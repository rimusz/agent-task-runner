//! End-to-end swarm awareness (#199): two fake CLI runs on one repo.

use super::*;
use std::os::unix::fs::PermissionsExt;

fn git(cwd: &std::path::Path, args: &[&str]) {
    let st = crate::util::git_command()
        .current_dir(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

/// One fake `claude` for both tasks, branching on `$ATR_TASK_KEY`:
/// - `t1-*` turn 0 reads `src/lib.rs` and `notes.md` (stream-json `Read`
///   tool_use), then stays live until `$OUT/t1-release` exists.
/// - `t2-*` edits `src/lib.rs` (read by T1) and creates `unrelated.txt`.
///
/// Every turn's prompt (stdin + args) lands in `$OUT/prompt-<key>-<n>.txt`.
fn write_fake_cli(dir: &std::path::Path, out: &std::path::Path) -> std::path::PathBuf {
    let cli = dir.join("fake-claude");
    std::fs::write(
        &cli,
        format!(
            r#"#!/bin/sh
OUT='{out}'
n=$(ls "$OUT" | grep -c "^prompt-$ATR_TASK_KEY-")
cat > "$OUT/prompt-$ATR_TASK_KEY-$n.txt"
echo "$@" >> "$OUT/prompt-$ATR_TASK_KEY-$n.txt"
echo '{{"type":"system","subtype":"init","session_id":"sess-'"$ATR_TASK_KEY"'"}}'
case "$ATR_TASK_KEY" in
  t1-*)
    if [ "$n" = "0" ]; then
      printf '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"r1","name":"Read","input":{{"file_path":"%s/src/lib.rs"}}}},{{"type":"tool_use","id":"r2","name":"Read","input":{{"file_path":"%s/notes.md"}}}}]}}}}\n' "$PWD" "$PWD"
      touch "$OUT/t1-read"
      i=0
      while [ ! -e "$OUT/t1-release" ] && [ "$i" -lt 600 ]; do
        echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working"}}]}}}}'
        sleep 0.05
        i=$((i + 1))
      done
    fi
    ;;
  t2-*)
    if [ "$n" = "0" ]; then
      echo 'changed by t2' >> src/lib.rs
      echo 'not read by t1' > unrelated.txt
    else
      touch "$OUT/t2-live"
      i=0
      while [ ! -e "$OUT/t2-release" ] && [ "$i" -lt 600 ]; do
        sleep 0.05
        i=$((i + 1))
      done
    fi
    ;;
esac
echo '{{"type":"result","subtype":"success","result":"done","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
            out = out.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    cli
}

fn swarm_shared(
    dir: &std::path::Path,
    repo: &std::path::Path,
    cli: &std::path::Path,
    enabled: bool,
) -> std::sync::Arc<Shared> {
    let prompt_file = dir.join("p.md");
    std::fs::write(&prompt_file, "sys\n").unwrap();
    let cfg_path = dir.join("c.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{wt}"
repo_path = "{repo}"
system_prompt_file = "{pf}"
kill_grace = "200ms"
[cache]
worktree_pool = false
[github]
poll_interval = "60s"
[swarm_awareness]
enabled = {enabled}
check_interval = "1h"
rate_limit = "1h"
max_notes = 1
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
max_parallel = 2
run_timeout = "60s"
"#,
            db = dir.join("s.db").display(),
            wt = dir.join("wt").display(),
            repo = repo.display(),
            pf = prompt_file.display(),
            cli = cli.display(),
        ),
    )
    .unwrap();
    let cfg = crate::config::load_config(&cfg_path).unwrap();
    crate::app::Shared::from_config(cfg_path, cfg).unwrap()
}

fn overlap_notes(shared: &Shared, key: &str) -> Vec<crate::db::Message> {
    shared
        .db
        .pending_messages(key)
        .unwrap()
        .into_iter()
        .filter(|m| m.source == crate::swarm::OVERLAP_SOURCE)
        .collect()
}

async fn wait_for(path: &std::path::Path, secs: u64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_runs_one_repo_overlap_note_is_deduped_rate_limited_and_waits_for_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app");
    crate::worktree::init_sample_repo(&repo).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(repo.join("notes.md"), "notes\n").unwrap();
    git(&repo, &["add", "src/lib.rs", "notes.md"]);
    git(&repo, &["commit", "-m", "files"]);
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let cli = write_fake_cli(dir.path(), &out);
    let shared = swarm_shared(dir.path(), &repo, &cli, true);
    let provider = shared
        .config
        .read()
        .unwrap()
        .provider("claude")
        .unwrap()
        .clone();

    let (t1, t2) = ("t1-swarm", "t2-swarm");
    for (k, body) in [(t1, "task one"), (t2, "task two")] {
        shared
            .db
            .upsert_task(k, &repo.display().to_string(), None)
            .unwrap();
        shared.db.set_status(k, "running").unwrap();
        shared.db.enqueue_message(k, body, "cli").unwrap();
    }

    // T1's first turn: reads two files, then stays live.
    let t1_turn = tokio::spawn(run_claimed(shared.clone(), t1.into(), provider.clone()));
    wait_for(&out.join("t1-read"), 20).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while shared.swarm.read_files_for(t1).len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "T1 reads not recorded"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        shared.swarm.read_files_for(t1),
        vec!["notes.md".to_string(), "src/lib.rs".to_string()]
    );
    let t1_run = shared.db.open_run_for_task(t1).unwrap().expect("T1 live");

    // T2's whole turn: edits src/lib.rs (read by T1) + unrelated.txt (not read).
    run_claimed(shared.clone(), t2.into(), provider.clone())
        .await
        .unwrap();
    let notes = overlap_notes(&shared, t1);
    assert_eq!(notes.len(), 1, "exactly one note: {notes:?}");
    assert!(notes[0].body.contains("`t2-swarm`"), "{}", notes[0].body);
    assert!(notes[0].body.contains("`src/lib.rs`"), "{}", notes[0].body);
    assert!(notes[0].body.contains("+1 -0"), "{}", notes[0].body);
    assert!(notes[0].body.contains("git -C "), "{}", notes[0].body);
    assert!(
        !notes[0].body.contains("unrelated.txt"),
        "{}",
        notes[0].body
    );
    assert!(
        overlap_notes(&shared, t2).is_empty(),
        "T2 read nothing, so it gets no notes"
    );

    // Repeated edits while T2 is running again: same (file, task) pair never
    // notifies twice, and a second read file inside the rate window is held back.
    shared.db.set_status(t2, "running").unwrap();
    shared.db.enqueue_message(t2, "still going", "cli").unwrap();
    let t2_again = tokio::spawn(run_claimed(shared.clone(), t2.into(), provider.clone()));
    wait_for(&out.join("t2-live"), 20).await;
    let t2_wt =
        std::path::PathBuf::from(shared.db.get_task(t2).unwrap().unwrap().worktree.unwrap());
    std::fs::write(t2_wt.join("src/lib.rs"), "pub fn a() {}\nmore\nand more\n").unwrap();
    std::fs::write(t2_wt.join("unrelated.txt"), "still not read\n").unwrap();
    std::fs::write(t2_wt.join("notes.md"), "notes\nedited by t2\n").unwrap();
    assert_eq!(crate::swarm::check_overlaps_sync(&shared, None), 0);
    assert_eq!(crate::swarm::check_overlaps_sync(&shared, Some(&repo)), 0);
    assert_eq!(overlap_notes(&shared, t1).len(), 1, "rate-limited");
    // After the window, the other read file gets its own (single) note. The
    // window is closed by shrinking it in the live config, not by sleeping
    // past it: starting T2 again takes longer than a short window on a slow
    // host, which let the held-back note through before the checks above.
    shared.config.write().unwrap().swarm_awareness.rate_limit = Duration::ZERO;
    assert_eq!(crate::swarm::check_overlaps_sync(&shared, None), 1);
    assert_eq!(crate::swarm::check_overlaps_sync(&shared, None), 0);
    let notes = overlap_notes(&shared, t1);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[1].body.contains("`notes.md`"), "{}", notes[1].body);
    std::fs::write(out.join("t2-release"), "").unwrap();
    t2_again.await.unwrap().unwrap();

    // Never interrupts the live turn: T1's run is still open, notes unconsumed.
    assert_eq!(shared.db.open_run_for_task(t1).unwrap(), Some(t1_run));
    assert!(!t1_turn.is_finished());
    let first_prompt = std::fs::read_to_string(out.join(format!("prompt-{t1}-0.txt"))).unwrap();
    assert!(
        !first_prompt.contains("[swarm awareness]"),
        "{first_prompt}"
    );

    // Live turn ends normally; the notes queue the next turn.
    std::fs::write(out.join("t1-release"), "").unwrap();
    t1_turn.await.unwrap().unwrap();
    assert_eq!(
        shared.db.run_outcome(t1_run).unwrap().as_deref(),
        Some("success")
    );
    assert_eq!(shared.db.get_task(t1).unwrap().unwrap().status, "queued");
    assert_eq!(overlap_notes(&shared, t1).len(), 2);

    // Next turn: delivered with it.
    shared.db.set_status(t1, "running").unwrap();
    run_claimed(shared.clone(), t1.into(), provider.clone())
        .await
        .unwrap();
    let second_prompt = std::fs::read_to_string(out.join(format!("prompt-{t1}-1.txt"))).unwrap();
    assert!(
        second_prompt.contains("[swarm awareness]"),
        "{second_prompt}"
    );
    assert!(second_prompt.contains("src/lib.rs"), "{second_prompt}");
    assert!(second_prompt.contains("notes.md"), "{second_prompt}");
    assert!(overlap_notes(&shared, t1).is_empty());

    // Overlap events are on T1's run log.
    let events = shared.db.events_for_run(t1_run).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == crate::swarm::OVERLAP_EVENT)
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_off_runs_record_nothing_and_queue_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app");
    crate::worktree::init_sample_repo(&repo).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(repo.join("notes.md"), "notes\n").unwrap();
    git(&repo, &["add", "src/lib.rs", "notes.md"]);
    git(&repo, &["commit", "-m", "files"]);
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let cli = write_fake_cli(dir.path(), &out);
    let shared = swarm_shared(dir.path(), &repo, &cli, false);
    let provider = shared
        .config
        .read()
        .unwrap()
        .provider("claude")
        .unwrap()
        .clone();
    let (t1, t2) = ("t1-off", "t2-off");
    for k in [t1, t2] {
        shared
            .db
            .upsert_task(k, &repo.display().to_string(), None)
            .unwrap();
        shared.db.set_status(k, "running").unwrap();
        shared.db.enqueue_message(k, "go", "cli").unwrap();
    }
    let t1_turn = tokio::spawn(run_claimed(shared.clone(), t1.into(), provider.clone()));
    wait_for(&out.join("t1-read"), 20).await;
    run_claimed(shared.clone(), t2.into(), provider.clone())
        .await
        .unwrap();
    assert!(shared.swarm.read_files_for(t1).is_empty());
    assert_eq!(crate::swarm::check_overlaps_sync(&shared, None), 0);
    std::fs::write(out.join("t1-release"), "").unwrap();
    t1_turn.await.unwrap().unwrap();
    assert!(overlap_notes(&shared, t1).is_empty());
    assert_eq!(shared.db.get_task(t1).unwrap().unwrap().status, "waiting");
}

fn running_pair(shared: &Shared, key: &str, repo: &std::path::Path) -> i64 {
    shared
        .db
        .upsert_task(key, &repo.display().to_string(), None)
        .unwrap();
    shared.db.set_status(key, "running").unwrap();
    shared.db.start_run(key, "claude", "m").unwrap()
}

#[test]
fn task_message_reaches_one_or_all_and_refuses_outsiders() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app");
    let other = dir.path().join("other");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let cli = dir.path().join("true");
    std::fs::write(&cli, "").unwrap();
    let shared = swarm_shared(dir.path(), &repo, &cli, true);

    let a = running_pair(&shared, "a-swarm", &repo);
    let b = running_pair(&shared, "b-swarm", &repo);
    let c = running_pair(&shared, "c-swarm", &repo);
    let elsewhere = running_pair(&shared, "other-repo", &other);
    running_pair(&shared, "idle-swarm", &repo);
    shared.db.set_status("idle-swarm", "waiting").unwrap();
    running_pair(&shared, "opt-swarm", &repo);
    shared
        .db
        .set_task_labels("opt-swarm", "atr:no-swarm")
        .unwrap();

    let one = crate::swarm::send_task_message(
        &shared,
        crate::swarm::TaskMessageRequest {
            from_key: "a-swarm".into(),
            to_key: Some("b-swarm".into()),
            broadcast: false,
            message: "check src/lib.rs".into(),
        },
    )
    .unwrap();
    assert_eq!(one.delivered, vec!["b-swarm".to_string()]);
    let pending = shared.db.pending_messages("b-swarm").unwrap();
    assert_eq!(pending.len(), 1);
    assert!(
        pending[0].body.contains("check src/lib.rs"),
        "{}",
        pending[0].body
    );
    assert!(pending[0].body.contains("a-swarm"), "{}", pending[0].body);
    assert!(
        pending[0].source.starts_with("swarm:"),
        "{}",
        pending[0].source
    );
    assert!(shared.db.pending_messages("c-swarm").unwrap().is_empty());

    let has = |run: i64, kind: &str| {
        shared
            .db
            .events_for_run(run)
            .unwrap()
            .iter()
            .any(|e| e.kind == kind)
    };
    assert!(has(a, crate::swarm::MESSAGE_OUT_EVENT));
    assert!(has(b, crate::swarm::MESSAGE_IN_EVENT));

    let all = crate::swarm::send_task_message(
        &shared,
        crate::swarm::TaskMessageRequest {
            from_key: "a-swarm".into(),
            to_key: None,
            broadcast: true,
            message: "heads up".into(),
        },
    )
    .unwrap();
    assert_eq!(
        all.delivered,
        vec!["b-swarm".to_string(), "c-swarm".to_string()]
    );
    assert!(shared.db.pending_messages("other-repo").unwrap().is_empty());
    assert!(shared.db.pending_messages("idle-swarm").unwrap().is_empty());
    assert!(shared.db.pending_messages("opt-swarm").unwrap().is_empty());
    assert!(has(c, crate::swarm::MESSAGE_IN_EVENT));
    let _ = elsewhere;

    let err = crate::swarm::send_task_message(
        &shared,
        crate::swarm::TaskMessageRequest {
            from_key: "a-swarm".into(),
            to_key: Some("other-repo".into()),
            broadcast: false,
            message: "nope".into(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("not on the same repo"), "{err}");

    let err = crate::swarm::send_task_message(
        &shared,
        crate::swarm::TaskMessageRequest {
            from_key: "a-swarm".into(),
            to_key: Some("idle-swarm".into()),
            broadcast: false,
            message: "nope".into(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("not running"), "{err}");

    let err = crate::swarm::send_task_message(
        &shared,
        crate::swarm::TaskMessageRequest {
            from_key: "a-swarm".into(),
            to_key: Some("missing-swarm".into()),
            broadcast: false,
            message: "nope".into(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown task"), "{err}");

    shared.config.write().unwrap().swarm_awareness.enabled = false;
    let err = crate::swarm::send_task_message(
        &shared,
        crate::swarm::TaskMessageRequest {
            from_key: "a-swarm".into(),
            to_key: Some("b-swarm".into()),
            broadcast: false,
            message: "nope".into(),
        },
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("disabled"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_without_read_paths_reports_unsupported_and_queues_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app");
    crate::worktree::init_sample_repo(&repo).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    git(&repo, &["add", "src/lib.rs"]);
    git(&repo, &["commit", "-m", "files"]);
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let cli = write_fake_cli(dir.path(), &out);
    let shared = swarm_shared(dir.path(), &repo, &cli, true);
    {
        let mut cfg = shared.config.write().unwrap();
        let p = cfg.providers.first_mut().unwrap();
        p.kind = "codex".into();
        p.name = "codex".into();
    }
    let provider = shared.config.read().unwrap().providers[0].clone();
    assert!(!crate::swarm::read_path_support(&provider).is_supported());

    let (t1, t2) = ("t1-codex", "t2-codex");
    for k in [t1, t2] {
        shared
            .db
            .upsert_task(k, &repo.display().to_string(), None)
            .unwrap();
        shared.db.set_status(k, "running").unwrap();
        shared.db.enqueue_message(k, "go", "cli").unwrap();
    }
    let t1_turn = tokio::spawn(run_claimed(shared.clone(), t1.into(), provider.clone()));
    wait_for(&out.join("t1-read"), 20).await;
    let t1_run = shared.db.open_run_for_task(t1).unwrap().expect("open");
    let events = shared.db.events_for_run(t1_run).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == crate::swarm::UNSUPPORTED_EVENT && e.raw.contains("unsupported")),
        "{events:?}"
    );
    assert!(shared.swarm.read_files_for(t1).is_empty());
    run_claimed(shared.clone(), t2.into(), provider)
        .await
        .unwrap();
    assert!(overlap_notes(&shared, t1).is_empty());
    assert_eq!(crate::swarm::check_overlaps_sync(&shared, None), 0);
    std::fs::write(out.join("t1-release"), "").unwrap();
    t1_turn.await.unwrap().unwrap();
}

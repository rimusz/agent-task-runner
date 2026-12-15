//! End-to-end tests for hub per-PR watch (stage 1, #511):
//!
//! 1. Forced-conflict PR (base moves after PR branch is opened) is fixed by ONE
//!    same-branch coding task queued over real HTTP `POST /worker/task` with NO
//!    bot/chat turn; the worker's real scheduler merges base into the PR branch,
//!    resolves the conflict, and pushes non-force-push back to `origin`.
//! 2. Red-check PR hits the 2-try cap, sends the PR back to the repo owner via
//!    the `#424` durable outbox + fake `tincan`, respects rate-limit backoff,
//!    and exposes state in `atr hub cycles` and the hub dashboard.
//! 3. Feature off (default) makes zero GitHub calls.

use atr::hub::{placement, pr_watch, router, Env, GhSeen, Hub, RealActions, RealGh, RealStatus};
use atr::Shared;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const REPO: &str = "example/app-repo";

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct FakeGh {
    bin: PathBuf,
    state: PathBuf,
}

impl FakeGh {
    fn install(root: &Path) -> Self {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh-hub.sh");
        let bin = root.join("gh");
        let state = root.join("gh-state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::copy(src, &bin).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self { bin, state }
    }

    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(&self.bin)
            .args(args)
            .env("ATR_FAKE_GH_STATE", &self.state)
            .output()
            .expect("fake gh");
        assert!(
            out.status.success(),
            "fake gh {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn gh_log(&self) -> String {
        std::fs::read_to_string(self.state.join("gh.log")).unwrap_or_default()
    }

    fn clear_log(&self) {
        let _ = std::fs::remove_file(self.state.join("gh.log"));
    }
}

fn install_fake_tincan(root: &Path) -> (PathBuf, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh");
    let bin = root.join("tincan");
    let log = root.join("tincan.log");
    std::fs::copy(src, &bin).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (bin, log)
}

/// Fake claude CLI that resolves the merge conflict with `origin/main` in the
/// worktree by merging (never rebasing, never force-pushing) and writing a
/// clean merge commit.
fn install_conflict_resolver_cli(root: &Path) -> PathBuf {
    let bin = root.join("claude");
    let script = r#"#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == "--version" || "${1:-}" == "-V" || "${1:-}" == "-v" ]]; then
  echo "claude 2.1.287"
  exit 0
fi
if [[ -d .git || -f .git ]]; then
  export GIT_AUTHOR_NAME="tester"
  export GIT_AUTHOR_EMAIL="tester@example.com"
  export GIT_COMMITTER_NAME="tester"
  export GIT_COMMITTER_EMAIL="tester@example.com"
  git fetch --quiet origin main
  if ! git merge --no-edit origin/main >/dev/null 2>&1; then
    printf 'resolved-both\n' > shared.txt
    git add shared.txt
    git commit --no-edit -m "Resolve merge conflict with main" >/dev/null
  fi
fi
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"merged main and resolved conflict"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"merged origin/main and resolved conflict","session_id":"sess-1","total_cost_usd":0.001,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":10}}'
"#;
    std::fs::write(&bin, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// Create a bare origin with a forced merge conflict between `main` and `branch`.
/// Returns `(origin_path, worker_clone_path, main_tip, pr_tip)`.
fn setup_forced_conflict_repo(root: &Path, branch: &str) -> (PathBuf, PathBuf, String, String) {
    let origin = root.join("origin.git");
    let seed = root.join("seed");
    let clone = root.join("app-repo");
    std::fs::create_dir_all(&seed).unwrap();
    git(root, &["init", "--bare", "-b", "main", "origin.git"]);
    git(&seed, &["init", "-b", "main"]);
    std::fs::write(seed.join("shared.txt"), "base-initial\n").unwrap();
    git(&seed, &["add", "shared.txt"]);
    git(&seed, &["commit", "-q", "-m", "initial"]);

    // Open PR branch modifying shared.txt
    git(&seed, &["checkout", "-q", "-b", branch]);
    std::fs::write(seed.join("shared.txt"), "from-pr\n").unwrap();
    git(&seed, &["add", "shared.txt"]);
    git(&seed, &["commit", "-q", "-m", "pr change"]);
    let pr_tip = git(&seed, &["rev-parse", "HEAD"]);

    // Move base `main` modifying the same line -> real merge conflict!
    git(&seed, &["checkout", "-q", "main"]);
    std::fs::write(seed.join("shared.txt"), "from-main\n").unwrap();
    git(&seed, &["add", "shared.txt"]);
    git(&seed, &["commit", "-q", "-m", "base moves"]);
    let main_tip = git(&seed, &["rev-parse", "HEAD"]);

    let origin_str = origin.to_string_lossy().to_string();
    git(&seed, &["push", "-q", &origin_str, "main", branch]);
    git(root, &["clone", "-q", &origin_str, "app-repo"]);
    (origin, clone, main_tip, pr_tip)
}

async fn run_pr_watch_tick(
    hub: &Arc<Shared>,
    memos: &(placement::Memo, router::Memo),
    gh: &FakeGh,
) {
    let s = hub.clone();
    let gh_bin = gh.bin.display().to_string();
    let gh_state = gh.state.clone();
    // SAFETY: FakeGh uses gh-state next to bin when ATR_FAKE_GH_STATE is unset;
    // since gh.bin and gh.state are siblings in root, no env mutation is needed.
    let _ = gh_state;
    // Build fresh memos inside blocking closure since they aren't needed across ticks here.
    let _ = memos;
    tokio::task::spawn_blocking(move || {
        let c = s.config.read().unwrap().clone();
        let real_gh = RealGh {
            cfg: &c,
            config_path: &s.config_path,
            gh: gh_bin,
        };
        let status = RealStatus { shared: s.clone() };
        let act = RealActions {
            shared: s.clone(),
            cfg: c.clone(),
        };
        let memo = placement::Memo::default();
        let rmemo = router::Memo::default();
        let h = Hub {
            cfg: &c,
            db: &s.db,
            env: Env {
                gh: &real_gh,
                status: &status,
                act: &act,
            },
            memo: &memo,
            router_memo: &rmemo,
            gh_seen: GhSeen::default(),
        };
        h.pr_watch_tick(None, false).unwrap();
        // `flush_sent_back` uses a process-wide BUSY guard to avoid concurrent
        // flushes in production; serialize calls across parallel tests here so
        // one test's flush never skips another test's outbox.
        static FLUSH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = FLUSH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        atr::hub_report::flush_sent_back(&c, &s.db);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn forced_conflict_pr_is_fixed_by_one_same_branch_task_with_no_bot_turn() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gh = FakeGh::install(root);
    let (tincan_bin, tincan_log) = install_fake_tincan(root);
    let claude_bin = install_conflict_resolver_cli(root);
    let key_file = root.join("hub.key");
    std::fs::write(&key_file, "test-shared-hub-key-0123456789\n").unwrap();
    let prompt_file = root.join("prompt.md");
    std::fs::write(&prompt_file, "system\n").unwrap();

    let branch = "feat/conflict";
    let (origin, worker_repo, main_tip, pr_tip) = setup_forced_conflict_repo(root, branch);

    // Start real worker (HTTP + scheduler) on a random loopback port.
    let worker_dir = root.join("worker");
    std::fs::create_dir_all(&worker_dir).unwrap();
    let worker_cfg_path = worker_dir.join("config.toml");
    std::fs::write(
        &worker_cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{w}/state.db"
worktree_root = "{w}/work"
system_prompt_file = "{prompt}"
[github]
enabled = false
cli = "{gh}"
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:1"
worker = "host-a"
command_token_file = "{key}"
[[provider]]
name = "claude"
kind = "claude"
cli = "{claude}"
timeout = "5m"
startup_timeout = "5m"
[[repo]]
name = "app-repo"
path = "{repo}"
github = "{REPO}"
owner = "app-owner"
"#,
            w = worker_dir.display(),
            prompt = prompt_file.display(),
            gh = gh.bin.display(),
            key = key_file.display(),
            claude = claude_bin.display(),
            repo = worker_repo.display(),
        ),
    )
    .unwrap();
    let worker_cfg = atr::load_config(&worker_cfg_path).unwrap();
    let worker = Shared::from_config(worker_cfg_path, worker_cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_addr = listener.local_addr().unwrap();
    let http_worker = worker.clone();
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(http_worker)).await;
    });
    let sched_worker = worker.clone();
    let sched_task = tokio::spawn(async move {
        atr::scheduler::scheduler_loop(sched_worker).await;
    });

    // Start hub node (pr_watch = true, remote worker over HTTP).
    let hub_dir = root.join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub_cfg_path = hub_dir.join("hub.toml");
    std::fs::write(
        &hub_cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{h}/state.db"
worktree_root = "{h}/work"
system_prompt_file = "{prompt}"
[github]
enabled = false
cli = "{gh}"
[host]
enabled = false
[notify.tincan]
enabled = true
bin = "{tincan}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{repo}"
github = "{REPO}"
owner = "app-owner"
[hub]
enabled = true
placement = false
pr_watch = true
pr_watch_quiet_after = "0"
command_token_file = "{key}"
[[worker]]
name = "host-a"
label = "atr:host-a"
status_url = "http://{addr}/status"
"#,
            h = hub_dir.display(),
            prompt = prompt_file.display(),
            gh = gh.bin.display(),
            tincan = tincan_bin.display(),
            repo = worker_repo.display(),
            key = key_file.display(),
            addr = worker_addr,
        ),
    )
    .unwrap();
    let hub_cfg = atr::load_config(&hub_cfg_path).unwrap();
    let hub = Shared::from_config(hub_cfg_path, hub_cfg).unwrap();

    // Seed same-repo PR #12 with real forced conflict in fake-gh-hub.sh.
    gh.run(&["seed", REPO, "12", "atr:code", "Conflicting PR"]);
    gh.run(&["head", REPO, "12", &pr_tip]);
    gh.run(&["pr-meta", REPO, "12", "branch", branch]);
    gh.run(&["pr-meta", REPO, "12", "base", "main"]);
    gh.run(&["pr-meta", REPO, "12", "mergeable", "CONFLICTING"]);
    gh.run(&["pr-meta", REPO, "12", "merge_state", "DIRTY"]);

    // Also seed a conflicting FORK PR #13 whose head branch is `main` at a
    // different SHA than upstream `main`. It must NEVER queue a task and must
    // NEVER touch upstream `main`, while notifying the repo owner once.
    gh.run(&["seed", REPO, "13", "atr:code", "Fork PR on main"]);
    gh.run(&[
        "head",
        REPO,
        "13",
        "9999999999999999999999999999999999999999",
    ]);
    gh.run(&["pr-meta", REPO, "13", "branch", "main"]);
    gh.run(&["pr-meta", REPO, "13", "base", "main"]);
    gh.run(&["pr-meta", REPO, "13", "head_repo", "fork-owner/app-repo"]);
    gh.run(&["pr-meta", REPO, "13", "mergeable", "CONFLICTING"]);
    gh.run(&["pr-meta", REPO, "13", "merge_state", "DIRTY"]);

    let memos = (placement::Memo::default(), router::Memo::default());
    // Tick 1: hub detects conflict and queues ONE same-branch fix task to worker with NO bot turn.
    run_pr_watch_tick(&hub, &memos, &gh).await;

    // Fork PR #13 must NOT have queued any task and must have notified owner once.
    assert!(
        worker
            .db
            .get_task("app-repo-pr-13-fix-1")
            .unwrap()
            .is_none(),
        "fork PR named main must never queue a fix task"
    );
    let fork_rec = pr_watch::load_record(&hub.db, REPO, 13).unwrap();
    assert_eq!(fork_rec.tries_used, 0);
    assert!(fork_rec.sent_back);
    assert!(
        fork_rec.next_action.contains("fork PR"),
        "{}",
        fork_rec.next_action
    );
    let fork_tincan = std::fs::read_to_string(&tincan_log).expect("tincan fork notice");
    assert!(fork_tincan.contains("#13"), "{fork_tincan}");
    assert!(fork_tincan.contains("fork-owner/app-repo"), "{fork_tincan}");

    let key = "app-repo-pr-12-fix-1";
    let rec_now = pr_watch::load_record(&hub.db, REPO, 12);
    let queued = worker.db.get_task(key).unwrap().unwrap_or_else(|| {
        panic!(
            "worker must have received same-branch fix task; rec={rec_now:?}; gh_log={}",
            gh.gh_log()
        )
    });
    assert_eq!(queued.output_kind, "branch");
    let target = atr::target_branch::get(&worker.db, key).expect("target_branch must be stored");
    assert_eq!(target.branch, branch);
    assert_eq!(target.expected_head, pr_tip);

    // Wait for worker scheduler to resolve the conflict and push back to origin.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let t = worker.db.get_task(key).unwrap().unwrap();
        let runs = worker.db.list_runs(Some(key)).unwrap();
        if t.status == "waiting" && !runs.is_empty() && runs.iter().all(|r| r.outcome.is_some()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fix task; status={} result={}",
            t.status,
            t.result_text
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Verify origin's PR branch now has a non-force-push merge commit with BOTH parents,
    // and upstream `main` was NEVER modified by the fork PR!
    assert_eq!(
        git(&origin, &["rev-parse", "refs/heads/main"]),
        main_tip,
        "upstream main must remain untouched"
    );
    let new_tip = git(&origin, &["rev-parse", &format!("refs/heads/{branch}")]);
    assert_ne!(new_tip, pr_tip, "PR branch must have advanced on origin");
    let parents = git(&origin, &["rev-list", "--parents", "-n", "1", &new_tip]);
    assert!(
        parents.contains(&pr_tip) && parents.contains(&main_tip),
        "expected merge commit with both {pr_tip} and {main_tip}, got: {parents}"
    );
    let content = git(&origin, &["show", &format!("{new_tip}:shared.txt")]);
    assert_eq!(content, "resolved-both");

    // Simulate GitHub now showing the new head as MERGEABLE + green checks.
    gh.run(&["head", REPO, "12", &new_tip]);
    gh.run(&["pr-meta", REPO, "12", "mergeable", "MERGEABLE"]);
    gh.run(&["pr-meta", REPO, "12", "merge_state", "CLEAN"]);
    gh.run(&[
        "pr-meta",
        REPO,
        "12",
        "checks",
        r#"[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS","isRequired":true}]"#,
    ]);
    run_pr_watch_tick(&hub, &memos, &gh).await;

    let rec = pr_watch::load_record(&hub.db, REPO, 12).unwrap();
    assert_eq!(rec.last_result, "clean");
    assert_eq!(rec.tries_used, 1);
    assert_eq!(rec.next_action, "none");
    assert!(worker
        .db
        .get_task("app-repo-pr-12-fix-2")
        .unwrap()
        .is_none());

    http_task.abort();
    sched_task.abort();
}

#[tokio::test]
async fn red_check_cap_sends_back_via_tincan_and_off_makes_zero_gh_calls() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gh = FakeGh::install(root);
    let (tincan_bin, tincan_log) = install_fake_tincan(root);
    let key_file = root.join("hub.key");
    std::fs::write(&key_file, "test-shared-hub-key-9876543210\n").unwrap();
    let prompt_file = root.join("prompt.md");
    std::fs::write(&prompt_file, "system\n").unwrap();

    let branch = "feat/red";
    let (origin, worker_repo, _main_tip, pr_tip) = setup_forced_conflict_repo(root, branch);

    // Worker node (HTTP only; no scheduler so tasks stay deterministically inspected).
    let worker_dir = root.join("worker");
    std::fs::create_dir_all(&worker_dir).unwrap();
    let worker_cfg_path = worker_dir.join("config.toml");
    std::fs::write(
        &worker_cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{w}/state.db"
worktree_root = "{w}/work"
system_prompt_file = "{prompt}"
[github]
enabled = false
cli = "{gh}"
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:1"
worker = "host-a"
command_token_file = "{key}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{repo}"
github = "{REPO}"
owner = "app-owner"
"#,
            w = worker_dir.display(),
            prompt = prompt_file.display(),
            gh = gh.bin.display(),
            key = key_file.display(),
            repo = worker_repo.display(),
        ),
    )
    .unwrap();
    let worker_cfg = atr::load_config(&worker_cfg_path).unwrap();
    let worker = Shared::from_config(worker_cfg_path, worker_cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_addr = listener.local_addr().unwrap();
    let http_worker = worker.clone();
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(http_worker)).await;
    });

    // Hub with pr_watch OFF first -> verify zero GitHub calls.
    let hub_dir = root.join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub_cfg_path = hub_dir.join("hub.toml");
    let make_hub_toml = |enabled: bool| {
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{h}/state.db"
worktree_root = "{h}/work"
system_prompt_file = "{prompt}"
[github]
enabled = false
cli = "{gh}"
[host]
enabled = false
[notify.tincan]
enabled = true
bin = "{tincan}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{repo}"
github = "{REPO}"
owner = "app-owner"
[hub]
enabled = true
placement = false
pr_watch = {enabled}
pr_watch_quiet_after = "0"
command_token_file = "{key}"
[[worker]]
name = "host-a"
label = "atr:host-a"
status_url = "http://{addr}/status"
"#,
            h = hub_dir.display(),
            prompt = prompt_file.display(),
            gh = gh.bin.display(),
            tincan = tincan_bin.display(),
            repo = worker_repo.display(),
            key = key_file.display(),
            addr = worker_addr,
        )
    };

    gh.run(&["seed", REPO, "20", "atr:code", "Red check PR"]);
    gh.run(&["head", REPO, "20", &pr_tip]);
    gh.run(&["pr-meta", REPO, "20", "branch", branch]);
    gh.run(&["pr-meta", REPO, "20", "base", "main"]);
    gh.run(&["pr-meta", REPO, "20", "mergeable", "MERGEABLE"]);
    gh.run(&[
        "pr-meta",
        REPO,
        "20",
        "checks",
        r#"[{"__typename":"CheckRun","name":"linux","status":"COMPLETED","conclusion":"FAILURE","isRequired":true}]"#,
    ]);
    gh.clear_log();

    std::fs::write(&hub_cfg_path, make_hub_toml(false)).unwrap();
    let hub_off = Shared::from_config(
        hub_cfg_path.clone(),
        atr::load_config(&hub_cfg_path).unwrap(),
    )
    .unwrap();
    let memos = (placement::Memo::default(), router::Memo::default());
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(
        gh.gh_log().trim().is_empty(),
        "feature off must make zero GitHub calls, got: {}",
        gh.gh_log()
    );

    // Enable pr_watch and reload.
    std::fs::write(&hub_cfg_path, make_hub_toml(true)).unwrap();
    hub_off.reload().unwrap();

    // Tick 1: head 1 red -> queues try 1.
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(worker
        .db
        .get_task("app-repo-pr-20-fix-1")
        .unwrap()
        .is_some());

    // Mark try 1 finished on worker; same head polled again -> still 1 task.
    worker
        .db
        .set_status("app-repo-pr-20-fix-1", "failed")
        .unwrap();
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(worker
        .db
        .get_task("app-repo-pr-20-fix-2")
        .unwrap()
        .is_none());

    // Rate-limit on -> tick backs off (per owner/token), and the following tick makes zero gh calls.
    let bucket = pr_watch::backoff_bucket(&hub_off.config.read().unwrap(), REPO);
    gh.run(&["rate-limit", "on"]);
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(pr_watch::load_backoff_for(&hub_off.db, &bucket).is_some());
    gh.clear_log();
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(
        gh.gh_log().trim().is_empty(),
        "during backoff must make zero gh calls, got: {}",
        gh.gh_log()
    );

    // Clear rate limit & backoff, advance origin/feat/red to a real second commit -> queues try 2.
    gh.run(&["rate-limit", "off"]);
    hub_off
        .db
        .meta_delete(&pr_watch::backoff_meta_key(&bucket))
        .unwrap();
    let seed = root.join("seed");
    git(&seed, &["checkout", "-q", branch]);
    std::fs::write(seed.join("retry.txt"), "try-2\n").unwrap();
    git(&seed, &["add", "retry.txt"]);
    git(&seed, &["commit", "-q", "-m", "second attempt"]);
    let pr_tip2 = git(&seed, &["rev-parse", "HEAD"]);
    let origin_str = origin.to_string_lossy().to_string();
    git(&seed, &["push", "-q", &origin_str, branch]);
    gh.run(&["head", REPO, "20", &pr_tip2]);
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(worker
        .db
        .get_task("app-repo-pr-20-fix-2")
        .unwrap()
        .is_some());

    // Try 2 fails with no progress -> sent back to app-owner via real fake-tincan.sh, NO 3rd task!
    worker
        .db
        .set_status("app-repo-pr-20-fix-2", "failed")
        .unwrap();
    run_pr_watch_tick(&hub_off, &memos, &gh).await;
    assert!(worker
        .db
        .get_task("app-repo-pr-20-fix-3")
        .unwrap()
        .is_none());

    let log = std::fs::read_to_string(&tincan_log).expect("tincan must have been called");
    assert!(log.contains("app-owner"), "{log}");
    assert!(log.contains(REPO), "{log}");
    assert!(log.contains("#20"), "{log}");
    assert!(log.contains("tries=2/2"), "{log}");

    // Verify `atr hub cycles` and dashboard view expose the state clearly.
    let cycles = atr::hub_cmd::cycles_with_max_tries(&hub_off.db, false, 2).unwrap();
    let cycles_text = atr::hub_cmd::cycles_text(&cycles, false);
    assert!(cycles_text.contains("example/app-repo#20"), "{cycles_text}");
    assert!(cycles_text.contains("tries=2/2"), "{cycles_text}");
    assert!(
        cycles_text.contains("sent back to app-owner"),
        "{cycles_text}"
    );

    let cfg_now = hub_off.config.read().unwrap().clone();
    let dash = pr_watch::dashboard_view(&hub_off.db, &cfg_now, jiff::Timestamp::now(), &|_| {
        "12:00 UTC".into()
    })
    .unwrap();
    assert_eq!(dash["count"], 1);
    assert_eq!(dash["rows"][0]["status_label"], "Checks failing");
    assert_eq!(dash["rows"][0]["tries_text"], "2 of 2");
    assert_eq!(dash["rows"][0]["next_action"], "Sent back to app-owner");

    http_task.abort();
}

#[test]
fn rest_pagination_fetches_past_100_open_prs_through_fake_gh() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gh = FakeGh::install(root);
    let repo_dir = root.join("gh-state/example__app-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    // Seed 105 open PRs directly into fake-gh-hub state to keep setup instant.
    for n in 1..=105 {
        std::fs::write(repo_dir.join(format!("{n}.labels")), "atr:code\n").unwrap();
        std::fs::write(repo_dir.join(format!("{n}.head")), format!("sha{n:04}")).unwrap();
    }
    let prompt_file = root.join("prompt.md");
    std::fs::write(&prompt_file, "system\n").unwrap();
    let cfg_path = root.join("hub.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{p}"
[github]
enabled = false
cli = "{gh}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            d = root.display(),
            p = prompt_file.display(),
            gh = gh.bin.display(),
        ),
    )
    .unwrap();
    let cfg = atr::load_config(&cfg_path).unwrap();
    let real_gh = RealGh {
        cfg: &cfg,
        config_path: &cfg_path,
        gh: gh.bin.display().to_string(),
    };
    use atr::hub::GhApi;
    let prs = real_gh.list_open_prs(REPO).unwrap();
    assert_eq!(prs.len(), 105, "must paginate past 100 open PRs");
    assert!(prs.iter().any(|p| p.number == 1));
    assert!(prs.iter().any(|p| p.number == 51));
    assert!(prs.iter().any(|p| p.number == 105));
    let log = gh.gh_log();
    assert!(log.contains("page=1"), "{log}");
    assert!(log.contains("page=2"), "{log}");
}

#[tokio::test]
async fn pr_head_named_origin_slash_release_targets_verbatim_branch_not_release() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gh = FakeGh::install(root);
    let (tincan_bin, _tincan_log) = install_fake_tincan(root);
    let claude_bin = install_conflict_resolver_cli(root);
    let key_file = root.join("hub.key");
    std::fs::write(&key_file, "test-shared-hub-key-origin-prefix\n").unwrap();
    let prompt_file = root.join("prompt.md");
    std::fs::write(&prompt_file, "system\n").unwrap();

    // Create a bare origin with BOTH `origin/release` AND `release` pointing at
    // the exact same commit `pr_tip`, conflicting with `main`.
    let head_branch = "origin/release";
    let (origin, worker_repo, main_tip, pr_tip) = setup_forced_conflict_repo(root, head_branch);
    let seed = root.join("seed");
    let origin_str = origin.to_string_lossy().to_string();
    git(
        &seed,
        &[
            "push",
            "-q",
            &origin_str,
            &format!("{pr_tip}:refs/heads/release"),
        ],
    );
    git(&worker_repo, &["fetch", "-q", "origin"]);
    assert_eq!(
        git(&origin, &["rev-parse", "refs/heads/origin/release"]),
        pr_tip
    );
    assert_eq!(git(&origin, &["rev-parse", "refs/heads/release"]), pr_tip);

    // Start real worker (HTTP + scheduler) on loopback.
    let worker_dir = root.join("worker");
    std::fs::create_dir_all(&worker_dir).unwrap();
    let worker_cfg_path = worker_dir.join("config.toml");
    std::fs::write(
        &worker_cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{w}/state.db"
worktree_root = "{w}/work"
system_prompt_file = "{prompt}"
[github]
enabled = false
cli = "{gh}"
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:1"
worker = "host-a"
command_token_file = "{key}"
[[provider]]
name = "claude"
kind = "claude"
cli = "{claude}"
timeout = "5m"
startup_timeout = "5m"
[[repo]]
name = "app-repo"
path = "{repo}"
github = "{REPO}"
owner = "app-owner"
"#,
            w = worker_dir.display(),
            prompt = prompt_file.display(),
            gh = gh.bin.display(),
            key = key_file.display(),
            claude = claude_bin.display(),
            repo = worker_repo.display(),
        ),
    )
    .unwrap();
    let worker_cfg = atr::load_config(&worker_cfg_path).unwrap();
    let worker = Shared::from_config(worker_cfg_path, worker_cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let worker_addr = listener.local_addr().unwrap();
    let http_worker = worker.clone();
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(http_worker)).await;
    });
    let sched_worker = worker.clone();
    let sched_task = tokio::spawn(async move {
        atr::scheduler::scheduler_loop(sched_worker).await;
    });

    // Start hub with pr_watch enabled.
    let hub_dir = root.join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let hub_cfg_path = hub_dir.join("hub.toml");
    std::fs::write(
        &hub_cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{h}/state.db"
worktree_root = "{h}/work"
system_prompt_file = "{prompt}"
[github]
enabled = false
cli = "{gh}"
[host]
enabled = false
[notify.tincan]
enabled = true
bin = "{tincan}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{repo}"
github = "{REPO}"
owner = "app-owner"
[hub]
enabled = true
placement = false
pr_watch = true
pr_watch_quiet_after = "0"
command_token_file = "{key}"
[[worker]]
name = "host-a"
label = "atr:host-a"
status_url = "http://{addr}/status"
"#,
            h = hub_dir.display(),
            prompt = prompt_file.display(),
            gh = gh.bin.display(),
            tincan = tincan_bin.display(),
            repo = worker_repo.display(),
            key = key_file.display(),
            addr = worker_addr,
        ),
    )
    .unwrap();
    let hub_cfg = atr::load_config(&hub_cfg_path).unwrap();
    let hub = Shared::from_config(hub_cfg_path, hub_cfg).unwrap();

    // Seed conflicting PR #41 whose GitHub headRefName is literally `origin/release`.
    gh.run(&["seed", REPO, "41", "atr:code", "Literal origin/release PR"]);
    gh.run(&["head", REPO, "41", &pr_tip]);
    gh.run(&["pr-meta", REPO, "41", "branch", head_branch]);
    gh.run(&["pr-meta", REPO, "41", "base", "main"]);
    gh.run(&["pr-meta", REPO, "41", "mergeable", "CONFLICTING"]);
    gh.run(&["pr-meta", REPO, "41", "merge_state", "DIRTY"]);

    let memos = (placement::Memo::default(), router::Memo::default());
    run_pr_watch_tick(&hub, &memos, &gh).await;

    let key = "app-repo-pr-41-fix-1";
    let target = atr::target_branch::get(&worker.db, key).expect("target_branch must be stored");
    assert_eq!(
        target.branch, "origin/release",
        "GitHub headRefName starting with origin/ must be kept verbatim, not stripped to release"
    );
    assert_eq!(target.expected_head, pr_tip);

    // Wait for worker scheduler to resolve and push.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let t = worker.db.get_task(key).unwrap().unwrap();
        let runs = worker.db.list_runs(Some(key)).unwrap();
        if t.status == "waiting" && !runs.is_empty() && runs.iter().all(|r| r.outcome.is_some()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for origin/release fix task; status={} result={}",
            t.status,
            t.result_text
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Verify `refs/heads/origin/release` advanced with the merge commit AND
    // `refs/heads/release` stayed completely untouched at `pr_tip`!
    let new_tip = git(&origin, &["rev-parse", "refs/heads/origin/release"]);
    assert_ne!(new_tip, pr_tip, "origin/release must have advanced");
    let parents = git(&origin, &["rev-list", "--parents", "-n", "1", &new_tip]);
    assert!(
        parents.contains(&pr_tip) && parents.contains(&main_tip),
        "expected merge commit with both {pr_tip} and {main_tip}, got: {parents}"
    );
    assert_eq!(
        git(&origin, &["rev-parse", "refs/heads/release"]),
        pr_tip,
        "refs/heads/release must NEVER be modified when PR head is origin/release"
    );

    http_task.abort();
    sched_task.abort();
}

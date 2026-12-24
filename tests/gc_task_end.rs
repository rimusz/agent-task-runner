//! #282: a task's own worktree goes when the task ends and nothing in it is
//! undelivered, through the real scheduler and a fake agent. Everything
//! else stays: uncommitted files, commits that were never pushed, and the
//! tree of a `needs_attention` task.
#[allow(dead_code)]
mod common;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

use common::Harness;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// One claude provider and per-task worktrees (no pool).
async fn harness(behaviour: &str) -> Harness {
    let h = Harness::with_providers(&[("claude", true, behaviour)], "127.0.0.1:0").await;
    let path = h.shared.config.path.clone();
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("\n[cache]\nworktree_pool = false\n");
    std::fs::write(&path, text).unwrap();
    h.shared.reload().unwrap();
    h
}

/// Give the harness repo a remote the fake agent can push to.
fn add_remote(h: &Harness) -> PathBuf {
    let remote = h.dir.path().join("remote.git");
    git(h.dir.path(), &["init", "-q", "--bare", "remote.git"]);
    git(
        &h.repo,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&h.repo, &["push", "-q", "origin", "main"]);
    remote
}

fn tree(h: &Harness, key: &str) -> PathBuf {
    h.dir.path().join("work").join("repo").join(key)
}

/// The run is over and the scheduler has let go of the task. The task-end
/// cleanup starts right after that: [`removed`] waits for it.
async fn settled(h: &Harness, key: &str, status: &str, runs: usize) {
    h.wait_until(key, 20_000, |h| {
        let at_rest = h
            .shared
            .db
            .get_task(key)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == status);
        let all_ended = h
            .shared
            .db
            .list_runs(Some(key))
            .is_ok_and(|r| r.len() == runs && r.iter().all(|r| r.outcome.is_some()));
        at_rest && all_ended && !h.shared.run.inflight.lock().unwrap().contains_key(key)
    })
    .await;
}

/// The scheduler's task-end cleanup removed the task's tree and the task
/// row forgot the path.
async fn removed(h: &Harness, key: &str) {
    let wt = tree(h, key);
    h.wait_until(key, 20_000, |h| {
        !wt.exists() && worktree_of(h, key).is_none()
    })
    .await;
}

/// What the task-end cleanup says about a tree that stays. The scheduler
/// asks the same after every run; asking again changes nothing.
fn kept_why(h: &Harness, key: &str) -> String {
    match atr::gc::on_task_end(&h.shared, key) {
        atr::gc::Outcome::Kept { why, .. } => why,
        other => panic!("expected the tree of {key} to be kept, got {other:?}"),
    }
}

fn worktree_of(h: &Harness, key: &str) -> Option<String> {
    h.shared.db.get_task(key).unwrap().unwrap().worktree
}

/// The agent commits and pushes: the task ends with a clean tree and all of
/// its work on the remote, so the tree is removed at once. A follow-up gets
/// a new tree on the task's branch and its push is a fast-forward.
#[tokio::test]
async fn clean_delivered_tree_is_removed_at_task_end_and_a_follow_up_continues_the_branch() {
    let h = harness("edit_lines").await;
    let remote = add_remote(&h);
    let wt = tree(&h, "demo-1");

    h.submit("demo-1", "add a line");
    settled(&h, "demo-1", "waiting", 1).await;
    assert_eq!(
        std::fs::read_to_string(h.fake_dir.join("claude.push"))
            .unwrap()
            .trim(),
        "pushed",
        "the fake agent delivered its commit"
    );
    // Clean and delivered: the scheduler removes it at task end.
    removed(&h, "demo-1").await;
    let first = git(&remote, &["rev-parse", "refs/heads/atr/demo-1"]);
    assert_eq!(git(&h.repo, &["rev-parse", "atr/demo-1"]), first);
    assert_eq!(
        git(&remote, &["rev-list", "--count", "main..atr/demo-1"]),
        "1"
    );

    // A follow-up: a second commit on top of the first. Had the new tree
    // started from `main` again, this push would be refused.
    std::fs::write(h.fake_dir.join("claude.lines"), "2").unwrap();
    std::fs::remove_file(h.fake_dir.join("claude.push")).unwrap();
    h.submit("demo-1", "one more line");
    settled(&h, "demo-1", "waiting", 2).await;
    assert_eq!(
        std::fs::read_to_string(h.fake_dir.join("claude.push"))
            .unwrap()
            .trim(),
        "pushed"
    );
    assert_eq!(
        git(&remote, &["rev-list", "--count", "main..atr/demo-1"]),
        "2",
        "the follow-up continued on the task branch"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/atr/demo-1~1"]),
        first
    );
    removed(&h, "demo-1").await;
    assert!(!wt.exists(), "removed again");
}

/// No remote takes the push: the commit exists only on the task's branch.
/// The tree stays, and so does one with uncommitted files.
#[tokio::test]
async fn undelivered_and_dirty_trees_survive_the_task_end() {
    let h = harness("edit_lines").await;
    h.submit("demo-1", "add a line");
    settled(&h, "demo-1", "waiting", 1).await;
    let wt = tree(&h, "demo-1");
    assert_eq!(kept_why(&h, "demo-1"), "1 unpushed commit");
    assert!(
        wt.join("CHANGE_claude.md").exists(),
        "an unpushed commit keeps the tree"
    );
    assert_eq!(git(&wt, &["rev-list", "--count", "main..HEAD"]), "1");
    assert_eq!(
        worktree_of(&h, "demo-1").as_deref(),
        Some(wt.to_str().unwrap())
    );

    std::fs::write(h.fake_dir.join("claude.behavior"), "edit_success").unwrap();
    h.submit("demo-2", "edit some files");
    settled(&h, "demo-2", "waiting", 1).await;
    let wt2 = tree(&h, "demo-2");
    let why = kept_why(&h, "demo-2");
    assert!(
        why.contains("uncommitted") || why.contains("unpushed"),
        "{why}"
    );
    assert!(
        wt2.join("ATR_A.md").exists(),
        "uncommitted work keeps the tree"
    );
    assert!(std::fs::read_to_string(wt2.join("README.md"))
        .unwrap()
        .contains("shadow-edit"));

    // A gc run leaves both where they are, and says why.
    let report = atr::gc::run(&h.shared, false, false, None, None, None).unwrap();
    assert!(
        report.ended.is_empty() && report.worktrees.is_empty(),
        "{report:?}"
    );
    assert_eq!(report.ended_kept.len(), 2, "{report:?}");
    assert!(wt.join("CHANGE_claude.md").exists());
    assert!(wt2.join("ATR_A.md").exists());
}

/// A pull-request task that changed nothing ends `needs_attention`. Its
/// tree is clean and has nothing to deliver, and it still stays.
#[tokio::test]
async fn needs_attention_task_keeps_its_tree() {
    let h = harness("success").await;
    h.install_gh_stub();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-n1",
            "# Nothing to do\n\nalready fixed upstream",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                source_kind: Some("cli".into()),
                title: Some("Nothing to do".into()),
                ..Default::default()
            },
        )
        .unwrap();
    settled(&h, "demo-n1", "needs_attention", 1).await;
    let wt = tree(&h, "demo-n1");
    assert!(kept_why(&h, "demo-n1").starts_with("needs_attention"));
    assert!(
        wt.join("README.md").exists(),
        "needs_attention keeps its tree"
    );
    let report = atr::gc::run(&h.shared, false, false, None, None, None).unwrap();
    assert!(report.ended.is_empty(), "{report:?}");
    assert!(
        report
            .ended_kept
            .iter()
            .any(|(p, why)| Path::new(p) == wt && why.starts_with("needs_attention")),
        "{report:?}"
    );
    assert!(wt.join("README.md").exists());
}

/// A run that changes nothing and a run that fails both end with a clean
/// tree: nothing to deliver, so it goes.
#[tokio::test]
async fn tree_of_a_run_that_changed_nothing_is_removed_on_success_and_on_failure() {
    let h = harness("success").await;
    h.submit("demo-1", "just answer");
    settled(&h, "demo-1", "waiting", 1).await;
    removed(&h, "demo-1").await;

    std::fs::write(h.fake_dir.join("claude.behavior"), "die").unwrap();
    h.submit("demo-2", "this one fails");
    settled(&h, "demo-2", "failed", 1).await;
    removed(&h, "demo-2").await;
}

/// The default: a pool slot is reused, never removed at task end.
#[tokio::test]
async fn pool_slot_is_not_removed_at_task_end() {
    let h = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    h.submit("demo-1", "just answer");
    settled(&h, "demo-1", "waiting", 1).await;
    let wt = worktree_of(&h, "demo-1").expect("the task keeps its slot path");
    assert!(atr::worktree::is_pool_worktree(Path::new(&wt)), "{wt}");
    assert!(Path::new(&wt).join("README.md").exists());
}

/// Make a pool slot and its task look unused for `days`.
fn age_slot(h: &Harness, key: &str, slot: &Path, days: u64) {
    let secs = days * 86_400;
    let then = jiff::Timestamp::now() - jiff::SignedDuration::from_secs(secs as i64);
    let stamp = then.to_string();
    h.shared.db.set_timestamps(key, &stamp, &stamp).unwrap();
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
    let dot_git = std::fs::read_to_string(slot.join(".git")).unwrap();
    let admin = PathBuf::from(dot_git.trim().strip_prefix("gitdir:").unwrap().trim());
    for p in [
        slot.to_path_buf(),
        slot.join(".atr"),
        admin.join("HEAD"),
        admin.join("logs").join("HEAD"),
    ] {
        if let Ok(f) = std::fs::File::open(&p) {
            f.set_modified(when).unwrap();
        }
    }
}

/// gc removes an idle pool slot whose work is delivered. The task that
/// comes back to it later continues on its branch, as it did while the slot
/// was still there.
#[tokio::test]
async fn idle_pool_slot_is_removed_by_gc_and_its_task_continues_the_branch_later() {
    let h = Harness::with_providers(&[("claude", true, "edit_lines")], "127.0.0.1:0").await;
    let remote = add_remote(&h);
    h.submit("demo-1", "add a line");
    settled(&h, "demo-1", "waiting", 1).await;
    let slot = PathBuf::from(worktree_of(&h, "demo-1").unwrap());
    assert!(atr::worktree::is_pool_worktree(&slot));
    let first = git(&remote, &["rev-parse", "refs/heads/atr/demo-1"]);

    // Used a moment ago: gc leaves it.
    let report = atr::gc::run(&h.shared, false, false, None, None, None).unwrap();
    assert!(report.pool_removed.is_empty(), "{report:?}");
    assert_eq!(report.pool_recent, 1, "{report:?}");
    assert!(slot.join("CHANGE_claude.md").exists());

    age_slot(&h, "demo-1", &slot, 8);
    let report = atr::gc::run(&h.shared, false, false, None, None, None).unwrap();
    assert_eq!(report.pool_removed, vec![slot.display().to_string()]);
    assert!(!slot.exists());

    std::fs::write(h.fake_dir.join("claude.lines"), "2").unwrap();
    std::fs::remove_file(h.fake_dir.join("claude.push")).unwrap();
    h.submit("demo-1", "one more line");
    settled(&h, "demo-1", "waiting", 2).await;
    assert_eq!(
        git(&remote, &["rev-list", "--count", "main..atr/demo-1"]),
        "2",
        "the follow-up pushed a fast-forward on the task branch"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/atr/demo-1~1"]),
        first
    );
    assert!(slot.join("CHANGE_claude.md").exists(), "the slot is back");
}

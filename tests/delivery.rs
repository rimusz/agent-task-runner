//! #299: a `pr` task whose run ended green is "passed" only when a pushed
//! commit or a pull request exists for its branch. Through the real
//! scheduler, a fake agent that edits files and never commits, a bare
//! remote, and the fake `gh`.
#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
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

/// One claude provider that edits files and leaves them uncommitted, the
/// fake `gh`, and per-task worktrees (no pool).
async fn harness() -> Harness {
    let h = Harness::with_providers(&[("claude", true, "edit_success")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let path = h.shared.config_path.clone();
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("\n[cache]\nworktree_pool = false\n");
    std::fs::write(&path, text).unwrap();
    h.shared.reload().unwrap();
    h
}

fn tree(h: &Harness, key: &str) -> PathBuf {
    h.dir.path().join("work").join("repo").join(key)
}

/// A coding task with the output GitHub intake gives an `atr:code` issue.
fn submit_coding(h: &Harness, key: &str, issue: i64) {
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            key,
            "# Add the notes\n\nwrite the notes file",
            "test",
            Some(&repo),
            Some(issue),
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                source_kind: Some("cli".into()),
                title: Some("Add the notes".into()),
                labels: "atr:code".into(),
                ..Default::default()
            },
        )
        .unwrap();
}

/// The same issue as a task that only replies: what a comment made of every
/// `atr:code` task before #299, and what `coding_output = "reply"` gives.
fn submit_reply(h: &Harness, key: &str, issue: i64) {
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            key,
            "# Add the notes\n\nwrite the notes file",
            "test",
            Some(&repo),
            Some(issue),
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("reply".into()),
                source_kind: Some("cli".into()),
                title: Some("Add the notes".into()),
                labels: "atr:code".into(),
                ..Default::default()
            },
        )
        .unwrap();
}

/// The run is over and the scheduler has let go of the task.
async fn settled(h: &Harness, key: &str, status: &str) {
    h.wait_until(key, common::PATIENT_MS, |h| {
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
            .is_ok_and(|r| !r.is_empty() && r.iter().all(|r| r.outcome.is_some()));
        at_rest && all_ended && !h.shared.run.inflight.lock().unwrap().contains_key(key)
    })
    .await;
}

/// The task's row in `/status`, which is all the hub reads.
fn status_row(h: &Harness, key: &str) -> serde_json::Value {
    h.shared.status_json()["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .cloned()
        .unwrap_or_else(|| panic!("no {key} in /status"))
}

/// What the hub makes of this worker's `/status` for a coding lane.
fn hub_outcome(h: &Harness, issue: i64) -> atr::hub::LaneOutcome {
    atr::hub::lane_outcome_kind(
        &h.shared.status_json(),
        &["demo"],
        issue,
        None,
        None,
        "coding",
    )
    .1
}

/// The state of #299: the run ends green and the edits are still
/// uncommitted (here no commit can be made at all). The task must not rest
/// as `waiting`, the hub must not read it as passed, and the tree stays.
#[tokio::test]
async fn a_green_run_with_uncommitted_edits_is_not_passed_and_keeps_its_tree() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    h.add_remote();
    std::fs::write(h.fake_dir.join("gh-allow-pr"), "").unwrap();
    // No commit can be made in this repository: signing is on and fails.
    git(&h.repo, &["config", "commit.gpgsign", "true"]);
    git(&h.repo, &["config", "gpg.program", "false"]);

    submit_coding(&h, "repo-381", 381);
    settled(&h, "repo-381", "needs_attention").await;

    let t = h.shared.db.get_task("repo-381").unwrap().unwrap();
    assert_eq!(t.output_kind, "pr");
    let first = t.result_text.lines().next().unwrap_or_default().to_string();
    assert!(
        first.starts_with("passed with nothing delivered: ")
            && first.ends_with("uncommitted files in the worktree"),
        "{}",
        t.result_text
    );
    assert_eq!(t.result_pr_url, "", "no pull request was opened");
    assert!(
        !h.fake_dir.join("gh-pr.log").exists(),
        "gh pr create must not run without a commit"
    );
    let runs = h.shared.db.list_runs(Some("repo-381")).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].outcome.as_deref(),
        Some("success"),
        "the run was green"
    );

    // The worker's `/status` and what the hub reads from it.
    let row = status_row(&h, "repo-381");
    assert_eq!(row["status"], "needs_attention");
    assert_eq!(row["output"], "pr");
    let status = h.shared.status_json();
    let failing = status["groups"]["failing"].as_array().unwrap();
    assert_eq!(failing.len(), 1, "{failing:?}");
    assert_eq!(failing[0]["key"], "repo-381");
    assert_eq!(failing[0]["why"], first.as_str());
    assert_eq!(hub_outcome(&h, 381), atr::hub::LaneOutcome::Failed(first));

    // The worktree is kept, with the edits in it.
    let wt = tree(&h, "repo-381");
    assert!(wt.join("ATR_A.md").exists(), "the edits stay in the tree");
    match atr::gc::on_task_end(&h.shared, "repo-381") {
        atr::gc::Outcome::Kept { why, .. } => {
            assert!(why.starts_with("needs_attention"), "{why}")
        }
        other => panic!("the tree must be kept, got {other:?}"),
    }
    let report = atr::gc::run(&h.shared, false, false, None, None, None).unwrap();
    assert!(report.ended.is_empty(), "{report:?}");
    assert!(wt.join("ATR_A.md").exists());
}

/// Committed, but nothing takes the push and no pull request opens: the
/// commit is on this machine only, so nothing was delivered.
#[tokio::test]
async fn a_green_run_whose_commit_was_never_pushed_is_not_passed() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    // No remote, and the fake gh refuses `pr create`.
    submit_coding(&h, "repo-5", 5);
    settled(&h, "repo-5", "needs_attention").await;
    let t = h.shared.db.get_task("repo-5").unwrap().unwrap();
    assert_eq!(
        t.result_text.lines().next(),
        Some("passed with nothing delivered: 1 unpushed commit and no pull request"),
        "{}",
        t.result_text
    );
    assert!(matches!(
        hub_outcome(&h, 5),
        atr::hub::LaneOutcome::Failed(_)
    ));
    let wt = tree(&h, "repo-5");
    assert_eq!(git(&wt, &["rev-list", "--count", "main..HEAD"]), "1");
    assert!(wt.join("ATR_A.md").exists());
}

/// The normal case: atr commits, pushes and opens the pull request, and
/// only then does the task rest as `waiting`.
#[tokio::test]
async fn a_delivered_run_passes_with_its_pull_request() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    let remote = h.add_remote();
    std::fs::write(h.fake_dir.join("gh-allow-pr"), "").unwrap();

    submit_coding(&h, "repo-6", 6);
    settled(&h, "repo-6", "waiting").await;
    let t = h.shared.db.get_task("repo-6").unwrap().unwrap();
    assert_eq!(t.result_pr_url, "https://github.com/example/repo/pull/7");
    assert_eq!(
        git(&remote, &["rev-list", "--count", "main..atr/repo-6"]),
        "1",
        "the commit is on the remote"
    );
    let row = status_row(&h, "repo-6");
    assert_eq!(row["status"], "waiting");
    assert_eq!(row["pr_url"], "https://github.com/example/repo/pull/7");
    assert!(matches!(
        hub_outcome(&h, 6),
        atr::hub::LaneOutcome::Passed(_)
    ));
}

/// A pushed commit without a pull request (the fake gh refuses `pr create`,
/// as GitHub does when the agent already opened one) is delivery too.
#[tokio::test]
async fn a_pushed_commit_without_a_pull_request_passes() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    let remote = h.add_remote();

    submit_coding(&h, "repo-8", 8);
    settled(&h, "repo-8", "waiting").await;
    let t = h.shared.db.get_task("repo-8").unwrap().unwrap();
    assert_eq!(t.result_pr_url, "");
    assert_eq!(
        git(&remote, &["rev-list", "--count", "main..atr/repo-8"]),
        "1"
    );
    assert!(matches!(
        hub_outcome(&h, 8),
        atr::hub::LaneOutcome::Passed(_)
    ));
}

/// A task that only replies keeps its edits in the worktree and rests as
/// `waiting`, as documented. The worker says what it left there, and a hub
/// does not read that coding lane as passed: the state of app-repo#381.
#[tokio::test]
async fn a_reply_task_says_what_it_left_and_its_coding_lane_is_not_passed() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    h.add_remote();

    submit_reply(&h, "repo-9", 9);
    settled(&h, "repo-9", "waiting").await;
    let wt = tree(&h, "repo-9");
    assert!(wt.join("ATR_A.md").exists(), "the edits are in the tree");
    let row = status_row(&h, "repo-9");
    assert_eq!(row["status"], "waiting");
    assert_eq!(row["output"], "reply");
    assert_eq!(row["undelivered"], "3 uncommitted files");
    assert_eq!(
        hub_outcome(&h, 9),
        atr::hub::LaneOutcome::Failed(
            "passed with nothing delivered: 3 uncommitted files in the worktree \
             (the task's output is reply)"
                .into()
        )
    );
    // Any other kind of lane is over when the task has answered.
    let proof = atr::hub::lane_outcome_kind(
        &h.shared.status_json(),
        &["demo"],
        9,
        None,
        None,
        "research",
    )
    .1;
    assert!(matches!(proof, atr::hub::LaneOutcome::Passed(_)));

    // Naming the output on the same task delivers the work, and the note
    // about what was left is gone with it.
    std::fs::write(h.fake_dir.join("gh-allow-pr"), "").unwrap();
    std::fs::write(h.fake_dir.join("claude.behavior"), "success").unwrap();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "repo-9",
            "deliver the work",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                output_kind: Some("pr".into()),
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_until("repo-9", common::PATIENT_MS, |h| {
        h.shared
            .db
            .get_task("repo-9")
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "waiting" && !t.result_pr_url.is_empty())
    })
    .await;
    let row = status_row(&h, "repo-9");
    assert_eq!(row["output"], "pr");
    assert!(row.get("undelivered").is_none(), "{row}");
    assert!(matches!(
        hub_outcome(&h, 9),
        atr::hub::LaneOutcome::Passed(_)
    ));
}

/// A reply task whose run changed no file has nothing to say.
#[tokio::test]
async fn a_reply_task_with_a_clean_tree_reports_nothing_undelivered() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    std::fs::write(h.fake_dir.join("claude.behavior"), "success").unwrap();
    submit_reply(&h, "repo-10", 10);
    settled(&h, "repo-10", "waiting").await;
    let row = status_row(&h, "repo-10");
    assert!(row.get("undelivered").is_none(), "{row}");
    assert!(matches!(
        hub_outcome(&h, 10),
        atr::hub::LaneOutcome::Passed(_)
    ));
}

/// #301: a GitHub `atr:code` task stored as `reply` (made before #299) is
/// named by the check `atr doctor` runs, and `atr repair output` gives it
/// `pr` and a turn that delivers the edits it left in the worktree.
#[tokio::test]
async fn a_coding_task_stored_as_reply_is_found_and_repaired() {
    let h = harness().await;
    h.patient(common::Stall::Never);
    let remote = h.add_remote();
    submit_reply(&h, "repo-11", 11);
    // GitHub intake is off in the harness: the row says where it came from.
    h.shared
        .db
        .upsert_task_spec("repo-11", "", None, Some("git"), None, None, Some("github"))
        .unwrap();
    settled(&h, "repo-11", "waiting").await;
    assert!(tree(&h, "repo-11").join("ATR_A.md").exists());
    let cfg = h.shared.config.read().unwrap().clone();
    let found = |h: &Harness| {
        atr::github::coding_tasks_stored_as_reply(&cfg, &h.shared.db.list_tasks().unwrap())
    };
    assert_eq!(found(&h), vec![("repo-11".to_string(), "pr")]);

    std::fs::write(h.fake_dir.join("gh-allow-pr"), "").unwrap();
    std::fs::write(h.fake_dir.join("claude.behavior"), "success").unwrap();
    let done = atr::repair::output(&h.shared, "repo-11", None).unwrap();
    assert_eq!((done.before.as_str(), done.after.as_str()), ("reply", "pr"));
    assert!(done.queued, "{done:?}");
    h.wait_until("repo-11", common::PATIENT_MS, |h| {
        h.shared
            .db
            .get_task("repo-11")
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "waiting" && !t.result_pr_url.is_empty())
    })
    .await;
    let t = h.shared.db.get_task("repo-11").unwrap().unwrap();
    assert_eq!(t.output_kind, "pr");
    assert_eq!(t.source_kind, "github", "the repair keeps the source");
    assert_eq!(
        git(&remote, &["rev-list", "--count", "main..atr/repo-11"]),
        "1"
    );
    assert!(found(&h).is_empty());
}

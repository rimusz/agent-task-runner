//! A worker run that "succeeds" but changes nothing must be reported as a
//! no-op (needs_attention + a NO-OP report), never as success, and must not
//! open a pull request.
#[allow(dead_code)]
mod common;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

use common::Harness;

#[tokio::test]
async fn pr_task_with_no_changes_is_a_noop_not_success() {
    let h = Harness::with_providers(&[("grok", true, "success")], "127.0.0.1:0").await;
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
    h.wait_status("demo-n1", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-n1").unwrap().unwrap();
    assert_eq!(t.status, "needs_attention");
    assert!(
        t.result_text.starts_with("NO-OP demo-n1: no file changes"),
        "{}",
        t.result_text
    );
    let runs = h.shared.db.list_runs(Some("demo-n1")).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("no_op"));
    assert!(!h.fake_dir.join("gh-pr.log").exists(), "no PR for a no-op");
    assert!(t.result_pr_url.is_empty());
}

#[tokio::test]
async fn run_that_edits_the_main_checkout_is_blocked_not_delivered() {
    let h = Harness::with_providers(&[("opencode", true, "edit_main")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-m1",
            "# Fix the readme\n\nadd a line",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                source_kind: Some("cli".into()),
                title: Some("Fix the readme".into()),
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-m1", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-m1").unwrap().unwrap();
    assert_eq!(t.status, "needs_attention");
    assert!(
        t.result_text
            .starts_with("BLOCKED demo-m1: the agent changed the main checkout"),
        "{}",
        t.result_text
    );
    assert!(t.result_text.contains("README.md"), "{}", t.result_text);
    let runs = h.shared.db.list_runs(Some("demo-m1")).unwrap();
    assert_eq!(
        runs.last().unwrap().outcome.as_deref(),
        Some("main_checkout_edit")
    );
    assert!(
        !h.fake_dir.join("gh-pr.log").exists(),
        "an escaped run must not open a PR"
    );
}

#[tokio::test]
async fn shell_provider_main_checkout_change_only_warns() {
    // A provider with a shell is trusted as in v0.1.34: a change in the
    // main checkout (maybe a human editing it) is logged, not a block.
    let h = Harness::with_providers(&[("grok", true, "edit_main")], "127.0.0.1:0").await;
    h.install_gh_stub();
    // `branch` output: the commit has to reach a remote to count as delivered.
    h.add_remote();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-m2",
            "# Fix the readme\n\nadd a line",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("branch".into()),
                source_kind: Some("cli".into()),
                title: Some("Fix the readme".into()),
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-m2", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-m2").unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    let runs = h.shared.db.list_runs(Some("demo-m2")).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("success"));
}

#[tokio::test]
async fn check_only_success_with_no_changes_is_checked() {
    let h = Harness::with_providers(&[("grok", true, "success")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-c1",
            "# Check the readme\n\nreport findings only",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                source_kind: Some("cli".into()),
                title: Some("Check the readme".into()),
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-c1", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-c1").unwrap().unwrap();
    assert!(t.check_only);
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    let runs = h.shared.db.list_runs(Some("demo-c1")).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("checked"));
    assert!(
        !h.fake_dir.join("gh-pr.log").exists(),
        "no PR for check-only"
    );
    assert!(t.result_pr_url.is_empty());
}

#[tokio::test]
async fn check_only_success_with_file_changes_needs_attention() {
    let h = Harness::with_providers(&[("grok", true, "edit_success")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-c2",
            "# Check the readme\n\nreport findings only",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                source_kind: Some("cli".into()),
                title: Some("Check the readme".into()),
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-c2", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-c2").unwrap().unwrap();
    assert!(t.check_only);
    assert_eq!(t.status, "needs_attention", "{}", t.result_text);
    assert!(
        t.result_text.lines().next().is_some_and(|l| l
            .starts_with("check-only task modified files: ")
            && l.contains("README.md")),
        "{}",
        t.result_text
    );
    let runs = h.shared.db.list_runs(Some("demo-c2")).unwrap();
    assert_eq!(
        runs.last().unwrap().outcome.as_deref(),
        Some("check_only_modified")
    );
    assert!(
        !h.fake_dir.join("gh-pr.log").exists(),
        "check-only must not open a PR"
    );
    assert!(t.result_pr_url.is_empty());
}

#[tokio::test]
async fn check_only_pr_tip_checkout_with_no_edits_is_checked() {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    std::fs::write(h.fake_dir.join("assistant.txt"), "VERDICT: PASS").unwrap();
    h.install_gh_stub();
    // Create a PR-tip commit ahead of `main`, then return h.repo to `main`.
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&h.repo)
            .output()
            .unwrap()
    };
    assert!(git(&["checkout", "-q", "-b", "pr-tip"]).status.success());
    std::fs::write(h.repo.join("pr_change.txt"), "pr\n").unwrap();
    assert!(git(&["add", "pr_change.txt"]).status.success());
    assert!(git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@e",
        "commit",
        "-q",
        "-m",
        "pr tip",
    ])
    .status
    .success());
    let sha_out = git(&["rev-parse", "HEAD"]);
    assert!(sha_out.status.success());
    let pr_sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_string();
    let sha8 = &pr_sha[..8];
    assert!(git(&["checkout", "-q", "main"]).status.success());

    let key = format!("app-repo-400-{sha8}-android");
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            &key,
            "# Proof on PR tip\n\nrun maestro",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("reply".into()),
                source_kind: Some("cli".into()),
                title: Some("Proof on PR tip".into()),
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status(&key, &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task(&key).unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    let runs = h.shared.db.list_runs(Some(&key)).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("checked"));
}

#[tokio::test]
async fn check_only_untracked_build_artifacts_is_checked() {
    let h = Harness::with_providers(&[("grok", true, "check_only_artifacts")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-c3",
            "# Proof with build artifacts\n\nrun maestro",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("reply".into()),
                source_kind: Some("cli".into()),
                title: Some("Proof with artifacts".into()),
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-c3", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-c3").unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    let runs = h.shared.db.list_runs(Some("demo-c3")).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("checked"));
}

#[tokio::test]
async fn check_only_committed_changes_report_ahead_count() {
    let h = Harness::with_providers(&[("grok", true, "commit_success")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-c4",
            "# Check the readme\n\nreport findings only",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                source_kind: Some("cli".into()),
                title: Some("Check the readme".into()),
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-c4", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-c4").unwrap().unwrap();
    assert_eq!(t.status, "needs_attention", "{}", t.result_text);
    assert!(
        t.result_text
            .lines()
            .next()
            .is_some_and(|l| l.contains("1 commit ahead")),
        "{}",
        t.result_text
    );
    let runs = h.shared.db.list_runs(Some("demo-c4")).unwrap();
    assert_eq!(
        runs.last().unwrap().outcome.as_deref(),
        Some("check_only_modified")
    );
}

#[tokio::test]
async fn check_only_with_attachment_and_artifacts_is_checked_and_frees_pool_slot() {
    let h = Harness::with_providers(&[("grok", true, "check_only_artifacts")], "127.0.0.1:0").await;
    h.install_gh_stub();
    let state_db = h.shared.config.read().state_db.clone();
    atr::intake::store_attachments(
        &state_db,
        "demo-c5",
        &[atr::intake::AttachFile {
            name: "review-notes.txt".into(),
            bytes: b"check this\n".to_vec(),
        }],
    )
    .unwrap();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-c5",
            "# Review with attachment and artifacts\n\nrun checks",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("reply".into()),
                source_kind: Some("cli".into()),
                title: Some("Review with attachment".into()),
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_status("demo-c5", &["needs_attention", "waiting"], 15000)
        .await;
    let t = h.shared.db.get_task("demo-c5").unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    let runs = h.shared.db.list_runs(Some("demo-c5")).unwrap();
    assert_eq!(runs.last().unwrap().outcome.as_deref(), Some("checked"));
    let wt = std::path::PathBuf::from(t.worktree.as_deref().unwrap());
    assert!(
        wt.join("review-notes.txt").exists(),
        "attachment was materialized in the worktree"
    );
    assert!(
        !h.shared.db.pool_slot_holds_work("demo-c5", &wt).unwrap(),
        "passed check-only task must not hold its pool slot for untracked artifacts"
    );
    assert!(
        !atr::output::undelivered_notes(&h.shared.db).contains_key("demo-c5"),
        "passed check-only task must not record an undelivered note"
    );
    // A check-only task whose latest run outcome is NOT `checked` (e.g. a plan
    // or assistant run that skipped the guard) must still hold its pool slot
    // when the tree has uncommitted files.
    let last_run_id = runs.last().unwrap().id;
    h.shared.db.set_run_outcome(last_run_id, "success").unwrap();
    assert!(
        h.shared.db.pool_slot_holds_work("demo-c5", &wt).unwrap(),
        "only outcome=checked should exempt a waiting check-only task from holding its slot"
    );
}

//! A worker run that "succeeds" but changes nothing must be reported as a
//! no-op (needs_attention + a NO-OP report), never as success, and must not
//! open a pull request.
#[allow(dead_code)]
mod common;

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
        t.result_text.lines().next() == Some("check-only task modified files"),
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

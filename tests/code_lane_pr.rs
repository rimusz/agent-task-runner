//! #512: `atr:code` on an existing pull request must push fast-forward to that
//! PR's head branch (never open a duplicate PR, never force-push) and always
//! post a PR comment carrying a `VERDICT:` line on every ending (proven,
//! not_proven, push refused, fork PR, moved head branch).
#[allow(dead_code)]
mod common;

use common::Harness;
use std::path::{Path, PathBuf};
use std::process::Command;

const BRANCH: &str = "feature/x";
const REPO_SLUG: &str = "example/repo";

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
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

/// Push `branch` to `origin`, one commit ahead of `main`, then remove the local
/// branch so the checkout matches a real worker cloning `origin`.
fn push_pr_branch(repo: &Path, branch: &str) -> String {
    git(repo, &["checkout", "-q", "-b", branch]);
    std::fs::write(repo.join("feature.txt"), "from the pull request\n").unwrap();
    git(repo, &["add", "feature.txt"]);
    git(repo, &["commit", "-q", "-m", "feature work"]);
    git(repo, &["push", "-q", "origin", branch]);
    let tip = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "-q", "main"]);
    git(repo, &["branch", "-q", "-D", branch]);
    tip
}

/// Harness wired for GitHub `atr:code` PR polling with `fake-gh.sh` allowing
/// `issue comment` (logged to `gh-comment.log`) and refusing `pr create`
/// (logged to `gh-writes.log` if ever attempted).
async fn pr_harness(agent_mode: &str) -> (Harness, PathBuf, String) {
    let h = Harness::with_providers(&[("claude", true, agent_mode)], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);
    std::fs::write(h.fake_dir.join("gh-allow-comment"), "").unwrap();

    let remote = h.add_remote();
    let tip = push_pr_branch(&h.repo, BRANCH);

    let cfg_path = h.shared.config_path.clone();
    let cfg = std::fs::read_to_string(&cfg_path).unwrap();
    let mut cfg = cfg.replace(
        "[github]\nenabled = false",
        "[github]\nenabled = true\ncoding_labels = [\"atr:code\"]\ncoding_output = \"pr\"",
    );
    cfg.push_str(&format!(
        r#"
[[repo]]
name = "demo"
path = "{repo}"
github = "{REPO_SLUG}"
label = "atr:code"
base = "main"
"#,
        repo = h.repo.display(),
    ));
    std::fs::write(&cfg_path, cfg).unwrap();
    h.shared.reload().unwrap();
    (h, remote, tip)
}

fn seed_pr(h: &Harness, number: i64, branch: &str, tip: &str, cross_repo: bool) {
    let url = format!("https://github.com/{REPO_SLUG}/pull/{number}");
    let json = serde_json::json!([{
        "number": number,
        "title": format!("Update PR #{number}"),
        "body": "apply requested change",
        "headRefOid": tip,
        "headRefName": branch,
        "baseRefName": "main",
        "isCrossRepository": cross_repo,
        "url": url,
        "labels": [{"name": "atr:code"}],
    }]);
    std::fs::write(
        h.fake_dir.join("gh-pr-list.json"),
        serde_json::to_string(&json).unwrap(),
    )
    .unwrap();
}

async fn settled(h: &Harness, key: &str, status: &str) -> atr::db::Task {
    h.wait_until(key, common::PATIENT_MS, |h| {
        let at_rest = h
            .shared
            .db
            .get_task(key)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == status);
        let runs_ended = h
            .shared
            .db
            .list_runs(Some(key))
            .is_ok_and(|r| r.iter().all(|r| r.outcome.is_some()));
        at_rest && runs_ended && !h.shared.inflight.lock().unwrap().contains_key(key)
    })
    .await;
    h.shared.db.get_task(key).unwrap().unwrap()
}

fn comments_log(h: &Harness) -> String {
    std::fs::read_to_string(h.fake_dir.join("gh-comment.log")).unwrap_or_default()
}

fn remote_task_branches(remote: &Path) -> String {
    git(remote, &["branch", "--list", "atr/*"])
}

fn status_row(h: &Harness, key: &str) -> serde_json::Value {
    h.shared.status_json()["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .cloned()
        .unwrap_or_else(|| panic!("no {key} in /status"))
}

#[tokio::test]
async fn atr_code_on_existing_pr_pushes_to_pr_head_and_comments_pass_verdict() {
    let (h, remote, tip) = pr_harness("edit_assistant").await;
    std::fs::write(
        h.fake_dir.join("assistant.txt"),
        "Updated README cleanly.\nVERDICT: PASS — tests green",
    )
    .unwrap();
    seed_pr(&h, 42, BRANCH, &tip, false);

    atr::github::poll_once(&h.shared).await.unwrap();
    let t = settled(&h, "demo-42", "waiting").await;

    assert_eq!(
        t.result_pr_url,
        format!("https://github.com/{REPO_SLUG}/pull/42"),
        "{}",
        t.result_text
    );
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        tip,
        "commit must sit directly on top of the PR head branch"
    );
    assert_eq!(
        git(&remote, &["show", &format!("{BRANCH}:feature.txt")]),
        "from the pull request"
    );
    assert!(
        git(&remote, &["show", &format!("{BRANCH}:README.md")]).contains("code-lane-edit"),
        "PR branch must include the new edit"
    );
    assert_eq!(remote_task_branches(&remote), "", "no atr/* branch created");
    assert!(
        !h.fake_dir.join("gh-pr.log").exists() && !h.fake_dir.join("gh-writes.log").exists(),
        "must not open a duplicate pull request"
    );

    let comment = comments_log(&h);
    assert!(
        comment.contains("42") && comment.contains(atr::output::CODE_COMMENT_PREFIX),
        "PR comment must target #42: {comment}"
    );
    assert_eq!(
        atr::lane_verdict::parse(&comment).map(|(v, _)| v),
        Some(atr::lane_verdict::Verdict::Pass),
        "PR comment must carry VERDICT: PASS: {comment}"
    );
    let row = status_row(&h, "demo-42");
    assert_eq!(row["verdict"], "PASS", "{row}");
}

#[tokio::test]
async fn atr_code_on_pr_not_proven_endings_always_comment_a_verdict() {
    // 1. Agent edits files and explicitly says VERDICT: NOT PROVEN.
    {
        let (h, remote, tip) = pr_harness("edit_assistant").await;
        std::fs::write(
            h.fake_dir.join("assistant.txt"),
            "Applied the patch but could not run e2e.\nVERDICT: NOT PROVEN — e2e skipped",
        )
        .unwrap();
        seed_pr(&h, 101, BRANCH, &tip, false);

        atr::github::poll_once(&h.shared).await.unwrap();
        let _ = settled(&h, "demo-101", "waiting").await;

        assert_eq!(git(&remote, &["rev-parse", &format!("{BRANCH}~1")]), tip);
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        let comment = comments_log(&h);
        assert_eq!(
            atr::lane_verdict::parse(&comment).map(|(v, _)| v),
            Some(atr::lane_verdict::Verdict::NotProven),
            "{comment}"
        );
        assert!(comment.contains("e2e skipped"), "{comment}");
        assert_eq!(status_row(&h, "demo-101")["verdict"], "NOT PROVEN");
    }

    // 2. Agent edits files and omits any VERDICT line: comment still carries VERDICT: NOT PROVEN.
    {
        let (h, remote, tip) = pr_harness("edit_assistant").await;
        std::fs::write(h.fake_dir.join("assistant.txt"), "Applied the merge.").unwrap();
        seed_pr(&h, 102, BRANCH, &tip, false);

        atr::github::poll_once(&h.shared).await.unwrap();
        let _ = settled(&h, "demo-102", "waiting").await;

        assert_eq!(git(&remote, &["rev-parse", &format!("{BRANCH}~1")]), tip);
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        let comment = comments_log(&h);
        assert_eq!(
            atr::lane_verdict::parse(&comment).map(|(v, _)| v),
            Some(atr::lane_verdict::Verdict::NotProven),
            "{comment}"
        );
        assert!(comment.contains("no VERDICT line"), "{comment}");
    }

    // 3. Agent makes no file changes (no-op) and reports NOT PROVEN: comments VERDICT: NOT PROVEN.
    {
        let (h, remote, tip) = pr_harness("assistant").await;
        std::fs::write(
            h.fake_dir.join("assistant.txt"),
            "Blocked on missing fixture.\nVERDICT: NOT PROVEN — missing fixture",
        )
        .unwrap();
        seed_pr(&h, 103, BRANCH, &tip, false);

        atr::github::poll_once(&h.shared).await.unwrap();
        let _ = settled(&h, "demo-103", "needs_attention").await;

        assert_eq!(git(&remote, &["rev-parse", BRANCH]), tip);
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        let comment = comments_log(&h);
        assert_eq!(
            atr::lane_verdict::parse(&comment).map(|(v, _)| v),
            Some(atr::lane_verdict::Verdict::NotProven),
            "{comment}"
        );
        assert!(comment.contains("missing fixture"), "{comment}");
    }

    // 4. Agent edits files but explicitly declares VERDICT: FAIL: does not push, comments FAIL.
    {
        let (h, remote, tip) = pr_harness("edit_assistant").await;
        std::fs::write(
            h.fake_dir.join("assistant.txt"),
            "Unit tests failed.\nVERDICT: FAIL — unit tests failed",
        )
        .unwrap();
        seed_pr(&h, 104, BRANCH, &tip, false);

        atr::github::poll_once(&h.shared).await.unwrap();
        let _ = settled(&h, "demo-104", "needs_attention").await;

        assert_eq!(
            git(&remote, &["rev-parse", BRANCH]),
            tip,
            "broken commits must not be pushed when agent reports VERDICT: FAIL"
        );
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        let comment = comments_log(&h);
        assert_eq!(
            atr::lane_verdict::parse(&comment).map(|(v, _)| v),
            Some(atr::lane_verdict::Verdict::Fail),
            "{comment}"
        );
    }
}

#[tokio::test]
async fn atr_code_on_pr_push_refused_protected_branch_comments_verdict_and_no_duplicate_pr() {
    let (h, remote, tip) = pr_harness("edit_assistant").await;
    // Install a pre-receive hook simulating a protected head branch.
    let hook = remote.join("hooks").join("pre-receive");
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'remote: error: GH006: Protected branch hook declined' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(h.fake_dir.join("assistant.txt"), "Fixed it.\nVERDICT: PASS").unwrap();
    seed_pr(&h, 201, BRANCH, &tip, false);

    atr::github::poll_once(&h.shared).await.unwrap();
    let t = settled(&h, "demo-201", "needs_attention").await;

    assert!(
        t.result_text.contains("git push to origin failed")
            && t.result_text.contains("pre-receive hook declined"),
        "{}",
        t.result_text
    );
    assert_eq!(git(&remote, &["rev-parse", BRANCH]), tip);
    assert_eq!(remote_task_branches(&remote), "", "no fallback branch");
    assert!(
        !h.fake_dir.join("gh-pr.log").exists() && !h.fake_dir.join("gh-writes.log").exists(),
        "must not open a duplicate pull request when push is refused"
    );
    let comment = comments_log(&h);
    assert_eq!(
        atr::lane_verdict::parse(&comment).map(|(v, _)| v),
        Some(atr::lane_verdict::Verdict::NotProven),
        "push refusal must post VERDICT: NOT PROVEN: {comment}"
    );
    assert!(
        comment.contains("push refused") && comment.contains("did not force-push"),
        "{comment}"
    );
}

#[tokio::test]
async fn atr_code_on_fork_pr_refuses_cleanly_comments_verdict_and_no_duplicate_pr() {
    let (h, remote, tip) = pr_harness("edit_assistant").await;
    let main_tip = git(&remote, &["rev-parse", "main"]);
    // Fork PR whose head branch happens to be named `main`: atr must not touch origin/main!
    seed_pr(&h, 202, "main", &tip, true);

    atr::github::poll_once(&h.shared).await.unwrap();
    let t = settled(&h, "demo-202", "needs_attention").await;

    assert!(t.result_text.contains("fork"), "{}", t.result_text);
    assert!(
        h.shared.db.list_runs(Some("demo-202")).unwrap().is_empty(),
        "fork PR must be refused before running an agent"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        main_tip,
        "origin/main must remain untouched"
    );
    assert!(
        !h.fake_dir.join("gh-pr.log").exists() && !h.fake_dir.join("gh-writes.log").exists(),
        "must not open a duplicate PR for a fork"
    );
    let comment = comments_log(&h);
    assert_eq!(
        atr::lane_verdict::parse(&comment).map(|(v, _)| v),
        Some(atr::lane_verdict::Verdict::NotProven),
        "{comment}"
    );
    assert!(comment.contains("fork"), "{comment}");
}

#[tokio::test]
async fn atr_code_on_pr_when_head_moves_rebases_cleanly_or_reports_conflict_without_force_push() {
    // Case A: remote PR head advances with a non-conflicting commit while the task runs.
    // atr rebases cleanly and pushes fast-forward (no force-push, no duplicate PR).
    {
        let (h, remote, tip) = pr_harness("edit_assistant").await;
        let peer = h.dir.path().join("peer");
        git(
            h.dir.path(),
            &[
                "clone",
                "-q",
                "-b",
                BRANCH,
                &remote.to_string_lossy(),
                "peer",
            ],
        );
        let during = h.fake_dir.join("during-run.sh");
        std::fs::write(
            &during,
            format!(
                r#"#!/bin/sh
set -e
cd '{}'
printf 'pushed while agent ran\n' > concurrent.txt
git add concurrent.txt
git -c user.name=peer -c user.email=peer@example.com commit -qm "concurrent update"
git push -q origin {}
"#,
                peer.display(),
                BRANCH
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&during, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            h.fake_dir.join("assistant.txt"),
            "Updated README.\nVERDICT: PASS",
        )
        .unwrap();
        seed_pr(&h, 301, BRANCH, &tip, false);

        atr::github::poll_once(&h.shared).await.unwrap();
        let t = settled(&h, "demo-301", "waiting").await;

        assert_eq!(
            t.result_pr_url,
            format!("https://github.com/{REPO_SLUG}/pull/301"),
            "{}",
            t.result_text
        );
        let peer_tip = git(&peer, &["rev-parse", "HEAD"]);
        // Remote head must be a fast-forward child of the concurrent commit!
        assert_eq!(
            git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
            peer_tip,
            "agent commit must be rebased fast-forward on top of the concurrent commit"
        );
        assert_eq!(
            git(&remote, &["show", &format!("{BRANCH}:concurrent.txt")]),
            "pushed while agent ran"
        );
        assert!(git(&remote, &["show", &format!("{BRANCH}:README.md")]).contains("code-lane-edit"));
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        let comment = comments_log(&h);
        assert_eq!(
            atr::lane_verdict::parse(&comment).map(|(v, _)| v),
            Some(atr::lane_verdict::Verdict::Pass),
            "{comment}"
        );
    }

    // Case B: remote PR head advances with a conflicting commit on README.md.
    // atr aborts rebase, does not force-push, opens no duplicate PR, and comments VERDICT: NOT PROVEN.
    {
        let (h, remote, tip) = pr_harness("edit_assistant").await;
        let peer = h.dir.path().join("peer");
        git(
            h.dir.path(),
            &[
                "clone",
                "-q",
                "-b",
                BRANCH,
                &remote.to_string_lossy(),
                "peer",
            ],
        );
        let during = h.fake_dir.join("during-run.sh");
        std::fs::write(
            &during,
            format!(
                r#"#!/bin/sh
set -e
cd '{}'
printf '\nconflicting peer line\n' >> README.md
git add README.md
git -c user.name=peer -c user.email=peer@example.com commit -qm "conflicting update"
git push -q origin {}
"#,
                peer.display(),
                BRANCH
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&during, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            h.fake_dir.join("assistant.txt"),
            "Updated README.\nVERDICT: PASS",
        )
        .unwrap();
        seed_pr(&h, 302, BRANCH, &tip, false);

        atr::github::poll_once(&h.shared).await.unwrap();
        let t = settled(&h, "demo-302", "needs_attention").await;

        let peer_tip = git(&peer, &["rev-parse", "HEAD"]);
        assert_eq!(
            git(&remote, &["rev-parse", BRANCH]),
            peer_tip,
            "remote PR branch must keep the concurrent commit and never be force-pushed"
        );
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        // Worktree must not be left stuck mid-rebase (check the real linked
        // worktree git dir, since `.git` in a linked worktree is a file).
        let wt = PathBuf::from(t.worktree.as_deref().expect("worktree kept"));
        let git_dir = PathBuf::from(git(&wt, &["rev-parse", "--git-dir"]));
        let git_dir = if git_dir.is_absolute() {
            git_dir
        } else {
            wt.join(git_dir)
        };
        assert!(
            !git_dir.join("rebase-merge").exists() && !git_dir.join("rebase-apply").exists(),
            "rebase must be aborted cleanly in {}",
            git_dir.display()
        );
        let comment = comments_log(&h);
        assert_eq!(
            atr::lane_verdict::parse(&comment).map(|(v, _)| v),
            Some(atr::lane_verdict::Verdict::NotProven),
            "{comment}"
        );
        assert!(
            comment.contains("rebase conflicted") && comment.contains("not force-pushing"),
            "{comment}"
        );
    }
}

#[tokio::test]
async fn atr_code_on_merged_or_closed_pr_with_intake_head_refuses_without_starting_agent() {
    for (pr_num, merged, expected_word) in [(401, true, "merged"), (402, false, "closed")] {
        let (h, remote, tip) = pr_harness("edit_assistant").await;
        std::fs::write(
            h.fake_dir.join("assistant.txt"),
            "Should never run.\nVERDICT: PASS",
        )
        .unwrap();
        // Intake already recorded a non-empty `headRefName`, but the PR merged
        // or closed before execution started.
        seed_pr(&h, pr_num, BRANCH, &tip, false);
        let meta = serde_json::json!({
            "state": "closed",
            "merged": merged,
            "html_url": format!("https://github.com/{REPO_SLUG}/pull/{pr_num}"),
            "head": { "ref": BRANCH, "repo": { "full_name": REPO_SLUG } },
            "base": { "ref": "main", "repo": { "full_name": REPO_SLUG } },
        });
        std::fs::write(
            h.fake_dir.join("gh-pr-meta.json"),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();

        atr::github::poll_once(&h.shared).await.unwrap();
        let key = format!("demo-{pr_num}");
        let t = settled(&h, &key, "cancelled").await;

        assert!(
            t.result_text.contains(&format!("already {expected_word}")),
            "expected refusal for {expected_word} PR: {}",
            t.result_text
        );
        assert!(
            h.shared.db.list_runs(Some(&key)).unwrap().is_empty(),
            "agent must never start on a {expected_word} PR"
        );
        assert_eq!(
            git(&remote, &["rev-parse", BRANCH]),
            tip,
            "leftover head branch on origin must stay untouched"
        );
        assert!(!h.fake_dir.join("gh-writes.log").exists());
        // #528: the finished PR still gets its `atr code (` verdict comment.
        let log = comments_log(&h);
        assert_eq!(log.matches("atr code (").count(), 1, "{log}");
        assert!(log.contains(&format!("already {expected_word}")), "{log}");
        assert!(log.contains("VERDICT: NOT PROVEN"), "{log}");
    }
}

#[tokio::test]
async fn atr_code_on_pr_delivery_gap_uncommitted_files_reports_gap_not_push_refused() {
    let (h, remote, tip) = pr_harness("edit_assistant").await;
    // Configure broken commit signing so `commit_for_delivery` cannot commit
    // the agent's edit; `delivery_gap` then reports uncommitted files with no
    // push error.
    git(&h.repo, &["config", "commit.gpgsign", "true"]);
    git(&h.repo, &["config", "gpg.program", "/nonexistent/atr-gpg"]);

    std::fs::write(
        h.fake_dir.join("assistant.txt"),
        "Edited README.\nVERDICT: PASS",
    )
    .unwrap();
    seed_pr(&h, 502, BRANCH, &tip, false);

    atr::github::poll_once(&h.shared).await.unwrap();
    let _ = settled(&h, "demo-502", "needs_attention").await;

    assert_eq!(git(&remote, &["rev-parse", BRANCH]), tip);
    assert!(!h.fake_dir.join("gh-writes.log").exists());
    let comment = comments_log(&h);
    assert!(
        comment.contains("502") && comment.contains(atr::output::CODE_COMMENT_PREFIX),
        "{comment}"
    );
    assert!(
        comment.contains("uncommitted"),
        "PR comment must report the real delivery gap: {comment}"
    );
    assert!(
        !comment.contains("push refused"),
        "PR comment must not falsely say push refused when nothing was pushed: {comment}"
    );
    assert_eq!(
        atr::lane_verdict::parse(&comment).map(|(v, _)| v),
        Some(atr::lane_verdict::Verdict::NotProven),
        "{comment}"
    );
}

#[tokio::test]
async fn atr_code_on_pr_per_task_wall_clock_cap_posts_code_verdict_comment() {
    let (h, _remote, _tip) = pr_harness("assistant").await;
    let key = "demo-503";
    h.shared
        .db
        .upsert_task_spec(
            key,
            &h.repo.display().to_string(),
            Some(503),
            Some("git"),
            Some("pr"),
            None,
            Some("github"),
        )
        .unwrap();
    atr::target_branch::set(
        &h.shared.db,
        key,
        &atr::target_branch::Target::for_pr(
            503,
            BRANCH,
            &format!("https://github.com/{REPO_SLUG}/pull/503"),
            false,
        ),
    )
    .unwrap();
    // Record a finished run so `wall_clock_started` is populated, then set
    // `task_timeout` to 0s so `task_over_cap` fires on dispatch.
    let run = h.shared.db.start_run(key, "claude", "").unwrap();
    h.shared.db.finish_run(run, "error", Some(1)).unwrap();
    h.shared.config.write().unwrap().task_timeout = std::time::Duration::from_secs(0);
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    h.shared
        .db
        .enqueue_message(key, "retry turn", "github")
        .unwrap();
    h.shared.db.set_status(key, "queued").unwrap();
    h.shared.kick.notify_waiters();

    let _ = settled(&h, key, "failed").await;

    let comment = comments_log(&h);
    assert!(
        comment.contains("503") && comment.contains(atr::output::CODE_COMMENT_PREFIX),
        "per-task wall-clock cap must post an atr code comment: {comment}"
    );
    assert!(
        comment.contains("per-task wall-clock cap exceeded"),
        "{comment}"
    );
    assert_eq!(
        atr::lane_verdict::parse(&comment).map(|(v, _)| v),
        Some(atr::lane_verdict::Verdict::NotProven),
        "{comment}"
    );
}

/// #528: intake backfills a PR target only onto a task that never started.
/// A finished `pr` task whose tree was cleared keeps its own output and does
/// not pick up the pull request's head branch on the next poll.
#[tokio::test]
async fn intake_does_not_backfill_a_pr_target_onto_a_finished_task() {
    let (h, _remote, tip) = pr_harness("edit_assistant").await;
    std::fs::write(h.fake_dir.join("assistant.txt"), "Done.\nVERDICT: PASS").unwrap();
    let key = "demo-403";
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            key,
            "# Older task\n\nfrom before PR targets",
            "test",
            Some(&repo),
            Some(403),
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("pr".into()),
                ..Default::default()
            },
        )
        .unwrap();
    h.wait_until(key, common::PATIENT_MS, |h| {
        let rest = h
            .shared
            .db
            .get_task(key)
            .ok()
            .flatten()
            .is_some_and(|t| !matches!(t.status.as_str(), "queued" | "running"));
        rest && !h.shared.inflight.lock().unwrap().contains_key(key)
    })
    .await;
    h.shared.db.clear_worktree(key).unwrap();
    assert!(atr::target_branch::get(&h.shared.db, key).is_none());

    seed_pr(&h, 403, BRANCH, &tip, false);
    atr::github::poll_once(&h.shared).await.unwrap();
    assert!(
        atr::target_branch::get(&h.shared.db, key).is_none(),
        "a finished task must not pick up an existing-PR target"
    );
}

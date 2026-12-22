//! #302: `atr add --branch <name> [--base <branch>]` puts a task on an
//! existing branch of origin. The real scheduler with a fake agent, a bare
//! remote and the fake `gh` (`gh-pr-list.json` is its open pull request),
//! and the real `atr add` for what the command refuses.
#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use common::Harness;
use std::path::{Path, PathBuf};
use std::process::Command;

const BRANCH: &str = "feature/x";
const OPEN_PR: &str = "https://github.com/example/repo/pull/400";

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

/// `feature/x` on origin, one commit past `main`, made the way a pull
/// request branch from somewhere else is: it is not a local branch here.
fn push_feature_branch(repo: &Path) -> String {
    git(repo, &["checkout", "-q", "-b", BRANCH]);
    std::fs::write(repo.join("feature.txt"), "from the pull request\n").unwrap();
    git(repo, &["add", "feature.txt"]);
    git(repo, &["commit", "-q", "-m", "feature work"]);
    git(repo, &["push", "-q", "origin", BRANCH]);
    let tip = git(repo, &["rev-parse", "HEAD"]);
    git(repo, &["checkout", "-q", "main"]);
    git(repo, &["branch", "-q", "-D", BRANCH]);
    tip
}

/// One claude provider that edits files, the fake `gh`, a bare origin with
/// `feature/x`. `pool` picks pool slots or per-task trees.
async fn harness(pool: bool) -> (Harness, PathBuf, String) {
    let h = Harness::with_providers(&[("claude", true, "edit_success")], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);
    let path = h.shared.config_path.clone();
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(&format!("\n[cache]\nworktree_pool = {pool}\n"));
    std::fs::write(&path, text).unwrap();
    h.shared.reload().unwrap();
    let remote = h.add_remote();
    let tip = push_feature_branch(&h.repo);
    (h, remote, tip)
}

fn submit(h: &Harness, key: &str, output: &str, branch: &str, base: &str) {
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            key,
            "# Follow up\n\nwrite the notes file",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some(output.into()),
                source_kind: Some("cli".into()),
                title: Some("Follow up".into()),
                target_branch: Some(atr::target_branch::Target {
                    branch: branch.into(),
                    base: base.into(),
                    expected_head: String::new(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .unwrap();
}

/// The run is over and the scheduler has let go of the task.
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
        at_rest && runs_ended && !h.shared.run.inflight.lock().unwrap().contains_key(key)
    })
    .await;
    h.shared.db.get_task(key).unwrap().unwrap()
}

fn remote_task_branches(remote: &Path) -> String {
    git(remote, &["branch", "--list", "atr/*"])
}

#[tokio::test]
async fn a_task_on_a_pull_request_branch_commits_on_top_and_updates_that_pull_request() {
    let (h, remote, tip) = harness(false).await;
    std::fs::write(
        h.fake_dir.join("gh-pr-list.json"),
        format!(r#"[{{"url":"{OPEN_PR}","baseRefName":"main"}}]"#),
    )
    .unwrap();

    submit(&h, "repo-401", "pr", BRANCH, "");
    let t = settled(&h, "repo-401", "waiting").await;

    assert_eq!(t.result_pr_url, OPEN_PR, "{}", t.result_text);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        tip,
        "one commit on top of the branch as it was"
    );
    assert_eq!(
        git(&remote, &["show", &format!("{BRANCH}:feature.txt")]),
        "from the pull request",
        "the pull request's own work is kept"
    );
    assert_eq!(remote_task_branches(&remote), "", "no atr/<key> branch");
    assert!(
        !h.fake_dir.join("gh-pr.log").exists() && !h.fake_dir.join("gh-writes.log").exists(),
        "no new pull request is opened"
    );
    let wt = PathBuf::from(t.worktree.unwrap());
    assert_eq!(git(&wt, &["branch", "--show-current"]), BRANCH);
}

/// With the pool on, a task on a named branch still gets a tree of its own
/// (never a pool slot): the branch is only ever checked out there.
#[tokio::test]
async fn with_the_pool_on_a_named_branch_task_uses_its_own_tree() {
    let (h, remote, tip) = harness(true).await;

    submit(&h, "repo-402", "branch", BRANCH, "");
    let t = settled(&h, "repo-402", "waiting").await;
    let runs = h.shared.db.list_runs(Some("repo-402")).unwrap();
    assert_eq!(runs.len(), 1);
    assert!(
        h.shared.db.list_pool_slots().unwrap().is_empty(),
        "no pool slot was taken"
    );
    // Its own tree. Once the run's in-flight slot drops, `gc::on_task_end`
    // may already have removed that clean tree and cleared `worktree` (seen
    // on linux CI): then the path is gone, which gc does only for a task's
    // own tree, never a pool slot.
    let own = h.dir.path().join("work").join("repo").join("repo-402");
    match t.worktree.clone() {
        Some(w) => assert_eq!(PathBuf::from(w), own, "its own tree"),
        None => assert!(!own.exists(), "gc removed its own tree"),
    }

    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        tip,
        "{}",
        t.result_text
    );
    assert_eq!(remote_task_branches(&remote), "");
}

#[tokio::test]
async fn a_branch_without_a_pull_request_gets_one_against_the_base() {
    let (h, remote, tip) = harness(false).await;
    std::fs::write(h.fake_dir.join("gh-allow-pr"), "").unwrap();

    submit(&h, "repo-403", "pr", BRANCH, "main");
    let t = settled(&h, "repo-403", "waiting").await;

    assert_eq!(t.result_pr_url, "https://github.com/example/repo/pull/7");
    let created = std::fs::read_to_string(h.fake_dir.join("gh-pr.log")).unwrap();
    assert!(
        created.contains("--base\nmain\n") && created.contains(&format!("--head\n{BRANCH}\n")),
        "{created}"
    );
    assert_eq!(git(&remote, &["rev-parse", &format!("{BRANCH}~1")]), tip);
}

#[tokio::test]
async fn a_branch_that_is_not_on_origin_fails_the_task() {
    let (h, remote, _) = harness(false).await;

    submit(&h, "repo-404", "branch", "feature/gone", "");
    let t = settled(&h, "repo-404", "failed").await;

    assert!(
        t.result_text
            .contains("branch `feature/gone` is not on origin"),
        "{}",
        t.result_text
    );
    assert!(
        h.shared.db.list_runs(Some("repo-404")).unwrap().is_empty(),
        "no agent ran"
    );
    assert_eq!(remote_task_branches(&remote), "");
}

#[tokio::test]
async fn a_branch_checked_out_in_the_users_checkout_is_left_alone() {
    let (h, _, tip) = harness(true).await;
    git(&h.repo, &["fetch", "-q", "origin"]);
    git(
        &h.repo,
        &["checkout", "-q", "-b", BRANCH, &format!("origin/{BRANCH}")],
    );

    submit(&h, "repo-405", "branch", BRANCH, "");
    let t = settled(&h, "repo-405", "failed").await;

    assert!(
        t.result_text
            .contains(&format!("branch `{BRANCH}` is checked out at")),
        "{}",
        t.result_text
    );
    assert_eq!(
        git(&h.repo, &["branch", "--show-current"]),
        BRANCH,
        "the user's checkout is not detached"
    );
    assert_eq!(git(&h.repo, &["rev-parse", "HEAD"]), tip);
}

/// A bare origin with `main` and `feature/x`, a clone of it, a config whose
/// `listen` answers nothing (so `atr add` submits locally) and the fake gh.
fn cli_setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    std::fs::create_dir_all(root.join("fake")).unwrap();
    let gh = root.join("bin").join("gh");
    test_exec::copy_exec(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh.sh"),
        &gh,
    );
    let repo = root.join("repo");
    atr::worktree::init_sample_repo(&repo).unwrap();
    git(root, &["init", "-q", "--bare", "remote.git"]);
    let remote = root.join("remote.git");
    git(
        &repo,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    push_feature_branch(&repo);
    std::fs::write(root.join("p.md"), "p\n").unwrap();
    let cfg = root.join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"
listen = "127.0.0.1:9"
repo_path = "{root}/repo"
system_prompt_file = "{root}/p.md"
state_db = "{root}/state.db"
worktree_root = "{root}/work"
[github]
cli = "{gh}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            root = root.display(),
            gh = gh.display()
        ),
    )
    .unwrap();
    (dir, cfg, repo)
}

fn atr_add(dir: &tempfile::TempDir, cfg: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("add")
        .args(args)
        .arg("follow up on the pull request")
        .env("ATR_CONFIG", cfg)
        .env("HOME", dir.path().join("home"))
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn db(dir: &tempfile::TempDir) -> atr::db::Db {
    atr::db::Db::open(&dir.path().join("state.db")).unwrap()
}

#[test]
fn atr_add_refuses_a_missing_branch_and_a_pr_task_without_a_pull_request_or_base() {
    let (dir, cfg, repo) = cli_setup();
    let r = repo.display().to_string();
    let cases: &[(&[&str], &str)] = &[
        (
            &["--repo", &r, "--branch", "feature/gone"],
            "branch `feature/gone` is not on origin",
        ),
        (
            &["--repo", &r, "--branch", BRANCH, "--output", "pr"],
            "has no open pull request; pass --base",
        ),
        (
            &["--repo", &r, "--branch", BRANCH, "--output", "reply"],
            "--branch needs --output branch or --output pr",
        ),
        (&["--repo", &r, "--base", "main"], "--branch"),
        (&["--branch", BRANCH], "--repo"),
    ];
    for (args, want) in cases {
        let (ok, out) = atr_add(&dir, &cfg, args);
        assert!(!ok, "{args:?}: {out}");
        assert!(out.contains(want), "{args:?}: {out}");
    }
    assert!(db(&dir).list_tasks().unwrap().is_empty(), "no task made");
}

#[test]
fn atr_add_stores_the_branch_and_reports_the_pull_request_it_updates() {
    let (dir, cfg, repo) = cli_setup();
    let r = repo.display().to_string();

    let (ok, out) = atr_add(
        &dir,
        &cfg,
        &[
            "--repo", &r, "--branch", BRANCH, "--output", "pr", "--base", "main", "--key", "b-1",
        ],
    );
    assert!(ok, "{out}");
    assert!(
        out.contains("no open pull request; opens one against main"),
        "{out}"
    );
    let target = atr::target_branch::get(&db(&dir), "b-1").unwrap();
    assert_eq!(
        (target.branch.as_str(), target.base.as_str()),
        (BRANCH, "main")
    );

    std::fs::write(
        dir.path().join("fake/gh-pr-list.json"),
        format!(r#"[{{"url":"{OPEN_PR}","baseRefName":"main"}}]"#),
    )
    .unwrap();
    let (ok, out) = atr_add(
        &dir,
        &cfg,
        &[
            "--repo",
            &r,
            "--branch",
            &format!("origin/{BRANCH}"),
            "--output",
            "pr",
            "--key",
            "b-2",
        ],
    );
    assert!(ok, "{out}");
    assert!(out.contains(&format!("updates {OPEN_PR}")), "{out}");
    let target = atr::target_branch::get(&db(&dir), "b-2").unwrap();
    assert_eq!((target.branch.as_str(), target.base.as_str()), (BRANCH, ""));

    // Without --output the task pushes to the branch.
    let (ok, out) = atr_add(
        &dir,
        &cfg,
        &["--repo", &r, "--branch", BRANCH, "--key", "b-3"],
    );
    assert!(ok, "{out}");
    let t = db(&dir).get_task("b-3").unwrap().unwrap();
    assert_eq!(t.output_kind, "branch");
    assert!(atr::target_branch::get(&db(&dir), "b-3").is_some());
}

/// Review of #335: the push is the update of an open pull request. When
/// origin refuses it, the pull request must not be recorded as delivery.
#[tokio::test]
async fn a_rejected_push_to_a_pull_request_branch_is_not_delivered() {
    let (h, remote, tip) = harness(false).await;
    std::fs::write(
        h.fake_dir.join("gh-pr-list.json"),
        format!(r#"[{{"url":"{OPEN_PR}","baseRefName":"main"}}]"#),
    )
    .unwrap();
    reject_pushes(&remote);

    submit(&h, "repo-406", "pr", BRANCH, "");
    let t = settled(&h, "repo-406", "needs_attention").await;

    assert_eq!(t.result_pr_url, "", "{}", t.result_text);
    assert_eq!(
        t.result_text.lines().next(),
        Some("passed with nothing delivered: 1 unpushed commit and no pull request"),
        "{}",
        t.result_text
    );
    assert!(
        t.result_text
            .contains("Delivery failed: open pr: git push to origin failed")
            && t.result_text.contains("pre-receive hook declined"),
        "{}",
        t.result_text
    );
    assert_eq!(
        git(&remote, &["rev-parse", BRANCH]),
        tip,
        "origin unchanged"
    );
}

fn reject_pushes(remote: &Path) {
    let hook = remote.join("hooks").join("pre-receive");
    test_exec::write_exec(
        &hook,
        "#!/bin/sh\necho 'rejected by test hook' >&2\nexit 1\n",
    );
}

/// The same for a `branch` task in a pool slot: its own named branch holds
/// the commit, which is not delivery (the tree is the task's, #282 keeps it).
#[tokio::test]
async fn a_rejected_push_of_a_branch_task_is_not_delivered() {
    let (h, remote, tip) = harness(true).await;
    reject_pushes(&remote);

    submit(&h, "repo-407", "branch", BRANCH, "");
    let t = settled(&h, "repo-407", "needs_attention").await;

    assert_eq!(
        t.result_text.lines().next(),
        Some("passed with nothing delivered: 1 unpushed commit"),
        "{}",
        t.result_text
    );
    assert!(
        t.result_text
            .contains("Delivery failed: git push to origin failed"),
        "{}",
        t.result_text
    );
    assert_eq!(git(&remote, &["rev-parse", BRANCH]), tip);
    let wt = PathBuf::from(t.worktree.unwrap());
    assert!(
        atr::worktree::undelivered(&wt, "repo-407").is_some(),
        "gc must keep the tree"
    );
}

/// `POST /tasks` with the bearer token; status and the JSON answer.
async fn post_task(h: &Harness, body: serde_json::Value) -> (u16, serde_json::Value) {
    let url = format!("http://{}/tasks", h.addr);
    tokio::task::spawn_blocking(move || {
        let resp = ureq::post(&url)
            .set("Authorization", &format!("Bearer {}", common::HTTP_TOKEN))
            .send_json(body);
        let resp = match resp {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("{e}"),
        };
        (resp.status(), resp.into_json().unwrap())
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn post_tasks_refuses_like_atr_add() {
    let (h, _, _) = harness(false).await;
    let repo = h.repo.display().to_string();
    let task = |key: &str, branch: &str, output: &str| serde_json::json!({"key": key, "body": "follow up", "repo": repo, "output": output, "branch": branch});

    let (code, out) = post_task(&h, task("h-1", BRANCH, "pr")).await;
    assert_eq!(code, 400, "{out}");
    let err = out["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("has no open pull request; pass --base"),
        "{err}"
    );

    let (code, out) = post_task(&h, task("h-2", "feature/gone", "branch")).await;
    assert_eq!(code, 400, "{out}");
    let err = out["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("branch `feature/gone` is not on origin"),
        "{err}"
    );
    assert!(h.shared.db.get_task("h-1").unwrap().is_none());
    assert!(h.shared.db.get_task("h-2").unwrap().is_none());

    let mut with_base = task("h-3", BRANCH, "pr");
    with_base["base"] = "main".into();
    let (code, out) = post_task(&h, with_base).await;
    assert!(code == 200 || code == 202, "{code} {out}");
    let target = atr::target_branch::get(&h.shared.db, "h-3").unwrap();
    assert_eq!(
        (target.branch.as_str(), target.base.as_str()),
        (BRANCH, "main")
    );
}

#[tokio::test]
async fn mcp_add_task_refuses_like_atr_add() {
    let (h, _, _) = harness(false).await;
    let repo = h.repo.display().to_string();
    let call = |key: &str| {
        serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "add_task", "arguments": {
                "key": key, "body": "follow up", "repo": repo, "output": "pr",
                "branch": BRANCH,
            }},
        })
        .to_string()
    };

    let out = atr::mcp::handle_raw(&h.shared, &call("m-1")).await;
    assert_eq!(out[0]["result"]["isError"], true, "{}", out[0]);
    let text = out[0]["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        text.contains("has no open pull request; pass --base"),
        "{text}"
    );
    assert!(h.shared.db.get_task("m-1").unwrap().is_none());

    std::fs::write(
        h.fake_dir.join("gh-pr-list.json"),
        format!(r#"[{{"url":"{OPEN_PR}","baseRefName":"main"}}]"#),
    )
    .unwrap();
    let out = atr::mcp::handle_raw(&h.shared, &call("m-2")).await;
    assert_eq!(out[0]["result"]["isError"], false, "{}", out[0]);
    let target = atr::target_branch::get(&h.shared.db, "m-2").unwrap();
    assert_eq!((target.branch.as_str(), target.base.as_str()), (BRANCH, ""));
}

/// Review of #335: a named branch is shared. A second task on it gets a
/// slot reset to the fetched tip, with that tip recorded as its start, even
/// when the slot (or another idle one) is still on the branch from the first.
#[tokio::test]
async fn a_second_task_on_the_branch_starts_at_its_tip() {
    let (h, remote, tip) = harness(true).await;

    submit(&h, "repo-410", "branch", BRANCH, "");
    let first = settled(&h, "repo-410", "waiting").await;
    let after_first = git(&remote, &["rev-parse", BRANCH]);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        tip,
        "{}",
        first.result_text
    );

    submit(&h, "repo-411", "branch", BRANCH, "");
    let second = settled(&h, "repo-411", "waiting").await;

    assert_eq!(
        git(&h.repo, &["rev-parse", "refs/atr/proof-start/repo-411"]),
        after_first,
        "the second task starts at the tip the first one pushed"
    );
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        after_first,
        "one commit of its own on top: {}",
        second.result_text
    );
}

/// A tree that holds work origin does not have stays on the branch: the
/// next task on the branch fails instead of detaching it.
#[tokio::test]
async fn a_held_tree_with_unpushed_work_on_the_branch_stays_attached() {
    let (h, remote, _) = harness(true).await;
    reject_pushes(&remote);
    submit(&h, "repo-412", "branch", BRANCH, "");
    let held = settled(&h, "repo-412", "needs_attention").await;
    let held_wt = PathBuf::from(held.worktree.unwrap());
    let held_head = git(&held_wt, &["rev-parse", "HEAD"]);
    std::fs::remove_file(remote.join("hooks").join("pre-receive")).unwrap();

    submit(&h, "repo-413", "branch", BRANCH, "");
    let t = settled(&h, "repo-413", "failed").await;

    assert!(
        t.result_text
            .contains(&format!("branch `{BRANCH}` is checked out at "))
            && t.result_text.contains(&format!(
                "{}, the tree of task repo-412",
                held_wt.file_name().unwrap().to_string_lossy()
            )),
        "{}",
        t.result_text
    );
    assert_eq!(git(&held_wt, &["branch", "--show-current"]), BRANCH);
    assert_eq!(git(&held_wt, &["rev-parse", "HEAD"]), held_head);
    assert_eq!(git(&h.repo, &["rev-parse", BRANCH]), held_head);
}

/// A pull request recorded by the first turn is not the delivery of a
/// later turn whose push origin rejected.
#[tokio::test]
async fn a_later_turn_whose_push_is_rejected_is_not_delivered_by_the_old_pull_request() {
    let (h, remote, _) = harness(false).await;
    std::fs::write(
        h.fake_dir.join("gh-pr-list.json"),
        format!(r#"[{{"url":"{OPEN_PR}","baseRefName":"main"}}]"#),
    )
    .unwrap();
    submit(&h, "repo-414", "pr", BRANCH, "");
    let first = settled(&h, "repo-414", "waiting").await;
    assert_eq!(first.result_pr_url, OPEN_PR);
    let pushed = git(&remote, &["rev-parse", BRANCH]);

    reject_pushes(&remote);
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "repo-414",
            "one more change",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts::default(),
        )
        .unwrap();
    let t = settled(&h, "repo-414", "needs_attention").await;

    assert_eq!(
        t.result_text.lines().next(),
        Some("passed with nothing delivered: 1 unpushed commit"),
        "{}",
        t.result_text
    );
    assert!(
        t.result_text
            .contains("Delivery failed: open pr: git push to origin failed"),
        "{}",
        t.result_text
    );
    assert_eq!(git(&remote, &["rev-parse", BRANCH]), pushed);
}

/// Task A pushes to the branch, then task B runs on it (A's delivered tree
/// was removed at task end, so the branch is free), then a follow-up of A:
/// a new tree at the tip B pushed, and its commit moves `origin/feature/x`.
async fn follow_up_after_another_task(pool: bool) {
    let (h, remote, _) = harness(pool).await;

    submit(&h, "repo-420", "branch", BRANCH, "");
    settled(&h, "repo-420", "waiting").await;
    let after_a = git(&remote, &["rev-parse", BRANCH]);
    submit(&h, "repo-421", "branch", BRANCH, "");
    let b = settled(&h, "repo-421", "waiting").await;
    let after_b = git(&remote, &["rev-parse", BRANCH]);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        after_a,
        "B is on top of A: {}",
        b.result_text
    );

    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "repo-420",
            "# One more\n\none more change",
            "test",
            Some(&repo),
            None,
            false,
            false,
            atr::SubmitOpts::default(),
        )
        .unwrap();
    h.wait_until("repo-420", common::PATIENT_MS, |h| {
        h.shared
            .db
            .list_runs(Some("repo-420"))
            .is_ok_and(|r| r.len() == 2 && r.iter().all(|r| r.outcome.is_some()))
            && h.shared
                .db
                .get_task("repo-420")
                .ok()
                .flatten()
                .is_some_and(|t| t.status != "running" && t.status != "queued")
            && !h
                .shared
                .run
                .inflight
                .lock()
                .unwrap()
                .contains_key("repo-420")
    })
    .await;
    let t = h.shared.db.get_task("repo-420").unwrap().unwrap();

    assert_eq!(t.status, "waiting", "{}", t.result_text);
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        after_b,
        "the follow-up of A adds one commit on top of B"
    );
    let wt = PathBuf::from(t.worktree.unwrap());
    assert_eq!(git(&wt, &["branch", "--show-current"]), BRANCH);
}

#[tokio::test]
async fn a_follow_up_after_another_task_on_the_branch_moves_origin_forward_in_a_pool() {
    follow_up_after_another_task(true).await;
}

#[tokio::test]
async fn a_follow_up_after_another_task_on_the_branch_moves_origin_forward_per_task() {
    follow_up_after_another_task(false).await;
}

/// Review of #335: a second task on the branch while the first one is
/// running (pool slots, two of them) fails, and the running task's tree is
/// never detached under it.
#[tokio::test]
async fn a_second_task_while_the_first_runs_on_the_branch_fails_and_leaves_it_attached() {
    let (h, _, _) = harness(true).await;
    for p in &mut h.shared.config.write().unwrap().providers {
        p.max_parallel = 2;
    }
    std::fs::write(h.fake_dir.join("claude.behavior"), "hold").unwrap();

    submit(&h, "repo-430", "branch", BRANCH, "");
    h.wait_until("repo-430", common::PATIENT_MS, |h| {
        let running = h
            .shared
            .db
            .get_task("repo-430")
            .ok()
            .flatten()
            .filter(|t| t.status == "running");
        let wt = running.and_then(|t| t.worktree).map(PathBuf::from);
        wt.is_some_and(|wt| {
            atr::worktree::current_branch(&wt).as_deref() == Some(BRANCH)
                && h.shared
                    .db
                    .list_runs(Some("repo-430"))
                    .is_ok_and(|r| r.iter().any(|r| r.outcome.is_none()))
        })
    })
    .await;
    let a_wt = PathBuf::from(
        h.shared
            .db
            .get_task("repo-430")
            .unwrap()
            .unwrap()
            .worktree
            .unwrap(),
    );

    submit(&h, "repo-431", "branch", BRANCH, "");
    let b = settled(&h, "repo-431", "failed").await;
    assert!(
        b.result_text
            .contains(&format!("branch `{BRANCH}` is checked out at "))
            && b.result_text.contains("the tree of task repo-430"),
        "{}",
        b.result_text
    );
    assert_eq!(
        atr::worktree::current_branch(&a_wt).as_deref(),
        Some(BRANCH),
        "the running task keeps the branch"
    );
    assert_ne!(
        PathBuf::from(b.worktree.unwrap_or_default()),
        a_wt,
        "B was not given A's tree"
    );

    std::fs::write(h.fake_dir.join("claude.release"), "").unwrap();
    h.wait_until("repo-430", common::PATIENT_MS, |h| {
        h.shared
            .db
            .list_runs(Some("repo-430"))
            .is_ok_and(|r| r.iter().all(|r| r.outcome.is_some()))
            && !h
                .shared
                .run
                .inflight
                .lock()
                .unwrap()
                .contains_key("repo-430")
    })
    .await;
}

/// Review of #335: two tasks on the same branch start at the same moment
/// (two slots, both dispatched together). Exactly one gets the branch; the
/// other fails in the branch check, and the winner keeps the branch while
/// its agent runs.
async fn two_tasks_claim_the_branch_at_once(pool: bool) {
    let (h, _, _) = harness(pool).await;
    for p in &mut h.shared.config.write().unwrap().providers {
        p.max_parallel = 2;
    }
    std::fs::write(h.fake_dir.join("claude.behavior"), "hold").unwrap();

    submit(&h, "repo-440", "branch", BRANCH, "");
    submit(&h, "repo-441", "branch", BRANCH, "");
    let status = |h: &Harness, k: &str| h.shared.db.get_task(k).unwrap().unwrap();
    let holding = |h: &Harness, k: &str| {
        let t = status(h, k);
        t.status == "running"
            && t.worktree.as_deref().is_some_and(|w| {
                atr::worktree::current_branch(Path::new(w)).as_deref() == Some(BRANCH)
            })
            && h.shared
                .db
                .list_runs(Some(k))
                .is_ok_and(|r| r.iter().any(|r| r.outcome.is_none()))
    };
    h.wait_until("repo-440", common::PATIENT_MS, |h| {
        let failed = ["repo-440", "repo-441"]
            .iter()
            .filter(|k| status(h, k).status == "failed")
            .count();
        let running = ["repo-440", "repo-441"]
            .iter()
            .filter(|k| holding(h, k))
            .count();
        failed == 1 && running == 1
    })
    .await;
    let (winner, loser) = if holding(&h, "repo-440") {
        ("repo-440", "repo-441")
    } else {
        ("repo-441", "repo-440")
    };
    let lost = status(&h, loser);
    assert!(
        lost.result_text
            .contains(&format!("branch `{BRANCH}` is checked out at "))
            && lost
                .result_text
                .contains(&format!("the tree of task {winner}")),
        "{}",
        lost.result_text
    );
    assert!(
        h.shared.db.list_runs(Some(loser)).unwrap().is_empty(),
        "no agent ran for the loser"
    );
    let won = PathBuf::from(status(&h, winner).worktree.unwrap());
    assert_eq!(
        atr::worktree::current_branch(&won).as_deref(),
        Some(BRANCH),
        "the running task keeps the branch"
    );

    std::fs::write(h.fake_dir.join("claude.release"), "").unwrap();
    h.wait_until(winner, common::PATIENT_MS, |h| {
        h.shared
            .db
            .list_runs(Some(winner))
            .is_ok_and(|r| r.iter().all(|r| r.outcome.is_some()))
            && !h.shared.run.inflight.lock().unwrap().contains_key(winner)
    })
    .await;
    assert_eq!(atr::worktree::current_branch(&won).as_deref(), Some(BRANCH));
}

#[tokio::test]
async fn two_tasks_claiming_the_branch_at_once_in_a_pool_one_wins() {
    two_tasks_claim_the_branch_at_once(true).await;
}

#[tokio::test]
async fn two_tasks_claiming_the_branch_at_once_per_task_one_wins() {
    two_tasks_claim_the_branch_at_once(false).await;
}

/// Review of #335: follow-ups on the same kept tree, already at the tip of
/// the branch. Each run starts at the tip it fetched, so the previous
/// turn's commits are not this run's work: test edits of an earlier turn
/// are not `tests_modified` now, and a turn that changes nothing is a no-op.
#[tokio::test]
async fn follow_ups_on_a_tree_at_the_tip_count_only_their_own_commits() {
    let (h, remote, _) = harness(false).await;
    let path = h.shared.config_path.clone();
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("\n[gc]\non_task_end = \"off\"\n");
    std::fs::write(&path, text).unwrap();
    h.shared.reload().unwrap();
    h.patient(common::Stall::Never);
    // The pull request branch has a passing test.
    git(&h.repo, &["fetch", "-q", "origin"]);
    git(
        &h.repo,
        &["checkout", "-q", "-b", BRANCH, &format!("origin/{BRANCH}")],
    );
    std::fs::create_dir_all(h.repo.join("tests")).unwrap();
    std::fs::write(h.repo.join("tests/check.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    git(&h.repo, &["add", "tests/check.sh"]);
    git(&h.repo, &["commit", "-q", "-m", "test"]);
    git(&h.repo, &["push", "-q", "origin", BRANCH]);
    git(&h.repo, &["checkout", "-q", "main"]);
    git(&h.repo, &["branch", "-q", "-D", BRANCH]);
    let verify = |protect: bool| {
        let mut cfg = h.shared.config.write().unwrap();
        cfg.verify.enabled = true;
        cfg.verify.protect_tests = protect;
        cfg.verify.only_listed_repos = false;
        cfg.verify.max_retries = 0;
        cfg.verify.timeout = std::time::Duration::from_secs(30);
        cfg.verify.commands = vec!["sh tests/check.sh".into()];
    };
    let behave = |b: &str| std::fs::write(h.fake_dir.join("claude.behavior"), b).unwrap();
    let repo = h.repo.display().to_string();
    let follow_up = |body: &str| {
        h.shared
            .submit_with(
                "repo-450",
                body,
                "test",
                Some(&repo),
                None,
                false,
                false,
                atr::SubmitOpts::default(),
            )
            .unwrap();
    };
    let turn_done = |n: usize| {
        move |h: &Harness| {
            h.shared
                .db
                .list_runs(Some("repo-450"))
                .is_ok_and(|r| r.len() == n && r.iter().all(|r| r.outcome.is_some()))
                && h.shared
                    .db
                    .get_task("repo-450")
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.status != "running" && t.status != "queued")
                && !h
                    .shared
                    .run
                    .inflight
                    .lock()
                    .unwrap()
                    .contains_key("repo-450")
        }
    };
    let last_outcome = |h: &Harness| {
        h.shared
            .db
            .list_runs(Some("repo-450"))
            .unwrap()
            .last()
            .and_then(|r| r.outcome.clone())
            .unwrap_or_default()
    };

    // Turn 1 edits the test (allowed: protect_tests is off) and pushes.
    verify(false);
    behave("weaken_tests");
    submit(&h, "repo-450", "branch", BRANCH, "");
    let t = settled(&h, "repo-450", "waiting").await;
    let wt = PathBuf::from(t.worktree.unwrap());
    let after_1 = git(&remote, &["rev-parse", BRANCH]);
    assert!(
        git(&remote, &["show", &format!("{BRANCH}:tests/check.sh")]).contains("AGENT"),
        "turn 1 pushed its test edit"
    );

    // Turn 2 on the same tree, at the tip: it edits other files only.
    verify(true);
    behave("edit_success");
    follow_up("# Two\n\nedit the notes");
    h.wait_until("repo-450", common::PATIENT_MS, turn_done(2))
        .await;
    assert_eq!(
        last_outcome(&h),
        "success",
        "turn 1's test edit is not turn 2's"
    );
    let t = h.shared.db.get_task("repo-450").unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    assert_eq!(PathBuf::from(t.worktree.unwrap()), wt, "the same tree");
    assert_eq!(
        git(&remote, &["rev-parse", &format!("{BRANCH}~1")]),
        after_1
    );

    // Turn 3 changes nothing: a no-op, not "passed" on earlier commits.
    behave("success");
    follow_up("# Three\n\nlook again");
    h.wait_until("repo-450", common::PATIENT_MS, turn_done(3))
        .await;
    let t = h.shared.db.get_task("repo-450").unwrap().unwrap();
    assert_eq!(last_outcome(&h), "no_op", "{} {}", t.status, t.result_text);
}

/// Review of #335: task A commits on the branch and is cancelled before it
/// pushes. Task B on the branch fails rather than take the branch from A's
/// tree, and the branch keeps A's commit.
#[tokio::test]
async fn a_cancelled_tasks_unpushed_commit_stays_on_the_branch() {
    let (h, _, _) = harness(true).await;
    std::fs::write(h.fake_dir.join("claude.behavior"), "hold").unwrap();
    submit(&h, "repo-460", "branch", BRANCH, "");
    h.wait_until("repo-460", common::PATIENT_MS, |h| {
        h.shared
            .db
            .get_task("repo-460")
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "running" && t.worktree.is_some())
            && h.shared
                .db
                .list_runs(Some("repo-460"))
                .is_ok_and(|r| r.iter().any(|r| r.outcome.is_none()))
    })
    .await;
    let a_wt = PathBuf::from(
        h.shared
            .db
            .get_task("repo-460")
            .unwrap()
            .unwrap()
            .worktree
            .unwrap(),
    );
    // What the agent committed before it was stopped.
    git(
        &a_wt,
        &["commit", "-q", "--allow-empty", "-m", "agent work"],
    );
    let a_commit = git(&a_wt, &["rev-parse", "HEAD"]);
    h.shared.cancel("repo-460", true).unwrap();
    h.wait_until("repo-460", common::PATIENT_MS, |h| {
        h.shared
            .db
            .get_task("repo-460")
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "cancelled" || t.status == "failed")
            && h.shared
                .db
                .list_runs(Some("repo-460"))
                .is_ok_and(|r| r.iter().all(|r| r.outcome.is_some()))
            && !h
                .shared
                .run
                .inflight
                .lock()
                .unwrap()
                .contains_key("repo-460")
    })
    .await;
    std::fs::write(h.fake_dir.join("claude.behavior"), "edit_success").unwrap();

    submit(&h, "repo-461", "branch", BRANCH, "");
    let b = settled(&h, "repo-461", "failed").await;

    assert!(
        b.result_text
            .contains(&format!("branch `{BRANCH}` is checked out at "))
            && b.result_text.contains("the tree of task repo-460"),
        "{}",
        b.result_text
    );
    assert_eq!(
        git(&h.repo, &["rev-parse", BRANCH]),
        a_commit,
        "the branch keeps A's commit"
    );
    assert_eq!(git(&a_wt, &["rev-parse", "HEAD"]), a_commit);
    assert_eq!(git(&a_wt, &["branch", "--show-current"]), BRANCH);
}

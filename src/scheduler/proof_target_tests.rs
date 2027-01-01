//! A proof lane and its GitHub pull request or issue (#235): refused when
//! that is already merged or closed, and reset to the pull request head, not
//! the base branch. Real `run_claimed`, a fake `gh` and a fake `claude`.

use super::*;
use std::path::{Path, PathBuf};

const KEY: &str = "app-7-android";
const OPEN_PR: &str = r#"{"state":"open","pull_request":{"merged_at":null}}"#;
const MERGED_PR: &str = r#"{"state":"closed","pull_request":{"merged_at":"2026-12-03T17:06:00Z"}}"#;
const CLOSED_ISSUE: &str = r#"{"state":"closed"}"#;

fn git(cwd: &Path, args: &[&str]) {
    let st = crate::util::git_command()
        .current_dir(cwd)
        .args(args)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?} in {}", cwd.display());
}

fn rev(cwd: &Path, name: &str) -> String {
    worktree::resolve_commit(cwd, name).unwrap_or_else(|| panic!("no {name} in {}", cwd.display()))
}

fn script(path: &Path, body: &str) {
    crate::test_exec::write_exec(path, body);
}

struct Fixture {
    dir: tempfile::TempDir,
    repo: PathBuf,
    shared: Arc<Shared>,
    cfg: Config,
    /// Tip of `develop`: `tests/check.sh` holds `DEVELOP`.
    develop: String,
    /// Head of pull request 7, only on the remote: `tests/check.sh` holds `PR`.
    pr_head: String,
}

impl Fixture {
    /// `verify_word` is what the verify command wants in `tests/check.sh`.
    fn new(pool: bool, verify_word: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let seed = root.join("seed");
        worktree::init_sample_repo(&seed).unwrap();
        std::fs::create_dir_all(seed.join("tests")).unwrap();
        std::fs::write(seed.join("tests/check.sh"), "DEVELOP\n").unwrap();
        git(&seed, &["add", "tests/check.sh"]);
        git(&seed, &["commit", "-m", "tests on develop"]);
        git(&seed, &["branch", "-M", "develop"]);
        let develop = rev(&seed, "HEAD");

        let origin = root.join("origin.git");
        git(
            root,
            &["clone", "--bare", "seed", &origin.display().to_string()],
        );
        // The pull request head lives on the remote alone, as on GitHub: a
        // plain clone or fetch of the branches never brings it in.
        git(&seed, &["checkout", "-b", "pr"]);
        std::fs::write(seed.join("tests/check.sh"), "PR\n").unwrap();
        git(&seed, &["commit", "-am", "pull request changes the test"]);
        let pr_head = rev(&seed, "HEAD");
        git(
            &seed,
            &["push", &origin.display().to_string(), "pr:refs/pull/7/head"],
        );

        let repo = root.join("app");
        git(
            root,
            &[
                "clone",
                // A local clone copies every object, the head included.
                "--no-local",
                "--branch",
                "develop",
                &origin.display().to_string(),
                "app",
            ],
        );
        git(&repo, &["config", "user.email", "atr@example.test"]);
        git(&repo, &["config", "user.name", "atr"]);
        assert!(
            worktree::resolve_commit(&repo, &pr_head).is_none(),
            "the checkout must not have the pull request head yet"
        );

        let gh_dir = root.join("gh");
        std::fs::create_dir_all(&gh_dir).unwrap();
        let gh = root.join("fake-gh");
        script(
            &gh,
            &format!(
                r#"#!/bin/sh
D='{d}'
echo "$*" >> "$D/log"
[ -e "$D/down" ] && {{ echo "error connecting to api.github.com" >&2; exit 1; }}
case "$1 $2" in
  "api repos/o/app/issues/7") cat "$D/issue.json" ;;
  "api repos/o/app/pulls/7") cat "$D/pull.json" ;;
  *) echo "unexpected gh $*" >&2; exit 1 ;;
esac
"#,
                d = gh_dir.display()
            ),
        );
        std::fs::write(
            gh_dir.join("pull.json"),
            format!(r#"{{"state":"open","merged":false,"head":{{"sha":"{pr_head}"}}}}"#),
        )
        .unwrap();

        let cli = root.join("fake-claude");
        script(
            &cli,
            &format!(
                r#"#!/bin/sh
cat >/dev/null
echo run >> '{runs}'
echo '{{"type":"system","subtype":"init","session_id":"sess-proof-1"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","input":{{"command":"maestro test flows/"}}}}]}}}}'
echo '{{"type":"result","subtype":"success","result":"VERDICT: PASS proof done","usage":{{"input_tokens":10,"output_tokens":5}}}}'
"#,
                runs = root.join("claude-runs").display()
            ),
        );

        std::fs::write(root.join("p.md"), "sys\n").unwrap();
        let cfg_path = root.join("c.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{wt}"
repo_path = "{repo}"
repo_default_branch = "main"
system_prompt_file = "{pf}"
[host]
enabled = false
[cache]
worktree_pool = {pool}
[github]
poll_interval = "60s"
cli = "{gh}"
[verify]
enabled = true
protect_tests = true
commands = ["grep -Eq '^({verify_word})$' tests/check.sh"]
[[repo]]
name = "app"
path = "{repo}"
github = "o/app"
base = "develop"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
                db = root.join("s.db").display(),
                wt = root.join("wt").display(),
                repo = repo.display(),
                pf = root.join("p.md").display(),
                gh = gh.display(),
                cli = cli.display(),
            ),
        )
        .unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        let shared = Shared::from_config(cfg_path, cfg.clone()).unwrap();
        Self {
            dir,
            repo,
            shared,
            cfg,
            develop,
            pr_head,
        }
    }

    fn github_says(&self, issue_json: &str) {
        std::fs::write(self.dir.path().join("gh/issue.json"), issue_json).unwrap();
    }

    fn gh_log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("gh/log")).unwrap_or_default()
    }

    fn claude_runs(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("claude-runs"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    /// Queue one message and run the task the way the dispatcher does after
    /// its claim.
    async fn run(&self, message: &str) -> crate::db::Task {
        let db = &self.shared.db;
        db.upsert_task(KEY, &self.repo.display().to_string(), Some(7))
            .unwrap();
        db.enqueue_message(KEY, message, "github").unwrap();
        db.set_status(KEY, "running").unwrap();
        let provider = self.cfg.provider("claude").unwrap().clone();
        run_claimed(self.shared.clone(), KEY.into(), provider)
            .await
            .unwrap();
        db.get_task(KEY).unwrap().unwrap()
    }
}

#[tokio::test]
async fn proof_lane_on_a_merged_or_closed_item_is_refused_before_anything_starts() {
    for (answer, why) in [
        (
            MERGED_PR,
            "Not started: pull request o/app#7 is already merged.",
        ),
        (
            CLOSED_ISSUE,
            "Not started: issue o/app#7 is already closed.",
        ),
    ] {
        let fx = Fixture::new(true, "PR");
        fx.github_says(answer);
        let t = fx.run("prove pull request 7").await;

        assert_eq!(t.status, "cancelled", "{t:?}");
        assert_eq!(t.result_text, why);
        assert_eq!(t.worktree, None, "no worktree may be handed out: {t:?}");
        assert!(
            !fx.dir.path().join("wt").exists(),
            "no worktree may be created for a refused lane"
        );
        assert_eq!(fx.claude_runs(), 0, "the agent must not start");
        assert!(
            fx.shared.db.list_runs(Some(KEY)).unwrap().is_empty(),
            "a refused lane has no run"
        );
        assert_eq!(
            fx.shared.db.pending_messages(KEY).unwrap().len(),
            1,
            "the brief stays unread"
        );
        // One call: a finished item never needs its head.
        assert_eq!(fx.gh_log().trim(), "api repos/o/app/issues/7");
        let status = fx.shared.status_json();
        let failing = status["groups"]["failing"].as_array().unwrap();
        assert_eq!(failing.len(), 1, "{status}");
        assert_eq!(failing[0]["key"], KEY);
        assert_eq!(failing[0]["status"], "cancelled");
        assert_eq!(failing[0]["why"], why);
    }
}

#[tokio::test]
async fn proof_lane_on_an_open_pull_request_runs_at_its_head_not_the_base_branch() {
    for pool in [true, false] {
        // The check passes only on the pull request's own test file. At the
        // base branch it fails, which is what a lane on the wrong tree got.
        let fx = Fixture::new(pool, "PR");
        fx.github_says(OPEN_PR);
        let t = fx.run("prove pull request 7").await;

        assert_eq!(t.status, "waiting", "pool={pool}: {t:?}");
        assert_eq!(
            fx.shared.db.last_run_outcome(KEY).unwrap().as_deref(),
            Some("success"),
            "pool={pool}"
        );
        assert_eq!(fx.claude_runs(), 1);
        let wt = PathBuf::from(t.worktree.clone().expect("worktree"));
        assert_eq!(
            rev(&wt, "HEAD"),
            fx.pr_head,
            "pool={pool}: tree is at the head"
        );
        assert_ne!(fx.pr_head, fx.develop);
        assert_eq!(
            std::fs::read_to_string(wt.join("tests/check.sh")).unwrap(),
            "PR\n"
        );
        assert_eq!(
            worktree::baseline_rev(&wt, KEY, "develop"),
            fx.pr_head,
            "pool={pool}: protect_tests compares with the head, not develop"
        );
        let log = fx.gh_log();
        assert!(log.contains("api repos/o/app/issues/7"), "{log}");
        assert!(log.contains("api repos/o/app/pulls/7"), "{log}");

        // The pull request merges while the task waits. A follow-up turn is a
        // start too, and is refused the same way.
        fx.github_says(MERGED_PR);
        let t = fx.run("one more round").await;
        assert_eq!(t.status, "cancelled", "pool={pool}: {t:?}");
        assert_eq!(
            t.result_text,
            "Not started: pull request o/app#7 is already merged."
        );
        assert_eq!(fx.claude_runs(), 1, "pool={pool}: no second agent run");
    }
}

#[tokio::test]
async fn proof_lane_starts_at_the_base_branch_when_github_cannot_be_asked() {
    let fx = Fixture::new(true, "DEVELOP");
    fx.github_says(OPEN_PR);
    std::fs::write(fx.dir.path().join("gh/down"), "").unwrap();
    let t = fx.run("prove pull request 7").await;

    assert_eq!(t.status, "waiting", "{t:?}");
    assert_eq!(fx.claude_runs(), 1, "an outage must not stop the lane");
    let wt = PathBuf::from(t.worktree.clone().expect("worktree"));
    assert_eq!(rev(&wt, "HEAD"), fx.develop);
    assert_eq!(worktree::baseline_rev(&wt, KEY, "develop"), "develop");
}

#[tokio::test]
async fn open_issue_proof_lane_starts_at_the_base_branch_with_one_github_call() {
    let fx = Fixture::new(true, "DEVELOP");
    fx.github_says(r#"{"state":"open"}"#);
    let t = fx.run("prove issue 7").await;

    assert_eq!(t.status, "waiting", "{t:?}");
    let wt = PathBuf::from(t.worktree.clone().expect("worktree"));
    assert_eq!(rev(&wt, "HEAD"), fx.develop);
    assert_eq!(fx.gh_log().trim(), "api repos/o/app/issues/7");
}

/// A task that is not a proof lane is never checked: its issue may be closed
/// by the very pull request it opens.
#[tokio::test]
async fn coding_task_is_not_asked_about_on_github() {
    let fx = Fixture::new(true, "DEVELOP");
    fx.github_says(CLOSED_ISSUE);
    let key = "app-7";
    let db = &fx.shared.db;
    db.upsert_task(key, &fx.repo.display().to_string(), Some(7))
        .unwrap();
    db.enqueue_message(key, "fix it", "github").unwrap();
    db.set_status(key, "running").unwrap();
    let provider = fx.cfg.provider("claude").unwrap().clone();
    run_claimed(fx.shared.clone(), key.into(), provider)
        .await
        .unwrap();
    assert_eq!(fx.claude_runs(), 1);
    assert_eq!(fx.gh_log(), "", "gh must not be called for a coding task");
}

impl Fixture {
    /// Push a new commit to pull request 7 on the remote, adding
    /// `tests/more.sh`, and point the fake `gh` at it. Returns the new head.
    fn push_to_pull_request(&self) -> String {
        let seed = self.dir.path().join("seed");
        std::fs::write(seed.join("tests/more.sh"), "MORE\n").unwrap();
        git(&seed, &["add", "tests/more.sh"]);
        git(&seed, &["commit", "-m", "pull request adds a test"]);
        let head = rev(&seed, "HEAD");
        let origin = self.dir.path().join("origin.git");
        git(
            &seed,
            &[
                "push",
                "--force",
                &origin.display().to_string(),
                "pr:refs/pull/7/head",
            ],
        );
        std::fs::write(
            self.dir.path().join("gh/pull.json"),
            format!(r#"{{"state":"open","merged":false,"head":{{"sha":"{head}"}}}}"#),
        )
        .unwrap();
        head
    }
}

/// #404: a proof lane that gets its kept tree back (its pool slot, or its own
/// tree from an earlier turn) and has no start note must get one at the pull
/// request head. Without it `protect_tests` diffed against `develop` and
/// blamed the pull request's own test edits (`tests_modified`).
#[tokio::test]
async fn kept_tree_without_a_start_note_records_the_pull_request_head() {
    for pool in [true, false] {
        let fx = Fixture::new(pool, "PR");
        fx.github_says(OPEN_PR);
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "pool={pool}: {first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str())
        );

        // The note is gone (an older atr made the tree, or it was lost). A
        // comment on the pull request queues a follow-up on the same tree.
        worktree::clear_proof_start(&fx.repo, KEY);
        assert_eq!(worktree::baseline_rev(&wt, KEY, "develop"), "develop");
        let db = &fx.shared.db;
        db.enqueue_message(KEY, "run it again", "github-comment")
            .unwrap();
        db.set_status(KEY, "running").unwrap();
        let provider = fx.cfg.provider("claude").unwrap().clone();
        run_claimed(fx.shared.clone(), KEY.into(), provider)
            .await
            .unwrap();
        let t = db.get_task(KEY).unwrap().unwrap();

        assert_eq!(
            t.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "pool={pool}: the follow-up keeps its tree"
        );
        assert_eq!(fx.claude_runs(), 2, "pool={pool}");
        assert_eq!(t.status, "waiting", "pool={pool}: {t:?}");
        assert_eq!(
            db.last_run_outcome(KEY).unwrap().as_deref(),
            Some("success"),
            "pool={pool}: protect_tests must not blame the pull request's own test edit"
        );
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str()),
            "pool={pool}: the note is written again on the kept tree"
        );
        assert_eq!(worktree::baseline_rev(&wt, KEY, "develop"), fx.pr_head);
    }
}

/// Pull request 7 for the other proof lane of the same pull request, no
/// issue for a coding task.
fn slots_issue(key: &str) -> Option<i64> {
    key.ends_with("-ios").then_some(7)
}

fn leftover_commits(repo: &Path) -> String {
    let out = crate::util::git_capture()
        .current_dir(repo)
        .args([
            "for-each-ref",
            "--format=%(objectname)",
            "refs/atr/leftover/",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// #659: the pull request moved on while the lane kept its tree at the older
/// head. The tree is reset to the new head and the note follows it, whether
/// an earlier start left a note or not: a note says where the tree was then.
/// A commit the lane made on the older head is saved first.
#[tokio::test]
async fn kept_tree_behind_an_advanced_pull_request_head_is_reset_to_it() {
    for (pool, noted) in [(true, true), (true, false), (false, true), (false, false)] {
        let fx = Fixture::new(pool, "PR");
        fx.github_says(OPEN_PR);
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "pool={pool}: {first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        if !noted {
            worktree::clear_proof_start(&fx.repo, KEY);
        }
        std::fs::write(wt.join("notes.txt"), "earlier turn\n").unwrap();
        git(&wt, &["add", "notes.txt"]);
        git(&wt, &["commit", "-m", "earlier turn"]);
        let earlier = rev(&wt, "HEAD");
        // What the lane noted as passed on the older head.
        let credit = wt.join(".atr").join(crate::proof_credit::FILE_NAME);
        std::fs::write(&credit, "PASS full customer.smoke\n").unwrap();

        let new_head = fx.push_to_pull_request();
        assert_ne!(new_head, fx.pr_head);
        let t = fx.run("one more round").await;

        let case = format!("pool={pool} noted={noted}");
        assert_eq!(
            std::fs::read_to_string(&credit).ok().as_deref(),
            Some(""),
            "{case}: the credit file is there and empty for the new head"
        );
        assert_eq!(
            t.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "{case}"
        );
        assert_eq!(rev(&wt, "HEAD"), new_head, "{case}: tree at the new head");
        assert_eq!(
            std::fs::read_to_string(wt.join("tests/more.sh")).unwrap(),
            "MORE\n",
            "{case}"
        );
        assert!(!wt.join("notes.txt").exists(), "{case}");
        assert!(
            leftover_commits(&fx.repo).contains(&earlier),
            "{case}: the earlier turn's commit is saved before the reset"
        );
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(new_head.as_str()),
            "{case}: the note is the head the tree is at now"
        );
        assert_eq!(worktree::baseline_rev(&wt, KEY, "develop"), new_head);
        assert_eq!(fx.claude_runs(), 2, "{case}");
        assert_eq!(t.status, "waiting", "{case}: {t:?}");
        assert_eq!(
            fx.shared.db.last_run_outcome(KEY).unwrap().as_deref(),
            Some("success"),
            "{case}"
        );
    }
}

/// #659 review: the pull request moved on and the lane's agent brought the
/// new head into its tree itself. The tree is kept (it holds the head), but
/// what the lane noted as passed is about the old head: it is dropped, and
/// the note follows the head.
#[tokio::test]
async fn kept_tree_already_at_a_new_head_drops_the_progress_of_the_old_one() {
    for pool in [true, false] {
        let fx = Fixture::new(pool, "PR");
        fx.github_says(OPEN_PR);
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "pool={pool}: {first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        let credit = wt.join(".atr").join(crate::proof_credit::FILE_NAME);
        std::fs::write(&credit, "PASS full customer.smoke\n").unwrap();
        std::fs::write(wt.join("evidence.txt"), "kept\n").unwrap();

        let new_head = fx.push_to_pull_request();
        let origin = fx.dir.path().join("origin.git").display().to_string();
        git(&wt, &["fetch", "--quiet", &origin, "refs/pull/7/head"]);
        git(&wt, &["merge", "--quiet", "--ff-only", "FETCH_HEAD"]);
        assert_eq!(rev(&wt, "HEAD"), new_head);
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str()),
            "pool={pool}: the note is still the old head"
        );

        let t = fx.run("one more round").await;

        assert_eq!(fx.claude_runs(), 2, "pool={pool}");
        assert_eq!(t.status, "waiting", "pool={pool}: {t:?}");
        assert_eq!(rev(&wt, "HEAD"), new_head, "pool={pool}");
        assert!(
            wt.join("evidence.txt").exists(),
            "pool={pool}: the tree is kept, not reset"
        );
        assert_eq!(
            std::fs::read_to_string(&credit).ok().as_deref(),
            Some(""),
            "pool={pool}: nothing noted on the old head is left"
        );
        assert!(!crate::proof_credit::is_stale(&fx.shared.db, KEY));
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(new_head.as_str()),
            "pool={pool}"
        );

        // The same head again: what the lane notes now stays.
        std::fs::write(&credit, "PASS full provider.smoke\n").unwrap();
        let t = fx.run("and again").await;
        assert_eq!(t.status, "waiting", "pool={pool}: {t:?}");
        assert_eq!(
            std::fs::read_to_string(&credit).unwrap(),
            "PASS full provider.smoke\n",
            "pool={pool}: progress on an unchanged head is kept"
        );
    }
}

/// #659 review: the start note names an older head and can be neither moved
/// nor removed (its ref lock is held). Verify would compare with the older
/// head, so the run does not start; once the lock is gone it does.
#[tokio::test]
async fn a_start_note_stuck_on_an_older_head_stops_the_run() {
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    let first = fx.run("prove pull request 7").await;
    assert_eq!(first.status, "waiting", "{first:?}");
    let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
    let new_head = fx.push_to_pull_request();
    let lock = fx
        .repo
        .join(".git/refs/atr/proof-start")
        .join(format!("{KEY}.lock"));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "").unwrap();

    let db = &fx.shared.db;
    db.enqueue_message(KEY, "one more round", "github").unwrap();
    db.set_status(KEY, "running").unwrap();
    let provider = fx.cfg.provider("claude").unwrap().clone();
    let _ = run_claimed(fx.shared.clone(), KEY.into(), provider).await;
    assert_eq!(fx.claude_runs(), 1, "the agent was not started");
    assert_eq!(
        worktree::proof_start(&fx.repo, KEY).as_deref(),
        Some(fx.pr_head.as_str()),
        "the stuck note"
    );

    std::fs::remove_file(&lock).unwrap();
    let t = fx.run("one more round").await;
    assert_eq!(fx.claude_runs(), 2);
    assert_eq!(t.status, "waiting", "{t:?}");
    assert_eq!(rev(&wt, "HEAD"), new_head);
    assert_eq!(
        worktree::proof_start(&fx.repo, KEY).as_deref(),
        Some(new_head.as_str())
    );
}

/// #659: a resumed lane whose tree is still at the pull request head is not
/// reset, cleaned or saved away, including when it has a commit of its own
/// on top of the head. #701: that dirt means the lane is not started. The
/// files stay where they are.
#[tokio::test]
async fn unchanged_kept_tree_is_resumed_without_a_reset() {
    for (pool, own_commit) in [(true, false), (true, true), (false, false), (false, true)] {
        let fx = Fixture::new(pool, "PR");
        fx.github_says(OPEN_PR);
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "pool={pool}: {first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        let branch = worktree::current_branch(&wt);
        // What a reset would take away: an untracked file, an edit that is
        // not committed, and (in one round) a commit on top of the head.
        std::fs::write(wt.join("evidence.txt"), "kept\n").unwrap();
        if own_commit {
            std::fs::write(wt.join("notes.txt"), "earlier turn\n").unwrap();
            git(&wt, &["add", "notes.txt"]);
            git(&wt, &["commit", "-m", "earlier turn"]);
        }
        std::fs::write(wt.join("README.md"), "edited, not committed\n").unwrap();
        let head = rev(&wt, "HEAD");

        let t = fx.run("one more round").await;

        let case = format!("pool={pool} own_commit={own_commit}");
        assert_eq!(t.status, "needs_attention", "{case}: {t:?}");
        assert!(
            t.result_text.contains("already differs"),
            "{case}: {}",
            t.result_text
        );
        assert!(
            t.result_text.contains("README.md"),
            "{case}: {}",
            t.result_text
        );
        if own_commit {
            assert!(
                t.result_text.contains("notes.txt"),
                "{case}: {}",
                t.result_text
            );
        }
        assert_eq!(
            t.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "{case}"
        );
        assert_eq!(fx.claude_runs(), 1, "{case}: a dirty tree is not started");
        assert_eq!(rev(&wt, "HEAD"), head, "{case}: HEAD not moved");
        assert_eq!(worktree::current_branch(&wt), branch, "{case}");
        assert_eq!(
            std::fs::read_to_string(wt.join("evidence.txt")).unwrap(),
            "kept\n",
            "{case}: nothing cleaned"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md")).unwrap(),
            "edited, not committed\n",
            "{case}: nothing reset"
        );
        assert_eq!(leftover_commits(&fx.repo), "", "{case}: nothing saved away");
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str()),
            "{case}: the note stays the pull request head"
        );
    }
}

impl Fixture {
    /// Run a coding task (`key` is no proof lane) the way the dispatcher
    /// does after its claim.
    async fn run_other(&self, key: &str, message: &str) -> crate::db::Task {
        let db = &self.shared.db;
        let issue = slots_issue(key);
        db.upsert_task(key, &self.repo.display().to_string(), issue)
            .unwrap();
        db.enqueue_message(key, message, "cli").unwrap();
        db.set_status(key, "running").unwrap();
        let provider = self.cfg.provider("claude").unwrap().clone();
        run_claimed(self.shared.clone(), key.into(), provider)
            .await
            .unwrap();
        db.get_task(key).unwrap().unwrap()
    }
}

/// #659: a proof lane rested, another task was given its pool slot and reset
/// it for itself, and the lane came back. Its stored worktree path still
/// names the slot and its start note still names the pull request head, so
/// the lane took the tree for its own and tested the other task's checkout.
/// Now the slot is reset to the pull request head for the lane again.
#[tokio::test]
async fn slot_reused_by_another_task_is_reset_for_the_resumed_proof_lane() {
    // The other task is a coding task on the base branch, or the other proof
    // lane of the same pull request: that one leaves the slot at the very
    // head this lane wants, on its own branch. With a slot note an older atr
    // left out (`legacy`), the slot's branch says whose tree it is.
    for (other_key, legacy) in [
        ("app-9", false),
        ("app-9", true),
        ("app-7-ios", false),
        ("app-7-ios", true),
    ] {
        let case = format!("other={other_key} legacy={legacy}");
        // Verify passes on either tree: the other task must come to rest,
        // or it keeps the slot for its next turn.
        let fx = Fixture::new(true, "DEVELOP|PR");
        fx.github_says(OPEN_PR);
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "{first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        let lane_branch = worktree::current_branch(&wt).expect("the lane's branch");
        assert_eq!(rev(&wt, "HEAD"), fx.pr_head);
        assert_eq!(worktree::slot_task(&wt).as_deref(), Some(KEY));

        // The pull request's branch is on the remote too, as it is for a
        // pull request from the same repo, and the next fetch brings it in:
        // the lane's tree holds nothing undelivered, so its slot is free.
        git(
            &fx.repo,
            &[
                "fetch",
                "--quiet",
                "origin",
                "refs/pull/7/head:refs/remotes/origin/pr",
            ],
        );
        assert_eq!(worktree::undelivered(&wt, KEY), None);

        // Another task takes the free slot: same directory, its own branch,
        // the base branch's files.
        let other = fx.run_other(other_key, "something else").await;
        assert_eq!(
            other.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "{case}: the other task was given the same slot"
        );
        assert_eq!(other.status, "waiting", "{case}: {other:?}");
        let other_head = if other_key == "app-9" {
            &fx.develop
        } else {
            &fx.pr_head
        };
        assert_eq!(&rev(&wt, "HEAD"), other_head, "{case}");
        let other_branch = worktree::current_branch(&wt).expect("the other task's branch");
        assert_ne!(other_branch, lane_branch, "{case}");
        assert_eq!(worktree::slot_task(&wt).as_deref(), Some(other_key));
        if legacy {
            std::fs::remove_file(wt.join(".atr/slot-task")).unwrap();
        }
        // Exactly the state of the report: the lane's path and note are as
        // its first run left them.
        let lane = fx.shared.db.get_task(KEY).unwrap().unwrap();
        assert_eq!(
            lane.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone())
        );
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str())
        );

        let t = fx.run("one more round").await;

        assert_eq!(
            t.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "{case}"
        );
        assert_eq!(
            rev(&wt, "HEAD"),
            fx.pr_head,
            "{case}: the slot is back at the pull request head"
        );
        assert_eq!(
            worktree::current_branch(&wt),
            Some(lane_branch),
            "{case}: and on the lane's branch"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("tests/check.sh")).unwrap(),
            "PR\n",
            "{case}"
        );
        assert_eq!(worktree::slot_task(&wt).as_deref(), Some(KEY));
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str()),
            "{case}"
        );
        assert_eq!(t.status, "waiting", "{case}: {t:?}");
        assert_eq!(fx.claude_runs(), 3, "{case}");
        assert_eq!(
            fx.shared.db.last_run_outcome(KEY).unwrap().as_deref(),
            Some("success"),
            "{case}"
        );
    }
}

/// #659, any task: a coding task rested with its commits pushed, another
/// task was given its pool slot, and a follow-up brought the first one back.
/// It continues on its own branch with its commits, not in the other task's
/// checkout.
#[tokio::test]
async fn slot_reused_by_another_task_puts_a_resumed_coding_task_back_on_its_branch() {
    let fx = Fixture::new(true, "DEVELOP");
    let first = fx.run_other("app-8", "fix it").await;
    assert_eq!(first.status, "waiting", "{first:?}");
    let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
    let branch = worktree::current_branch(&wt).expect("the task's branch");
    // The task's work, pushed: nothing undelivered holds the slot.
    std::fs::write(wt.join("fix.txt"), "the fix\n").unwrap();
    git(&wt, &["add", "fix.txt"]);
    git(&wt, &["commit", "-m", "the fix"]);
    let fix = rev(&wt, "HEAD");
    git(
        &wt,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("HEAD:refs/heads/{branch}"),
        ],
    );
    git(&fx.repo, &["fetch", "--quiet", "origin"]);
    assert_eq!(worktree::undelivered(&wt, "app-8"), None);

    let other = fx.run_other("app-9", "something else").await;
    assert_eq!(
        other.worktree.as_deref().map(PathBuf::from),
        Some(wt.clone()),
        "the other task was given the same slot"
    );
    assert_eq!(other.status, "waiting", "{other:?}");
    assert_eq!(rev(&wt, "HEAD"), fx.develop);
    assert!(!wt.join("fix.txt").exists());
    // The other task left a commit on a detached HEAD, tree clean, and was
    // cancelled: nothing holds the slot, and only the reflog has the commit.
    git(&wt, &["checkout", "--quiet", "--detach"]);
    std::fs::write(wt.join("other.txt"), "the other task's work\n").unwrap();
    git(&wt, &["add", "other.txt"]);
    git(&wt, &["commit", "-m", "the other task's work"]);
    let others = rev(&wt, "HEAD");
    fx.shared.db.set_status("app-9", "cancelled").unwrap();
    assert_eq!(leftover_commits(&fx.repo), "");

    let t = fx.run_other("app-8", "one more thing").await;

    assert!(
        leftover_commits(&fx.repo).contains(&others),
        "the other task's commit is saved before the slot is reset"
    );

    assert_eq!(t.worktree.as_deref().map(PathBuf::from), Some(wt.clone()));
    assert_eq!(worktree::current_branch(&wt), Some(branch));
    assert_eq!(rev(&wt, "HEAD"), fix, "back on its own commits");
    assert_eq!(worktree::slot_task(&wt).as_deref(), Some("app-8"));
    assert_eq!(fx.claude_runs(), 3);
    assert_eq!(t.status, "waiting", "{t:?}");
}

/// #659: a lane whose key names the commit under test gets its kept tree
/// back. A tree still at that commit stays as it is; one that left it (HEAD
/// moved to another history) is reset to the commit.
#[tokio::test]
async fn kept_tree_of_a_lane_keyed_by_commit_is_reset_when_it_left_that_commit() {
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    git(
        &fx.repo,
        &[
            "fetch",
            "--quiet",
            "origin",
            "refs/pull/7/head:refs/remotes/origin/pr",
        ],
    );
    let key = format!("app-7-{}-ios", &fx.pr_head[..8]);
    let first = fx.run_other(&key, "prove pull request 7").await;
    assert_eq!(first.status, "waiting", "{first:?}");
    let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
    assert_eq!(rev(&wt, "HEAD"), fx.pr_head);

    std::fs::write(wt.join("evidence.txt"), "kept\n").unwrap();
    let t = fx.run_other(&key, "one more round").await;
    assert_eq!(t.worktree.as_deref().map(PathBuf::from), Some(wt.clone()));
    assert_eq!(rev(&wt, "HEAD"), fx.pr_head);
    assert!(
        wt.join("evidence.txt").exists(),
        "a tree at its commit is not reset"
    );
    assert_eq!(fx.claude_runs(), 2);

    std::fs::remove_file(wt.join("evidence.txt")).unwrap();
    git(&wt, &["checkout", "--quiet", "--detach", &fx.develop]);
    let t = fx.run_other(&key, "and again").await;
    assert_eq!(t.worktree.as_deref().map(PathBuf::from), Some(wt.clone()));
    assert_eq!(
        rev(&wt, "HEAD"),
        fx.pr_head,
        "back at the commit in the key"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join("tests/check.sh")).unwrap(),
        "PR\n"
    );
    assert_eq!(fx.claude_runs(), 3);
    assert_eq!(t.status, "waiting", "{t:?}");
}

/// A kept tree that started at the base branch (GitHub could not be asked
/// then, or a planning turn that was not a proof lane, #480) holds none of
/// the pull request: the next run resets it to the head like a fresh tree,
/// and writes the note there.
#[tokio::test]
async fn kept_tree_that_started_at_the_base_branch_is_reset_to_the_head() {
    for pool in [true, false] {
        let fx = Fixture::new(pool, "DEVELOP|PR");
        fx.github_says(OPEN_PR);
        let down = fx.dir.path().join("gh/down");
        std::fs::write(&down, "").unwrap();
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "pool={pool}: {first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        assert_eq!(rev(&wt, "HEAD"), fx.develop);
        assert_eq!(worktree::proof_start(&fx.repo, KEY), None, "pool={pool}");
        // A commit the earlier turn made on the base branch tree.
        std::fs::write(wt.join("notes.txt"), "earlier turn\n").unwrap();
        git(&wt, &["add", "notes.txt"]);
        git(&wt, &["commit", "-m", "earlier turn"]);
        let earlier = rev(&wt, "HEAD");

        std::fs::remove_file(&down).unwrap();
        let t = fx.run("one more round").await;
        assert_eq!(
            t.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "pool={pool}"
        );
        assert_eq!(rev(&wt, "HEAD"), fx.pr_head, "pool={pool}: tree reset");
        assert_eq!(
            std::fs::read_to_string(wt.join("tests/check.sh")).unwrap(),
            "PR\n"
        );
        let saved = crate::util::git_capture()
            .current_dir(&fx.repo)
            .args([
                "for-each-ref",
                "--format=%(objectname)",
                "refs/atr/leftover/",
            ])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&saved.stdout).contains(&earlier),
            "pool={pool}: the earlier turn's commit is saved before the reset"
        );
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str()),
            "pool={pool}"
        );
        assert_eq!(worktree::baseline_rev(&wt, KEY, "develop"), fx.pr_head);
        assert_eq!(t.status, "waiting", "pool={pool}: {t:?}");
        assert_eq!(
            fx.shared.db.last_run_outcome(KEY).unwrap().as_deref(),
            Some("success"),
            "pool={pool}"
        );
    }
}

/// A kept tree at the pull request head, where only writing the note fails,
/// is left as it is (#480 review): it is the tree under test, and the run
/// goes on with `protect_tests` comparing with the base branch.
#[tokio::test]
async fn kept_tree_whose_note_cannot_be_written_is_not_moved() {
    for pool in [true, false] {
        let fx = Fixture::new(pool, "DEVELOP|PR");
        fx.github_says(OPEN_PR);
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "pool={pool}: {first:?}");
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        worktree::clear_proof_start(&fx.repo, KEY);
        // A ref below the note's name: `git update-ref` cannot write it.
        git(
            &fx.repo,
            &[
                "update-ref",
                &format!("refs/atr/proof-start/{KEY}/in-the-way"),
                &fx.develop,
            ],
        );
        assert!(worktree::record_proof_start(&fx.repo, KEY, &fx.pr_head).is_err());

        let t = fx.run("one more round").await;
        assert_eq!(
            t.worktree.as_deref().map(PathBuf::from),
            Some(wt.clone()),
            "pool={pool}"
        );
        assert_eq!(fx.claude_runs(), 2, "pool={pool}");
        assert_eq!(rev(&wt, "HEAD"), fx.pr_head, "pool={pool}: tree not moved");
        assert_eq!(worktree::proof_start(&fx.repo, KEY), None, "pool={pool}");
    }
}

/// #480: a proof lane whose brief is at least `[planner] auto_chars` long
/// takes no planning turn. The planning run was not a proof lane, so it
/// skipped the GitHub lookup and made its pool tree at the base branch; the
/// real run then kept that tree and tested the base branch.
#[tokio::test]
async fn long_proof_lane_brief_takes_no_planning_turn_and_runs_at_the_head() {
    for pool in [true, false] {
        let fx = Fixture::new(pool, "PR");
        fx.github_says(OPEN_PR);
        let body =
            "prove pull request 7 on every platform\n".repeat(fx.cfg.planner.auto_chars / 20 + 1);
        assert!(crate::plan::should_plan(&fx.cfg, &body));
        let repo = fx.repo.display().to_string();
        let db = &fx.shared.db;

        // The same brief on a coding task still plans.
        fx.shared
            .submit("app-7", &body, "cli", Some(&repo), Some(7), false, false)
            .unwrap();
        assert_eq!(db.get_task("app-7").unwrap().unwrap().role, "plan");

        fx.shared
            .submit(KEY, &body, "cli", Some(&repo), Some(7), false, false)
            .unwrap();
        assert_ne!(
            db.get_task(KEY).unwrap().unwrap().role,
            "plan",
            "pool={pool}"
        );
        db.set_status(KEY, "running").unwrap();
        let provider = fx.cfg.provider("claude").unwrap().clone();
        run_claimed(fx.shared.clone(), KEY.into(), provider)
            .await
            .unwrap();
        let t = db.get_task(KEY).unwrap().unwrap();

        assert_eq!(fx.claude_runs(), 1, "pool={pool}: one run, no planner");
        assert_eq!(t.status, "waiting", "pool={pool}: {t:?}");
        let wt = PathBuf::from(t.worktree.clone().expect("worktree"));
        assert_eq!(rev(&wt, "HEAD"), fx.pr_head, "pool={pool}");
        assert_eq!(
            worktree::proof_start(&fx.repo, KEY).as_deref(),
            Some(fx.pr_head.as_str()),
            "pool={pool}"
        );
    }
}

/// A proof lane row queued for planning by an older atr runs as one task at
/// the pull request head: the planning role is dropped before the run.
#[tokio::test]
async fn proof_lane_queued_for_planning_runs_as_one_task_at_the_head() {
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    let db = &fx.shared.db;
    db.upsert_task(KEY, &fx.repo.display().to_string(), Some(7))
        .unwrap();
    db.set_task_role(KEY, "plan").unwrap();
    let t = fx.run("prove pull request 7").await;

    assert_eq!(t.role, "worker", "{t:?}");
    assert_eq!(fx.claude_runs(), 1);
    assert_eq!(t.status, "waiting", "{t:?}");
    let wt = PathBuf::from(t.worktree.clone().expect("worktree"));
    assert_eq!(rev(&wt, "HEAD"), fx.pr_head);
}

#[test]
fn item_for_says_why_a_proof_lane_cannot_be_looked_up() {
    let fx = Fixture::new(false, "PR");
    let lane = |repo: Option<&str>, issue: Option<i64>, key: &str| crate::db::Task {
        key: key.into(),
        repo: repo.map(str::to_string),
        issue,
        ..crate::db::Task::default()
    };
    let repo = fx.repo.display().to_string();
    assert_eq!(
        crate::proof_target::item_for(&fx.cfg, &lane(Some(&repo), Some(7), KEY)),
        Some(Ok(("o/app".to_string(), 7)))
    );
    // The hub names the repo by its `[[repo]]` name.
    assert_eq!(
        crate::proof_target::item_for(&fx.cfg, &lane(Some("app"), None, KEY)),
        Some(Ok(("o/app".to_string(), 7))),
        "the number comes from the key"
    );
    let no_number = crate::proof_target::item_for(&fx.cfg, &lane(Some(&repo), None, "app-ios"));
    assert!(
        matches!(&no_number, Some(Err(why)) if why.contains("number")),
        "{no_number:?}"
    );
    let no_slug =
        crate::proof_target::item_for(&fx.cfg, &lane(Some("/elsewhere/other-repo"), Some(7), KEY));
    assert!(
        matches!(&no_slug, Some(Err(why)) if why.contains("GitHub slug")),
        "{no_slug:?}"
    );
    assert_eq!(
        crate::proof_target::item_for(&fx.cfg, &lane(Some(&repo), Some(7), "app-7")),
        None,
        "a coding task is never looked up"
    );
}

// --- #686: a finished proof lane that is proved again starts over.

const FLAKY: &str = "The Android proof is complete, all flows done.\\nVERDICT: FLAKY 4/5";

impl Fixture {
    /// `[scratch] scope = "all"`, which would otherwise clean a shell
    /// provider such as claude before the proof-tree diff.
    fn enable_scratch_all(&mut self) {
        let path = self.dir.path().join("c.toml");
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("\n[scratch]\nscope = \"all\"\n");
        std::fs::write(&path, &text).unwrap();
        self.cfg = crate::config::load_config(&path).unwrap();
        assert_eq!(self.cfg.scratch.scope, crate::config::ScratchScope::All);
        self.shared = Shared::from_config(path, self.cfg.clone()).unwrap();
    }

    /// The next runs of the fake agent: it keeps its arguments and prompt,
    /// runs `sh` in the worktree, says it called `command` and ends with
    /// `answer` (JSON-escaped).
    fn agent(&self, sh: &str, command: &str, answer: &str) {
        let root = self.dir.path().display();
        script(
            &self.dir.path().join("fake-claude"),
            &format!(
                r#"#!/bin/sh
echo "$*" > '{root}/args.txt'
cat > '{root}/prompt.txt'
{sh}
cat <<'EOF'
{{"type":"system","subtype":"init","session_id":"sess-proof-1"}}
{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","input":{{"command":"{command}"}}}}]}}}}
{{"type":"result","subtype":"success","result":"{answer}","usage":{{"input_tokens":10,"output_tokens":5}}}}
EOF
"#
            ),
        );
    }

    /// Everything the agent was sent: its arguments and its prompt.
    fn sent(&self) -> String {
        ["args.txt", "prompt.txt"]
            .map(|f| std::fs::read_to_string(self.dir.path().join(f)).unwrap())
            .join("\n")
    }

    /// `atr retry`, then the run the scheduler starts for it.
    async fn retry(&self) -> crate::db::Task {
        self.shared.retry(KEY).unwrap();
        let db = &self.shared.db;
        assert!(!db.pending_messages(KEY).unwrap().is_empty());
        db.set_status(KEY, "running").unwrap();
        let provider = self.cfg.provider("claude").unwrap().clone();
        run_claimed(self.shared.clone(), KEY.into(), provider)
            .await
            .unwrap();
        db.get_task(KEY).unwrap().unwrap()
    }

    fn outcome(&self) -> String {
        self.shared.db.last_run_outcome(KEY).unwrap().unwrap()
    }
}

/// The report of #686, on a new head and on the same one: the retry is told
/// nothing of the earlier verdict, an agent that repeats it anyway does not
/// succeed, and one that runs the suite does.
#[tokio::test]
async fn retried_proof_lane_starts_over_and_a_repeated_verdict_is_not_a_result() {
    for moved in [true, false] {
        let fx = Fixture::new(true, "PR");
        fx.github_says(OPEN_PR);
        fx.agent(
            "mkdir -p .atr; echo '- [x] full suite, 41 minutes' > .atr/checklist.md",
            "maestro test flows/",
            FLAKY,
        );
        let first = fx.run("prove pull request 7").await;
        assert_eq!(first.status, "waiting", "moved={moved}: {first:?}");
        assert_eq!(
            fx.outcome(),
            "proof_flaky",
            "#685: the outcome follows the verdict"
        );
        let wt = PathBuf::from(first.worktree.clone().expect("worktree"));
        let head = if moved {
            fx.push_to_pull_request()
        } else {
            fx.pr_head.clone()
        };

        fx.agent(":", "git log -1; tail qa/full.log", FLAKY);
        let t = fx.retry().await;
        let sent = fx.sent();
        for gone in [
            "Previous run summary",
            "VERDICT: FLAKY 4/5",
            "all flows done",
            "maestro test flows/",
            "41 minutes",
            "sess-proof-1",
        ] {
            assert!(!sent.contains(gone), "moved={moved} {gone}: {sent}");
        }
        for there in [
            "prove pull request 7".to_string(),
            format!(
                "ran on head {}; its result does not apply",
                &fx.pr_head[..12]
            ),
            format!(
                "Run the full suite again on the current head {}",
                &head[..12]
            ),
        ] {
            assert!(sent.contains(&there), "moved={moved} {there}: {sent}");
        }
        assert_eq!(rev(&wt, "HEAD"), head, "moved={moved}");
        assert_eq!(fx.outcome(), crate::config::PROOF_NOT_RERUN_OUTCOME);
        assert_eq!(t.status, "failed", "moved={moved}: {t:?}");
        assert!(
            t.result_text
                .starts_with("proof not rerun: atr saw no suite run in this attempt"),
            "{}",
            t.result_text
        );
        // The refusal quotes the verdict and is not taken for one.
        assert_eq!(crate::lane_verdict::parse(&t.result_text), None);
        assert_eq!(crate::lane_result::parse_proof(&t.result_text), None);
        assert!(!crate::lane_result::all(&fx.shared.db).contains_key(KEY));
        // Nor is the report taken for one when it is delivered again.
        let task = fx.shared.db.get_task(KEY).unwrap().unwrap();
        crate::lane_result::note_proof(&fx.shared.config, &fx.shared.db, &task, "PASS 5/5");
        assert!(!crate::lane_result::all(&fx.shared.db).contains_key(KEY));

        fx.agent(":", "maestro test flows/", FLAKY);
        let t = fx.retry().await;
        assert_eq!(t.status, "waiting", "moved={moved}: {t:?}");
        assert_eq!(fx.outcome(), "proof_flaky", "moved={moved}");
        assert!(t.result_text.ends_with("VERDICT: FLAKY 4/5"));

        // A question about this result, on the same head, is no new attempt.
        fx.agent(":", "tail qa/full.log", FLAKY);
        let t = fx.run("which flow was flaky?").await;
        assert!(fx.sent().contains("sess-proof-1"), "the session goes on");
        assert_eq!(t.status, "waiting", "moved={moved}: {t:?}");
        assert_eq!(fx.outcome(), "proof_flaky", "moved={moved}");
    }
}

/// #686: phase logs of an older head are not the new head's result, whatever
/// else the agent ran.
#[tokio::test]
async fn verdict_that_names_only_logs_of_an_earlier_attempt_is_not_recorded() {
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    let logs = fx.dir.path().join("lane");
    std::fs::create_dir_all(&logs).unwrap();
    let old = logs.join("full.log");
    std::fs::write(&old, "48/48\n").unwrap();
    let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(hour_ago)
        .unwrap();
    let answer = format!("Log: `{}`.\\nVERDICT: PASS 48/48", old.display());
    fx.agent(":", "maestro test flows/", &answer);
    let first = fx.run("prove pull request 7").await;
    assert_eq!(first.status, "waiting", "{first:?}");
    fx.push_to_pull_request();

    let t = fx.retry().await;
    assert_eq!(fx.outcome(), crate::config::PROOF_NOT_RERUN_OUTCOME);
    assert_eq!(t.status, "failed", "{t:?}");
    assert!(
        t.result_text
            .contains("every log its message names was written before"),
        "{}",
        t.result_text
    );

    // The same message with a log of this attempt beside the old one.
    let sh = format!("echo ok > '{}'", logs.join("full-2.log").display());
    fx.agent(&sh, "maestro test flows/", &answer);
    let t = fx.retry().await;
    assert_eq!(t.status, "waiting", "{t:?}");
    assert_eq!(fx.outcome(), "success");
}

/// #686: half way through the new attempt another provider takes over. It
/// gets that attempt's summary and commands, and nothing of the earlier one.
#[tokio::test]
async fn provider_switch_inside_the_new_attempt_keeps_its_handoff() {
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    fx.agent(":", "maestro test old-flow", FLAKY);
    fx.run("prove pull request 7").await;
    fx.shared.retry(KEY).unwrap();
    let db = &fx.shared.db;
    let run = db.start_run(KEY, "claude", "m").unwrap();
    for raw in [
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"maestro test new-flow"}}]}}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"two flows passed so far"}]}}"#,
    ] {
        db.insert_event(run, "assistant", raw).unwrap();
    }
    db.finish_run(run, "limit", Some(1)).unwrap();
    let task = db.get_task(KEY).unwrap().unwrap();
    let wt = PathBuf::from(task.worktree.clone().unwrap());
    // Notes of the earlier attempt that could not be moved stay out.
    std::fs::create_dir_all(wt.join(".atr")).unwrap();
    std::fs::write(wt.join(".atr/handoff.md"), "old notes\n").unwrap();
    let brief = crate::handoff::build_for_switch(
        &fx.cfg,
        db,
        KEY,
        &task,
        &wt,
        "claude",
        "limit",
        None,
        Some(run),
    )
    .unwrap();
    assert!(
        brief.contains("### Previous run summary\ntwo flows passed so far"),
        "{brief}"
    );
    assert!(brief.contains("maestro test new-flow"), "{brief}");
    assert!(brief.contains("its result does not apply"), "{brief}");
    assert!(!brief.contains("old-flow"), "{brief}");
    assert!(!brief.contains("old notes"), "{brief}");
    // Logs from before the switch are this attempt's: the cutoff is its start.
    let started = db.run_by_id(run).unwrap().unwrap().started;
    assert!(
        brief.contains(&format!("written before {started}")),
        "{brief}"
    );
    assert!(!brief.contains("VERDICT: FLAKY 4/5"), "{brief}");
}

/// #686: a pull request's own commits are not work the lane left, so a
/// finished lane does not keep its slot for them; a commit of its own does.
#[tokio::test]
async fn finished_proof_lane_holds_no_slot_for_the_pull_request_s_own_commits() {
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    let t = fx.run("prove pull request 7").await;
    let wt = PathBuf::from(t.worktree.expect("worktree"));
    assert_eq!(rev(&wt, "HEAD"), fx.pr_head);
    assert_eq!(worktree::undelivered(&wt, KEY), None);
    git(&wt, &["commit", "--allow-empty", "-m", "the lane's own"]);
    assert_eq!(worktree::undelivered(&wt, KEY).unwrap().unpushed, 1);

    // The same for a lane whose key names the commit.
    let fx = Fixture::new(true, "PR");
    fx.github_says(OPEN_PR);
    git(
        &fx.repo,
        &["fetch", "--quiet", "origin", "refs/pull/7/head"],
    );
    let key = format!("app-7-{}-ios", &fx.pr_head[..8]);
    let t = fx.run_other(&key, "prove pull request 7").await;
    let wt = PathBuf::from(t.worktree.expect("worktree"));
    assert_eq!(rev(&wt, "HEAD"), fx.pr_head);
    assert_eq!(worktree::undelivered(&wt, &key), None);
    git(&wt, &["commit", "--allow-empty", "-m", "the lane's own"]);
    assert_eq!(worktree::undelivered(&wt, &key).unwrap().unpushed, 1);
    // A commit this repo does not have changes nothing.
    let gone = "app-7-deadbeef-ios";
    let branch = worktree::current_branch(&wt).unwrap();
    git(&wt, &["checkout", "--quiet", "--detach"]);
    git(&wt, &["branch", "--quiet", "-D", &branch]);
    assert!(worktree::undelivered(&wt, gone).unwrap().unpushed > 0);
}

/// #686: a new attempt without `atr retry`: the pull request moved on, or
/// the lane has its result and no session is left. New files (a note, a
/// `LOOPS` line, a copied log) do not make a repeated verdict a result.
#[tokio::test]
async fn follow_up_on_a_new_head_or_without_a_session_is_a_new_attempt() {
    for moved in [true, false] {
        let fx = Fixture::new(true, "PR");
        fx.github_says(OPEN_PR);
        fx.agent(":", "maestro test flows/", FLAKY);
        fx.run("prove pull request 7").await;
        if moved {
            fx.push_to_pull_request();
        } else {
            fx.shared.db.clear_task_sessions(KEY).unwrap();
        }
        let answer = "Log: qa/full.log\\nVERDICT: FLAKY 4/5";
        fx.agent(
            "mkdir -p qa .atr; echo x > qa/full.log; echo LOOPS 3 4 >> .atr/proof-credit.txt",
            "echo x > qa/full.log",
            answer,
        );
        let t = fx.run("one more round").await;
        let sent = fx.sent();
        assert!(sent.contains("its result does not apply"), "{sent}");
        assert!(!sent.contains("VERDICT: FLAKY 4/5"), "{sent}");
        assert!(!sent.contains("sess-proof-1"), "moved={moved}: {sent}");
        assert_eq!(t.status, "failed", "moved={moved}: {t:?}");
        assert_eq!(fx.outcome(), crate::config::PROOF_NOT_RERUN_OUTCOME);
    }
}

/// #701: a proof lane that edits a tracked non-test file and says PASS
/// keeps the source report. Finalization must not replace it with the
/// model's text, and that text must not be stored as the lane verdict.
#[tokio::test]
async fn a_source_edit_that_says_pass_keeps_the_report_and_no_lane_result() {
    let fx = Fixture::new(false, "PR");
    fx.github_says(OPEN_PR);
    fx.agent(
        "printf 'edited\\n' >> README.md",
        "printf edited >> README.md",
        "VERDICT: PASS proof done",
    );
    let t = fx.run("prove pull request 7").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text
            .starts_with("needs_attention app-7-android (source_modified)"),
        "{}",
        t.result_text
    );
    assert!(t.result_text.contains("README.md"), "{}", t.result_text);
    assert!(
        !t.result_text.contains("VERDICT: PASS"),
        "{}",
        t.result_text
    );
    assert_eq!(fx.outcome(), "source_modified");
    assert!(
        !crate::lane_result::all(&fx.shared.db).contains_key(KEY),
        "a source edit must not leave a PASS lane verdict"
    );
}

/// #701: scratch cleanup must not delete a new source file before the
/// proof-tree diff. With `[scratch] scope = "all"`, `src/debug.py` matches
/// a scratch name and sits under a source directory. The run stays
/// `source_modified` and the file is still there to list.
#[tokio::test]
async fn scratch_cleanup_cannot_hide_a_proof_source_file() {
    let mut fx = Fixture::new(false, "PR");
    fx.enable_scratch_all();
    fx.github_says(OPEN_PR);
    fx.agent(
        "mkdir -p src && printf 'fn x() {}\\n' > src/debug.py",
        "mkdir -p src && printf x > src/debug.py",
        "VERDICT: PASS proof done",
    );
    let t = fx.run("prove pull request 7").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text.contains("(source_modified)"),
        "{}",
        t.result_text
    );
    assert!(t.result_text.contains("src/debug.py"), "{}", t.result_text);
    let wt = PathBuf::from(t.worktree.expect("worktree"));
    assert!(
        wt.join("src/debug.py").is_file(),
        "scratch cleanup must not erase the source file before the diff"
    );
}

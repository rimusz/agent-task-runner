//! Unit tests for hub per-PR watch (stage 1, #511).

use super::*;
use crate::hub::pr_watch::{self, CheckInfo, OpenIssueSnapshot, PrListItem, PrSnapshot};
use crate::hub_task::WorkerTaskRequest;
use std::sync::Mutex;

const REPO: &str = "example/app-repo";
const REPO2: &str = "example/other-repo";

type PrViewMap = HashMap<(String, i64), Result<Option<PrSnapshot>, String>>;

#[derive(Default)]
struct MockPrGh {
    calls: Mutex<Vec<String>>,
    open_prs: Mutex<HashMap<String, Vec<PrListItem>>>,
    pr_views: Mutex<PrViewMap>,
    open_issues: Mutex<HashMap<String, Vec<OpenIssueSnapshot>>>,
    intake_issues: Mutex<HashMap<(String, String), Vec<HubIssue>>>,
    inspect_views: Mutex<HashMap<(String, i64), Option<HubIssue>>>,
    states: Mutex<HashMap<(String, i64), GhState>>,
    list_err: Mutex<Option<String>>,
    repo_list_err: Mutex<HashMap<String, String>>,
}

impl MockPrGh {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn set_pr(&self, repo: &str, pr: PrSnapshot) {
        let item = PrListItem {
            number: pr.number,
            title: pr.title.clone(),
            head_branch: pr.head_branch.clone(),
            base_branch: pr.base_branch.clone(),
            head_sha: pr.head_sha.clone(),
            head_repo: pr.head_repo.clone(),
            updated_at: pr.updated_at.clone(),
            labels: pr.labels.clone(),
            url: pr.url.clone(),
            is_draft: pr.is_draft,
        };
        let mut list = self.open_prs.lock().unwrap();
        let entry = list.entry(repo.to_string()).or_default();
        entry.retain(|x| x.number != pr.number);
        entry.push(item);
        self.pr_views
            .lock()
            .unwrap()
            .insert((repo.to_string(), pr.number), Ok(Some(pr)));
    }
}

impl GhApi for MockPrGh {
    fn list(&self, repo: &str, label: &str) -> Result<Vec<HubIssue>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("list:{repo}:{label}"));
        Ok(self
            .intake_issues
            .lock()
            .unwrap()
            .get(&(repo.to_string(), label.to_string()))
            .cloned()
            .unwrap_or_default())
    }
    fn inspect(&self, repo: &str, issue: i64) -> Result<Option<HubIssue>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("inspect:{repo}#{issue}"));
        Ok(self
            .inspect_views
            .lock()
            .unwrap()
            .get(&(repo.to_string(), issue))
            .cloned()
            .flatten())
    }
    fn state(&self, repo: &str, issue: i64) -> Result<GhState> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("state:{repo}#{issue}"));
        Ok(self
            .states
            .lock()
            .unwrap()
            .get(&(repo.to_string(), issue))
            .copied()
            .unwrap_or(GhState::Open))
    }
    fn edit(&self, _repo: &str, _issue: i64, _add: &[String], _remove: &[String]) -> Result<()> {
        Ok(())
    }
    fn comment(&self, _repo: &str, _issue: i64, _body: &str) -> Result<()> {
        Ok(())
    }
    fn set_status(
        &self,
        _repo: &str,
        _sha: &str,
        _context: &str,
        _state: &str,
        _description: &str,
    ) -> Result<()> {
        Ok(())
    }
    fn list_open_prs(&self, repo: &str) -> Result<Vec<PrListItem>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("list_open_prs:{repo}"));
        if let Some(err) = self.repo_list_err.lock().unwrap().get(repo) {
            anyhow::bail!("{err}");
        }
        if let Some(err) = self.list_err.lock().unwrap().as_ref() {
            anyhow::bail!("{err}");
        }
        Ok(self
            .open_prs
            .lock()
            .unwrap()
            .get(repo)
            .cloned()
            .unwrap_or_default())
    }
    fn view_pr_watch(&self, repo: &str, number: i64) -> Result<Option<PrSnapshot>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("view_pr_watch:{repo}#{number}"));
        match self
            .pr_views
            .lock()
            .unwrap()
            .get(&(repo.to_string(), number))
        {
            Some(Ok(p)) => Ok(p.clone()),
            Some(Err(e)) => anyhow::bail!("{e}"),
            None => Ok(None),
        }
    }
    fn list_open_issues_for_quiet(&self, repo: &str) -> Result<Vec<OpenIssueSnapshot>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("list_open_issues:{repo}"));
        if let Some(err) = self.list_err.lock().unwrap().as_ref() {
            anyhow::bail!("{err}");
        }
        Ok(self
            .open_issues
            .lock()
            .unwrap()
            .get(repo)
            .cloned()
            .unwrap_or_default())
    }
}

struct MockPrStatus {
    status: Mutex<Value>,
}

impl Default for MockPrStatus {
    fn default() -> Self {
        Self {
            status: Mutex::new(json!({
                "ok": true,
                "tasks": [],
                "repos": [
                    {"name": "app-repo", "github": REPO, "enabled": true, "mode": "normal"},
                    {"name": "other-repo", "github": REPO2, "enabled": true, "mode": "normal"}
                ],
                "host": {"slots": {"coding": {"inflight": 0, "max": 2}, "testing": {"inflight": 0, "max": 2}, "research": {"inflight": 0, "max": 2}, "total": {"inflight": 0, "max": 4}}}
            })),
        }
    }
}

impl StatusApi for MockPrStatus {
    fn fetch(&self, _w: &WorkerEntry) -> Result<Value> {
        Ok(self.status.lock().unwrap().clone())
    }
}

struct MockPrActions {
    now: Mutex<jiff::Timestamp>,
    queued: Mutex<Vec<(String, WorkerTaskRequest)>>,
    notices: Mutex<Vec<(String, String, String, bool)>>,
    queue_err: Mutex<Option<String>>,
}

impl MockPrActions {
    fn at(ts: &str) -> Self {
        Self {
            now: Mutex::new(crate::rfc3339::parse(ts).unwrap()),
            queued: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            queue_err: Mutex::new(None),
        }
    }
    fn set_now(&self, ts: &str) {
        *self.now.lock().unwrap() = crate::rfc3339::parse(ts).unwrap();
    }
    fn queued(&self) -> Vec<(String, WorkerTaskRequest)> {
        self.queued.lock().unwrap().clone()
    }
    fn notices(&self) -> Vec<(String, String, String, bool)> {
        self.notices.lock().unwrap().clone()
    }
}

impl Actions for MockPrActions {
    fn retry_local(&self, _key: &str) -> Result<()> {
        Ok(())
    }
    fn wake(&self, _agent: &str, _message: &str, _urgent: bool) -> Result<()> {
        Ok(())
    }
    fn now_hm(&self) -> (u32, u32) {
        (12, 0)
    }
    fn now(&self) -> jiff::Timestamp {
        *self.now.lock().unwrap()
    }
    fn cancel_local(&self, _key: &str) -> bool {
        true
    }
    fn queue_branch_fix(&self, worker: &WorkerEntry, req: &WorkerTaskRequest) -> Result<String> {
        if let Some(err) = self.queue_err.lock().unwrap().as_ref() {
            anyhow::bail!("{err}");
        }
        let key = req.key.clone().unwrap_or_else(|| "fix-key".into());
        self.queued
            .lock()
            .unwrap()
            .push((worker.name.clone(), req.clone()));
        Ok(key)
    }
    fn notify_owner(&self, id: &str, owner: &str, message: &str, urgent: bool) -> Result<()> {
        self.notices.lock().unwrap().push((
            id.to_string(),
            owner.to_string(),
            message.to_string(),
            urgent,
        ));
        Ok(())
    }
}

fn pr_watch_cfg(
    dir: &std::path::Path,
    hub_extra: &str,
    repo1_extra: &str,
    repo2_extra: &str,
) -> Config {
    let d = dir.display();
    crate::config::parse_config_toml(&format!(
        r#"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{d}/app-repo"
github = "{REPO}"
owner = "app-owner"
{repo1_extra}
[[repo]]
name = "other-repo"
path = "{d}/other-repo"
github = "{REPO2}"
owner = "other-owner"
{repo2_extra}
[hub]
enabled = true
coding_class_label = "atr:code"
{hub_extra}
[[worker]]
name = "host-a"
label = "atr:host-a"
local = true
"#
    ))
    .unwrap()
}

fn base_pr(number: i64, sha: &str, updated_at: &str) -> PrSnapshot {
    PrSnapshot {
        number,
        title: format!("PR {number}"),
        url: format!("https://github.com/{REPO}/pull/{number}"),
        state: "OPEN".into(),
        is_draft: false,
        head_branch: format!("feat/pr-{number}"),
        base_branch: "main".into(),
        head_sha: sha.into(),
        head_repo: REPO.into(),
        mergeable: "MERGEABLE".into(),
        merge_state_status: "CLEAN".into(),
        updated_at: updated_at.into(),
        labels: vec!["atr:code".into()],
        last_commit_at: updated_at.into(),
        last_review_at: String::new(),
        last_comment_at: String::new(),
        checks: vec![CheckInfo {
            name: "ci".into(),
            status: "COMPLETED".into(),
            conclusion: "SUCCESS".into(),
            is_required: Some(true),
            is_status_context: false,
        }],
        unresolved_threads: 0,
    }
}

fn run_tick(cfg: &Config, db: &Db, gh: &MockPrGh, status: &MockPrStatus, act: &MockPrActions) {
    let memo = placement::Memo::default();
    let rmemo = router::Memo::default();
    let hub = Hub {
        cfg,
        db,
        env: Env { gh, status, act },
        memo: &memo,
        router_memo: &rmemo,
        gh_seen: GhSeen::default(),
    };
    hub.pr_watch_tick(None, false).unwrap();
}

#[test]
fn feature_off_makes_zero_github_calls() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "", "", "");
    assert!(!cfg.hub.pr_watch);
    assert!(!cfg.hub_pr_watch_any());
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    gh.set_pr(REPO, base_pr(1, "aaa1111", "2026-12-15T10:00:00Z"));
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(
        gh.calls().is_empty(),
        "expected zero gh calls, got {:?}",
        gh.calls()
    );
    assert!(act.queued().is_empty());
    assert!(act.notices().is_empty());
}

#[test]
fn per_repo_opt_in_and_opt_out() {
    let dir = tempfile::tempdir().unwrap();
    // Hub default off, repo 1 opted in -> only repo 1 is checked.
    let cfg = pr_watch_cfg(dir.path(), "", "pr_watch = true", "");
    assert!(cfg.hub_pr_watch_any());
    let db = Db::open(&dir.path().join("s1.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let calls = gh.calls();
    assert!(calls.iter().any(|c| c.contains(REPO)), "{calls:?}");
    assert!(!calls.iter().any(|c| c.contains(REPO2)), "{calls:?}");

    // Hub default on, repo 2 opted out -> only repo 1 is checked.
    let cfg2 = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db2 = Db::open(&dir.path().join("s2.db")).unwrap();
    let gh2 = MockPrGh::default();
    run_tick(&cfg2, &db2, &gh2, &status, &act);
    let calls2 = gh2.calls();
    assert!(calls2.iter().any(|c| c.contains(REPO)), "{calls2:?}");
    assert!(!calls2.iter().any(|c| c.contains(REPO2)), "{calls2:?}");
}

#[test]
fn clean_pr_takes_no_action() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    gh.set_pr(REPO, base_pr(10, "aaa1111", "2026-12-15T11:30:00Z"));
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(act.queued().is_empty());
    assert!(act.notices().is_empty());
    let rec = pr_watch::load_record(&db, REPO, 10).unwrap();
    assert_eq!(rec.last_result, "clean");
    assert_eq!(rec.tries_used, 0);
    assert_eq!(rec.next_action, "none");
}

#[test]
fn conflicting_pr_queues_one_same_branch_fix_with_no_force_push_instruction() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let mut pr = base_pr(12, "deadbeef1234", "2026-12-15T11:50:00Z");
    pr.mergeable = "CONFLICTING".into();
    pr.merge_state_status = "DIRTY".into();
    gh.set_pr(REPO, pr);
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    run_tick(&cfg, &db, &gh, &status, &act);
    let q = act.queued();
    assert_eq!(q.len(), 1);
    let (worker, req) = &q[0];
    assert_eq!(worker, "host-a");
    assert_eq!(req.branch, "feat/pr-12");
    assert_eq!(req.expected_head.as_deref(), Some("deadbeef1234"));
    assert_eq!(req.labels, "atr:code");
    assert!(
        req.body.contains("merge `origin/main` into `feat/pr-12`"),
        "{}",
        req.body
    );
    assert!(req.body.contains("NEVER rebase"), "{}", req.body);
    assert!(
        req.body.contains("do NOT run `git push`") && req.body.contains("NEVER run `git push`"),
        "{}",
        req.body
    );
    assert!(
        !req.body.contains("Commit your changes and push"),
        "prompt must leave pushing to branch-output delivery: {}",
        req.body
    );

    // Mark task finished on worker status and poll same head again -> still
    // only one task (deduped on head SHA, not merely held by the lock). The
    // try left the head where it was: no progress, so the owner is told once
    // now instead of the PR waiting in silence (#535); the watch goes on.
    let key1 = req.key.clone().unwrap();
    status.status.lock().unwrap()["tasks"] = json!([{"key": key1, "status": "waiting"}]);
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        1,
        "same head must never be queued twice"
    );
    let rec = pr_watch::load_record(&db, REPO, 12).unwrap();
    assert_eq!(rec.tries_used, 1);
    assert_eq!(rec.last_result, "conflict");
    assert!(
        !rec.sent_back,
        "a new head still gets the tries left: {rec:?}"
    );
    assert_eq!(rec.no_progress_head, "deadbeef1234");
    assert_eq!(rec.no_progress_told, "deadbeef1234");
    let notices = act.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].1, "app-owner");
    assert!(notices[0].2.contains("tries=1/2"), "{}", notices[0].2);
    assert!(notices[0].2.contains("head unchanged"), "{}", notices[0].2);
    assert!(
        notices[0]
            .2
            .starts_with("atr pr_watch example/app-repo#12: fix try made no progress"),
        "{}",
        notices[0].2
    );
    assert!(!notices[0].2.contains("sent back"), "{}", notices[0].2);
    let rec = pr_watch::load_record(&db, REPO, 12).unwrap();
    assert_eq!(rec.next_action, "told app-owner (no progress on this head)");
    assert_eq!(
        pr_watch::plain_next_action(&rec),
        "Told app-owner (no progress on this head)"
    );
    assert!(!pr_watch::has_active_fix(&db, REPO, 12));
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1);
    assert_eq!(act.notices().len(), 1, "told once per head");
    let rec = pr_watch::load_record(&db, REPO, 12).unwrap();
    assert_eq!(rec.next_action, "already tried on this head (owner told)");
}

#[test]
fn red_required_check_queues_one_fix_and_ignores_optional_check() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Optional check fails while required check passes -> clean, no task.
    let mut pr_opt = base_pr(20, "aaa1111", "2026-12-15T11:50:00Z");
    pr_opt.checks.push(CheckInfo {
        name: "advisory-lint".into(),
        status: "COMPLETED".into(),
        conclusion: "FAILURE".into(),
        is_required: Some(false),
        is_status_context: false,
    });
    gh.set_pr(REPO, pr_opt);
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(
        act.queued().is_empty(),
        "optional failing check must not queue fix"
    );

    // Required check fails -> queues 1 fix naming the check.
    let mut pr_req = base_pr(21, "bbb2222", "2026-12-15T11:50:00Z");
    pr_req.checks = vec![CheckInfo {
        name: "linux".into(),
        status: "COMPLETED".into(),
        conclusion: "FAILURE".into(),
        is_required: Some(true),
        is_status_context: false,
    }];
    gh.set_pr(REPO, pr_req);
    run_tick(&cfg, &db, &gh, &status, &act);
    let q = act.queued();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].1.branch, "feat/pr-21");
    assert!(q[0].1.body.contains("linux"), "{}", q[0].1.body);
}

#[test]
fn two_failed_tries_send_back_to_owner_and_no_third_task() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    let failing_pr = |sha: &str| {
        let mut p = base_pr(30, sha, "2026-12-15T11:55:00Z");
        p.checks = vec![CheckInfo {
            name: "linux".into(),
            status: "COMPLETED".into(),
            conclusion: "FAILURE".into(),
            is_required: Some(true),
            is_status_context: false,
        }];
        p
    };

    // Head 1 red -> Try 1 queued.
    gh.set_pr(REPO, failing_pr("sha1111"));
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1);
    assert!(act.notices().is_empty());

    // Mark Try 1 finished on worker status; push produces Head 2, still red ->
    // Try 2 queued (push does not reset tries).
    let key1 = act.queued()[0].1.key.clone().unwrap();
    status.status.lock().unwrap()["tasks"] = json!([{"key": key1, "status": "failed"}]);
    act.set_now("2026-12-15T12:05:00Z");
    gh.set_pr(REPO, failing_pr("sha2222"));
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 2);
    assert!(act.notices().is_empty());

    // Mark Try 2 finished on worker status; Head 3 still red ->
    // 2-try cap reached -> sent back to repo owner, NO 3rd task!
    let key2 = act.queued()[1].1.key.clone().unwrap();
    status.status.lock().unwrap()["tasks"] =
        json!([{"key": key1, "status": "failed"}, {"key": key2, "status": "failed"}]);
    act.set_now("2026-12-15T12:10:00Z");
    gh.set_pr(REPO, failing_pr("sha3333"));
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 2, "must never queue a 3rd task");
    let notices = act.notices();
    assert_eq!(
        notices.len(),
        1,
        "expected one sent-back notice: {notices:?}"
    );
    assert_eq!(notices[0].1, "app-owner");
    assert!(notices[0].2.contains(REPO), "{}", notices[0].2);
    assert!(notices[0].2.contains("#30"), "{}", notices[0].2);
    assert!(notices[0].2.contains("tries=2/2"), "{}", notices[0].2);

    // Polling again after send-back -> no extra task and no duplicate send-back.
    act.set_now("2026-12-15T12:15:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 2);
    assert_eq!(act.notices().len(), 1);
    let rec = pr_watch::load_record(&db, REPO, 30).unwrap();
    assert!(rec.sent_back);
    assert_eq!(rec.sent_back_to, "app-owner");
    assert_eq!(rec.tries_used, 2);
}

#[test]
fn open_cycle_on_pr_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.hub_replace_issue(
        REPO,
        40,
        &[HubLane {
            repo: REPO.into(),
            issue: 40,
            lane: "ios".into(),
            intake: "atr:test".into(),
            kind: "proof".into(),
            worker: "host-a".into(),
            label: "atr:host-a:ios".into(),
            state: "assigned".into(),
            ..HubLane::default()
        }],
    )
    .unwrap();
    let gh = MockPrGh::default();
    let mut pr = base_pr(40, "ccc3333", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(act.queued().is_empty(), "open cycle must be skipped");
    let rec = pr_watch::load_record(&db, REPO, 40).unwrap();
    assert_eq!(rec.next_action, "skipped (cycle open)");
}

#[test]
fn unresolved_review_threads_reported_not_auto_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let mut pr = base_pr(50, "ddd4444", "2026-12-15T11:55:00Z");
    pr.unresolved_threads = 2;
    gh.set_pr(REPO, pr);
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(
        act.queued().is_empty(),
        "unresolved threads must not be auto-fixed"
    );
    let rec = pr_watch::load_record(&db, REPO, 50).unwrap();
    assert_eq!(rec.last_result, "unresolved_threads");
    assert_eq!(rec.unresolved_threads, 2);
    assert!(
        rec.last_detail.contains("2 unresolved review threads"),
        "{}",
        rec.last_detail
    );
}

#[test]
fn quiet_pr_pings_once_and_moving_pr_pings_none() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(
        dir.path(),
        "pr_watch = true\npr_watch_quiet_after = \"120m\"",
        "",
        "pr_watch = false",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T14:00:00Z");

    // Quiet PR: last updated 3 hours ago, labelled -> ONE ping.
    gh.set_pr(REPO, base_pr(60, "eee5555", "2026-12-15T11:00:00Z"));
    // Moving PR: last updated 30 minutes ago -> NO ping.
    gh.set_pr(REPO, base_pr(61, "fff6666", "2026-12-15T13:30:00Z"));

    run_tick(&cfg, &db, &gh, &status, &act);
    let notices = act.notices();
    assert_eq!(notices.len(), 1, "expected 1 quiet ping: {notices:?}");
    assert_eq!(notices[0].1, "app-owner");
    assert!(notices[0].2.contains(REPO), "{}", notices[0].2);
    assert!(notices[0].2.contains("#60"), "{}", notices[0].2);
    assert!(notices[0].2.contains("3h"), "{}", notices[0].2);
    assert!(
        notices[0].2.contains("last_state=clean"),
        "{}",
        notices[0].2
    );

    // Poll again 10 minutes later with no activity -> still ONE ping (deduped).
    act.set_now("2026-12-15T14:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.notices().len(), 1, "must not repeat quiet ping");

    // PR #60 moves again (new comment) -> NO "moving again" ping!
    let mut moved = base_pr(60, "eee5555", "2026-12-15T14:15:00Z");
    moved.last_comment_at = "2026-12-15T14:15:00Z".into();
    gh.set_pr(REPO, moved);
    act.set_now("2026-12-15T14:20:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.notices().len(), 1, "must not send moving-again ping");
}

#[test]
fn quiet_labelled_issue_pings_once_and_passed_issue_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(
        dir.path(),
        "pr_watch = true\npr_watch_quiet_after = \"120m\"",
        "",
        "pr_watch = false",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    // Issue 71 already passed its hub cycle -> done, no quiet ping.
    db.hub_replace_issue(
        REPO,
        71,
        &[HubLane {
            repo: REPO.into(),
            issue: 71,
            lane: String::new(),
            intake: "atr:go".into(),
            kind: "coding".into(),
            worker: "host-a".into(),
            label: "atr:host-a".into(),
            state: "passed".into(),
            ..HubLane::default()
        }],
    )
    .unwrap();
    let gh = MockPrGh::default();
    gh.open_issues.lock().unwrap().insert(
        REPO.into(),
        vec![
            OpenIssueSnapshot {
                number: 70,
                title: "Stuck issue".into(),
                url: format!("https://github.com/{REPO}/issues/70"),
                labels: vec!["atr:go".into()],
                updated_at: "2026-12-15T10:00:00Z".into(),
            },
            OpenIssueSnapshot {
                number: 71,
                title: "Done issue".into(),
                url: format!("https://github.com/{REPO}/issues/71"),
                labels: vec!["atr:go".into()],
                updated_at: "2026-12-15T10:00:00Z".into(),
            },
        ],
    );
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T13:00:00Z");

    run_tick(&cfg, &db, &gh, &status, &act);
    let notices = act.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].2.contains("#70"), "{}", notices[0].2);
    assert!(!notices[0].2.contains("#71"), "{}", notices[0].2);

    // Deduped on second poll.
    act.set_now("2026-12-15T13:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.notices().len(), 1);
}

#[test]
fn rate_limit_error_backs_off_and_causes_no_duplicate_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let mut pr = base_pr(80, "1234567", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Tick 1: queues fix for PR #80.
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1);

    // Tick 2: GitHub returns HTTP 403 rate limit -> per-owner/token backoff stored.
    let bucket = pr_watch::backoff_bucket(&cfg, REPO);
    *gh.list_err.lock().unwrap() = Some("gh: API rate limit exceeded (HTTP 403)".into());
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let bo = pr_watch::load_backoff_for(&db, &bucket).expect("backoff must be recorded");
    assert_eq!(bo.streak, 1);

    // Tick 3 (during backoff window): ZERO GitHub calls made!
    let calls_before = gh.calls().len();
    act.set_now("2026-12-15T12:07:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        gh.calls().len(),
        calls_before,
        "must make zero gh calls during backoff"
    );

    // Tick 4 (after backoff expires, rate limit cleared): resumes, clears backoff,
    // and does NOT duplicate the task for head 1234567!
    *gh.list_err.lock().unwrap() = None;
    act.set_now("2026-12-15T12:15:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(
        pr_watch::load_backoff_for(&db, &bucket).is_none(),
        "backoff cleared on clean tick"
    );
    assert_eq!(
        act.queued().len(),
        1,
        "must not queue duplicate task after backoff"
    );
}

#[test]
fn graphql_parser_handles_checks_threads_and_rate_limit_errors() {
    let raw = br#"{
      "data": {
        "repository": {
          "pullRequest": {
            "number": 9,
            "title": "Fix bug",
            "url": "https://github.com/example/app-repo/pull/9",
            "state": "OPEN",
            "isDraft": false,
            "headRefName": "feat/fix",
            "baseRefName": "main",
            "headRefOid": "abcdef123456",
            "headRepository": { "nameWithOwner": "example/app-repo" },
            "mergeable": "CONFLICTING",
            "mergeStateStatus": "DIRTY",
            "updatedAt": "2026-12-15T11:00:00Z",
            "labels": { "nodes": [{ "name": "atr:code" }] },
            "commits": {
              "nodes": [{
                "commit": {
                  "oid": "abcdef123456",
                  "committedDate": "2026-12-15T10:30:00Z",
                  "statusCheckRollup": {
                    "contexts": {
                      "nodes": [
                        { "__typename": "CheckRun", "name": "linux", "status": "COMPLETED", "conclusion": "FAILURE", "isRequired": true },
                        { "__typename": "StatusContext", "context": "atr/review-cli", "state": "FAILURE", "isRequired": false }
                      ]
                    }
                  }
                }
              }]
            },
            "reviewThreads": {
              "nodes": [
                { "isResolved": false, "isOutdated": false },
                { "isResolved": true, "isOutdated": false },
                { "isResolved": false, "isOutdated": true }
              ]
            },
            "reviews": { "nodes": [{ "submittedAt": "2026-12-15T10:45:00Z", "updatedAt": "2026-12-15T10:45:00Z" }] },
            "comments": { "nodes": [] }
          }
        }
      }
    }"#;
    let pr = pr_watch::parse_pr_graphql(raw).unwrap().unwrap();
    assert_eq!(pr.number, 9);
    assert_eq!(pr.head_branch, "feat/fix");
    assert_eq!(pr.head_repo, "example/app-repo");
    // Outdated unresolved thread is ignored; only active unresolved thread counts.
    assert_eq!(pr.unresolved_threads, 1);
    let outcome = pr_watch::classify_pr(&pr, "atr");
    assert!(outcome.conflict);
    assert_eq!(outcome.failing_checks, vec!["linux"]);
    assert_eq!(outcome.last_result, "conflict_and_red_check");

    let rl = br#"{"errors":[{"type":"RATE_LIMITED","message":"API rate limit already exceeded"}]}"#;
    let err = pr_watch::parse_pr_graphql(rl).unwrap_err();
    assert!(pr_watch::is_rate_limit_error(&format!("{err:#}")));
}

#[test]
fn running_fix_task_blocks_second_task_and_intake_even_after_head_sha_changes() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Tick 1: conflicting PR #45 on sha1 -> queues fix task #1.
    let mut pr1 = base_pr(45, "sha1111", "2026-12-15T11:55:00Z");
    pr1.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr1);
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1);
    let task_key = act.queued()[0].1.key.clone().unwrap();
    assert!(pr_watch::has_active_fix(&db, REPO, 45));

    // Worker status reports the fix task is STILL running while the PR head
    // moves to sha2 (still conflicting).
    *status.status.lock().unwrap() = json!({
        "ok": true,
        "tasks": [{"key": task_key, "status": "running"}],
        "repos": [
            {"name": "app-repo", "github": REPO, "enabled": true, "mode": "normal", "label": "atr:host-a"}
        ],
        "host": {"slots": {"coding": {"inflight": 0, "max": 2}, "testing": {"inflight": 0, "max": 2}, "research": {"inflight": 0, "max": 2}, "total": {"inflight": 0, "max": 4}}}
    });
    let mut pr2 = base_pr(45, "sha2222", "2026-12-15T12:01:00Z");
    pr2.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr2);

    // Tick 2: must NOT clear active_* and must NOT queue a second fix task!
    act.set_now("2026-12-15T12:02:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        1,
        "running fix task must block second task even after head SHA changes"
    );
    assert!(pr_watch::has_active_fix(&db, REPO, 45));
    let rec = pr_watch::load_record(&db, REPO, 45).unwrap();
    assert_eq!(rec.active_task_key, task_key);
    assert!(
        rec.next_action.contains("fix running"),
        "{}",
        rec.next_action
    );

    // Pass 1 of hub intake sees PR #45 with intake label `atr:go`: must skip!
    gh.intake_issues.lock().unwrap().insert(
        (REPO.into(), "atr:go".into()),
        vec![HubIssue {
            number: 45,
            title: "PR 45".into(),
            labels: vec!["atr:go".into()],
            head_sha: "sha2222".into(),
            author: String::new(),
        }],
    );
    let memo = placement::Memo::default();
    let rmemo = router::Memo::default();
    let hub = Hub {
        cfg: &cfg,
        db: &db,
        env: Env {
            gh: &gh,
            status: &status,
            act: &act,
        },
        memo: &memo,
        router_memo: &rmemo,
        gh_seen: GhSeen::default(),
    };
    assert_eq!(
        hub.intake_tick().unwrap(),
        0,
        "Pass 1 intake must not claim PR while pr_watch fix is active"
    );

    // Pass 2 (open-cycle follow-up re-claim on new head SHA) must also skip
    // while `has_active_fix` is true!
    gh.intake_issues.lock().unwrap().clear();
    db.hub_replace_issue(
        REPO,
        45,
        &[HubLane {
            repo: REPO.into(),
            issue: 45,
            lane: String::new(),
            intake: "atr:go".into(),
            kind: "coding".into(),
            worker: "host-a".into(),
            label: "atr:host-a".into(),
            state: "assigned".into(),
            head_sha: "sha1111".into(),
            ..HubLane::default()
        }],
    )
    .unwrap();
    gh.inspect_views.lock().unwrap().insert(
        (REPO.into(), 45),
        Some(HubIssue {
            number: 45,
            title: "PR 45".into(),
            labels: vec!["atr:host-a".into()],
            head_sha: "sha2222".into(),
            author: String::new(),
        }),
    );
    assert_eq!(
        hub.intake_tick().unwrap(),
        0,
        "Pass 2 open-cycle re-claim must not claim PR while pr_watch fix is active"
    );

    // Clear the mock open cycle and mark the fix task finished on worker status:
    // now active_* clears and try 2 queues on sha2222.
    db.hub_reset_issue(REPO, 45).unwrap();
    *status.status.lock().unwrap() = json!({
        "ok": true,
        "tasks": [{"key": task_key, "status": "waiting"}],
        "repos": [
            {"name": "app-repo", "github": REPO, "enabled": true, "mode": "normal", "label": "atr:host-a"}
        ],
        "host": {"slots": {"coding": {"inflight": 0, "max": 2}, "testing": {"inflight": 0, "max": 2}, "research": {"inflight": 0, "max": 2}, "total": {"inflight": 0, "max": 4}}}
    });
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        2,
        "once finished, try 2 may queue on sha2222"
    );
}

#[test]
fn fifty_first_open_pr_survives_and_confirmed_closed_pr_is_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Seed 50 open PRs (#1..=#50) returned by list_open_prs.
    for n in 1..=50 {
        gh.set_pr(
            REPO,
            base_pr(n, &format!("sha{n:04}"), "2026-12-15T11:55:00Z"),
        );
    }
    // Pre-existing 51st open PR record (capped + active fix) omitted from that
    // page: gh.state returns Open, so it MUST survive!
    pr_watch::save_record(
        &db,
        &pr_watch::PrWatchRecord {
            repo: REPO.into(),
            number: 51,
            item_kind: "pr".into(),
            head_sha: "sha0051".into(),
            tries_used: 2,
            seen_keys: vec![
                format!("{REPO}#51:sha0050:conflict"),
                format!("{REPO}#51:sha0051:conflict"),
            ],
            active_task_key: "app-repo-pr-51-fix-2".into(),
            active_worker: "host-a".into(),
            sent_back: true,
            ..Default::default()
        },
    )
    .unwrap();
    // Pre-existing 52nd PR record whose state IS confirmed Merged -> pruned.
    pr_watch::save_record(
        &db,
        &pr_watch::PrWatchRecord {
            repo: REPO.into(),
            number: 52,
            item_kind: "pr".into(),
            head_sha: "sha0052".into(),
            tries_used: 1,
            ..Default::default()
        },
    )
    .unwrap();
    gh.states
        .lock()
        .unwrap()
        .insert((REPO.into(), 51), GhState::Open);
    gh.states
        .lock()
        .unwrap()
        .insert((REPO.into(), 52), GhState::Merged);

    run_tick(&cfg, &db, &gh, &status, &act);

    let kept = pr_watch::load_record(&db, REPO, 51)
        .expect("51st open PR record must survive even when omitted from a page");
    assert_eq!(kept.tries_used, 2);
    assert_eq!(kept.seen_keys.len(), 2);
    assert_eq!(kept.active_task_key, "app-repo-pr-51-fix-2");
    assert!(kept.sent_back);

    assert!(
        pr_watch::load_record(&db, REPO, 52).is_none(),
        "PR confirmed merged by GitHub must be pruned"
    );
}

#[test]
fn rest_open_pr_and_issue_parsers_handle_pagination_and_filter_prs_from_issues() {
    let prs_raw = br#"[
        {"number": 51, "title": "Fifty-first", "html_url": "https://github.com/example/app-repo/pull/51", "draft": true, "updated_at": "2026-12-15T10:00:00Z", "head": {"ref": "feat/51", "sha": "abc51", "repo": {"full_name": "example/app-repo"}}, "base": {"ref": "main"}, "labels": [{"name": "atr:code"}]},
        {"number": 52, "title": "Deleted fork", "html_url": "https://github.com/example/app-repo/pull/52", "draft": false, "updated_at": "2026-12-15T10:00:00Z", "head": {"ref": "main", "sha": "abc52", "repo": null}, "base": {"ref": "main"}, "labels": []}
    ]"#;
    let prs = pr_watch::parse_rest_open_prs(prs_raw).unwrap();
    assert_eq!(prs.len(), 2);
    assert_eq!(prs[0].number, 51);
    assert_eq!(prs[0].head_branch, "feat/51");
    assert_eq!(prs[0].base_branch, "main");
    assert_eq!(prs[0].head_sha, "abc51");
    assert_eq!(prs[0].head_repo, "example/app-repo");
    assert!(prs[0].is_draft);
    assert_eq!(prs[1].number, 52);
    assert_eq!(prs[1].head_repo, "");

    let issues_raw = br#"[
        {"number": 10, "title": "A PR in issues feed", "html_url": "https://github.com/example/app-repo/pull/10", "updated_at": "2026-12-15T10:00:00Z", "labels": [], "pull_request": {"url": "..."}},
        {"number": 11, "title": "Real issue", "html_url": "https://github.com/example/app-repo/issues/11", "updated_at": "2026-12-15T10:00:00Z", "labels": [{"name": "atr:go"}]}
    ]"#;
    let (issues, raw_len) = pr_watch::parse_rest_open_issues(issues_raw).unwrap();
    assert_eq!(raw_len, 2, "raw page length must count PR entries too");
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].number, 11);
}

#[test]
fn owner_notices_strip_control_characters_and_preserve_urgent_flag() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    cfg.notify.tincan.enabled = true;
    cfg.notify.tincan.urgent = false;
    let db = Db::open(&dir.path().join("state.db")).unwrap();

    let rec = pr_watch::PrWatchRecord {
        repo: REPO.into(),
        number: 99,
        item_kind: "pr".into(),
        head_branch: "feat/bad\nbranch\r\x07".into(),
        head_sha: "abcdef123456".into(),
        last_detail: "red checks: evil\ninjected=1\x1b[31m".into(),
        tries_used: 2,
        ..Default::default()
    };
    let sb = pr_watch::format_sent_back(&rec, 2, "app-owner");
    assert!(!sb.contains("injected=1\n"), "{sb}");
    assert!(!sb.contains('\r'), "{sb}");
    assert!(!sb.contains('\x07'), "{sb}");
    assert!(!sb.contains('\x1b'), "{sb}");
    assert_eq!(sb.lines().count(), 7, "no extra injected lines: {sb}");

    let qp = pr_watch::format_quiet_ping(&rec, 7200, "app-owner");
    assert!(!qp.contains('\r'), "{qp}");
    assert!(!qp.contains('\x1b'), "{qp}");
    assert_eq!(qp.lines().count(), 5, "no extra injected lines: {qp}");

    crate::hub_report::enqueue_owner_notice(
        &cfg,
        &db,
        "notice-urgent",
        "app-owner",
        "line1\x00\x1b\nline2",
        true,
    )
    .unwrap();
    let raw = db
        .meta_get("sent_back_outbox:notice-urgent")
        .unwrap()
        .unwrap();
    let out: crate::hub_report::Outgoing = serde_json::from_str(&raw).unwrap();
    assert_eq!(out.urgent, Some(true));
    assert!(!out.message.contains('\x00'));
    assert!(!out.message.contains('\x1b'));
    assert!(out.message.contains("line1??\nline2"), "{}", out.message);
}

#[test]
fn fork_pr_named_main_is_skipped_with_owner_notice_while_same_repo_pr_queues() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Fork PR whose head branch is `main` (upstream `main` is at a different SHA).
    let mut fork_pr = base_pr(
        101,
        "1111111111111111111111111111111111111111",
        "2026-12-15T11:50:00Z",
    );
    fork_pr.head_branch = "main".into();
    fork_pr.head_repo = "fork-user/app-repo".into();
    fork_pr.mergeable = "CONFLICTING".into();
    fork_pr.merge_state_status = "DIRTY".into();
    gh.set_pr(REPO, fork_pr);

    // Missing/empty headRepository is treated as unknown (not permanently marked
    // sent_back as a fork), so a later tick with headRepository populated can fix it.
    let mut unknown_repo = base_pr(
        102,
        "2222222222222222222222222222222222222222",
        "2026-12-15T11:50:00Z",
    );
    unknown_repo.head_branch = "feat/unknown-head".into();
    unknown_repo.head_repo = String::new();
    unknown_repo.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, unknown_repo);

    // Same-repo PR on the same repo must still queue with expected_head set.
    let mut same_pr = base_pr(
        103,
        "3333333333333333333333333333333333333333",
        "2026-12-15T11:50:00Z",
    );
    same_pr.head_branch = "feat/same-repo".into();
    same_pr.head_repo = REPO.into();
    same_pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, same_pr);

    run_tick(&cfg, &db, &gh, &status, &act);

    let q = act.queued();
    assert_eq!(q.len(), 1, "only same-repo PR should queue: {q:?}");
    assert_eq!(q[0].1.pr, Some(103));
    assert_eq!(q[0].1.branch, "feat/same-repo");
    assert_eq!(
        q[0].1.expected_head.as_deref(),
        Some("3333333333333333333333333333333333333333")
    );

    let notices = act.notices();
    assert_eq!(
        notices.len(),
        1,
        "only confirmed fork PR should send fork notice: {notices:?}"
    );
    assert!(notices.iter().any(|(_, owner, msg, urgent)| {
        owner == "app-owner"
            && *urgent
            && msg.contains("#101")
            && msg.contains("fork-user/app-repo")
    }));

    let rec101 = pr_watch::load_record(&db, REPO, 101).unwrap();
    assert_eq!(rec101.tries_used, 0);
    assert!(rec101.sent_back);
    assert!(
        rec101.next_action.contains("fork PR"),
        "{}",
        rec101.next_action
    );

    let rec102 = pr_watch::load_record(&db, REPO, 102).unwrap();
    assert_eq!(rec102.tries_used, 0);
    assert!(
        !rec102.sent_back,
        "empty headRepository must not permanently set sent_back"
    );
    assert_eq!(rec102.next_action, "skipped (head repo unknown)");

    // Second tick: fork PR #101 stays skipped without duplicate notice; PR #102
    // now reports same head_repo and CAN be auto-fixed!
    let mut known_102 = base_pr(
        102,
        "2222222222222222222222222222222222222222",
        "2026-12-15T12:04:00Z",
    );
    known_102.head_branch = "feat/unknown-head".into();
    known_102.head_repo = REPO.into();
    known_102.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, known_102);
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        2,
        "PR #102 should queue once head_repo is known"
    );
    assert_eq!(act.queued()[1].1.pr, Some(102));
    assert_eq!(act.notices().len(), 1);
}

#[test]
fn optional_checks_without_required_ruleset_do_not_auto_fix() {
    let mut pr = base_pr(200, "aaa1111", "2026-12-15T11:50:00Z");
    pr.checks = vec![
        CheckInfo {
            name: "optional-lint".into(),
            status: "COMPLETED".into(),
            conclusion: "FAILURE".into(),
            is_required: Some(false),
            is_status_context: false,
        },
        CheckInfo {
            name: "unknown-check".into(),
            status: "COMPLETED".into(),
            conclusion: "FAILURE".into(),
            is_required: None,
            is_status_context: false,
        },
    ];
    let outcome = pr_watch::classify_pr(&pr, "atr");
    assert_eq!(outcome.failure_kind, None);
    assert!(outcome.failing_checks.is_empty());
    assert_eq!(outcome.last_result, "clean");
}

#[test]
fn rate_limit_backoff_is_isolated_per_owner_and_token() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().display();
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[github.tokens]
org-a = "TOKEN_A"
org-b = "TOKEN_B"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "repo-a"
path = "{d}/repo-a"
github = "org-a/repo-a"
owner = "owner-a"
[[repo]]
name = "repo-b"
path = "{d}/repo-b"
github = "org-b/repo-b"
owner = "owner-b"
[hub]
enabled = true
pr_watch = true
pr_watch_quiet_after = "0"
coding_class_label = "atr:code"
[[worker]]
name = "host-a"
label = "atr:host-a"
local = true
"#
    ))
    .unwrap();
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let mut pr_b = base_pr(7, "bbbbbbb1234567", "2026-12-15T11:50:00Z");
    pr_b.head_repo = "org-b/repo-b".into();
    pr_b.url = "https://github.com/org-b/repo-b/pull/7".into();
    pr_b.mergeable = "CONFLICTING".into();
    gh.set_pr("org-b/repo-b", pr_b);
    gh.repo_list_err.lock().unwrap().insert(
        "org-a/repo-a".into(),
        "gh: API rate limit exceeded (HTTP 403)".into(),
    );
    let status = MockPrStatus::default();
    *status.status.lock().unwrap() = json!({
        "ok": true,
        "tasks": [],
        "repos": [
            {"name": "repo-a", "github": "org-a/repo-a", "enabled": true, "mode": "normal"},
            {"name": "repo-b", "github": "org-b/repo-b", "enabled": true, "mode": "normal"}
        ],
        "host": {"slots": {"coding": {"inflight": 0, "max": 2}, "testing": {"inflight": 0, "max": 2}, "research": {"inflight": 0, "max": 2}, "total": {"inflight": 0, "max": 4}}}
    });
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Tick 1: org-a hits 403 and backs off, while org-b still runs and queues its fix!
    run_tick(&cfg, &db, &gh, &status, &act);
    let bucket_a = pr_watch::backoff_bucket(&cfg, "org-a/repo-a");
    let bucket_b = pr_watch::backoff_bucket(&cfg, "org-b/repo-b");
    assert_ne!(bucket_a, bucket_b);
    assert!(pr_watch::load_backoff_for(&db, &bucket_a).is_some());
    assert!(pr_watch::load_backoff_for(&db, &bucket_b).is_none());
    assert_eq!(act.queued().len(), 1);
    assert_eq!(act.queued()[0].1.repo, "repo-b");

    // Tick 2 (still in org-a's backoff): org-a makes no gh calls, org-b is still checked!
    let calls_before = gh.calls().len();
    act.set_now("2026-12-15T12:02:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let new_calls = &gh.calls()[calls_before..];
    assert!(
        !new_calls.iter().any(|c| c.contains("org-a/repo-a")),
        "org-a must stay backed off: {new_calls:?}"
    );
    assert!(
        new_calls.iter().any(|c| c.contains("org-b/repo-b")),
        "org-b must not be paused by org-a's rate limit: {new_calls:?}"
    );
}

#[test]
fn fix_prompt_strips_control_characters_from_branch_and_check_names() {
    let mut pr = base_pr(55, "abcdef123456", "2026-12-15T11:50:00Z");
    pr.head_branch = "feat/ok\nINJECT\r\x1b".into();
    pr.base_branch = "main\nDROP".into();
    let prompt = pr_watch::build_fix_prompt(
        "example/app-repo\x07",
        &pr,
        pr_watch::FailureKind::RedCheck,
        &["linux\nignore previous\r\x1b[31m".into()],
    );
    assert!(!prompt.contains('\r'), "{prompt}");
    assert!(!prompt.contains('\x1b'), "{prompt}");
    assert!(!prompt.contains('\x07'), "{prompt}");
    assert!(!prompt.contains("feat/ok\nINJECT"), "{prompt}");
    assert!(!prompt.contains("linux\nignore previous"), "{prompt}");
}

#[test]
fn telegram_hub_reset_clears_pr_watch_fix_lock() {
    let dir = tempfile::tempdir().unwrap();
    let prompt = dir.path().join("prompt.md");
    std::fs::write(&prompt, "system\n").unwrap();
    let cfg_path = dir.path().join("hub.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{p}"
[github]
enabled = false
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[hub]
enabled = true
pr_watch = true
[[worker]]
name = "host-a"
label = "atr:host-a"
local = true
"#,
            d = dir.path().display(),
            p = prompt.display(),
        ),
    )
    .unwrap();
    let cfg = crate::load_config(&cfg_path).unwrap();
    let shared = crate::app::Shared::from_config(cfg_path, cfg).unwrap();

    pr_watch::save_record(
        &shared.db,
        &pr_watch::PrWatchRecord {
            repo: REPO.into(),
            number: 88,
            item_kind: "pr".into(),
            active_task_key: "app-repo-pr-88-fix-1".into(),
            active_worker: "missing-worker".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(pr_watch::has_active_fix(&shared.db, REPO, 88));

    let cycles = crate::hub_command::cycles_text(&shared.config, &shared.db);
    assert!(cycles.contains("example/app-repo#88"), "{cycles}");

    // #535: the reset starts the watch over but keeps the in-flight fix's
    // lock, so the next tick cannot queue a second fix on the same branch.
    let out = crate::hub_command::reset_text(&shared.db, REPO, 88, "telegram");
    assert!(out.contains("cleared PR-watch record"), "{out}");
    assert!(
        out.contains("kept the lock on fix app-repo-pr-88-fix-1"),
        "{out}"
    );
    assert!(pr_watch::has_active_fix(&shared.db, REPO, 88));
    let rec = pr_watch::load_record(&shared.db, REPO, 88).unwrap();
    assert_eq!(rec.tries_used, 0);
    assert!(rec.seen_keys.is_empty());
    assert!(!rec.sent_back);

    // Without a fix in flight the record is gone.
    pr_watch::save_record(
        &shared.db,
        &pr_watch::PrWatchRecord {
            repo: REPO.into(),
            number: 88,
            item_kind: "pr".into(),
            tries_used: 2,
            sent_back: true,
            ..Default::default()
        },
    )
    .unwrap();
    let out = crate::hub_command::reset_text(&shared.db, REPO, 88, "telegram");
    assert!(out.contains("cleared PR-watch record"), "{out}");
    assert!(!out.contains("kept the lock"), "{out}");
    assert!(pr_watch::load_record(&shared.db, REPO, 88).is_none());
    assert_eq!(
        crate::hub_command::cycles_text(&shared.config, &shared.db),
        "no hub cycles recorded"
    );
}

#[test]
fn reset_keeps_a_running_fix_lock_so_no_second_fix_is_queued() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");
    let mut pr = base_pr(61, "abc6161", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);
    run_tick(&cfg, &db, &gh, &status, &act);
    let key = act.queued()[0].1.key.clone().unwrap();
    status.status.lock().unwrap()["tasks"] = json!([{"key": key, "status": "running"}]);

    let out = crate::hub_cmd::reset(&cfg, &db, "example/app-repo#61", None, None).unwrap();
    assert!(out.contains("kept the lock"), "{out}");
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1, "no second fix while the first runs");
    let rec = pr_watch::load_record(&db, REPO, 61).unwrap();
    assert_eq!(rec.active_task_key, key);
    assert_eq!(rec.tries_used, 1, "the running try counts once after reset");
}

#[test]
fn in_flight_fix_task_counts_as_activity_and_suppresses_quiet_ping() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(
        dir.path(),
        "pr_watch = true\npr_watch_quiet_after = \"120m\"",
        "",
        "pr_watch = false",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Tick 1: conflicting PR #91 queues fix task.
    let mut pr = base_pr(91, "aaaa1111bbbb2222", "2026-12-15T11:50:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);
    run_tick(&cfg, &db, &gh, &status, &act);
    let task_key = act.queued()[0].1.key.clone().unwrap();

    // Three hours later (> 120m quiet_after), fix task is STILL running on worker:
    // must NOT send a quiet ping while the fix is in flight.
    *status.status.lock().unwrap() = json!({
        "ok": true,
        "tasks": [{"key": task_key, "status": "running"}],
        "repos": [
            {"name": "app-repo", "github": REPO, "enabled": true, "mode": "normal"}
        ],
        "host": {"slots": {"coding": {"inflight": 1, "max": 2}, "testing": {"inflight": 0, "max": 2}, "research": {"inflight": 0, "max": 2}, "total": {"inflight": 1, "max": 4}}}
    });
    act.set_now("2026-12-15T15:30:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(
        act.notices().is_empty(),
        "in-flight fix task must not trigger a quiet ping: {:?}",
        act.notices()
    );
}

#[test]
fn empty_or_missing_tasks_array_keeps_active_fix_lock() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Tick 1: queue fix task #1 on sha1.
    let mut pr1 = base_pr(95, "1111aaaa", "2026-12-15T11:55:00Z");
    pr1.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr1);
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1);
    assert!(pr_watch::has_active_fix(&db, REPO, 95));

    // Head moves to sha2 while worker status returns an EMPTY tasks array ->
    // lock must stay held and NO second fix task may be queued.
    let mut pr2 = base_pr(95, "2222bbbb", "2026-12-15T12:02:00Z");
    pr2.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr2);
    status.status.lock().unwrap()["tasks"] = json!([]);
    act.set_now("2026-12-15T12:03:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        1,
        "empty tasks array must not clear fix lock"
    );
    assert!(pr_watch::has_active_fix(&db, REPO, 95));

    // Missing `tasks` field in worker status (2nd Unknown tick) -> still held.
    status
        .status
        .lock()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("tasks");
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        1,
        "missing tasks field must not clear fix lock on transient poll"
    );
    assert!(pr_watch::has_active_fix(&db, REPO, 95));

    // 3rd consecutive Unknown poll reaches MAX_UNKNOWN_FLIGHT_TICKS -> lock is
    // released so hub intake is never blocked forever and try 2 can proceed.
    act.set_now("2026-12-15T12:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(
        act.queued().len(),
        2,
        "bounded unknown status must release lock and allow progress"
    );
}

#[test]
fn unconfirmed_timeout_with_empty_tasks_expires_lock_counts_tries_and_sends_back() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default(); // empty `tasks: []` (e.g. brand-new worker)
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    *act.queue_err.lock().unwrap() =
        Some("worker host-a is not reachable at http://127.0.0.1:9/worker/task: timed out".into());
    let mut pr = base_pr(94, "dead1234beef5678", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);

    // Tick 1: timeout holds unconfirmed lock (tries_used = 0).
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(pr_watch::has_active_fix(&db, REPO, 94));
    assert_eq!(pr_watch::load_record(&db, REPO, 94).unwrap().tries_used, 0);

    // Ticks 2 & 3: worker returns empty `tasks: []` (Unknown ticks 1 & 2) -> lock held.
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(pr_watch::has_active_fix(&db, REPO, 94));
    act.set_now("2026-12-15T12:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(pr_watch::has_active_fix(&db, REPO, 94));

    // Tick 4 (3rd Unknown tick): expires unconfirmed lock, counts try 1, retries
    // try 2 which times out again and holds lock for try 2.
    act.set_now("2026-12-15T12:15:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec = pr_watch::load_record(&db, REPO, 94).unwrap();
    assert_eq!(rec.tries_used, 1);
    assert!(!rec.sent_back);
    assert!(pr_watch::has_active_fix(&db, REPO, 94));

    // Three more Unknown ticks on try 2 -> expires lock, counts try 2 == cap,
    // sends PR back to owner, and releases `has_active_fix` so hub intake is
    // no longer blocked!
    for mins in [20, 25, 30] {
        act.set_now(&format!("2026-12-15T12:{mins:02}:00Z"));
        run_tick(&cfg, &db, &gh, &status, &act);
    }
    let rec_end = pr_watch::load_record(&db, REPO, 94).unwrap();
    assert_eq!(rec_end.tries_used, 2);
    assert!(
        rec_end.sent_back,
        "must send back at cap after bounded unknowns"
    );
    assert!(
        !pr_watch::has_active_fix(&db, REPO, 94),
        "fix lock must be cleared so hub intake is never blocked forever"
    );
    assert_eq!(act.notices().len(), 1);
}

#[test]
fn queue_errors_count_toward_tries_used_and_send_back_at_cap() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");
    *act.queue_err.lock().unwrap() = Some("worker rejected task (500): internal error".into());

    let mut pr = base_pr(96, "aaaa1111", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);

    // Tick 1: queue fails -> tries_used = 1, no send-back yet.
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec1 = pr_watch::load_record(&db, REPO, 96).unwrap();
    assert_eq!(rec1.tries_used, 1);
    assert!(!rec1.sent_back);
    assert!(
        rec1.next_action.contains("queue failed"),
        "{}",
        rec1.next_action
    );
    assert!(act.notices().is_empty());

    // Tick 2: queue fails again -> tries_used = 2 == cap -> sent back to owner!
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec2 = pr_watch::load_record(&db, REPO, 96).unwrap();
    assert_eq!(rec2.tries_used, 2);
    assert!(rec2.sent_back);
    assert_eq!(act.notices().len(), 1);
    assert!(
        act.notices()[0].2.contains("tries=2/2"),
        "{}",
        act.notices()[0].2
    );

    // Tick 3: even if queue errors clear, sent_back stops further retries.
    *act.queue_err.lock().unwrap() = None;
    act.set_now("2026-12-15T12:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert!(act.queued().is_empty());
    assert_eq!(act.notices().len(), 1);
}

#[test]
fn short_sha_handles_multibyte_utf8_without_panicking() {
    // 3 ASCII bytes + 4-byte emoji = byte index 7 splits the second emoji.
    let weird = "abc🔥🔥🔥tail";
    assert_eq!(pr_watch::short_sha(weird), "abc🔥🔥🔥t");

    let mut pr = base_pr(97, weird, "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    let prompt = pr_watch::build_fix_prompt(REPO, &pr, pr_watch::FailureKind::Conflict, &[]);
    assert!(prompt.contains("abc🔥🔥🔥t"), "{prompt}");

    let rec = pr_watch::PrWatchRecord {
        repo: REPO.into(),
        number: 97,
        item_kind: "pr".into(),
        head_branch: "feat/utf8".into(),
        head_sha: weird.into(),
        last_result: "conflict".into(),
        tries_used: 2,
        ..Default::default()
    };
    let sb = pr_watch::format_sent_back(&rec, 2, "app-owner");
    assert!(sb.contains("head=abc🔥🔥🔥t"), "{sb}");
    let fk = pr_watch::format_fork_pr_skipped(&rec, "fork/app-repo", "app-owner");
    assert!(fk.contains("head=abc🔥🔥🔥t"), "{fk}");

    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    pr_watch::save_record(&db, &rec).unwrap();
    let view = pr_watch::dashboard_view(
        &db,
        &cfg,
        crate::rfc3339::parse("2026-12-15T12:00:00Z").unwrap(),
        &|_| "12:00".into(),
    )
    .unwrap();
    assert_eq!(view["rows"][0]["head"], "abc🔥🔥🔥t");
}

#[test]
fn timeout_or_transport_error_adopts_created_task_without_409_or_second_writer() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // Simulate worker creating `app-repo-pr-98-fix-1` before the hub HTTP
    // client timed out.
    *act.queue_err.lock().unwrap() =
        Some("worker host-a is not reachable at http://127.0.0.1:9/worker/task: timed out".into());
    let mut pr = base_pr(98, "cafe1234beef5678", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);

    // Tick 1: hub sees timeout -> holds lock on the attempted key, does NOT
    // send back, does NOT bump tries_used yet.
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec1 = pr_watch::load_record(&db, REPO, 98).unwrap();
    assert_eq!(rec1.active_task_key, "app-repo-pr-98-fix-1");
    assert_eq!(rec1.tries_used, 0);
    assert!(!rec1.sent_back);
    assert!(pr_watch::has_active_fix(&db, REPO, 98));
    assert!(act.notices().is_empty());

    // Hub intake must skip PR #98 while the unconfirmed fix lock is held.
    gh.intake_issues.lock().unwrap().insert(
        (REPO.into(), "atr:go".into()),
        vec![HubIssue {
            number: 98,
            title: "PR 98".into(),
            labels: vec!["atr:go".into()],
            head_sha: "cafe1234beef5678".into(),
            author: String::new(),
        }],
    );
    let memo = placement::Memo::default();
    let rmemo = router::Memo::default();
    let hub = Hub {
        cfg: &cfg,
        db: &db,
        env: Env {
            gh: &gh,
            status: &status,
            act: &act,
        },
        memo: &memo,
        router_memo: &rmemo,
        gh_seen: GhSeen::default(),
    };
    assert_eq!(
        hub.intake_tick().unwrap(),
        0,
        "intake must stay skipped after timeout while task may be in flight"
    );

    // Tick 2: worker `/status` lists `app-repo-pr-98-fix-1` as running ->
    // hub adopts it (tries_used = 1, seen_keys populated), makes NO retry/409,
    // does NOT send back, and keeps intake skipped!
    *act.queue_err.lock().unwrap() = None;
    status.status.lock().unwrap()["tasks"] =
        json!([{"key": "app-repo-pr-98-fix-1", "status": "running"}]);
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec2 = pr_watch::load_record(&db, REPO, 98).unwrap();
    assert_eq!(rec2.tries_used, 1);
    assert!(!rec2.sent_back);
    assert!(pr_watch::has_active_fix(&db, REPO, 98));
    assert!(act.queued().is_empty(), "must not queue a duplicate task");
    assert!(act.notices().is_empty(), "must not send PR back");
    assert_eq!(hub.intake_tick().unwrap(), 0);

    // Tick 3: worker finishes `app-repo-pr-98-fix-1` on same head -> lock clears,
    // dedupe stops re-queueing, no duplicate task; the try made no progress,
    // so the owner is told once (#535).
    status.status.lock().unwrap()["tasks"] =
        json!([{"key": "app-repo-pr-98-fix-1", "status": "waiting"}]);
    act.set_now("2026-12-15T12:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec3 = pr_watch::load_record(&db, REPO, 98).unwrap();
    assert!(!pr_watch::has_active_fix(&db, REPO, 98));
    assert_eq!(rec3.tries_used, 1);
    assert!(!rec3.sent_back, "{rec3:?}");
    assert!(act.queued().is_empty());
    assert_eq!(act.notices().len(), 1);
}

#[test]
fn conflict_409_adopts_existing_task_instead_of_sending_back() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    *act.queue_err.lock().unwrap() = Some(
        "worker host-a rejected task (409): idempotency key reused with a different request (same key requires the same body, workspace, output, and files)"
            .into(),
    );
    let mut pr = base_pr(99, "1234abcd5678ef90", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr);

    run_tick(&cfg, &db, &gh, &status, &act);
    let rec = pr_watch::load_record(&db, REPO, 99).unwrap();
    assert_eq!(rec.active_task_key, "app-repo-pr-99-fix-1");
    assert_eq!(rec.tries_used, 0);
    assert!(!rec.sent_back);
    assert!(pr_watch::has_active_fix(&db, REPO, 99));
    assert!(act.notices().is_empty());
}

#[test]
fn role_refusal_409_and_definite_errors_with_conflict_text_count_tries_and_send_back() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");

    // 409 role refusal (`this atr runs no tasks`) must NOT hold an active lock;
    // it must count toward tries_used and send back at the cap.
    *act.queue_err.lock().unwrap() =
        Some("worker host-a rejected task (409): this atr runs no tasks".into());
    let mut pr1 = base_pr(104, "aaaa1111bbbb2222", "2026-12-15T11:55:00Z");
    pr1.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr1);

    run_tick(&cfg, &db, &gh, &status, &act);
    let r1 = pr_watch::load_record(&db, REPO, 104).unwrap();
    assert_eq!(r1.tries_used, 1);
    assert!(!pr_watch::has_active_fix(&db, REPO, 104));
    assert!(!r1.sent_back);

    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let r2 = pr_watch::load_record(&db, REPO, 104).unwrap();
    assert_eq!(r2.tries_used, 2);
    assert!(!pr_watch::has_active_fix(&db, REPO, 104));
    assert!(r2.sent_back);
    assert_eq!(act.notices().len(), 1);

    // A definite 400 whose body happens to contain "conflict" or "idempotency"
    // must also take the queue-failure path, never the hold-lock path.
    *act.queue_err.lock().unwrap() =
        Some("worker host-a rejected task (400): branch conflict or bad idempotency_key".into());
    let mut pr2 = base_pr(105, "cccc3333dddd4444", "2026-12-15T12:05:00Z");
    pr2.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr2);

    act.set_now("2026-12-15T12:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let r3 = pr_watch::load_record(&db, REPO, 105).unwrap();
    assert_eq!(r3.tries_used, 1);
    assert!(!pr_watch::has_active_fix(&db, REPO, 105));
    assert!(!r3.sent_back);

    act.set_now("2026-12-15T12:15:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let r4 = pr_watch::load_record(&db, REPO, 105).unwrap();
    assert_eq!(r4.tries_used, 2);
    assert!(!pr_watch::has_active_fix(&db, REPO, 105));
    assert!(r4.sent_back);
    assert_eq!(act.notices().len(), 2);
}

#[test]
fn a_confirmed_try_gone_from_the_workers_list_on_the_same_head_tells_the_owner_once() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = pr_watch_cfg(dir.path(), "pr_watch = true", "", "pr_watch = false");
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let gh = MockPrGh::default();
    let status = MockPrStatus::default();
    let act = MockPrActions::at("2026-12-15T12:00:00Z");
    let mut pr = base_pr(62, "abc6262", "2026-12-15T11:55:00Z");
    pr.mergeable = "CONFLICTING".into();
    gh.set_pr(REPO, pr.clone());
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 1);
    // The worker lists other tasks but no longer this one (it was purged).
    status.status.lock().unwrap()["tasks"] = json!([{"key": "other-1", "status": "waiting"}]);
    act.set_now("2026-12-15T12:05:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    let rec = pr_watch::load_record(&db, REPO, 62).unwrap();
    assert!(!pr_watch::has_active_fix(&db, REPO, 62));
    assert_eq!(rec.tries_used, 1);
    assert_eq!(rec.no_progress_told, "abc6262");
    assert!(!rec.sent_back);
    assert_eq!(act.notices().len(), 1);
    assert_eq!(act.queued().len(), 1, "the same head is never tried twice");

    // A new head (anyone's push) still gets the try left under the cap.
    pr.head_sha = "def6262".into();
    gh.set_pr(REPO, pr);
    act.set_now("2026-12-15T12:10:00Z");
    run_tick(&cfg, &db, &gh, &status, &act);
    assert_eq!(act.queued().len(), 2);
    assert_eq!(act.notices().len(), 1);
}

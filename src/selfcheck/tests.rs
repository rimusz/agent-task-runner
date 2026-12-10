use super::*;
use crate::db::HubLane;
use serde_json::json;
use std::process::Command;
use std::sync::Mutex;

#[derive(Default)]
struct Mock {
    down: Vec<String>,
    listener: Option<bool>,
    resume_ok: bool,
    resumed: Mutex<Vec<String>>,
    telegrams: Mutex<Vec<String>>,
    wakes: Mutex<Vec<(String, String)>>,
}

impl Io for Mock {
    fn worker_status(&self, w: &WorkerEntry) -> Result<Value> {
        if self.down.contains(&w.name) {
            anyhow::bail!("connection refused");
        }
        Ok(json!({"tasks": []}))
    }
    fn listener_up(&self, _cfg: &Config) -> Option<bool> {
        self.listener
    }
    fn retry_stall(&self, key: &str) -> Result<bool> {
        self.resumed.lock().unwrap().push(key.into());
        Ok(self.resume_ok)
    }
    fn telegram(&self, body: &str) {
        self.telegrams.lock().unwrap().push(body.into());
    }
    fn wake(&self, agent: &str, message: &str) -> Result<()> {
        self.wakes
            .lock()
            .unwrap()
            .push((agent.into(), message.into()));
        Ok(())
    }
}

impl Mock {
    fn telegrams(&self) -> Vec<String> {
        self.telegrams.lock().unwrap().clone()
    }
}

/// `selfcheck` / `extra` are TOML lines appended to `[selfcheck]` and the
/// end of the file. Thresholds default to `0s` so nothing waits.
fn harness(selfcheck: &str, extra: &str) -> (tempfile::TempDir, Arc<Shared>, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let defaults: String = ["stall_after", "held_after", "assign_after", "slot_idle"]
        .iter()
        .filter(|k| !selfcheck.contains(*k))
        .map(|k| format!("{k} = \"0s\"\n"))
        .collect();
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{root}/s.db"
worktree_root = "{root}/work"
repo_path = "{root}/repo"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[selfheal]
enabled = false
[selfcheck]
{defaults}{selfcheck}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
heartbeat_timeout = "0s"
{extra}
"#,
        root = dir.path().display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = Config::from_raw(raw).unwrap();
    let shared = Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    (dir, shared, cfg)
}

const HUB: &str = r#"
[notify.tincan]
enabled = true
[hub]
enabled = true
intake_labels = ["atr:go"]
notify_agent = "ops"
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
"#;

fn find<'a>(s: &'a Sweep, check: &str) -> Vec<&'a Finding> {
    s.findings.iter().filter(|f| f.check == check).collect()
}

struct Child(std::process::Child);
impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn live_running(shared: &Shared, key: &str) -> Child {
    let child = Child(Command::new("sleep").arg("60").spawn().unwrap());
    shared.db.upsert_task(key, "/repo", None).unwrap();
    shared.db.set_status(key, "running").unwrap();
    let run = shared.db.start_run(key, "claude", "").unwrap();
    shared.db.set_run_pid(run, child.0.id()).unwrap();
    child
}

#[test]
fn stall_is_resumed_once_then_alerts_once() {
    let (_d, shared, cfg) = harness("", "");
    let _child = live_running(&shared, "t-stall");
    let io = Mock {
        resume_ok: true,
        ..Mock::default()
    };
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "stall");
    assert_eq!(f.len(), 1, "{s:?}");
    assert_eq!(f[0].outcome, "fixed");
    assert_eq!(*io.resumed.lock().unwrap(), vec!["t-stall".to_string()]);
    assert!(io.telegrams().is_empty(), "a fix does not alert");

    // Still stalled on the next sweep: no second resume, one alert.
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "stall");
    assert_eq!(f[0].outcome, "alert");
    assert!(
        f[0].detail.contains("already resumed once"),
        "{}",
        f[0].detail
    );
    assert_eq!(io.resumed.lock().unwrap().len(), 1);
    assert_eq!(io.telegrams().len(), 1);
    assert!(io.telegrams()[0].contains("t-stall"));

    // Deduped while it persists.
    let s = sweep(&shared, &cfg, &io);
    assert_eq!(s.alerted, 0);
    assert_eq!(io.telegrams().len(), 1);
}

#[test]
fn stall_not_flagged_before_threshold_or_for_dead_pid() {
    let (_d, shared, cfg) = harness(r#"stall_after = "1h""#, "");
    let _child = live_running(&shared, "t-fresh");
    let io = Mock::default();
    assert!(find(&sweep(&shared, &cfg, &io), "stall").is_empty());

    let (_d, shared, cfg) = harness("", "");
    shared.db.upsert_task("t-dead", "/repo", None).unwrap();
    shared.db.set_status("t-dead", "running").unwrap();
    let run = shared.db.start_run("t-dead", "claude", "").unwrap();
    shared.db.set_run_pid(run, 1_999_999_981).unwrap();
    assert!(
        find(&sweep(&shared, &cfg, &io), "stall").is_empty(),
        "dead pid is the selfheal reaper's job"
    );
}

#[test]
fn stall_with_fix_off_or_no_resume_alerts() {
    let (_d, shared, cfg) = harness("fix = false", "");
    let _child = live_running(&shared, "t-a");
    let io = Mock {
        resume_ok: true,
        ..Mock::default()
    };
    let s = sweep(&shared, &cfg, &io);
    assert_eq!(find(&s, "stall")[0].outcome, "alert");
    assert!(io.resumed.lock().unwrap().is_empty());

    let (_d, shared, cfg) = harness("", "");
    let _child = live_running(&shared, "t-b");
    let io = Mock::default();
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "stall");
    assert_eq!(f[0].outcome, "alert");
    assert!(f[0].detail.contains("cannot resume"), "{}", f[0].detail);
}

#[test]
fn held_task_is_released_when_its_dependency_recovered() {
    let (_d, shared, cfg) = harness("", "");
    let db = &shared.db;
    db.upsert_task("dep", "/repo", None).unwrap();
    db.set_status("dep", "failed").unwrap();
    db.upsert_task("child", "/repo", None).unwrap();
    db.set_task_deps("child", "dep").unwrap();
    db.set_status("child", "held").unwrap();
    db.set_hold("child", "after dep failed", true).unwrap();
    let io = Mock::default();

    // Dependency still failed: stays held, nothing reported.
    let s = sweep(&shared, &cfg, &io);
    assert!(find(&s, "held").is_empty());
    assert_eq!(db.get_task("child").unwrap().unwrap().status, "held");

    // Dependency done (e.g. retried outside `atr retry`): released.
    db.set_status("dep", "done").unwrap();
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "held");
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].outcome, "fixed");
    let t = db.get_task("child").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(t.hold_reason.is_empty());
}

#[test]
fn held_without_fix_alerts_and_human_hold_is_ignored() {
    let (_d, shared, cfg) = harness("fix = false", "");
    let db = &shared.db;
    db.upsert_task("dep", "/repo", None).unwrap();
    db.set_status("dep", "done").unwrap();
    db.upsert_task("child", "/repo", None).unwrap();
    db.set_task_deps("child", "dep").unwrap();
    db.set_status("child", "held").unwrap();
    db.set_hold("child", "after dep failed", true).unwrap();
    db.upsert_task("other", "/repo", None).unwrap();
    db.set_status("other", "held").unwrap();
    db.set_hold("other", "needs a person", true).unwrap();
    let s = sweep(&shared, &cfg, &Mock::default());
    let f = find(&s, "held");
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].subject, "child");
    assert_eq!(f[0].outcome, "alert");
    assert_eq!(db.get_task("child").unwrap().unwrap().status, "held");
}

#[test]
fn provider_cooldown_alerts_once_per_episode() {
    let (_d, shared, cfg) = harness("", "");
    let io = Mock::default();
    assert!(find(&sweep(&shared, &cfg, &io), "provider").is_empty());
    let future = crate::db::cooldown_rfc3339(Duration::from_secs(3600));
    shared.db.set_cooldown("claude", &future).unwrap();
    let s = sweep(&shared, &cfg, &io);
    assert_eq!(find(&s, "provider")[0].detail, "in cooldown (limited)");
    sweep(&shared, &cfg, &io);
    assert_eq!(io.telegrams().len(), 1, "deduped");
    // Recovers, then fails again: a new episode alerts again.
    let past = crate::db::cooldown_rfc3339(Duration::ZERO);
    shared.db.set_cooldown("claude", &past).unwrap();
    assert!(find(&sweep(&shared, &cfg, &io), "provider").is_empty());
    shared.db.set_cooldown("claude", &future).unwrap();
    sweep(&shared, &cfg, &io);
    assert_eq!(io.telegrams().len(), 2);
}

#[test]
fn alert_off_records_but_sends_nothing() {
    let (_d, shared, cfg) = harness("alert = false", "");
    let future = crate::db::cooldown_rfc3339(Duration::from_secs(3600));
    shared.db.set_cooldown("claude", &future).unwrap();
    let io = Mock::default();
    let s = sweep(&shared, &cfg, &io);
    assert_eq!(find(&s, "provider").len(), 1);
    assert_eq!(s.alerted, 0);
    assert!(io.telegrams().is_empty());
}

#[test]
fn missing_worker_heartbeat_alerts_and_wakes_hub_agent() {
    let (_d, shared, cfg) = harness("", HUB);
    let io = Mock {
        down: vec!["m1".into(), "mhost".into()],
        ..Mock::default()
    };
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "worker");
    assert_eq!(f.len(), 1, "local worker is this process: {f:?}");
    assert_eq!(f[0].subject, "m1");
    assert_eq!(io.telegrams().len(), 1);
    let wakes = io.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, "ops");
    assert!(wakes[0].1.contains("m1"), "{}", wakes[0].1);

    // Hub off: no worker check at all.
    let (_d, shared, cfg) = harness("", "");
    assert!(find(&sweep(&shared, &cfg, &io), "worker").is_empty());
}

fn lane(worker: &str, tries: i64) -> HubLane {
    HubLane {
        repo: "o/r".into(),
        issue: 7,
        lane: String::new(),
        intake: "atr:go".into(),
        kind: "coding".into(),
        worker: worker.into(),
        label: format!("atr:{worker}"),
        state: "assigned".into(),
        tries,
        ..HubLane::default()
    }
}

#[test]
fn stale_remote_assignment_is_reassigned_once() {
    let (_d, shared, cfg) = harness("", HUB);
    shared
        .db
        .hub_replace_issue("o/r", 7, &[lane("m1", 0)])
        .unwrap();
    let io = Mock::default();
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "assignment");
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].outcome, "fixed");
    let l = &shared.db.hub_lanes_for("o/r", 7).unwrap()[0];
    assert_eq!(l.detail, HUB_REASSIGN_MARK);
    assert_eq!(l.tries, 0);
    // Already marked: the hub owns it now, nothing more to do.
    assert!(find(&sweep(&shared, &cfg, &io), "assignment").is_empty());

    // Already moved once: alert, with the repo's notify agent woken.
    shared
        .db
        .hub_replace_issue("o/r", 7, &[lane("m1", 1)])
        .unwrap();
    let s = sweep(&shared, &cfg, &io);
    let f = find(&s, "assignment");
    assert_eq!(f[0].outcome, "alert");
    assert!(f[0].detail.contains("already moved once"));
    assert_eq!(f[0].repo, "o/r");
    assert_eq!(io.wakes.lock().unwrap().len(), 1);
}

#[test]
fn local_or_fresh_assignment_is_not_reassigned() {
    let (_d, shared, cfg) = harness("", HUB);
    shared
        .db
        .hub_replace_issue("o/r", 7, &[lane("mhost", 0)])
        .unwrap();
    let s = sweep(&shared, &cfg, &Mock::default());
    assert_eq!(find(&s, "assignment")[0].outcome, "alert");
    assert!(shared.db.hub_lanes_for("o/r", 7).unwrap()[0]
        .detail
        .is_empty());

    let (_d, shared, cfg) = harness(r#"assign_after = "1h""#, HUB);
    shared
        .db
        .hub_replace_issue("o/r", 7, &[lane("m1", 0)])
        .unwrap();
    assert!(find(&sweep(&shared, &cfg, &Mock::default()), "assignment").is_empty());
}

fn git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(st.status.success(), "git {args:?}: {st:?}");
}

/// A repo plus a pool-slot worktree at `<root>/repo/.atr/wt/claude-0`.
fn slot(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let wt = repo.join(".atr").join("wt").join("claude-0");
    git(
        &repo,
        &["worktree", "add", "-q", "-b", "atr/t", wt.to_str().unwrap()],
    );
    (repo, wt)
}

#[test]
fn dirty_idle_slot_is_saved_and_cleaned() {
    let (d, shared, cfg) = harness("", "");
    let (repo, wt) = slot(d.path());
    std::fs::write(wt.join("a.txt"), "edited\n").unwrap();
    std::fs::write(wt.join("new.txt"), "new\n").unwrap();
    let db = &shared.db;
    db.upsert_task("t-slot", "/repo", None).unwrap();
    db.set_worktree("t-slot", wt.to_str().unwrap()).unwrap();
    db.set_status("t-slot", "failed").unwrap();
    let s = sweep(&shared, &cfg, &Mock::default());
    let f = find(&s, "slot");
    assert_eq!(f.len(), 1, "{s:?}");
    assert_eq!(f[0].outcome, "fixed");
    assert!(
        f[0].detail.contains("refs/atr/leftover/"),
        "{}",
        f[0].detail
    );
    assert!(!crate::worktree::is_dirty(&wt));
    assert!(!wt.join("new.txt").exists());
    let refs = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", "refs/atr/leftover/"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(!refs.stdout.is_empty());
    // Clean now: nothing on the next sweep.
    assert!(find(&sweep(&shared, &cfg, &Mock::default()), "slot").is_empty());
}

#[test]
fn slot_with_an_idle_or_live_owner_is_left_alone() {
    let (d, shared, cfg) = harness("", "");
    let (_repo, wt) = slot(d.path());
    std::fs::write(wt.join("new.txt"), "new\n").unwrap();
    let db = &shared.db;
    for (k, st) in [("old", "done"), ("next", "waiting")] {
        db.upsert_task(k, "/repo", None).unwrap();
        db.set_worktree(k, wt.to_str().unwrap()).unwrap();
        db.set_status(k, st).unwrap();
    }
    assert!(find(&sweep(&shared, &cfg, &Mock::default()), "slot").is_empty());
    assert!(wt.join("new.txt").exists());

    let (d, shared, cfg) = harness(r#"slot_idle = "1h""#, "");
    let (_repo, wt) = slot(d.path());
    std::fs::write(wt.join("new.txt"), "new\n").unwrap();
    shared.db.upsert_task("old", "/repo", None).unwrap();
    shared.db.set_worktree("old", wt.to_str().unwrap()).unwrap();
    shared.db.set_status("old", "done").unwrap();
    assert!(find(&sweep(&shared, &cfg, &Mock::default()), "slot").is_empty());
}

#[test]
fn listener_down_alerts() {
    let (_d, shared, cfg) = harness("", "");
    let io = Mock {
        listener: Some(false),
        ..Mock::default()
    };
    let s = sweep(&shared, &cfg, &io);
    assert_eq!(find(&s, "listener").len(), 1);
    assert_eq!(io.telegrams().len(), 1);
    let io = Mock {
        listener: Some(true),
        ..Mock::default()
    };
    assert!(find(&sweep(&shared, &cfg, &io), "listener").is_empty());
}

#[test]
fn probe_listen_sees_a_bound_port() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    assert_eq!(probe_listen(&format!("127.0.0.1:{port}")), Some(true));
    assert_eq!(probe_listen(&format!("0.0.0.0:{port}")), Some(true));
    drop(l);
    assert_eq!(probe_listen("127.0.0.1:0"), None);
    assert_eq!(probe_listen("not an address"), None);
}

#[test]
fn live_report_shows_last_sweep_and_staleness() {
    let (_d, shared, cfg) = harness("", "");
    let r = live_report(&cfg, &shared.db);
    assert_eq!(r.checks[0].status, Status::Warn, "no sweep yet");

    shared.db.upsert_task("dep", "/repo", None).unwrap();
    shared.db.set_status("dep", "done").unwrap();
    shared.db.upsert_task("child", "/repo", None).unwrap();
    shared.db.set_task_deps("child", "dep").unwrap();
    shared.db.set_status("child", "held").unwrap();
    shared
        .db
        .set_hold("child", "after dep failed", true)
        .unwrap();
    sweep(&shared, &cfg, &Mock::default());
    let r = live_report(&cfg, &shared.db);
    assert_eq!(r.checks[0].status, Status::Ok, "{}", r.format());
    assert!(r.ok());
    let held = r
        .checks
        .iter()
        .find(|c| c.name == "self-check held")
        .unwrap();
    assert!(held.detail.contains("child [fixed]"), "{}", held.detail);
    assert_eq!(
        r.checks.len(),
        1 + CHECKS.len() - 1,
        "sweep line + one per check (listener probe skipped on port 0)"
    );

    let mut s = last_sweep(&shared.db).unwrap();
    s.at = "2020-01-01T00:00:00Z".into();
    shared
        .db
        .meta_set(LAST_META, &serde_json::to_string(&s).unwrap())
        .unwrap();
    let r = live_report(&cfg, &shared.db);
    assert_eq!(r.checks[0].status, Status::Fail);
    assert!(r.checks[0].detail.starts_with("stale"));
    assert!(!r.ok());
}

#[test]
fn defaults_match_the_issue() {
    let c = crate::config::SelfcheckConfig::default();
    assert!(c.enabled && c.fix && c.alert);
    assert_eq!(c.interval, Duration::from_secs(600));
    let raw: crate::config::RawConfig =
        toml::from_str("[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n")
            .unwrap();
    let parsed = Config::from_raw(raw).unwrap();
    assert_eq!(parsed.selfcheck.interval, Duration::from_secs(600));
    assert_eq!(parsed.selfcheck.stall_after, Duration::from_secs(1800));
}

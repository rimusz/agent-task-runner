//! The hub's watch on worker tasks (#513): a hub-only service (no task rows
//! of its own) with its bot on and `[telegram.watch]` in its config, reports
//! from worker `w1` (no watch config) through the real intake, `w1`'s
//! `/status` rows in the hub's read cache, a real worker on loopback that
//! takes `POST /worker/chat` with the hub's key (its own chat code and
//! Confirm), and the stateful fake `gh`.

use super::*;
use crate::app::Role;
use crate::db::Db;
use crate::hub_report::{receive_keyed, Report};
use std::sync::Arc;

const TOKEN_ENV: &str = "ATR_TEST_HUB_WATCH_TG_TOKEN";
const KEY: &str = "hub-watch-test-key-0123456789";
const PR: &str = "https://github.com/example/app-repo/pull/5";

struct Hub {
    dir: tempfile::TempDir,
    shared: Arc<Shared>,
    /// Worker `w1` (role worker, its bot off), serving its HTTP routes.
    worker: Arc<Shared>,
    _worker_dir: tempfile::TempDir,
}

impl Hub {
    fn cfg(&self) -> Config {
        self.shared.config.snapshot()
    }
    fn tick(&self) {
        tick(&self.shared, &self.cfg());
    }
    /// A report with the hub's key, as a worker with `[hub_report]
    /// command_token_file` sends it.
    fn report(&self, r: Report) -> Value {
        self.report_keyed(r, true)
    }
    fn report_keyed(&self, r: Report, keyed: bool) -> Value {
        let reply = receive_keyed(&self.shared, r, keyed);
        assert_eq!(reply.code, 200, "{}", reply.body);
        reply.body
    }
    /// `w1`'s `/status` as the hub last read it.
    fn status(&self, tasks: Value) {
        self.shared
            .fleet
            .hub_view
            .note("w1", Ok(&json!({ "tasks": tasks })), Timestamp::now());
    }
    fn outbox(&self) -> Vec<(String, String)> {
        self.shared.db.meta_with_prefix("chat_outbox:").unwrap()
    }
    fn gh(&self, args: &[&str]) {
        let st = std::process::Command::new(self.dir.path().join("gh"))
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "{args:?}");
    }
}

/// Serve `router` on a loopback port from a background runtime.
fn serve(router: axum::Router) -> String {
    let std_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_l.set_nonblocking(true).unwrap();
    let addr = std_l.local_addr().unwrap();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_l).unwrap();
                axum::serve(l, router).await.ok();
            });
    });
    format!("http://{addr}")
}

/// Worker `w1`: its bot off, the hub's key, allowed chat 42 (the watch
/// chat), served on loopback. Returns it, its dir and its base URL.
fn real_worker() -> (Arc<Shared>, tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().display().to_string();
    std::fs::write(dir.path().join("key"), format!("{KEY}\n")).unwrap();
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
display_timezone = "UTC"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[telegram]
enabled = false
bot_token_env = "ATR_TEST_HUB_WATCH_WORKER_TG"
allowed_chat_ids = [42]
daily_summary = ""
[slack]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:1"
worker = "w1"
command_token_file = "{d}/key"
"#
    ))
    .unwrap();
    let worker = Shared::from_config(dir.path().join("config.toml"), cfg).unwrap();
    worker.serve.role.set(Role::Worker).unwrap();
    let url = serve(crate::http::router(worker.clone()));
    (worker, dir, url)
}

/// A failed task on the worker (one failed run).
fn worker_failed(db: &Db, key: &str) {
    db.upsert_task(key, "/repo", None).unwrap();
    let run = db.start_run(key, "claude", "m").unwrap();
    db.finish_run(run, "failed", Some(1)).unwrap();
    db.set_status(key, "failed").unwrap();
}

fn worker_status(db: &Db, key: &str) -> String {
    db.get_task(key).unwrap().unwrap().status
}

/// A hub-only service: role hub, its bot on, `[telegram.watch] enabled =
/// on` with `watch` lines, worker `w1` at the fake worker, and the fake gh.
fn hub_with(on: bool, watch: &str) -> Hub {
    std::env::set_var(TOKEN_ENV, "tok-hub-watch");
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().display().to_string();
    let gh = dir.path().join("gh");
    crate::test_exec::write_exec(&gh, include_str!("../../../tests/fixtures/fake-gh-hub.sh"));
    std::fs::write(dir.path().join("key"), format!("{KEY}\n")).unwrap();
    let (worker, worker_dir, worker_url) = real_worker();
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
display_timezone = "UTC"
[host]
enabled = false
[github]
cli = "{d}/gh"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[telegram]
enabled = true
bot_token_env = "{TOKEN_ENV}"
api_base = "http://127.0.0.1:9"
allowed_chat_ids = [42]
daily_summary = ""
[telegram.watch]
enabled = {on}
stuck_after = "30m"
{watch}
[slack]
enabled = false
[hub]
enabled = true
command_token_file = "{d}/key"
[[worker]]
name = "w1"
status_url = "{worker_url}/status"
"#
    ))
    .unwrap();
    let shared = Shared::from_config(dir.path().join("config.toml"), cfg).unwrap();
    shared.serve.role.set(Role::Hub).unwrap();
    crate::telegram::watch::take_sent_for_test();
    Hub {
        dir,
        shared,
        worker,
        _worker_dir: worker_dir,
    }
}

fn hub() -> Hub {
    hub_with(true, "")
}

/// What the hub's watch sent about `w1`'s tasks since the last call.
fn sent() -> Vec<(String, String, Option<Value>)> {
    crate::telegram::watch::take_sent_for_test()
        .into_iter()
        .filter(|(_, text, _)| text.contains("w1/"))
        .collect()
}

fn ago(secs: i64) -> String {
    crate::rfc3339::secs(
        Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_secs(secs))
            .unwrap(),
    )
}

fn report(events: Vec<TaskEvent>, alerts: Vec<ChatAlert>, watch: bool) -> Report {
    Report {
        worker: "w1".into(),
        version: "0.1.0".into(),
        interval_secs: 30,
        heartbeat: Beat {
            watch,
            ..Beat::default()
        },
        events,
        alerts,
        ..Report::default()
    }
}

fn event(kind: &str, task: &str, status: &str, at: &str) -> TaskEvent {
    TaskEvent {
        kind: kind.into(),
        task: task.into(),
        status: status.into(),
        repo: "app".into(),
        at: at.into(),
        ..TaskEvent::default()
    }
}

fn fail(task: &str, error: &str) -> TaskEvent {
    TaskEvent {
        error: error.into(),
        outcome: "failed".into(),
        ..event("fail", task, "failed", &ago(1))
    }
}

fn card(task: &str, event: &str, text: &str) -> ChatAlert {
    ChatAlert {
        id: format!("{task}|{}|{event}", ago(1)),
        task: task.into(),
        event: event.into(),
        text: text.into(),
        ..ChatAlert::default()
    }
}

fn buttons(markup: &Option<Value>) -> Vec<String> {
    markup
        .as_ref()
        .map(|m| {
            m["inline_keyboard"][0]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["callback_data"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn lock() -> std::sync::MutexGuard<'static, ()> {
    crate::telegram::watch::TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[test]
fn a_worker_fail_report_is_one_incident_on_a_hub_only_service() {
    let _g = lock();
    let h = hub();
    assert!(
        h.shared.db.list_tasks().unwrap().is_empty(),
        "no local tasks"
    );
    h.report(report(
        vec![fail("app-1", "assertion failed: left == right")],
        vec![],
        false,
    ));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "tg:42");
    assert!(got[0].1.contains("w1/app-1 failed"), "{}", got[0].1);
    assert!(got[0].1.contains("the task itself"), "{}", got[0].1);
    assert!(got[0].1.contains("assertion failed"), "{}", got[0].1);
    // The buttons are kept for w1: a tap goes to the worker as its own.
    let b = buttons(&got[0].2);
    assert_eq!(b.len(), 4, "{b:?}");
    let back: Vec<String> = b
        .iter()
        .map(|d| {
            let (w, data) = crate::hub_chat::kept_callback(&h.shared.db, d).unwrap();
            assert_eq!(w, "w1");
            data
        })
        .collect();
    assert_eq!(back, ["rt:app-1", "sp:app-1", "cn:app-1", "dl:app-1"]);
    // Told once: another pass, or the report sent again, says nothing.
    h.tick();
    h.report(report(
        vec![fail("app-1", "assertion failed")],
        vec![],
        false,
    ));
    h.tick();
    assert!(sent().is_empty());
}

#[test]
fn the_report_and_the_workers_card_are_one_incident_and_replace_the_card() {
    let _g = lock();
    let h = hub();
    let c = card("app-2", "failed", "❌ app-2: Failed\nbuild broke");
    let limit = card(
        "app-3",
        "fallback",
        "↪️ app-3: Switching provider\nWhy: limit; models exhausted",
    );
    // A key with "limit" in it, failing over on an outage: not a limit.
    let outage = card(
        "rate-limit-fix",
        "fallback",
        "↪️ rate-limit-fix: Switching provider\nWhy: unavailable",
    );
    let other = card("app-4", "finished", "✅ app-4: Finished");
    let reply = h.report(report(
        vec![fail("app-2", "error: build broke")],
        vec![c.clone(), limit.clone(), other.clone(), outage.clone()],
        false,
    ));
    let stored: Vec<&str> = reply["alerts_stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for a in [&c, &limit, &other, &outage] {
        assert!(stored.contains(&a.id.as_str()), "{reply}");
    }
    // Only the cards watch does not speak for go to the outbox.
    let outbox = h.outbox();
    assert_eq!(outbox.len(), 2, "{outbox:?}");
    assert!(outbox.iter().any(|o| o.1.contains("app-4")));
    assert!(outbox.iter().any(|o| o.1.contains("rate-limit-fix")));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got
        .iter()
        .any(|m| m.1.contains("w1/app-2 failed") && m.1.contains("error: build broke")));
    assert!(got
        .iter()
        .any(|m| m.1.contains("w1/app-3 hit a usage limit")));
}

#[test]
fn a_worker_task_running_past_stuck_after_is_one_incident() {
    let _g = lock();
    let h = hub();
    // From report times: started two hours ago, nothing since.
    h.report(report(
        vec![event("start", "app-5", "running", &ago(7200))],
        vec![],
        false,
    ));
    // Started as long ago but finished: nothing.
    h.report(report(
        vec![event("start", "app-6", "running", &ago(7200))],
        vec![],
        false,
    ));
    h.report(report(
        vec![event("finish", "app-6", "waiting", &ago(60))],
        vec![],
        false,
    ));
    // Started a minute ago: not stuck yet.
    h.report(report(
        vec![event("start", "app-7", "running", &ago(60))],
        vec![],
        false,
    ));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-5 looks stuck"), "{}", got[0].1);
    h.tick();
    assert!(sent().is_empty(), "once per stuck stretch");

    // From `/status` rows: the latest run's start wins; a row that says the
    // task moved on clears its report time.
    let h = hub();
    h.report(report(
        vec![event("start", "app-8", "running", &ago(7200))],
        vec![],
        false,
    ));
    // Claimed again a minute ago; `run_started_at` is still the old run's.
    h.report(report(
        vec![event("start", "app-29", "running", &ago(60))],
        vec![],
        false,
    ));
    h.status(json!([
        {"key": "app-8", "status": "waiting", "updated": ago(30)},
        {"key": "app-9", "status": "running", "run_started_at": ago(5400), "updated": ago(10)},
        {"key": "app-10", "status": "running", "run_started_at": ago(120), "updated": ago(7200)},
        {"key": "app-11", "status": "running", "run_started_at": ago(7200), "shadow": true},
        {"key": "app-12", "status": "queued", "updated": ago(3600)},
        {"key": "app-29", "status": "running", "run_started_at": ago(7200), "updated": ago(30)},
    ]));
    h.tick();
    let mut got: Vec<String> = sent().into_iter().map(|m| m.1).collect();
    got.sort();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].contains("w1/app-12 looks stuck"), "{got:?}");
    assert!(got[1].contains("w1/app-9 looks stuck"), "{got:?}");
    assert!(h
        .shared
        .db
        .meta_get(&format!("{SINCE}w1/app-8"))
        .unwrap()
        .is_none());
}

#[test]
fn a_finished_worker_task_whose_pr_is_green_is_one_ready_line() {
    let _g = lock();
    let h = hub_with(true, "pr_check_interval = \"1s\"");
    h.gh(&["seed", "example/app-repo", "5", "bot:x"]);
    h.gh(&["head", "example/app-repo", "5", "abc1234def"]);
    h.gh(&[
        "pr-meta",
        "example/app-repo",
        "5",
        "checks",
        r#"[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"},{"__typename":"StatusContext","context":"atr/review-cli","state":"SUCCESS"}]"#,
    ]);
    h.status(json!([{"key": "app-13", "status": "waiting", "pr_url": PR}]));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0]
            .1
            .contains(&format!("w1/app-13 is ready to merge: {PR}")),
        "{}",
        got[0].1
    );
    assert!(got[0].1.contains("head abc1234"), "{}", got[0].1);
    // The same head again: nothing.
    let _ = h.shared.db.meta_delete(PR_CHECK_AT);
    h.tick();
    assert!(sent().is_empty());
    // A red check: not ready.
    let h = hub_with(true, "pr_check_interval = \"1s\"");
    h.gh(&["seed", "example/app-repo", "5", "bot:x"]);
    h.gh(&["head", "example/app-repo", "5", "abc1234def"]);
    h.gh(&[
        "pr-meta",
        "example/app-repo",
        "5",
        "checks",
        r#"[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"FAILURE"}]"#,
    ]);
    h.status(json!([{"key": "app-13", "status": "waiting", "pr_url": PR}]));
    h.tick();
    assert!(sent().is_empty());
}

#[test]
fn retry_flake_is_sent_to_the_worker_once() {
    let _g = lock();
    let h = hub_with(true, "auto_actions = [\"retry_flake\"]");
    let flake = "curl: (6) Could not resolve host: github.com";
    for k in ["app-14", "app-15", "app-25"] {
        worker_failed(&h.worker.db, k);
    }
    h.status(json!([
        {"key": "app-14", "status": "failed", "source": "cli"},
        {"key": "app-15", "status": "failed", "source": "cli", "issue": 15},
        {"key": "app-25", "status": "failed", "source": "cli"},
        {"key": "app-26", "status": "failed", "source": "github"},
    ]));
    h.report(report(vec![fail("app-14", flake)], vec![], false));
    h.tick();
    // The worker's own `/retry` and Confirm ran: the task is queued again.
    assert_eq!(worker_status(&h.worker.db, "app-14"), "queued");
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0]
            .1
            .contains("retried it once automatically on worker w1"),
        "{}",
        got[0].1
    );
    // It fails the same way again: not retried, and reported.
    worker_failed(&h.worker.db, "app-14");
    h.report(report(vec![fail("app-14", flake)], vec![], false));
    h.tick();
    assert_eq!(
        worker_status(&h.worker.db, "app-14"),
        "failed",
        "once per task"
    );
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-14 failed"), "{}", got[0].1);
    assert!(got[0].1.contains("infrastructure flake"), "{}", got[0].1);
    // Never from a report without the hub's key: anyone can POST a report.
    // It is not even taken: no retry and no message.
    h.report_keyed(report(vec![fail("app-25", flake)], vec![], false), false);
    h.tick();
    assert_eq!(
        worker_status(&h.worker.db, "app-25"),
        "failed",
        "no key, no retry"
    );
    assert!(sent().is_empty(), "an unkeyed fail event queues nothing");
    // Never for an issue-driven task (its lane retries it), a GitHub one, or
    // one the worker's `/status` does not list.
    for k in ["app-15", "app-26", "app-27"] {
        h.report(report(vec![fail(k, flake)], vec![], false));
        h.tick();
        assert!(sent()[0].1.contains(&format!("w1/{k} failed")), "{k}");
    }
    assert_eq!(worker_status(&h.worker.db, "app-15"), "failed");
    // A retry the worker does not do is the plain card with its answer.
    h.status(json!([{"key": "app-28", "status": "failed", "source": "cli"}]));
    h.report(report(vec![fail("app-28", flake)], vec![], false));
    h.tick();
    let got = sent();
    assert!(got[0].1.contains("w1/app-28 failed"), "{}", got[0].1);
    assert!(
        got[0].1.contains("Automatic retry not done"),
        "{}",
        got[0].1
    );
    assert!(h
        .shared
        .db
        .meta_get(&format!("{AUTORETRY}w1/app-28"))
        .unwrap()
        .is_none());
    // Off by default.
    let h = hub();
    worker_failed(&h.worker.db, "app-16");
    h.status(json!([{"key": "app-16", "status": "failed", "source": "cli"}]));
    h.report(report(vec![fail("app-16", flake)], vec![], false));
    h.tick();
    assert_eq!(worker_status(&h.worker.db, "app-16"), "failed");
    assert!(sent()[0].1.contains("w1/app-16 failed"));
}

#[test]
fn one_message_when_the_worker_runs_watch_too() {
    let _g = lock();
    let h = hub();
    // The worker runs watch: its card goes out, the hub adds nothing.
    let mut wc = card("app-17", "finished", "⚠️ app-17 failed (provider claude).");
    wc.reply_to = "tg:42".into();
    wc.incident = "app-17|failed".into();
    h.report(report(
        vec![
            fail("app-17", "boom"),
            event("start", "app-18", "running", &ago(7200)),
        ],
        vec![wc],
        true,
    ));
    assert_eq!(h.outbox().len(), 1, "the worker's card is sent");
    h.status(json!([{"key": "app-19", "status": "running", "run_started_at": ago(7200)}]));
    h.tick();
    assert!(sent().is_empty(), "the worker speaks for its tasks");

    // The hub told it first (the worker did not run watch then): the
    // worker's card for that incident is not sent again.
    let h = hub();
    h.report(report(vec![fail("app-20", "boom")], vec![], false));
    h.tick();
    assert_eq!(sent().len(), 1);
    let mut wc = card("app-20", "finished", "⚠️ app-20 failed (provider claude).");
    wc.reply_to = "tg:42".into();
    wc.incident = "app-20|failed".into();
    let reply = h.report(report(vec![], vec![wc.clone()], true));
    assert!(
        reply["alerts_stored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(wc.id.as_str())),
        "{reply}"
    );
    assert!(h.outbox().is_empty(), "not sent twice");

    // The worker told first: the hub's watch keeps quiet for it.
    let h = hub();
    let mut wc = card("app-21", "finished", "⚠️ app-21 failed (provider claude).");
    wc.reply_to = "tg:42".into();
    wc.incident = "app-21|failed".into();
    h.report(report(vec![], vec![wc], true));
    h.report(report(vec![fail("app-21", "boom")], vec![], false));
    h.tick();
    assert!(sent().is_empty());
}

#[test]
fn with_watch_off_on_the_hub_nothing_changes() {
    let _g = lock();
    let h = hub_with(false, "");
    let c = card("app-22", "failed", "❌ app-22: Failed");
    let reply = h.report(report(
        vec![
            fail("app-22", "boom"),
            event("start", "app-23", "running", &ago(7200)),
        ],
        vec![c],
        false,
    ));
    assert_eq!(reply["alerts_stored"].as_array().unwrap().len(), 1);
    assert_eq!(h.outbox().len(), 1, "the card goes out as before");
    h.status(json!([{"key": "app-23", "status": "running", "run_started_at": ago(7200)}]));
    h.tick();
    assert!(sent().is_empty());
    assert!(
        h.shared
            .db
            .meta_with_prefix("hub_watch.")
            .unwrap()
            .is_empty(),
        "nothing kept"
    );

    // Paused with `/watch off` after it took a card: the card goes out.
    let h = hub();
    let c = card("app-24", "failed", "❌ app-24: Failed");
    h.report(report(vec![], vec![c], false));
    assert!(h.outbox().is_empty());
    let _ = h.shared.db.meta_set("watch.enabled", "off");
    h.tick();
    assert!(sent().is_empty());
    let outbox = h.outbox();
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert!(outbox[0].1.contains("app-24"));
}

/// A quiet-hours range around now with an hour of margin each side.
fn quiet_around_now(h: &Hub) -> String {
    let (hour, _) = h.cfg().display_timezone.now_local_hm();
    format!("{:02}:00-{:02}:00", (hour + 23) % 24, (hour + 2) % 24)
}

fn forged_fail(task: &str) -> TaskEvent {
    TaskEvent {
        outcome: "unavailable".into(),
        ..fail(task, "curl: (6) Could not resolve host: github.com")
    }
}

#[test]
fn a_report_without_the_key_never_sets_off_the_retry_of_a_keyed_failure() {
    let _g = lock();
    let h = hub_with(true, "auto_actions = [\"retry_flake\"]");
    for k in ["app-30", "app-31"] {
        worker_failed(&h.worker.db, k);
    }
    h.status(json!([
        {"key": "app-30", "status": "failed", "source": "cli"},
        {"key": "app-31", "status": "failed", "source": "cli"},
    ]));
    // Keyed code failure, held through quiet hours; a forged flake report
    // for the same task arrives meanwhile.
    h.shared.config.write().telegram.watch.quiet_hours = quiet_around_now(&h);
    h.report(report(
        vec![fail("app-30", "assertion failed: 1 == 2")],
        vec![],
        false,
    ));
    h.tick();
    h.report_keyed(report(vec![forged_fail("app-30")], vec![], false), false);
    h.tick();
    assert!(sent().is_empty(), "held for quiet hours");
    h.shared.config.write().telegram.watch.quiet_hours = String::new();
    h.tick();
    assert_eq!(
        worker_status(&h.worker.db, "app-30"),
        "failed",
        "not retried"
    );
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("the task itself"), "{}", got[0].1);
    assert!(got[0].1.contains("assertion failed"), "{}", got[0].1);
    // A forged flake report first, then the worker's keyed card: the forged
    // text is not lent to the keyed incident.
    h.report_keyed(report(vec![forged_fail("app-31")], vec![], false), false);
    h.report(report(
        vec![],
        vec![card(
            "app-31",
            "failed",
            "❌ app-31: Failed\nWhy: assertion failed",
        )],
        false,
    ));
    h.tick();
    assert_eq!(
        worker_status(&h.worker.db, "app-31"),
        "failed",
        "not retried"
    );
    let got = sent();
    assert!(got[0].1.contains("the task itself"), "{}", got[0].1);
}

#[test]
fn a_report_without_the_key_cannot_silence_the_hubs_watch() {
    let _g = lock();
    let h = hub();
    // An unkeyed heartbeat that says the worker runs watch is not believed,
    // and an unkeyed fail event raises nothing.
    h.report_keyed(report(vec![fail("app-32", "boom")], vec![], true), false);
    h.tick();
    assert!(sent().is_empty(), "{:?}", sent());
    h.report(report(vec![fail("app-32", "boom")], vec![], false));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-32 failed"));
    // An unkeyed card is not posted at all (the worker sends it itself), and
    // its `incident` neither marks the incident told nor silences the hub.
    let mut wc = card("app-33", "finished", "⚠️ app-33 failed (provider claude).");
    wc.reply_to = "tg:42".into();
    wc.incident = "app-33|failed".into();
    h.report_keyed(report(vec![], vec![wc], false), false);
    assert!(h.outbox().is_empty(), "an unkeyed card is not posted");
    h.report(report(vec![fail("app-33", "boom")], vec![], false));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-33 failed"));
}

#[test]
fn a_report_without_the_key_does_not_move_the_stuck_clock() {
    let _g = lock();
    let h = hub();
    // Forged: a start two hours ago (a false stuck card), and a finish for a
    // keyed start (it would hide a real one).
    h.report_keyed(
        report(
            vec![event("start", "app-40", "running", &ago(7200))],
            vec![],
            false,
        ),
        false,
    );
    h.report(report(
        vec![event("start", "app-41", "running", &ago(7200))],
        vec![],
        false,
    ));
    h.report_keyed(
        report(
            vec![event("finish", "app-41", "waiting", &ago(60))],
            vec![],
            false,
        ),
        false,
    );
    assert!(h
        .shared
        .db
        .meta_get(&format!("{SINCE}w1/app-40"))
        .unwrap()
        .is_none());
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-41 looks stuck"), "{}", got[0].1);
}

#[test]
fn a_task_claimed_again_is_not_timed_from_a_run_that_ended() {
    let _g = lock();
    let h = hub();
    // Claimed a minute ago, no `start` report yet: the old run (two hours
    // ago) has ended, so the claim is timed from the row's last change.
    h.status(json!([
        {"key": "app-42", "status": "running", "run_started_at": ago(7200),
         "run_ended_at": ago(7000), "updated": ago(60)},
        // A run that is still open is timed from its start.
        {"key": "app-43", "status": "running", "run_started_at": ago(7200),
         "updated": ago(60)},
    ]));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-43 looks stuck"), "{}", got[0].1);
}

#[test]
fn retry_flake_skips_proof_lanes_and_a_paused_worker() {
    let _g = lock();
    let h = hub_with(true, "auto_actions = [\"retry_flake\"]");
    let flake = "curl: (6) Could not resolve host: github.com";
    for k in ["app-44-ios", "app-45", "app-46"] {
        worker_failed(&h.worker.db, k);
    }
    // A proof lane by key, and one by label only (the worker says `proof`).
    h.status(json!([
        {"key": "app-44-ios", "status": "failed", "source": "cli"},
        {"key": "app-45", "status": "failed", "source": "cli", "proof": true},
        {"key": "app-46", "status": "failed", "source": "cli"},
    ]));
    for k in ["app-44-ios", "app-45"] {
        h.report(report(vec![fail(k, flake)], vec![], false));
        h.tick();
        let got = sent();
        assert_eq!(got.len(), 1, "{k}: {got:?}");
        assert!(got[0].1.contains(&format!("w1/{k} failed")), "{}", got[0].1);
        assert_eq!(worker_status(&h.worker.db, k), "failed", "{k}: not retried");
    }
    // The worker's heartbeat says its intake is paused: no retry.
    let mut r = report(vec![fail("app-46", flake)], vec![], false);
    r.heartbeat.intake_paused = true;
    h.report(r);
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-46 failed"), "{}", got[0].1);
    assert_eq!(worker_status(&h.worker.db, "app-46"), "failed", "paused");
}

#[test]
fn retry_flake_waits_while_the_workers_run_holds_the_task() {
    let _g = lock();
    let h = hub_with(true, "auto_actions = [\"retry_flake\"]");
    let flake = "curl: (6) Could not resolve host: github.com";
    worker_failed(&h.worker.db, "app-47");
    let run = h.worker.db.list_runs(Some("app-47")).unwrap()[0].id;
    h.worker.run.inflight.lock().unwrap().insert(
        "app-47".into(),
        crate::app::InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: run,
            kill: Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    h.status(json!([{"key": "app-47", "status": "failed", "source": "cli"}]));
    h.report(report(vec![fail("app-47", flake)], vec![], false));
    h.tick();
    assert!(sent().is_empty(), "waits for the slot");
    assert!(
        meta(&h.shared.db, &format!("{PENDING}w1/app-47|failed")).is_some(),
        "kept for the next pass"
    );
    assert!(meta(&h.shared.db, &format!("{AUTORETRY}w1/app-47")).is_none());
    h.tick();
    assert!(sent().is_empty(), "still waiting");
    // The run lets go: the next pass retries it.
    h.worker.run.inflight.lock().unwrap().remove("app-47");
    h.tick();
    assert_eq!(worker_status(&h.worker.db, "app-47"), "queued");
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(
        got[0].1.contains("retried it once automatically"),
        "{}",
        got[0].1
    );
}

#[test]
fn a_long_task_key_keeps_its_card_buttons() {
    let _g = lock();
    let h = hub();
    let key = format!("app-{}", "x".repeat(70));
    h.report(report(vec![fail(&key, "boom")], vec![], false));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    let b = buttons(&got[0].2);
    assert_eq!(b.len(), 4, "{b:?}");
    for d in &b {
        assert!(d.len() <= 64, "{d}");
    }
    let (w, data) = crate::hub_chat::kept_callback(&h.shared.db, &b[0]).unwrap();
    assert_eq!(w, "w1");
    assert_eq!(data, format!("rt:{key}"));
}

#[test]
fn retry_flake_gives_up_waiting_for_the_workers_run_after_the_bound() {
    let _g = lock();
    let h = hub_with(true, "auto_actions = [\"retry_flake\"]");
    let flake = "curl: (6) Could not resolve host: github.com";
    worker_failed(&h.worker.db, "app-48");
    let run = h.worker.db.list_runs(Some("app-48")).unwrap()[0].id;
    h.worker.run.inflight.lock().unwrap().insert(
        "app-48".into(),
        crate::app::InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: run,
            kill: Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    h.status(json!([{"key": "app-48", "status": "failed", "source": "cli"}]));
    h.report(report(vec![fail("app-48", flake)], vec![], false));
    h.tick();
    assert!(sent().is_empty(), "waits for the slot");
    // The incident has waited past the bound: the plain card with the reason.
    let key = format!("{PENDING}w1/app-48|failed");
    let mut p: Pending = serde_json::from_str(&meta(&h.shared.db, &key).unwrap()).unwrap();
    p.got = ago(RETRY_WAIT_SECS + 60);
    h.shared
        .db
        .meta_set(&key, &serde_json::to_string(&p).unwrap())
        .unwrap();
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-48 failed"), "{}", got[0].1);
    assert!(
        got[0].1.contains("Automatic retry not done"),
        "{}",
        got[0].1
    );
    assert!(got[0].1.contains("is running"), "{}", got[0].1);
    assert!(meta(&h.shared.db, &key).is_none());
    assert_eq!(worker_status(&h.worker.db, "app-48"), "failed");
    h.worker.run.inflight.lock().unwrap().remove("app-48");
}

#[test]
fn an_unkeyed_fail_event_queues_no_watch_message_but_a_keyed_one_does() {
    let _g = lock();
    let h = hub();
    h.report_keyed(report(vec![fail("app-40", "boom")], vec![], false), false);
    h.tick();
    assert!(sent().is_empty(), "unkeyed: {:?}", sent());
    h.report(report(vec![fail("app-40", "boom")], vec![], false));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 1, "keyed: {got:?}");
    assert!(got[0].1.contains("w1/app-40 failed"));
}

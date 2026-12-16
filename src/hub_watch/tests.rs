//! The hub's watch on worker tasks (#513): a hub-only service (no task rows
//! of its own) with its bot on and `[telegram.watch]` in its config, reports
//! from worker `w1` (no watch config) through the real intake, `w1`'s
//! `/status` rows in the hub's read cache, a fake worker on loopback that
//! takes `POST /worker/chat`, and the stateful fake `gh`.

use super::*;
use crate::app::Role;
use crate::hub_report::{receive_keyed, Report};
use std::sync::{Arc, Mutex};

const TOKEN_ENV: &str = "ATR_TEST_HUB_WATCH_TG_TOKEN";
const KEY: &str = "hub-watch-test-key-0123456789";
const PR: &str = "https://github.com/example/app-repo/pull/5";

struct Hub {
    dir: tempfile::TempDir,
    shared: Arc<Shared>,
    /// What the fake worker got on `POST /worker/chat`.
    worker_got: Arc<Mutex<Vec<Value>>>,
}

impl Hub {
    fn cfg(&self) -> Config {
        self.shared.config.read().unwrap().clone()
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

/// A fake worker: `POST /worker/chat` records the request and answers as a
/// worker's chat code would.
fn fake_worker() -> (String, Arc<Mutex<Vec<Value>>>) {
    let got = Arc::new(Mutex::new(Vec::<Value>::new()));
    let g = got.clone();
    let app = axum::Router::new().route(
        crate::hub_chat::ROUTE,
        axum::routing::post(move |body: axum::Json<Value>| {
            let g = g.clone();
            async move {
                g.lock().unwrap().push(body.0);
                axum::Json(json!({"ok": true, "outgoing": [{"text": "🔁 retrying"}]}))
            }
        }),
    );
    (serve(app), got)
}

/// A hub-only service: role hub, its bot on, `[telegram.watch] enabled =
/// on` with `watch` lines, worker `w1` at the fake worker, and the fake gh.
fn hub_with(on: bool, watch: &str) -> Hub {
    std::env::set_var(TOKEN_ENV, "tok-hub-watch");
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().display().to_string();
    let gh = dir.path().join("gh");
    std::fs::write(&gh, include_str!("../../tests/fixtures/fake-gh-hub.sh")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(dir.path().join("key"), format!("{KEY}\n")).unwrap();
    let (worker_url, worker_got) = fake_worker();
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
    shared.role.set(Role::Hub).unwrap();
    crate::telegram::watch::take_sent_for_test();
    Hub {
        dir,
        shared,
        worker_got,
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
        "↪️ app-3: Switching provider\nlimit reached",
    );
    let other = card("app-4", "finished", "✅ app-4: Finished");
    let reply = h.report(report(
        vec![fail("app-2", "error: build broke")],
        vec![c.clone(), limit.clone(), other.clone()],
        false,
    ));
    let stored: Vec<&str> = reply["alerts_stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for a in [&c, &limit, &other] {
        assert!(stored.contains(&a.id.as_str()), "{reply}");
    }
    // Only the card watch does not speak for goes to the outbox.
    let outbox = h.outbox();
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert!(outbox[0].1.contains("app-4"));
    h.tick();
    let got = sent();
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.iter().any(|m| m.1.contains("w1/app-2 failed")));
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
    h.status(json!([
        {"key": "app-8", "status": "waiting", "updated": ago(30)},
        {"key": "app-9", "status": "running", "run_started_at": ago(5400), "updated": ago(10)},
        {"key": "app-10", "status": "running", "run_started_at": ago(120), "updated": ago(7200)},
        {"key": "app-11", "status": "running", "run_started_at": ago(7200), "shadow": true},
        {"key": "app-12", "status": "queued", "updated": ago(3600)},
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
    h.report(report(vec![fail("app-14", flake)], vec![], false));
    h.tick();
    let asked = h.worker_got.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(asked[0]["kind"], "message");
    assert_eq!(asked[0]["text"], "/retry app-14");
    assert_eq!(asked[0]["chat"], 42);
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
    h.report(report(vec![fail("app-14", flake)], vec![], false));
    h.tick();
    assert_eq!(h.worker_got.lock().unwrap().len(), 1, "once per task");
    let got = sent();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].1.contains("w1/app-14 failed"), "{}", got[0].1);
    assert!(got[0].1.contains("infrastructure flake"), "{}", got[0].1);
    // Never from a report without the hub's key: anyone can POST a report.
    h.report_keyed(report(vec![fail("app-25", flake)], vec![], false), false);
    h.tick();
    assert_eq!(h.worker_got.lock().unwrap().len(), 1, "no key, no retry");
    let got = sent();
    assert!(got[0].1.contains("w1/app-25 failed"), "{}", got[0].1);
    assert!(got[0].1.contains("without the hub's key"), "{}", got[0].1);
    // Never for an issue-driven task (its lane retries it).
    let mut e = fail("app-15", flake);
    e.issue = Some(15);
    h.report(report(vec![e], vec![], false));
    h.tick();
    assert_eq!(h.worker_got.lock().unwrap().len(), 1);
    assert!(sent()[0].1.contains("w1/app-15 failed"));
    // Off by default.
    let h = hub();
    h.report(report(vec![fail("app-16", flake)], vec![], false));
    h.tick();
    assert!(h.worker_got.lock().unwrap().is_empty());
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

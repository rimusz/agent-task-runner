//! Worker task alerts through the hub's chat bot (#447 part 1b), over real
//! HTTP: a hub process (role hub) with a Telegram bot and a worker (role
//! worker) with its bot off that reports to it.

use super::*;
use crate::app::Role;
use std::sync::Mutex;

const TOKEN_ENV: &str = "ATR_TEST_HUB_ALERTS_TG_TOKEN";
const SLACK_ENV: &str = "ATR_TEST_HUB_ALERTS_SLACK_TOKEN";

fn shared_with(dir: &std::path::Path, extra: &str) -> Arc<Shared> {
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{extra}
"#,
        d = dir.display()
    ))
    .unwrap();
    Shared::from_config(dir.join("config.toml"), cfg).unwrap()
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

/// A fake Telegram: every request body it got.
fn fake_telegram() -> (String, Arc<Mutex<Vec<String>>>) {
    let got = Arc::new(Mutex::new(Vec::<String>::new()));
    let g = got.clone();
    let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
        let g = g.clone();
        async move {
            g.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).to_string());
            axum::Json(json!({"ok": true, "result": {"message_id": 1}}))
        }
    });
    (serve(app), got)
}

fn telegram(enabled: bool, api: &str) -> String {
    format!(
        "[telegram]\nenabled = {enabled}\nbot_token_env = \"{TOKEN_ENV}\"\n\
         allowed_chat_ids = [42]\nnotify_interval = \"1s\"\ndaily_summary = \"\"\n\
         api_base = \"{api}\"\n"
    )
}

struct Mesh {
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    hub: Arc<Shared>,
    worker: Arc<Shared>,
    target: Target,
    sent_here: Arc<Mutex<Vec<String>>>,
    /// What the worker posted to Slack itself.
    slack_here: Arc<Mutex<Vec<String>>>,
}

/// A hub with its bot on and worker `m1` with its bot off, reporting to it.
fn mesh() -> Mesh {
    std::env::set_var(TOKEN_ENV, "tok-hub-alerts");
    std::env::set_var(SLACK_ENV, "xoxb-hub-alerts-test");
    let (hd, wd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let hub = shared_with(
        hd.path(),
        &format!(
            "{}\n[hub]\nenabled = true\n[[worker]]\nname = \"m1\"\n\
             status_url = \"http://127.0.0.1:1/status\"\n",
            telegram(true, "http://127.0.0.1:1")
        ),
    );
    hub.role.set(Role::Hub).unwrap();
    let url = serve(crate::http::router(hub.clone()));
    let (tg, sent_here) = fake_telegram();
    let (slack, slack_here) = fake_telegram();
    let worker = shared_with(
        wd.path(),
        &format!(
            "{}report_back = true\n[slack]\nenabled = false\n\
             bot_token_env = \"{SLACK_ENV}\"\napi_base = \"{slack}\"\n\
             [hub_report]\nhub_url = \"{url}\"\nworker = \"m1\"\n",
            telegram(false, &tg)
        ),
    );
    worker.role.set(Role::Worker).unwrap();
    let cfg = worker.config.read().unwrap().clone();
    let target = target(&cfg).unwrap();
    assert!(matches!(target, Target::Http { .. }));
    Mesh {
        _dirs: (hd, wd),
        hub,
        worker,
        target,
        sent_here,
        slack_here,
    }
}

/// One report now, as the worker's loop sends it.
fn report_once(m: &Mesh, rep: &mut Reporter) -> (Report, Value) {
    rep.last_attempt = None;
    let cfg = m.worker.config.read().unwrap().clone();
    let report = rep
        .step(&m.worker, &cfg, &m.target)
        .expect("a report is due");
    let result = deliver(&m.worker, &m.target, report.clone());
    let reply = result.as_ref().unwrap().clone();
    rep.settle(&m.worker, report.events.len(), &result);
    (report, reply)
}

fn card(key: &str, mark: &str) -> crate::telegram::AlertCard {
    crate::telegram::AlertCard {
        task_key: key.into(),
        state_key: "failed".into(),
        chain_key: key.into(),
        text: format!("{mark} {key} failed\nWhy: tests failed"),
        is_terminal_failure: true,
    }
}

fn task(key: &str) -> crate::db::Task {
    crate::db::Task {
        key: key.into(),
        ..crate::db::Task::default()
    }
}

fn hub_lines(mark: &str) -> usize {
    crate::telegram::pending_notify_lines()
        .iter()
        .filter(|l| l.contains(mark))
        .count()
}

/// One hub loop pass's worth: hand the outbox to the hub's bot.
fn flush(m: &Mesh) {
    let cfg = m.hub.config.read().unwrap().clone();
    flush_chat_alerts(&m.hub, &cfg);
}

fn held(m: &Mesh) -> usize {
    m.worker.db.meta_with_prefix(HELD).unwrap().len()
}

fn sent_here(m: &Mesh, mark: &str) -> bool {
    m.sent_here.lock().unwrap().iter().any(|b| b.contains(mark))
}

#[test]
fn the_hubs_bot_sends_a_workers_card_once_and_the_worker_sends_nothing() {
    let m = mesh();
    let mut rep = Reporter::default();
    let ev = crate::notify::Event::Failed;
    // Before the hub said it sends chat alerts, the worker keeps its card.
    assert!(!leave_alert_to_hub(
        &m.worker,
        &m.worker.config.read().unwrap(),
        ev,
        &card("hubalert-0", "MARK-HA0"),
        &task("hubalert-0")
    ));
    let (_, reply) = report_once(&m, &mut rep);
    assert_eq!(reply["chat_alerts"], json!(true), "{reply}");
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(hub_sends_alerts(&wcfg, &m.worker.db));
    let status = worker_status_json(&wcfg, &m.worker.db).unwrap();
    assert_eq!(status["chat_alerts_by_hub"], json!(true));
    assert!(status_lines(&json!({"hub_report": status}))[0].contains("sent by the hub's chat bot"));

    // Left to the hub: held here, carried by the next report, stored and
    // handed to the hub's bot before the answer, then dropped here.
    assert!(leave_alert_to_hub(
        &m.worker,
        &wcfg,
        ev,
        &card("hubalert-1", "MARK-HA1"),
        &task("hubalert-1")
    ));
    assert_eq!(held(&m), 1);
    let (report, reply) = report_once(&m, &mut rep);
    assert_eq!(report.alerts.len(), 1);
    let id = report.alerts[0].id.clone();
    assert_eq!(reply["alerts_stored"], json!([id]), "{reply}");
    assert_eq!(held(&m), 0);
    // Stored first; the hub loop's pass (woken by the report) hands it on.
    assert_eq!(m.hub.db.meta_with_prefix(OUTBOX).unwrap().len(), 1);
    assert!(
        m.hub.fleet.hub_link.take_pushed(),
        "the report woke the hub loop"
    );
    flush(&m);
    assert_eq!(hub_lines("MARK-HA1"), 1);
    assert!(m.hub.db.meta_with_prefix(OUTBOX).unwrap().is_empty());
    assert!(!sent_here(&m, "MARK-HA1"), "the worker sent nothing itself");

    // The same report again (its answer was lost): stored, not sent twice.
    let again = post(
        &format!(
            "{}{ROUTE}",
            m.worker.config.read().unwrap().hub_report.hub_url
        ),
        &report,
    )
    .unwrap();
    assert_eq!(again["alerts_stored"], json!([id]));
    flush(&m);
    assert_eq!(hub_lines("MARK-HA1"), 1);

    // A shadow task is never left to the hub.
    let mut shadow = task("hubalert-s");
    shadow.shadow = true;
    assert!(!leave_alert_to_hub(
        &m.worker,
        &wcfg,
        ev,
        &card("hubalert-s", "MARK-HAS"),
        &shadow
    ));
}

#[test]
fn a_hub_without_a_bot_refuses_and_the_worker_sends_the_card_itself() {
    let m = mesh();
    let mut rep = Reporter::default();
    let ev = crate::notify::Event::Failed;
    report_once(&m, &mut rep);
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(leave_alert_to_hub(
        &m.worker,
        &wcfg,
        ev,
        &card("hubalert-2", "MARK-HA2"),
        &task("hubalert-2")
    ));
    // The bot moves off the hub before the card goes.
    m.hub.config.write().unwrap().telegram.enabled = false;
    let (report, reply) = report_once(&m, &mut rep);
    assert_eq!(reply["chat_alerts"], json!(false), "{reply}");
    assert_eq!(
        reply["alerts_refused"],
        json!([report.alerts[0].id.clone()])
    );
    assert_eq!(held(&m), 0);
    assert!(
        sent_here(&m, "MARK-HA2"),
        "{:?}",
        m.sent_here.lock().unwrap()
    );
    assert_eq!(hub_lines("MARK-HA2"), 0);
    // From now on the worker sends its cards itself.
    assert!(!hub_sends_alerts(&wcfg, &m.worker.db));
    assert!(!leave_alert_to_hub(
        &m.worker,
        &wcfg,
        ev,
        &card("hubalert-3", "MARK-HA3"),
        &task("hubalert-3")
    ));
}

#[test]
fn an_older_hub_a_late_hub_and_a_worker_with_its_own_bot() {
    let m = mesh();
    let ev = crate::notify::Event::Failed;
    let mut wcfg = m.worker.config.read().unwrap().clone();
    // A hub that never says `chat_alerts` (older than this) gets nothing.
    settle_alerts(&m.worker, &[], &json!({"ok": true}));
    assert!(!hub_sends_alerts(&wcfg, &m.worker.db));
    settle_alerts(&m.worker, &[], &json!({"ok": true, "chat_alerts": true}));
    assert!(hub_sends_alerts(&wcfg, &m.worker.db));
    // A worker that runs its own bot sends its own cards.
    wcfg.telegram.enabled = true;
    assert!(!hub_sends_alerts(&wcfg, &m.worker.db));
    wcfg.telegram.enabled = false;
    wcfg.slack.enabled = true;
    assert!(!hub_sends_alerts(&wcfg, &m.worker.db));
    wcfg.slack.enabled = false;

    // A card the hub has not taken in time is sent from the worker.
    assert!(leave_alert_to_hub(
        &m.worker,
        &wcfg,
        ev,
        &card("hubalert-4", "MARK-HA4"),
        &task("hubalert-4")
    ));
    let (id, raw) = m.worker.db.meta_with_prefix(HELD).unwrap().remove(0);
    let mut h: HeldAlert = serde_json::from_str(&raw).unwrap();
    h.at = "2026-01-01T00:00:00Z".into();
    m.worker
        .db
        .meta_set(&format!("{HELD}{id}"), &serde_json::to_string(&h).unwrap())
        .unwrap();
    assert!(held_alerts(&m.worker, &wcfg).is_empty());
    assert_eq!(held(&m), 0);
    assert!(sent_here(&m, "MARK-HA4"));
}

#[test]
fn the_hub_refuses_cards_it_cannot_send_and_cleans_what_it_stores() {
    let m = mesh();
    let w = m.hub.config.read().unwrap().workers[0].clone();
    let a = |id: &str, event: &str, text: &str| ChatAlert {
        id: id.into(),
        task: "app-9".into(),
        event: event.into(),
        text: text.into(),
        ..ChatAlert::default()
    };
    let alerts = vec![
        a("ok|1|failed", "failed", "app-9 failed\u{7}"),
        a("bad|1|x", "no-such-event", "x"),
        a("empty|1|failed", "failed", "  "),
    ];
    let (stored, refused) = take_alerts(
        true,
        &m.hub.config.read().unwrap().clone(),
        &m.hub.db,
        &w,
        &alerts,
        false,
    )
    .unwrap();
    assert_eq!(stored, vec!["ok|1|failed".to_string()]);
    assert_eq!(
        refused,
        vec!["bad|1|x".to_string(), "empty|1|failed".to_string()]
    );
    let out = m.hub.db.meta_with_prefix(OUTBOX).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "m1|ok|1|failed");
    let kept: ChatAlert = serde_json::from_str(&out[0].1).unwrap();
    assert_eq!(kept.text, "app-9 failed?");
    // Off: everything is refused, nothing stored.
    let (stored, refused) = take_alerts(
        false,
        &m.hub.config.read().unwrap().clone(),
        &m.hub.db,
        &w,
        &alerts[..1],
        false,
    )
    .unwrap();
    assert!(stored.is_empty());
    assert_eq!(refused.len(), 1);
    // The card's keys carry the worker's name on the hub.
    let c = card_of(&kept, "m1");
    assert_eq!(c.task_key, "m1/app-9");
    assert_eq!(c.chain_key, "m1/app-9");
}

/// The scheduler's alert path: a worker task's card is held for the hub,
/// not sent from the worker.
#[test]
fn a_failed_task_on_the_worker_leaves_its_card_to_the_hub() {
    let m = mesh();
    let mut rep = Reporter::default();
    report_once(&m, &mut rep);
    let wcfg = m.worker.config.read().unwrap().clone();
    crate::scheduler::notify_run(
        &m.worker,
        &wcfg,
        crate::notify::Event::Failed,
        "hubalert-5 failed: MARK-HA5 tests failed",
        &task("hubalert-5"),
    );
    assert_eq!(held(&m), 1);
    assert!(!sent_here(&m, "hubalert-5"));
    let (report, reply) = report_once(&m, &mut rep);
    assert_eq!(report.alerts[0].task, "hubalert-5");
    assert_eq!(
        reply["alerts_stored"].as_array().unwrap().len(),
        1,
        "{reply}"
    );
    assert_eq!(held(&m), 0);
    flush(&m);
    assert!(crate::telegram::pending_notify_lines()
        .iter()
        .any(|l| l.contains("hubalert-5")));
}

/// A task started from a Slack thread on a worker whose bot moved to the
/// hub: the card goes to the hub, and the thread that started the task
/// still gets its line from the worker (`[telegram] report_back`), with
/// `[slack] enabled = false` and only the bot token kept.
#[test]
fn a_slack_started_task_still_answers_its_thread_from_the_worker() {
    let m = mesh();
    let mut rep = Reporter::default();
    report_once(&m, &mut rep);
    let wcfg = m.worker.config.read().unwrap().clone();
    assert!(!wcfg.slack.enabled && wcfg.telegram.report_back);
    let mut t = task("hubalert-6");
    t.source_kind = "slack".into();
    t.output_spec = "C0STAGE1/1700000000.000600".into();
    crate::scheduler::notify_run(
        &m.worker,
        &wcfg,
        crate::notify::Event::Failed,
        "hubalert-6 failed: MARK-HA6 tests failed",
        &t,
    );
    // The card is left to the hub.
    assert_eq!(held(&m), 1);
    // The thread reply goes out from here, to the starting thread.
    let start = std::time::Instant::now();
    let posted = loop {
        let got = m.slack_here.lock().unwrap().clone();
        if let Some(p) = got.into_iter().find(|b| b.contains("hubalert-6")) {
            break p;
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "no Slack thread reply from the worker"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let v: Value = serde_json::from_str(&posted).unwrap();
    assert_eq!(v["channel"], json!("C0STAGE1"), "{v}");
    assert_eq!(v["thread_ts"], json!("1700000000.000600"), "{v}");
    assert!(!posted.contains("xoxb-hub-alerts-test"));
    // Only the thread line: the alert card itself was not posted here.
    assert_eq!(
        m.slack_here
            .lock()
            .unwrap()
            .iter()
            .filter(|b| b.contains("hubalert-6"))
            .count(),
        1
    );
}

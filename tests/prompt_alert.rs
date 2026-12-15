//! End-to-end integration tests for `[prompt_alert]` (#510):
//! - worker runs fake desktop & CLI login checks, reports over real HTTP to the hub
//! - only the hub notifies (captured by a local fake Telegram API server)
//! - dedupe, cleared / fixed messages, hub restart persistence, events filtering,
//!   and worker-side silence when the hub is unreachable.

use atr::prompt_alert::detect::{DesktopSource, ProcessInfo, WindowInfo};
use atr::prompt_alert::login::LoginStatusSource;
use atr::prompt_alert::{LoginState, LoginStatus, Settings, WorkerController};
use atr::Shared;
use axum::{extract::State, routing::post, Json, Router};
use jiff::{SignedDuration, Timestamp};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

struct FakeTg {
    sent: Arc<Mutex<Vec<String>>>,
    base_url: String,
    _task: tokio::task::JoinHandle<()>,
}

async fn start_fake_tg() -> FakeTg {
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/botTESTTOKEN/sendMessage",
            post(
                |State(log): State<Arc<Mutex<Vec<String>>>>,
                 Json(body): Json<serde_json::Value>| async move {
                    if let Some(t) = body.get("text").and_then(|v| v.as_str()) {
                        log.lock().unwrap().push(t.to_string());
                    }
                    Json(serde_json::json!({"ok": true, "result": {"message_id": 1}}))
                },
            ),
        )
        .with_state(sent.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeTg {
        sent,
        base_url: format!("http://{addr}"),
        _task: task,
    }
}

struct StubDesktop {
    processes: Vec<ProcessInfo>,
    windows: Option<Vec<WindowInfo>>,
    console_user: Option<String>,
}

impl DesktopSource for StubDesktop {
    fn processes(&self) -> Vec<ProcessInfo> {
        self.processes.clone()
    }
    fn windows(&self) -> Option<Vec<WindowInfo>> {
        self.windows.clone()
    }
    fn console_user(&self) -> Option<String> {
        self.console_user.clone()
    }
}

struct StubLogins(HashMap<String, (LoginState, Option<String>)>);

impl LoginStatusSource for StubLogins {
    fn check(
        &self,
        cli: &str,
        _providers: &[atr::config::Provider],
        _now: Timestamp,
        _warn_before: Duration,
    ) -> LoginStatus {
        let (state, expires_at) = self.0.get(cli).cloned().unwrap_or((LoginState::Ok, None));
        LoginStatus {
            cli: cli.to_string(),
            state,
            expires_at,
        }
    }
}

fn build_hub(dir: &Path, tg_base: &str, events_toml: &str) -> Arc<Shared> {
    let d = dir.display();
    let token_file = dir.join("tg.token");
    std::fs::write(&token_file, "TESTTOKEN\n").unwrap();
    let cfg_path = dir.join("hub.toml");
    let toml = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/hub.db"
worktree_root = "{d}/hub-wt"

[hub]
enabled = true

[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:1/status"

[telegram]
enabled = false
token_file = "{}"
allowed_chat_ids = [12345]
api_base = "{tg_base}"
{events_toml}

[[provider]]
name = "claude"
kind = "claude"
"#,
        token_file.display()
    );
    let cfg = atr::config::parse_config_toml(&toml).unwrap();
    let shared = Shared::from_config(cfg_path, cfg).unwrap();
    let _ = shared.role.set(atr::app::Role::Hub);
    shared
}

fn build_worker(dir: &Path, hub_url: &str, tg_base: &str) -> Arc<Shared> {
    let d = dir.display();
    let token_file = dir.join("worker-tg.token");
    std::fs::write(&token_file, "TESTTOKEN\n").unwrap();
    let cfg_path = dir.join("worker.toml");
    let toml = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/worker.db"
worktree_root = "{d}/worker-wt"

[hub_report]
hub_url = "{hub_url}"
worker = "host-a"
heartbeat_interval = "5s"

[prompt_alert]
enabled = true
interval = "1m"
login_check = true
login_interval = "1m"
login_warn_before = "72h"

[telegram]
enabled = false
token_file = "{}"
allowed_chat_ids = [12345]
api_base = "{tg_base}"

[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "codex"
kind = "codex"
[[provider]]
name = "agy"
kind = "agy"
[[provider]]
name = "opencode"
kind = "opencode"
"#,
        token_file.display()
    );
    let cfg = atr::config::parse_config_toml(&toml).unwrap();
    let shared = Shared::from_config(cfg_path, cfg).unwrap();
    let _ = shared.role.set(atr::app::Role::Worker);
    shared
}

async fn start_hub_http(shared: Arc<Shared>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = atr::http::serve_app(listener, atr::http::router(shared)).await;
    });
    (format!("http://{addr}"), task)
}

#[tokio::test]
async fn worker_reports_prompts_and_logins_over_http_hub_notifies_and_dedupes_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    let worker_dir = dir.path().join("worker");
    std::fs::create_dir_all(&hub_dir).unwrap();
    std::fs::create_dir_all(&worker_dir).unwrap();

    let tg = start_fake_tg().await;
    let hub1 = build_hub(&hub_dir, &tg.base_url, "events = []");
    let (hub_url, hub1_http) = start_hub_http(hub1.clone()).await;

    let worker = build_worker(&worker_dir, &hub_url, &tg.base_url);
    let wcfg = worker.config.read().unwrap().clone();
    let target = atr::hub_report::target(&wcfg).unwrap();

    let mut ctrl = WorkerController::new(true);
    let mut rep = atr::hub_report::Reporter::default();
    let t0 = atr::rfc3339::parse("2026-12-15T14:21:00Z").unwrap();
    let mono0 = Instant::now();

    // 1. Worker detects auth_prompt + expiring claude + logged_out codex + ok agy/opencode.
    let desktop_open = StubDesktop {
        processes: vec![ProcessInfo {
            pid: 777,
            name: "SecurityAgent".into(),
            exe: "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent".into(),
        }],
        windows: Some(vec![]),
        console_user: Some("alice".into()),
    };
    let logins_bad = StubLogins(HashMap::from([
        (
            "claude".into(),
            (LoginState::Expiring, Some("2026-12-17T14:21:00Z".into())),
        ),
        ("codex".into(), (LoginState::LoggedOut, None)),
        ("agy".into(), (LoginState::Ok, None)),
        ("opencode".into(), (LoginState::Unknown, None)),
    ]));

    ctrl.tick_prompts(
        &wcfg.prompt_alert,
        &desktop_open,
        &worker.prompt_alert,
        t0,
        mono0,
    );
    ctrl.tick_logins(
        &wcfg.prompt_alert,
        &wcfg.providers,
        &logins_bad,
        &worker.prompt_alert,
        t0,
        mono0,
    );

    // Send report over real HTTP to hub1.
    let report = rep.step(&worker, &wcfg, &target).expect("report due");
    assert!(report.prompt_state.is_some());
    assert!(report.login_health.is_some());
    let sent_events = report.events.len();
    let post_url = format!("{hub_url}/hub/report");
    let reply = tokio::task::spawn_blocking(move || atr::hub_report::post(&post_url, &report))
        .await
        .unwrap();
    rep.settle(&worker, sent_events, &reply);
    assert!(reply.is_ok(), "{reply:?}");

    // Flush alerts on hub1 (runs on blocking thread because notify sends via ureq).
    let h1 = hub1.clone();
    tokio::task::spawn_blocking(move || {
        let c = h1.config.read().unwrap().clone();
        atr::prompt_alert::flush_hub_alerts(&h1, &c);
    })
    .await
    .unwrap();

    {
        let msgs = tg.sent.lock().unwrap();
        assert_eq!(msgs.len(), 3, "got {msgs:?}");
        assert!(msgs.iter().any(|m| m
            .contains("worker host-a is waiting on a human: auth_prompt")
            && m.contains("2026-12-15 14:21 UTC")));
        assert!(msgs
            .iter()
            .any(|m| m.contains("worker host-a login: claude expires 2026-12-17 14:21 UTC")));
        assert!(msgs
            .iter()
            .any(|m| m.contains("worker host-a login: codex is logged out")));
    }

    // 2. Restart hub on the SAME state db.
    hub1_http.abort();
    drop(hub1);
    let hub2 = build_hub(&hub_dir, &tg.base_url, "events = []");
    let (hub2_url, hub2_http) = start_hub_http(hub2.clone()).await;

    // Repeat report with same open prompt and login states -> ZERO duplicate alerts.
    let repeat_report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: worker.prompt_alert.snapshot().0,
        login_health: worker.prompt_alert.snapshot().1,
        ..atr::hub_report::Report::default()
    };
    let post_url = format!("{hub2_url}/hub/report");
    let reply =
        tokio::task::spawn_blocking(move || atr::hub_report::post(&post_url, &repeat_report))
            .await
            .unwrap();
    assert!(reply.is_ok(), "{reply:?}");
    let h2 = hub2.clone();
    tokio::task::spawn_blocking(move || {
        let c = h2.config.read().unwrap().clone();
        atr::prompt_alert::flush_hub_alerts(&h2, &c);
    })
    .await
    .unwrap();
    assert_eq!(tg.sent.lock().unwrap().len(), 3);

    // 3. Prompt clears and logins become healthy -> cleared + fixed alerts!
    let t1 = t0 + SignedDuration::from_mins(37);
    let mono1 = mono0 + Duration::from_secs(120);
    let desktop_clean = StubDesktop {
        processes: vec![],
        windows: Some(vec![]),
        console_user: Some("alice".into()),
    };
    let logins_fixed = StubLogins(HashMap::from([
        ("claude".into(), (LoginState::Ok, None)),
        ("codex".into(), (LoginState::Ok, None)),
        ("agy".into(), (LoginState::Ok, None)),
        ("opencode".into(), (LoginState::Ok, None)),
    ]));
    ctrl.tick_prompts(
        &wcfg.prompt_alert,
        &desktop_clean,
        &worker.prompt_alert,
        t1,
        mono1,
    );
    ctrl.tick_logins(
        &wcfg.prompt_alert,
        &wcfg.providers,
        &logins_fixed,
        &worker.prompt_alert,
        t1,
        mono1,
    );
    let clear_report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: worker.prompt_alert.snapshot().0,
        login_health: worker.prompt_alert.snapshot().1,
        ..atr::hub_report::Report::default()
    };
    let post_url = format!("{hub2_url}/hub/report");
    let reply =
        tokio::task::spawn_blocking(move || atr::hub_report::post(&post_url, &clear_report))
            .await
            .unwrap();
    assert!(reply.is_ok());
    let h2 = hub2.clone();
    tokio::task::spawn_blocking(move || {
        let c = h2.config.read().unwrap().clone();
        atr::prompt_alert::flush_hub_alerts(&h2, &c);
    })
    .await
    .unwrap();

    {
        let msgs = tg.sent.lock().unwrap();
        assert_eq!(msgs.len(), 6, "got {msgs:?}");
        assert!(msgs
            .iter()
            .any(|m| m.contains("worker host-a cleared: auth_prompt")
                && m.contains("2026-12-15 14:21 UTC")));
        assert!(msgs
            .iter()
            .any(|m| m.contains("worker host-a login fixed: claude")));
        assert!(msgs
            .iter()
            .any(|m| m.contains("worker host-a login fixed: codex")));
    }

    // 4. Hub unreachable: worker checks and fails HTTP post, but NEVER sends Telegram itself.
    hub2_http.abort();
    let count_before = tg.sent.lock().unwrap().len();
    ctrl.tick_prompts(
        &Settings {
            enabled: true,
            interval: Duration::from_secs(60),
            ..Settings::default()
        },
        &desktop_open,
        &worker.prompt_alert,
        t1 + SignedDuration::from_mins(5),
        mono1 + Duration::from_secs(120),
    );
    let dead_url = format!("{hub2_url}/hub/report");
    let fail_report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: worker.prompt_alert.snapshot().0,
        ..atr::hub_report::Report::default()
    };
    let res = tokio::task::spawn_blocking(move || atr::hub_report::post(&dead_url, &fail_report))
        .await
        .unwrap();
    assert!(res.is_err());
    assert_eq!(
        tg.sent.lock().unwrap().len(),
        count_before,
        "worker must never send alerts itself even when hub is unreachable"
    );
}

#[tokio::test]
async fn hub_events_filter_blocks_human_prompt_and_login_health_when_excluded() {
    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();
    let tg = start_fake_tg().await;

    // Hub excludes human_prompt and login_health by listing only "failed".
    let hub = build_hub(&hub_dir, &tg.base_url, r#"events = ["failed"]"#);
    let report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: Some(vec![atr::prompt_alert::PromptState {
            kind: "auth_prompt".into(),
            first_seen: "2026-12-15T14:21:00Z".into(),
        }]),
        login_health: Some(vec![LoginStatus {
            cli: "codex".into(),
            state: LoginState::LoggedOut,
            expires_at: None,
        }]),
        ..atr::hub_report::Report::default()
    };
    let reply = atr::hub_report::receive(&hub, report);
    assert_eq!(reply.code, 200);
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.read().unwrap().clone();
        atr::prompt_alert::flush_hub_alerts(&h, &c);
    })
    .await
    .unwrap();
    assert!(
        tg.sent.lock().unwrap().is_empty(),
        "filtered events must not reach Telegram"
    );
}

#[tokio::test]
async fn hub_outbox_survives_telegram_outage_and_delivers_once_recovered() {
    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();

    // Start a fake Telegram server whose first attempt returns HTTP 500, then 200.
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fail_first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let app = Router::new().route(
        "/botTESTTOKEN/sendMessage",
        post({
            let sent = sent.clone();
            let fail_first = fail_first.clone();
            move |Json(body): Json<serde_json::Value>| {
                let sent = sent.clone();
                let fail_first = fail_first.clone();
                async move {
                    if fail_first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(serde_json::json!({"ok": false, "description": "temporary"})),
                        );
                    }
                    if let Some(t) = body.get("text").and_then(|v| v.as_str()) {
                        sent.lock().unwrap().push(t.to_string());
                    }
                    (
                        axum::http::StatusCode::OK,
                        Json(serde_json::json!({"ok": true, "result": {"message_id": 1}})),
                    )
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _tg_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let tg_base = format!("http://{addr}");

    let hub = build_hub(&hub_dir, &tg_base, "events = []");
    let report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: Some(vec![atr::prompt_alert::PromptState {
            kind: "auth_prompt".into(),
            first_seen: "2026-12-15T14:21:00Z".into(),
        }]),
        ..atr::hub_report::Report::default()
    };
    assert_eq!(atr::hub_report::receive(&hub, report).code, 200);

    // Note: telegram::client::send_message_mode retries transient 5xx once
    // internally, so our server returns 500 on call 1 and 200 on call 2,
    // proving delivery completes before the outbox row is deleted.
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.read().unwrap().clone();
        atr::prompt_alert::flush_hub_alerts(&h, &c);
    })
    .await
    .unwrap();

    let msgs = sent.lock().unwrap();
    assert_eq!(msgs.len(), 1, "expected 1 delivered alert, got {msgs:?}");
    assert!(msgs[0].contains("worker host-a is waiting on a human: auth_prompt"));
    assert!(
        hub.db
            .meta_with_prefix("prompt_alert_outbox:")
            .unwrap()
            .is_empty(),
        "outbox should be empty only after confirmed delivery"
    );
}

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
    let _ = shared.serve.role.set(atr::app::Role::Hub);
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
    let _ = shared.serve.role.set(atr::app::Role::Worker);
    shared
}

/// A hub's HTTP server for a test; [`HubHttp::stop`] takes it down.
struct HubHttp {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl HubHttp {
    /// Stop serving and close the open connections, as a stopped process
    /// does (a worker's client keeps an idle one for reuse).
    async fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.task.await;
    }
}

async fn start_hub_http(shared: Arc<Shared>) -> (String, HubHttp) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let app =
            atr::http::router(shared).into_make_service_with_connect_info::<std::net::SocketAddr>();
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await;
    });
    (format!("http://{addr}"), HubHttp { stop, task })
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
    let wcfg = worker.config.snapshot();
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
        &worker.caches.prompt_alert,
        t0,
        mono0,
    );
    ctrl.tick_logins(
        &wcfg.prompt_alert,
        &wcfg.providers,
        &logins_bad,
        &worker.caches.prompt_alert,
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
        let c = h1.config.snapshot();
        atr::prompt_alert::flush_hub_alerts(&h1.db, &h1.serve, &c);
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
    hub1_http.stop().await;
    drop(hub1);
    let hub2 = build_hub(&hub_dir, &tg.base_url, "events = []");
    let (hub2_url, hub2_http) = start_hub_http(hub2.clone()).await;

    // Repeat report with same open prompt and login states -> ZERO duplicate alerts.
    let repeat_report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: worker.caches.prompt_alert.snapshot().0,
        login_health: worker.caches.prompt_alert.snapshot().1,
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
        let c = h2.config.snapshot();
        atr::prompt_alert::flush_hub_alerts(&h2.db, &h2.serve, &c);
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
        &worker.caches.prompt_alert,
        t1,
        mono1,
    );
    ctrl.tick_logins(
        &wcfg.prompt_alert,
        &wcfg.providers,
        &logins_fixed,
        &worker.caches.prompt_alert,
        t1,
        mono1,
    );
    let clear_report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: worker.caches.prompt_alert.snapshot().0,
        login_health: worker.caches.prompt_alert.snapshot().1,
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
        let c = h2.config.snapshot();
        atr::prompt_alert::flush_hub_alerts(&h2.db, &h2.serve, &c);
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
    hub2_http.stop().await;
    let count_before = tg.sent.lock().unwrap().len();
    ctrl.tick_prompts(
        &Settings {
            enabled: true,
            interval: Duration::from_secs(60),
            ..Settings::default()
        },
        &desktop_open,
        &worker.caches.prompt_alert,
        t1 + SignedDuration::from_mins(5),
        mono1 + Duration::from_secs(120),
    );
    let dead_url = format!("{hub2_url}/hub/report");
    let fail_report = atr::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: worker.caches.prompt_alert.snapshot().0,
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
        let c = h.config.snapshot();
        atr::prompt_alert::flush_hub_alerts(&h.db, &h.serve, &c);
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

    // Fake Telegram returns 500 until flipped to 200; single-shot send does NOT
    // sleep/retry in-call, so flush 1 retains the outbox row and flush 2 (after
    // backoff) delivers once and removes it.
    let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let outage = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let app = Router::new().route(
        "/botTESTTOKEN/sendMessage",
        post({
            let sent = sent.clone();
            let outage = outage.clone();
            move |Json(body): Json<serde_json::Value>| {
                let sent = sent.clone();
                let outage = outage.clone();
                async move {
                    if outage.load(std::sync::atomic::Ordering::SeqCst) {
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
    let t0 = atr::rfc3339::parse("2026-12-15T14:21:00Z").unwrap();
    let p_auth = vec![atr::prompt_alert::PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&p_auth), None, t0).unwrap(),
        1
    );

    // Flush 1 during outage: 0 delivered, outbox row kept for retry.
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t0, None);
    })
    .await
    .unwrap();
    assert!(sent.lock().unwrap().is_empty());
    assert_eq!(
        hub.db
            .meta_with_prefix("prompt_alert_outbox:")
            .unwrap()
            .len(),
        1
    );

    // Telegram recovers; flush 2 after backoff delivers once and clears outbox.
    outage.store(false, std::sync::atomic::Ordering::SeqCst);
    let h = hub.clone();
    let t1 = t0 + SignedDuration::from_mins(2);
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t1, None);
    })
    .await
    .unwrap();

    let msgs = sent.lock().unwrap();
    assert_eq!(msgs.len(), 1, "expected 1 delivered alert, got {msgs:?}");
    assert!(msgs[0].contains("worker host-a is waiting on a human: auth_prompt"));
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn hub_outbox_two_chats_persists_per_chat_progress_without_resending_first_chat() {
    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();

    // Chat 111 always returns 200.
    // Chat 222 returns 403 on alert 1 (permanent -> settle, no retry), and
    // returns 500 then 200 on alert 2 (retryable -> retry ONLY chat 222).
    let posts: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let chat222_mode = Arc::new(std::sync::atomic::AtomicU8::new(0)); // 0=403, 1=500, 2=200
    let app = Router::new().route(
        "/botTESTTOKEN/sendMessage",
        post({
            let posts = posts.clone();
            let chat222_mode = chat222_mode.clone();
            move |Json(body): Json<serde_json::Value>| {
                let posts = posts.clone();
                let chat222_mode = chat222_mode.clone();
                async move {
                    let chat = body["chat_id"].as_i64().unwrap();
                    let text = body["text"].as_str().unwrap_or("").to_string();
                    posts.lock().unwrap().push((chat, text));
                    if chat == 222 {
                        match chat222_mode.load(std::sync::atomic::Ordering::SeqCst) {
                            0 => {
                                return (
                                    axum::http::StatusCode::FORBIDDEN,
                                    Json(serde_json::json!({"ok": false, "description": "Forbidden"})),
                                );
                            }
                            1 => {
                                return (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(serde_json::json!({"ok": false, "description": "retryable"})),
                                );
                            }
                            _ => {}
                        }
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

    let token_file = hub_dir.join("tg.token");
    std::fs::write(&token_file, "TESTTOKEN\n").unwrap();
    let cfg_path = hub_dir.join("hub.toml");
    let d = hub_dir.display();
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
allowed_chat_ids = [111, 222]
api_base = "http://{addr}"
events = []
[[provider]]
name = "claude"
kind = "claude"
"#,
        token_file.display()
    );
    let cfg = atr::config::parse_config_toml(&toml).unwrap();
    let hub = Shared::from_config(cfg_path, cfg).unwrap();
    let _ = hub.serve.role.set(atr::app::Role::Hub);

    // Case A: permanent 403 on second chat -> first chat gets 1 post, second gets 1 attempt,
    // outbox is cleared (no retry, no duplicate to chat 111).
    let t0 = atr::rfc3339::parse("2026-12-15T14:21:00Z").unwrap();
    let p_auth = vec![atr::prompt_alert::PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&p_auth), None, t0).unwrap(),
        1
    );
    for tick_t in [t0, t0 + SignedDuration::from_mins(5)] {
        let h = hub.clone();
        tokio::task::spawn_blocking(move || {
            let c = h.config.snapshot();
            atr::prompt_alert::hub::flush_hub_alerts_with_timeout(
                &h.db, &h.serve, &c, tick_t, None,
            );
        })
        .await
        .unwrap();
    }
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());
    {
        let p = posts.lock().unwrap();
        assert_eq!(p.iter().filter(|(c, _)| *c == 111).count(), 1, "{p:?}");
        assert_eq!(p.iter().filter(|(c, _)| *c == 222).count(), 1, "{p:?}");
    }

    // Case B: retryable 500 on second chat -> chat 111 persisted in tg_chats_done,
    // retry after recovery sends ONLY to chat 222 (chat 111 still has only 1 post for this alert).
    posts.lock().unwrap().clear();
    chat222_mode.store(1, std::sync::atomic::Ordering::SeqCst);
    let t1 = t0 + SignedDuration::from_mins(10);
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&[]), None, t1).unwrap(),
        1
    );
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t1, None);
    })
    .await
    .unwrap();
    // Outbox kept for chat 222, with chat 111 already persisted as done.
    assert_eq!(
        hub.db
            .meta_with_prefix("prompt_alert_outbox:")
            .unwrap()
            .len(),
        1
    );

    chat222_mode.store(2, std::sync::atomic::Ordering::SeqCst);
    let h = hub.clone();
    let t2 = t1 + SignedDuration::from_mins(2);
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t2, None);
    })
    .await
    .unwrap();
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());
    {
        let p = posts.lock().unwrap();
        assert_eq!(p.iter().filter(|(c, _)| *c == 111).count(), 1, "{p:?}");
        assert_eq!(p.iter().filter(|(c, _)| *c == 222).count(), 2, "{p:?}");
    }
}

#[tokio::test]
async fn hub_outbox_does_not_retry_ambiguous_send_message_timeout_after_accept() {
    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();

    // Fake Telegram accepts the POST, records it, and hangs past the client's
    // read timeout (200ms) before replying. Delivery is ambiguous and must NOT
    // be retried (server must see exactly 1 POST).
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new().route(
        "/botTESTTOKEN/sendMessage",
        post({
            let received = received.clone();
            move |Json(_body): Json<serde_json::Value>| {
                let received = received.clone();
                async move {
                    received.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(600)).await;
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

    let hub = build_hub(&hub_dir, &format!("http://{addr}"), "events = []");
    let t0 = atr::rfc3339::parse("2026-12-15T14:21:00Z").unwrap();
    let p_auth = vec![atr::prompt_alert::PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&p_auth), None, t0).unwrap(),
        1
    );

    // Flush 1 hits the 200ms read timeout after server accepted the POST.
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(
            &h.db,
            &h.serve,
            &c,
            t0,
            Some(Duration::from_millis(200)),
        );
    })
    .await
    .unwrap();

    // Outbox row must be cleared (ambiguous delivery is NOT retried).
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());

    // Subsequent flush does nothing; server saw exactly 1 POST.
    let h = hub.clone();
    let t1 = t0 + SignedDuration::from_mins(5);
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(
            &h.db,
            &h.serve,
            &c,
            t1,
            Some(Duration::from_millis(200)),
        );
    })
    .await
    .unwrap();
    assert_eq!(
        received.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "ambiguous read timeout must never be retried"
    );
}

#[tokio::test]
async fn hub_outbox_persists_telegram_done_before_slack_retry_and_does_not_retry_slack_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    std::fs::create_dir_all(&hub_dir).unwrap();

    let tg_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sl_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // 0 = HTTP 200 {"ok":false,"error":"service_unavailable"} (retryable),
    // 1 = HTTP 200 {"ok":true},
    // 2 = hang past timeout (ambiguous, not retried),
    // 3 = HTTP 200 {"ok":false,"error":"internal_error"} (ambiguous, not retried)
    let sl_mode = Arc::new(std::sync::atomic::AtomicU8::new(0));

    let app = Router::new()
        .route(
            "/botTESTTOKEN/sendMessage",
            post({
                let tg_count = tg_count.clone();
                move |Json(_body): Json<serde_json::Value>| {
                    let tg_count = tg_count.clone();
                    async move {
                        tg_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        (
                            axum::http::StatusCode::OK,
                            Json(serde_json::json!({"ok": true, "result": {"message_id": 1}})),
                        )
                    }
                }
            }),
        )
        .route(
            "/chat.postMessage",
            post({
                let sl_count = sl_count.clone();
                let sl_mode = sl_mode.clone();
                move |Json(_body): Json<serde_json::Value>| {
                    let sl_count = sl_count.clone();
                    let sl_mode = sl_mode.clone();
                    async move {
                        sl_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        match sl_mode.load(std::sync::atomic::Ordering::SeqCst) {
                            0 => (
                                axum::http::StatusCode::OK,
                                Json(serde_json::json!({"ok": false, "error": "service_unavailable"})),
                            ),
                            2 => {
                                tokio::time::sleep(Duration::from_millis(600)).await;
                                (
                                    axum::http::StatusCode::OK,
                                    Json(serde_json::json!({"ok": true})),
                                )
                            }
                            3 => (
                                axum::http::StatusCode::OK,
                                Json(serde_json::json!({"ok": false, "error": "internal_error"})),
                            ),
                            _ => (
                                axum::http::StatusCode::OK,
                                Json(serde_json::json!({"ok": true})),
                            ),
                        }
                    }
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    std::env::set_var("ATR_TEST_SLACK_PROMPT_TOKEN", "xoxb-test-token");
    let token_file = hub_dir.join("tg.token");
    std::fs::write(&token_file, "TESTTOKEN\n").unwrap();
    let cfg_path = hub_dir.join("hub.toml");
    let d = hub_dir.display();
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
api_base = "http://{addr}"
events = []
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_PROMPT_TOKEN"
api_base = "http://{addr}"
events = []
[slack.alerts]
channel = "C12345"
[[provider]]
name = "claude"
kind = "claude"
"#,
        token_file.display()
    );
    let cfg = atr::config::parse_config_toml(&toml).unwrap();
    let hub = Shared::from_config(cfg_path, cfg).unwrap();
    let _ = hub.serve.role.set(atr::app::Role::Hub);

    // 1. Telegram succeeds, Slack returns 503 -> tg_done persisted, retry only retries Slack.
    let t0 = atr::rfc3339::parse("2026-12-15T14:21:00Z").unwrap();
    let p_auth = vec![atr::prompt_alert::PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&p_auth), None, t0).unwrap(),
        1
    );
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t0, None);
    })
    .await
    .unwrap();
    assert_eq!(tg_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(sl_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        hub.db
            .meta_with_prefix("prompt_alert_outbox:")
            .unwrap()
            .len(),
        1
    );

    sl_mode.store(1, std::sync::atomic::Ordering::SeqCst);
    let h = hub.clone();
    let t1 = t0 + SignedDuration::from_mins(2);
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t1, None);
    })
    .await
    .unwrap();
    assert_eq!(
        tg_count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "Telegram must not be retried once tg_done was persisted"
    );
    assert_eq!(sl_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());

    // 2. Slack read timeout is ambiguous -> NOT retried.
    sl_count.store(0, std::sync::atomic::Ordering::SeqCst);
    sl_mode.store(2, std::sync::atomic::Ordering::SeqCst);
    let t2 = t1 + SignedDuration::from_mins(5);
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&[]), None, t2).unwrap(),
        1
    );
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(
            &h.db,
            &h.serve,
            &c,
            t2,
            Some(Duration::from_millis(200)),
        );
    })
    .await
    .unwrap();
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());
    assert_eq!(sl_count.load(std::sync::atomic::Ordering::SeqCst), 1);

    // 3. Slack HTTP 200 {"ok":false,"error":"internal_error"} is ambiguous -> NOT retried.
    sl_count.store(0, std::sync::atomic::Ordering::SeqCst);
    sl_mode.store(3, std::sync::atomic::Ordering::SeqCst);
    let t3 = t2 + SignedDuration::from_mins(5);
    assert_eq!(
        atr::prompt_alert::take_report(&hub.db, "host-a", Some(&p_auth), None, t3).unwrap(),
        1
    );
    let h = hub.clone();
    tokio::task::spawn_blocking(move || {
        let c = h.config.snapshot();
        atr::prompt_alert::hub::flush_hub_alerts_with_timeout(&h.db, &h.serve, &c, t3, None);
    })
    .await
    .unwrap();
    assert!(hub
        .db
        .meta_with_prefix("prompt_alert_outbox:")
        .unwrap()
        .is_empty());
    assert_eq!(sl_count.load(std::sync::atomic::Ordering::SeqCst), 1);
}

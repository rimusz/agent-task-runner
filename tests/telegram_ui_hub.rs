//! #258: the real `atr serve --role worker` with a Telegram bot, on a host
//! that also has a hub service's `hub.toml`. `/ui` must send the hub's
//! `[dashboard] public_url`, not the worker's.
//!
//! Telegram is a fake HTTP server in this process (`[telegram] api_base`);
//! every path the worker touches is inside the test's temp dir.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::Uri;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "ui-hub-test-token";
const WORKER_URL: &str = "https://worker.example.ts.net/";
const HUB_URL: &str = "https://hub.example.ts.net:8443/";

/// A running `atr serve`, stopped when dropped.
struct Serve {
    child: Child,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Default)]
struct FakeTg {
    updates: Arc<Mutex<Vec<Value>>>,
    sent: Arc<Mutex<Vec<Value>>>,
}

async fn telegram_api(uri: Uri, State(fake): State<FakeTg>, body: Bytes) -> Json<Value> {
    let prefix = format!("/bot{TOKEN}");
    let Some(rest) = uri.path().strip_prefix(&prefix) else {
        return Json(json!({"ok": false, "error_code": 401}));
    };
    match rest {
        "/getUpdates" => {
            let offset: i64 = uri
                .query()
                .unwrap_or("")
                .split('&')
                .find_map(|p| p.strip_prefix("offset="))
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let mut store = fake.updates.lock().unwrap();
            let mut out = Vec::new();
            store.retain(|u| {
                let due = u["update_id"].as_i64().unwrap_or(0) >= offset;
                if due {
                    out.push(u.clone());
                }
                !due
            });
            Json(json!({"ok": true, "result": out}))
        }
        "/sendMessage" => {
            let payload: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
            fake.sent.lock().unwrap().push(payload);
            Json(json!({"ok": true, "result": {"message_id": 1}}))
        }
        _ => Json(json!({"ok": true, "result": true})),
    }
}

/// A loopback port nothing listens on right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

const PROVIDER: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";

/// The worker's `config.toml`: the Telegram bot is here, as after
/// `atr service install`.
fn write_worker(dir: &Path, port: u16, tg: &str) {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:{port}"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[github]
enabled = false
[mcp]
token_file = "{d}/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/atr.log"
[dashboard]
public_url = "{WORKER_URL}"
[telegram]
enabled = true
bot_token_env = "ATR_UI_HUB_TG_TOKEN"
allowed_chat_ids = [42]
notify_interval = "1s"
daily_summary = ""
api_base = "http://{tg}"
{PROVIDER}
"#,
            d = dir.display(),
        ),
    )
    .unwrap();
}

/// The hub service's `hub.toml` beside it. No hub process runs in this test:
/// the worker only reads the file.
fn write_hub(dir: &Path, worker_port: u16, dashboard: &str) {
    std::fs::write(
        dir.join("hub.toml"),
        format!(
            r#"
listen = "127.0.0.1:{hub_port}"
state_db = "{d}/hub/hub-state.db"
{dashboard}
[telegram]
enabled = false
[hub]
enabled = true
[[worker]]
name = "here"
status_url = "http://127.0.0.1:{worker_port}/status"
{PROVIDER}
"#,
            hub_port = free_port(),
            d = dir.display(),
        ),
    )
    .unwrap();
}

fn serve_worker(dir: &Path, port: u16) -> Serve {
    let child = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args(["serve", "--role", "worker"])
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env("ATR_UI_HUB_TG_TOKEN", TOKEN)
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start atr serve");
    let s = Serve { child };
    let health = format!("http://127.0.0.1:{port}/health");
    let start = Instant::now();
    while !tokio::task::block_in_place(|| ureq::get(&health).call().is_ok()) {
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "the worker did not listen\n{}",
            log_tail(dir)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    s
}

fn log_tail(dir: &Path) -> String {
    let log = std::fs::read_to_string(dir.join("atr.log")).unwrap_or_default();
    let tail: Vec<&str> = log.lines().rev().take(40).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// Send `/ui` from the allowed chat and return the bot's answer to it.
async fn ask_ui(fake: &FakeTg, update_id: i64, dir: &Path) -> Value {
    let seen = fake.sent.lock().unwrap().len();
    fake.updates.lock().unwrap().push(json!({
        "update_id": update_id,
        "message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "text": "/ui"}
    }));
    let start = Instant::now();
    loop {
        let sent = fake.sent.lock().unwrap().clone();
        if let Some(m) = sent.iter().skip(seen).find(|m| {
            m["text"]
                .as_str()
                .is_some_and(|t| t.contains("atr dashboard"))
        }) {
            return m.clone();
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no /ui answer; sent={sent:?}\n{}",
            log_tail(dir)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui_from_the_worker_bot_sends_the_hub_public_url() {
    let fake = FakeTg::default();
    let app = Router::new()
        .fallback(telegram_api)
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tg = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let port = free_port();
    write_worker(dir, port, &tg);
    write_hub(
        dir,
        port,
        &format!("[dashboard]\npublic_url = \"{HUB_URL}\""),
    );
    let _worker = serve_worker(dir, port);

    // hub.toml has the key: the hub's address, as a link and as the button.
    let m = ask_ui(&fake, 10, dir).await;
    let text = m["text"].as_str().unwrap();
    assert_eq!(m["chat_id"], json!(42));
    assert!(text.contains(HUB_URL), "{text}");
    assert!(!text.contains(WORKER_URL), "{text}");
    assert!(!text.contains("Local only"), "{text}");
    let markup = m["reply_markup"].to_string();
    assert!(markup.contains(HUB_URL), "{markup}");

    // The key is read at each `/ui`: no restart after hub.toml changes.
    // Without it in hub.toml the worker's own key is the link.
    write_hub(dir, port, "");
    let m = ask_ui(&fake, 11, dir).await;
    let text = m["text"].as_str().unwrap();
    assert!(text.contains(WORKER_URL), "{text}");

    // No hub service on this host: the worker's own key, as before.
    std::fs::remove_file(dir.join("hub.toml")).unwrap();
    let m = ask_ui(&fake, 12, dir).await;
    assert!(m["text"].as_str().unwrap().contains(WORKER_URL), "{m}");
    for m in fake.sent.lock().unwrap().iter() {
        assert!(!m.to_string().contains(TOKEN), "the bot token leaked: {m}");
    }
}

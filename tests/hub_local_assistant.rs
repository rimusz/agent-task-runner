//! #549: the real `atr serve --role hub` with `[hub] assistant_worker =
//! "local"` answers a Telegram chat message itself: its scheduler runs the
//! assistant turn on the hub's own (fake) `claude` and its bot sends the
//! answer. The only `[[worker]]` is down, so nothing could have gone to a
//! worker.
//!
//! Telegram is a fake HTTP server in this process (`[telegram] api_base`);
//! every path the hub touches is inside the test's temp dir.

mod serve_child;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::Uri;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TOKEN: &str = "hub-local-test-token";
const ANSWER: &str = "MARK-HUB-LOCAL the hub answered this itself";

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
        "/sendMessage" | "/editMessageText" => {
            let payload: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
            fake.sent.lock().unwrap().push(payload);
            Json(json!({"ok": true, "result": {"message_id": 7}}))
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

/// `bin/claude` (the fake agent) and its `fake/` state: answer every turn
/// with [`ANSWER`].
fn fake_claude(dir: &Path) {
    let bin = dir.join("bin");
    let fake = dir.join("fake");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&fake).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-agent.sh");
    let dest = bin.join("claude");
    std::fs::copy(&script, &dest).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(fake.join("claude.behavior"), "assistant").unwrap();
    std::fs::write(fake.join("assistant.txt"), ANSWER).unwrap();
}

fn write_hub(dir: &Path, port: u16, tg: &str) {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    std::fs::write(
        dir.join("hub.toml"),
        format!(
            r#"
listen = "127.0.0.1:{port}"
state_db = "{d}/hub/hub-state.db"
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
[telegram]
enabled = true
bot_token_env = "ATR_HUB_LOCAL_TG_TOKEN"
allowed_chat_ids = [42]
notify_interval = "1s"
daily_summary = ""
api_base = "http://{tg}"
[telegram.assistant]
enabled = true
provider = "claude"
[hub]
enabled = true
assistant_worker = "local"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:{dead}/status"
[[provider]]
name = "claude"
kind = "claude"
cli = "{d}/bin/claude"
"#,
            d = dir.display(),
            dead = free_port(),
        ),
    )
    .unwrap();
}

fn serve_hub(dir: &Path, port: u16) -> Serve {
    let child = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(dir.join("hub.toml"))
        .args(["serve", "--role", "hub"])
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env("ATR_HUB_LOCAL_TG_TOKEN", TOKEN)
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_FAKE_DIR")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(serve_child::stderr_file(dir))
        .spawn()
        .expect("start atr serve");
    let mut s = Serve { child };
    tokio::task::block_in_place(|| {
        serve_child::wait_listening(
            &mut s.child,
            &format!("http://127.0.0.1:{port}"),
            "the hub",
            &serve_child::Said::in_dir(dir),
        )
    });
    s
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_with_a_local_assistant_answers_chat_itself() {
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
    fake_claude(dir);
    write_hub(dir, port, &tg);
    let _hub = serve_hub(dir, port);

    fake.updates.lock().unwrap().push(json!({
        "update_id": 10,
        "message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "text": "hello from the chat"}
    }));
    let said = serve_child::Said::in_dir(dir);
    let start = Instant::now();
    let answer = loop {
        let sent = fake.sent.lock().unwrap().clone();
        if let Some(m) = sent.iter().find(|m| {
            m["text"]
                .as_str()
                .is_some_and(|t| t.contains("MARK-HUB-LOCAL"))
        }) {
            break m.clone();
        }
        assert!(
            start.elapsed() < serve_child::WAIT_LIMIT,
            "no answer from the hub; sent={sent:?}\n{}",
            said.tail()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(answer["chat_id"], json!(42));
    let all = fake.sent.lock().unwrap().clone();
    for m in &all {
        let t = m["text"].as_str().unwrap_or("");
        assert!(!t.contains("runs no tasks"), "{m}");
        assert!(!t.contains("not sent"), "{m}");
        assert!(!t.contains("on worker"), "{m}");
        assert!(!m.to_string().contains(TOKEN), "the bot token leaked: {m}");
    }
    // The turn ran in the hub's own assistant workspace.
    assert!(dir.join("work/_src/assistant/.git").exists());
}

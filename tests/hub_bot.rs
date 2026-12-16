//! #447 part 1: the hub service runs the Telegram bot, and one bot token
//! has one poller. The real `atr serve --role hub` on a `hub.toml` with
//! `[telegram] enabled = true` answers hub commands from chat and refuses
//! task commands (it runs no tasks). A worker started beside it with the
//! same token turned on does not poll and says so in its log; once the hub
//! stops, the worker takes the bot over.
//!
//! Telegram is a fake HTTP server in this process (`[telegram] api_base`);
//! every path the services touch is inside the test's temp dir.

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

const TOKEN: &str = "hub-bot-test-token";
const ENV: &str = "ATR_HUB_BOT_TEST_TG_TOKEN";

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

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

const PROVIDER: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";

fn telegram(tg: &str) -> String {
    format!(
        r#"[telegram]
enabled = true
bot_token_env = "{ENV}"
allowed_chat_ids = [42]
notify_interval = "1s"
daily_summary = ""
api_base = "http://{tg}"
"#
    )
}

/// `config.toml` (the worker) and `hub.toml` (the hub) in one directory,
/// both with the same bot token turned on. Each keeps its own state, log
/// and stderr in a folder of its own.
fn write_configs(dir: &Path, worker_port: u16, hub_port: u16, tg: &str) {
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    for sub in ["home", "worker", "hub"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let d = dir.display();
    let tg = telegram(tg);
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:{worker_port}"
state_db = "{d}/worker/state.db"
worktree_root = "{d}/worker/work"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[github]
enabled = false
[mcp]
token_file = "{d}/worker/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/worker/atr.log"
{tg}
{PROVIDER}
"#
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("hub.toml"),
        format!(
            r#"
listen = "127.0.0.1:{hub_port}"
state_db = "{d}/hub/state.db"
worktree_root = "{d}/hub/work"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[github]
enabled = false
[mcp]
token_file = "{d}/hub/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/hub/atr.log"
{tg}
[hub]
enabled = true
[[worker]]
name = "here"
status_url = "http://127.0.0.1:{worker_port}/status"
{PROVIDER}
"#
        ),
    )
    .unwrap();
}

fn serve(dir: &Path, config: &str, role: &str, sub: &str, port: u16) -> Serve {
    let own = dir.join(sub);
    let child = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(dir.join(config))
        .args(["serve", "--role", role])
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env(ENV, TOKEN)
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(serve_child::stderr_file(&own))
        .spawn()
        .expect("start atr serve");
    let mut s = Serve { child };
    serve_child::wait_listening(
        &mut s.child,
        &format!("http://127.0.0.1:{port}"),
        role,
        &serve_child::Said::in_dir(&own),
    );
    s
}

fn said(dir: &Path, sub: &str) -> String {
    let own = dir.join(sub);
    format!(
        "{}\n{}",
        std::fs::read_to_string(own.join("atr.log")).unwrap_or_default(),
        std::fs::read_to_string(own.join(serve_child::STDERR_FILE)).unwrap_or_default()
    )
}

fn wait_for(what: &str, dir: &Path, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(
            start.elapsed() < serve_child::WAIT_LIMIT,
            "{what}\n--- hub ---\n{}\n--- worker ---\n{}",
            said(dir, "hub"),
            said(dir, "worker")
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Send `text` from the allowed chat; return the first answer that
/// contains `want`.
fn ask(fake: &FakeTg, dir: &Path, update_id: i64, text: &str, want: &str) -> String {
    let seen = fake.sent.lock().unwrap().len();
    fake.updates.lock().unwrap().push(json!({
        "update_id": update_id,
        "message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "text": text}
    }));
    let mut got = String::new();
    wait_for(&format!("no answer to {text:?} with {want:?}"), dir, || {
        let sent = fake.sent.lock().unwrap();
        if let Some(t) = sent
            .iter()
            .skip(seen)
            .filter_map(|m| m["text"].as_str())
            .find(|t| t.contains(want))
        {
            got = t.to_string();
            return true;
        }
        false
    });
    got
}

const BUSY: &str = "already receives for this bot token";

#[test]
fn the_hub_runs_the_bot_and_a_second_poller_on_the_token_stands_by() {
    let fake = FakeTg::default();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let tg = {
        let app = Router::new()
            .fallback(telegram_api)
            .with_state(fake.clone());
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        rt.spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        addr
    };

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let (worker_port, hub_port) = (free_port(), free_port());
    write_configs(dir, worker_port, hub_port, &tg);

    // The hub first: it takes the bot.
    let hub = serve(dir, "hub.toml", "hub", "hub", hub_port);
    let out = ask(&fake, dir, 10, "/workers", "/hosts");
    assert!(!out.contains(TOKEN), "{out}");
    // Task commands go to a worker; none is up yet, so nothing is queued.
    let out = ask(
        &fake,
        dir,
        11,
        "/add fix the flaky test",
        "nothing was queued",
    );
    assert!(out.contains("worker"), "{out}");

    // The worker with the same token on: it does not poll, and says why.
    let _worker = serve(dir, "config.toml", "worker", "worker", worker_port);
    wait_for("the worker never said the token is taken", dir, || {
        said(dir, "worker").contains(BUSY)
    });
    assert!(!said(dir, "hub").contains(BUSY), "the hub kept the bot");
    // The hub still answers.
    ask(&fake, dir, 12, "/workers", "/hosts");

    // The hub stops: the lock goes with it, and the worker takes the bot.
    drop(hub);
    wait_for("the worker never took the bot over", dir, || {
        said(dir, "worker").contains("this one receives now")
    });
    // A worker runs tasks: no hub-only answer from it.
    let out = ask(&fake, dir, 13, "/add fix the flaky test", "");
    assert!(!out.contains("runs no tasks"), "{out}");

    for m in fake.sent.lock().unwrap().iter() {
        assert!(!m.to_string().contains(TOKEN), "the bot token leaked: {m}");
    }
    drop(rt);
}

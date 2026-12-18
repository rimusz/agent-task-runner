use super::*;
use crate::app::Shared;
use crate::config::{SlackConfig, TelegramAlerts};
use crate::notify::{self, Event};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn fake_bot_token(suffix: &str) -> String {
    format!("{}b-1111111111-2222222222-{suffix}", "xox")
}

fn fake_app_token(suffix: &str) -> String {
    format!("{}p-1-A0123456789-9999999999999-{suffix}", "xap")
}

fn fake_gh_token() -> String {
    format!("{}_abcdefghijklmnopqrstuvwxyz012345", "ghp")
}

fn fake_sk_token() -> String {
    format!("{}-1234567890abcdefghijklmno", "sk")
}

fn shared_with(extra: &str) -> (Arc<Shared>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().display().to_string();
    let dbp = dir.path().join("s.db");
    let cfg = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[github]
poll_interval = "60s"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
        db = dbp.display(),
        extra = extra.replace("{root}", &root),
    );
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let path = dir.path().join("c.toml");
    std::fs::write(&path, &cfg).unwrap();
    let parsed = crate::config::parse_config_toml(&cfg).unwrap();
    let shared = Shared::from_config(path, parsed).unwrap();
    (shared, dir)
}

fn slack_dm_envelope(user: &str, channel: &str, text: &str) -> Value {
    json!({
        "envelope_id": "env-1",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "channel_type": "im",
                "channel": channel,
                "user": user,
                "text": text,
                "ts": "1700000000.000100"
            }
        }
    })
}

fn slack_action_envelope(user: &str, channel: &str, is_im: Option<bool>, value: &str) -> Value {
    let mut ch = json!({"id": channel});
    if let Some(im) = is_im {
        ch["is_im"] = json!(im);
    }
    json!({
        "envelope_id": "env-2",
        "type": "interactive",
        "payload": {
            "type": "block_actions",
            "user": {"id": user},
            "channel": ch,
            "message": {"ts": "1700000000.000200"},
            "actions": [{"action_id": "atr_0_0", "value": value}]
        }
    })
}

fn find_button_value(out: &SlackOutgoing, prefix: &str) -> Option<String> {
    let blocks = out.blocks.as_ref()?.as_array()?;
    for block in blocks {
        if block.get("type").and_then(|v| v.as_str()) == Some("actions") {
            if let Some(els) = block.get("elements").and_then(|v| v.as_array()) {
                for el in els {
                    if let Some(val) = el.get("value").and_then(|v| v.as_str()) {
                        if val.starts_with(prefix) {
                            return Some(val.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

type CapturedRequests = Arc<Mutex<Vec<(String, String)>>>;

/// Start a tiny one-shot/multi-request local mock Slack HTTP server.
fn start_mock_slack_http(
    status: u16,
    response_body: String,
    max_requests: usize,
) -> (String, CapturedRequests, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(false).unwrap();
    let received: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = Arc::clone(&received);
    let handle = std::thread::spawn(move || {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut content_len = 0usize;
            let mut header_end = None;
            while let Ok(n) = stream.read(&mut tmp) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if buf.len() >= he + content_len {
                        break;
                    }
                }
            }
            let req_str = String::from_utf8_lossy(&buf).to_string();
            let first_line = req_str.lines().next().unwrap_or("").to_string();
            let body = header_end
                .map(|he| String::from_utf8_lossy(&buf[he..]).to_string())
                .unwrap_or_default();
            rec_clone.lock().unwrap().push((first_line, body));
            let reason = if status == 200 { "OK" } else { "ERROR" };
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), received, handle)
}

#[test]
fn config_default_off_and_rejects_raw_tokens() {
    let (shared, _dir) = shared_with("");
    let cfg = shared.config.read().unwrap().clone();
    assert!(!cfg.slack.enabled);
    assert!(cfg.slack.allowed_user_ids.is_empty());
    assert!(cfg.slack.events.is_empty());
    assert!(cfg.slack.alerts.channel.is_empty());
    assert_eq!(cfg.slack.alerts.mode, TelegramAlerts::All);
    assert_eq!(cfg.slack.bot_token_env, "ATR_SLACK_BOT_TOKEN");
    assert_eq!(cfg.slack.app_token_env, "ATR_SLACK_APP_TOKEN");

    // Raw token keys in [slack] must be rejected at config load.
    let bad = format!(
        r#"
repo_path = "/tmp/r"
[slack]
enabled = true
bot_token = "{}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
        fake_bot_token("abcdefghijklmnop")
    );
    let err = crate::config::parse_config_toml(&bad)
        .unwrap_err()
        .to_string();
    assert!(err.contains("looks like a secret"), "{err}");

    let bad_app = format!(
        r#"
repo_path = "/tmp/r"
[slack]
enabled = true
app_token = "{}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
        fake_app_token("abcdef0123456789")
    );
    let err2 = crate::config::parse_config_toml(&bad_app)
        .unwrap_err()
        .to_string();
    assert!(err2.contains("looks like a secret"), "{err2}");

    // Unknown slack event name fails at load.
    let bad_ev = r#"
repo_path = "/tmp/r"
[slack]
enabled = true
events = ["not_a_real_event"]
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#;
    let err3 = crate::config::parse_config_toml(bad_ev)
        .unwrap_err()
        .to_string();
    assert!(err3.contains("unknown slack.events"), "{err3}");
}

#[test]
fn allow_list_and_dm_only_enforced() {
    let cfg = SlackConfig {
        enabled: true,
        allowed_user_ids: vec!["U_OWNER".into()],
        mention_channels: vec![
            "C42".into(),
            "G42".into(),
            "CPUB1".into(),
            "GPRIV1".into(),
            "GMPIM1".into(),
            "C_UNKNOWN1".into(),
            "D777".into(),
        ],
        ..SlackConfig::default()
    };

    // Allow-listed user in DM is served.
    let ok = slack_dm_envelope("U_OWNER", "D12345", "/status");
    assert_eq!(
        parse_inbound(&cfg, &ok),
        Some(Inbound::Message {
            channel: "D12345".into(),
            user: "U_OWNER".into(),
            text: "/status".into(),
            thread: None,
        })
    );

    // Non-listed user in DM is ignored.
    let stranger = slack_dm_envelope("U_STRANGER", "D12345", "/status");
    assert!(parse_inbound(&cfg, &stranger).is_none());

    // Public channel message from allow-listed user is ignored.
    let pub_ch = json!({
        "envelope_id": "e",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "channel_type": "channel",
                "channel": "C12345",
                "user": "U_OWNER",
                "text": "/status"
            }
        }
    });
    assert!(parse_inbound(&cfg, &pub_ch).is_none());

    // Private channel ("group") message from allow-listed user is ignored.
    let priv_ch = json!({
        "envelope_id": "e",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "channel_type": "group",
                "channel": "G12345",
                "user": "U_OWNER",
                "text": "/status"
            }
        }
    });
    assert!(parse_inbound(&cfg, &priv_ch).is_none());

    // Group DM ("mpim") message from allow-listed user is ignored.
    let mpim = json!({
        "envelope_id": "e",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "channel_type": "mpim",
                "channel": "G99999",
                "user": "U_OWNER",
                "text": "/status"
            }
        }
    });
    assert!(parse_inbound(&cfg, &mpim).is_none());

    // Bot message / edit subtype is ignored even in DM.
    let bot_msg = json!({
        "envelope_id": "e",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "channel_type": "im",
                "channel": "D12345",
                "user": "U_OWNER",
                "bot_id": "B001",
                "text": "/status"
            }
        }
    });
    assert!(parse_inbound(&cfg, &bot_msg).is_none());

    let edited = json!({
        "envelope_id": "e",
        "type": "events_api",
        "payload": {
            "event": {
                "type": "message",
                "subtype": "message_changed",
                "channel_type": "im",
                "channel": "D12345",
                "user": "U_OWNER",
                "text": "/status"
            }
        }
    });
    assert!(parse_inbound(&cfg, &edited).is_none());

    // Interactive action: DM + allow-listed user allowed; non-listed or channel rejected.
    assert!(parse_inbound(
        &cfg,
        &slack_action_envelope("U_OWNER", "D12345", Some(true), "y:1")
    )
    .is_some());
    assert!(parse_inbound(
        &cfg,
        &slack_action_envelope("U_STRANGER", "D12345", Some(true), "y:1")
    )
    .is_none());
    assert!(parse_inbound(
        &cfg,
        &slack_action_envelope("U_OWNER", "C12345", Some(false), "y:1")
    )
    .is_none());
    assert!(parse_inbound(
        &cfg,
        &slack_action_envelope("U_OWNER", "C12345", None, "y:1")
    )
    .is_none());
    assert!(parse_inbound(
        &cfg,
        &slack_action_envelope("U_OWNER", "G12345", None, "y:1")
    )
    .is_none());

    // Empty allow-list ignores everyone.
    let empty = SlackConfig {
        enabled: true,
        allowed_user_ids: vec![],
        ..SlackConfig::default()
    };
    assert!(parse_inbound(&empty, &ok).is_none());
}

#[test]
fn side_effect_commands_require_confirm_and_stale_confirm_expires() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, _dir) = shared_with(
        r#"
[slack]
enabled = true
allowed_user_ids = ["U_OWNER"]
[telegram.assistant]
enabled = true
providers = ["grok", "claude"]
[telegram.agent]
enabled = true
name = "Atr"
allow_issue_labels = true
[telegram.agent.memory]
enabled = true
dir = "{root}/mem"
[[repo]]
name = "demo"
path = "{root}"
github = "acme/demo"
enabled = true
"#,
    );

    // 1. /add creates pending Confirm and queues nothing until confirmed.
    let outs = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_MAIN", "/add demo fix bug"),
    );
    assert_eq!(outs.len(), 1);
    assert!(
        outs[0].text.contains("Queue this task?"),
        "{}",
        outs[0].text
    );
    let y_add = find_button_value(&outs[0], "y:").expect("confirm button");
    assert!(find_button_value(&outs[0], "n:").is_some(), "cancel button");
    assert!(
        shared.db.list_tasks().unwrap().is_empty(),
        "must not queue before confirm"
    );

    // Wrong user clicking Confirm is ignored.
    let ignored = handle_envelope(
        &shared,
        &slack_action_envelope("U_OTHER", "D_MAIN", Some(true), &y_add),
    );
    assert!(ignored.is_empty());
    assert!(shared.db.list_tasks().unwrap().is_empty());

    // Confirming from a different DM channel is rejected (chat_id mismatch).
    let wrong_dm = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_OTHER", Some(true), &y_add),
    );
    assert!(wrong_dm[0].text.contains("Expired"), "{}", wrong_dm[0].text);
    assert!(shared.db.list_tasks().unwrap().is_empty());

    // Re-propose /add and confirm from the same DM.
    let outs = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_MAIN", "/add demo fix bug"),
    );
    let y_add = find_button_value(&outs[0], "y:").unwrap();
    let done = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y_add),
    );
    assert!(done[0].text.contains("Confirmed"), "{}", done[0].text);
    assert_eq!(done[0].update_ts.as_deref(), Some("1700000000.000200"));
    assert_eq!(done[0].blocks, Some(json!([])));
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].source_kind, "slack");
    assert_eq!(tasks[0].output_spec, "D_MAIN");

    // Double-click cannot re-run.
    let dup = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y_add),
    );
    assert!(dup[0].text.contains("Expired"), "{}", dup[0].text);
    assert_eq!(shared.db.list_tasks().unwrap().len(), 1);

    // 2. /pause creates pending Confirm; stale confirm expires and does nothing.
    assert!(!shared.intake_paused.load(Ordering::Relaxed));
    let pause_out = handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D_MAIN", "/pause"));
    let y_pause = find_button_value(&pause_out[0], "y:").expect("pause confirm button");
    let pause_id: u64 = y_pause.strip_prefix("y:").unwrap().parse().unwrap();
    assert!(!shared.intake_paused.load(Ordering::Relaxed));

    // Expire it and click Confirm -> Expired, intake still NOT paused!
    crate::telegram::expire_pending_for_test(pause_id);
    let expired = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y_pause),
    );
    assert!(expired[0].text.contains("Expired"), "{}", expired[0].text);
    assert!(!shared.intake_paused.load(Ordering::Relaxed));

    // Fresh /pause -> Cancel -> intake still NOT paused!
    let pause_out2 = handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D_MAIN", "/pause"));
    let n_pause = find_button_value(&pause_out2[0], "n:").unwrap();
    let cancelled = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &n_pause),
    );
    assert!(
        cancelled[0].text.contains("Cancelled"),
        "{}",
        cancelled[0].text
    );
    assert!(!shared.intake_paused.load(Ordering::Relaxed));

    // Fresh /pause -> Confirm -> intake IS paused!
    let pause_out3 = handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D_MAIN", "/pause"));
    let y_pause3 = find_button_value(&pause_out3[0], "y:").unwrap();
    let confirmed = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y_pause3),
    );
    assert!(
        confirmed[0].text.contains("intake paused"),
        "{}",
        confirmed[0].text
    );
    assert!(shared.intake_paused.load(Ordering::Relaxed));

    // 3. /remember in Slack creates pending Confirm and writes nothing until confirmed.
    let cfg = shared.config.read().unwrap().clone();
    let rem_out = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_MAIN", "/remember deploys on Tuesday"),
    );
    let y_rem = find_button_value(&rem_out[0], "y:").expect("remember confirm button");
    let before_mem = std::fs::read_to_string(cfg.telegram.agent.memory.dir.join("MEMORY.md"))
        .unwrap_or_default();
    assert!(
        !before_mem.contains("deploys on Tuesday"),
        "must not write fact before confirm: {before_mem}"
    );
    let rem_done = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y_rem),
    );
    assert!(
        rem_done[0].text.contains("Confirmed"),
        "{}",
        rem_done[0].text
    );
    let mem_text =
        std::fs::read_to_string(cfg.telegram.agent.memory.dir.join("MEMORY.md")).unwrap();
    assert!(mem_text.contains("deploys on Tuesday"), "{mem_text}");

    // /remember refuses secrets before Confirm.
    let secret_rem = format!("/remember secret {}", fake_bot_token("abcdefghijklmnop"));
    let bad_rem = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_MAIN", &secret_rem),
    );
    assert!(
        bad_rem[0].text.contains("looks like a secret"),
        "{}",
        bad_rem[0].text
    );
    assert!(find_button_value(&bad_rem[0], "y:").is_none());

    // 4. /retry creates pending Confirm and does nothing until confirmed.
    let key = tasks[0].key.clone();
    shared.db.set_status(&key, "failed").unwrap();
    let retry_out = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_MAIN", &format!("/retry {key}")),
    );
    let y_retry = find_button_value(&retry_out[0], "y:").expect("retry confirm button");
    assert_eq!(shared.db.get_task(&key).unwrap().unwrap().status, "failed");
    let retry_done = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y_retry),
    );
    assert!(
        retry_done[0].text.contains("retried"),
        "{}",
        retry_done[0].text
    );
    assert_eq!(shared.db.get_task(&key).unwrap().unwrap().status, "queued");
}

#[test]
fn label_command_in_slack_creates_pending_confirm() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, _dir) = shared_with(
        r#"
[hub]
enabled = true
intake_labels = ["atr:test"]
[[worker]]
name = "w1"
status_url = "http://127.0.0.1:7420/status"
local = true
[slack]
enabled = true
allowed_user_ids = ["U_OWNER"]
[telegram.agent]
enabled = true
name = "Atr"
allow_issue_labels = true
[[repo]]
name = "demo"
path = "{root}"
github = "acme/demo"
label = "for:atr"
enabled = true
"#,
    );
    let out = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_LABEL", "/label demo 77 atr:test"),
    );
    assert_eq!(out.len(), 1);
    let y = find_button_value(&out[0], "y:").expect("label confirm button");
    assert!(
        find_button_value(&out[0], "n:").is_some(),
        "label cancel button"
    );
    let id: u64 = y.strip_prefix("y:").unwrap().parse().unwrap();
    // Stale label confirm expires cleanly without calling gh.
    crate::telegram::expire_pending_for_test(id);
    let expired = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_LABEL", Some(true), &y),
    );
    assert!(expired[0].text.contains("Expired"), "{}", expired[0].text);
}

#[test]
fn slack_chat_uses_same_agent_persona_and_memory() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (shared, dir) = shared_with(
        r#"
[slack]
enabled = true
allowed_user_ids = ["U_OWNER"]
[telegram.assistant]
enabled = true
providers = ["grok", "claude"]
[telegram.agent]
enabled = true
name = "AtrBot"
personality = "concise hub operator"
[telegram.agent.memory]
enabled = true
dir = "{root}/mem"
context_files = ["{root}/brain.md"]
"#,
    );
    std::fs::write(dir.path().join("brain.md"), "shared brain context line\n").unwrap();

    // Plain-text DM queues sl_<channel> assistant session.
    let outs = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_CHAT", "what is queued?"),
    );
    assert_eq!(outs.len(), 1);
    assert!(outs[0].text.contains("AtrBot"), "{}", outs[0].text);
    let key = assistant_task_key("D_CHAT", None);
    assert_eq!(key, "sl_D_CHAT");
    assert!(crate::telegram::is_assistant_key(&key));
    let task = shared
        .db
        .get_task(&key)
        .unwrap()
        .expect("assistant task queued");
    assert_eq!(task.source_kind, "slack");

    // Same persona + shared notes context_files are injected for the assistant.
    let cfg = shared.config.read().unwrap().clone();
    let mut prefix = String::new();
    crate::telegram::extend_assistant_prefix(&cfg, &mut prefix);
    assert!(prefix.contains("Name: AtrBot"), "{prefix}");
    assert!(prefix.contains("concise hub operator"), "{prefix}");
    // Stable context (memory, context files) is in the cached prefix.
    assert!(prefix.contains("shared brain context line"), "{prefix}");

    // Assistant reply parses ATR: commands into Confirm buttons on Slack.
    let run_id = shared.db.start_run(&key, "grok", "").unwrap();
    shared
        .db
        .insert_event(
            run_id,
            "assistant",
            &json!({"text": "I can pause intake for you.\nATR: /pause"}).to_string(),
        )
        .unwrap();
    shared.db.finish_run(run_id, "success", Some(0)).unwrap();
    let reply_outs =
        crate::telegram::assistant_reply_for_slack(&shared, "D_CHAT", &key, run_id, "success");
    assert_eq!(reply_outs.len(), 2);
    assert!(
        reply_outs[0].text.contains("pause intake"),
        "{}",
        reply_outs[0].text
    );
    let slack_confirm = format::outgoing_to_slack(&reply_outs[1], "D_CHAT", None, &[]);
    assert!(find_button_value(&slack_confirm, "y:").is_some());
}

#[test]
fn alert_sink_filters_like_telegram_and_failure_does_not_block() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var(
        "ATR_TEST_SLACK_ALERT_BOT",
        fake_bot_token("testalerttoken12345"),
    );

    // 1. Empty events matches Telegram: every standard event, not opt-in cache_miss.
    let mut sc = SlackConfig {
        enabled: true,
        bot_token_env: "ATR_TEST_SLACK_ALERT_BOT".into(),
        alerts: crate::config::SlackAlertsConfig {
            channel: "C_ALERTS".into(),
            mode: TelegramAlerts::All,
        },
        ..SlackConfig::default()
    };
    for e in Event::ALL {
        assert_eq!(allows_event(&sc, *e), !e.is_opt_in(), "{}", e.as_str());
        assert_eq!(
            should_deliver(&sc, *e, false, false),
            !e.is_opt_in(),
            "{}",
            e.as_str()
        );
        assert!(!should_deliver(&sc, *e, false, true), "shadow must skip");
    }
    assert!(!allows_event(&sc, Event::CacheMiss));
    sc.events = notify::parse_event_names_in(&["cache_miss".into()], "slack.events").unwrap();
    assert!(allows_event(&sc, Event::CacheMiss));
    assert!(should_deliver(&sc, Event::CacheMiss, false, false));
    sc.events.clear();

    // 2. Non-empty events matches Telegram semantics (stalled admits cap_reached).
    sc.events =
        notify::parse_event_names_in(&["failed".into(), "stalled".into()], "slack.events").unwrap();
    assert!(allows_event(&sc, Event::Failed));
    assert!(allows_event(&sc, Event::Stalled));
    assert!(allows_event(&sc, Event::CapReached));
    assert!(!allows_event(&sc, Event::Start));
    assert!(!allows_event(&sc, Event::Finished));
    assert!(!allows_event(&sc, Event::Hook));

    // 3. Failure-only mode matches Telegram alerts = "failures".
    sc.events.clear();
    sc.alerts.mode = TelegramAlerts::Failures;
    assert!(should_deliver(&sc, Event::Failed, true, false));
    assert!(should_deliver(&sc, Event::NeedsAttention, true, false));
    assert!(should_deliver(&sc, Event::Held, true, false));
    assert!(should_deliver(&sc, Event::CapReached, true, false));
    assert!(!should_deliver(&sc, Event::CapReached, false, false));
    assert!(!should_deliver(&sc, Event::Finished, false, false));
    assert!(!should_deliver(&sc, Event::Start, false, false));
    assert!(!should_deliver(&sc, Event::CacheMiss, false, false));

    // 4. End-to-end post to mock HTTP server: one event = one message, unfiltered alerts bypass events.
    let (base, received, handle) = start_mock_slack_http(
        200,
        r#"{"ok":true,"ts":"1700000001.000100"}"#.to_string(),
        2,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_ALERT_BOT"
events = ["failed"]
api_base = "{base}"
[slack.alerts]
channel = "C_ALERTS"
"#
    ));
    let cfg = shared.config.read().unwrap().clone();
    // Filtered out event (Start) -> does NOT post.
    notify::emit(&cfg, Event::Start, "started t1", false, None);
    // Allowed event (Failed) -> posts once.
    notify::emit(&cfg, Event::Failed, "failed t1 (boom)", false, None);
    // Unfiltered alert (token expiry) -> posts even though not in `events`.
    send_unfiltered_alert(&cfg, "GitHub token expires in 3 days");

    let deadline = Instant::now() + Duration::from_secs(5);
    while received.lock().unwrap().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = handle.join();
    let msgs = received.lock().unwrap().clone();
    assert_eq!(msgs.len(), 2, "expected exactly 2 posts, got {msgs:?}");
    let bodies: Vec<String> = msgs.iter().map(|(_, b)| b.clone()).collect();
    assert!(
        bodies
            .iter()
            .any(|b| b.contains("failed t1 (boom)") && b.contains("C_ALERTS")),
        "{bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b.contains("GitHub token expires")),
        "{bodies:?}"
    );

    // 5. Failing post returns an error synchronously and never panics or blocks async caller.
    let (bad_base, _rec2, handle2) = start_mock_slack_http(
        500,
        r#"{"ok":false,"error":"internal_error"}"#.to_string(),
        1,
    );
    let mut bad_sc = cfg.slack.clone();
    bad_sc.api_base = bad_base;
    let err = post_alert_sync(&bad_sc, "hello").unwrap_err();
    assert!(err.contains("HTTP 500"), "{err}");
    assert!(!err.contains("testalerttoken12345"), "{err}");
    let _ = handle2.join();

    // Closed port: async notify_event returns immediately without blocking!
    let dead_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let mut dead_cfg = cfg.clone();
    dead_cfg.slack.api_base = format!("http://127.0.0.1:{dead_port}");
    let t0 = Instant::now();
    notify::emit(&dead_cfg, Event::Failed, "failed non-blocking", false, None);
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "notify::emit blocked for {:?}",
        t0.elapsed()
    );
}

#[test]
fn redaction_and_token_never_leaks_in_doctor_logs_or_status_json() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bot_tok = fake_bot_token("SuperSecretBotTokenValue99");
    let app_tok = fake_app_token("supersecretapptokenvalue99");
    let gh_tok = fake_gh_token();
    let sk_tok = fake_sk_token();
    std::env::set_var("ATR_TEST_REDACT_SLACK_BOT", &bot_tok);
    std::env::set_var("ATR_TEST_REDACT_SLACK_APP", &app_tok);

    // 1. Outbound text redaction covers Slack tokens, GitHub tokens, sk- keys, Bearer, env assignments.
    let dirty = format!(
        "bot={bot_tok} app={app_tok} gh={gh_tok} sk={sk_tok} auth=Bearer supersecrettokenvalue1234"
    );
    let clean = sanitize(&dirty, &[&bot_tok, &app_tok]);
    assert!(!clean.contains("SuperSecretBotTokenValue99"), "{clean}");
    assert!(!clean.contains("supersecretapptokenvalue99"), "{clean}");
    assert!(!clean.contains("xoxb-"), "{clean}");
    assert!(!clean.contains("xapp-"), "{clean}");
    assert!(!clean.contains("ghp_"), "{clean}");
    assert!(!clean.contains("sk-123456"), "{clean}");
    assert!(!clean.contains("supersecrettokenvalue1234"), "{clean}");
    assert!(clean.contains("***"), "{clean}");

    // 2. Doctor check (reachable): shows token present, reachable, allow-list set; NEVER leaks tokens!
    let (ok_base, _rec_ok, h_ok) = start_mock_slack_http(
        200,
        r#"{"ok":true,"team":"Acme","user":"atrbot"}"#.to_string(),
        1,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_REDACT_SLACK_BOT"
app_token_env = "ATR_TEST_REDACT_SLACK_APP"
allowed_user_ids = ["U_OWNER"]
api_base = "{ok_base}"
[slack.alerts]
channel = "C_ALERTS"
"#
    ));
    let cfg = shared.config.read().unwrap().clone();
    // The running service has connected (see `doctor_reports_what_the_running_service_sees`).
    write_health(&shared.config_path, 0, None);
    let check_ok = doctor_check(&cfg, &shared.config_path);
    let _ = h_ok.join();
    assert_eq!(check_ok.status, crate::doctor::Status::Ok, "{check_ok:?}");
    assert!(check_ok.detail.contains("socket ok"), "{}", check_ok.detail);
    assert!(
        check_ok.detail.contains("ATR_SLACK")
            || check_ok.detail.contains("ATR_TEST_REDACT_SLACK_BOT"),
        "{}",
        check_ok.detail
    );
    assert!(check_ok.detail.contains("reachable"), "{}", check_ok.detail);
    assert!(
        check_ok.detail.contains("allow-list=1"),
        "{}",
        check_ok.detail
    );
    assert!(!check_ok.detail.contains(&bot_tok), "{}", check_ok.detail);
    assert!(!check_ok.detail.contains(&app_tok), "{}", check_ok.detail);

    // 3. Doctor check (failing server echoing the token!): STILL never leaks tokens!
    let (fail_base, _rec_fail, h_fail) = start_mock_slack_http(
        401,
        format!(r#"{{"ok":false,"error":"invalid_auth {bot_tok} {app_tok}"}}"#),
        1,
    );
    let mut fail_cfg = cfg.clone();
    fail_cfg.slack.api_base = fail_base;
    let check_fail = doctor_check(&fail_cfg, &shared.config_path);
    let _ = h_fail.join();
    assert_eq!(check_fail.status, crate::doctor::Status::Fail);
    assert!(
        !check_fail.detail.contains(&bot_tok),
        "{}",
        check_fail.detail
    );
    assert!(
        !check_fail.detail.contains(&app_tok),
        "{}",
        check_fail.detail
    );
    if let Some(hint) = &check_fail.hint {
        assert!(!hint.contains(&bot_tok), "{hint}");
        assert!(!hint.contains(&app_tok), "{hint}");
    }

    // 4. Health log file, status_json(), and dashboard::snapshot() never leak tokens!
    let _ = std::fs::remove_file(health::state_path(&shared.config_path));
    health::observe_socket(
        &shared.config_path,
        Some(&format!("auth failed with {bot_tok} and {app_tok}")),
    );
    let health_file = std::fs::read_to_string(health::state_path(&shared.config_path)).unwrap();
    assert!(!health_file.contains(&bot_tok), "{health_file}");
    assert!(!health_file.contains(&app_tok), "{health_file}");

    let st_json = shared.status_json().to_string();
    assert!(st_json.contains("slack_health"), "{st_json}");
    assert!(!st_json.contains(&bot_tok), "{st_json}");
    assert!(!st_json.contains(&app_tok), "{st_json}");

    let dash_json = crate::dashboard::snapshot(&shared).to_string();
    assert!(dash_json.contains("slack_health"), "{dash_json}");
    assert!(!dash_json.contains(&bot_tok), "{dash_json}");
    assert!(!dash_json.contains(&app_tok), "{dash_json}");
}

#[test]
fn socket_mode_ws_handshake_ack_ping_and_disconnect() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("ATR_TEST_WS_SLACK_BOT", fake_bot_token("wstesttoken123456"));

    let (http_base, posted, http_handle) = start_mock_slack_http(
        200,
        r#"{"ok":true,"ts":"1700000009.000100"}"#.to_string(),
        1,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_WS_SLACK_BOT"
allowed_user_ids = ["U_OWNER"]
api_base = "{http_base}"
"#
    ));

    // Spin up a local RFC 6455 WebSocket mock server simulating Slack Socket Mode.
    let ws_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let acked = Arc::new(AtomicUsize::new(0));
    let ponged = Arc::new(AtomicUsize::new(0));
    let acked2 = Arc::clone(&acked);
    let ponged2 = Arc::clone(&ponged);

    let ws_server = std::thread::spawn(move || {
        let (mut sock, _) = ws_listener.accept().unwrap();
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
        let mut hdr = Vec::new();
        let mut b = [0u8; 1024];
        while !hdr.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut b).unwrap();
            assert!(n > 0);
            hdr.extend_from_slice(&b[..n]);
        }
        let req = String::from_utf8_lossy(&hdr);
        let key = req
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim().to_string())
            })
            .expect("Sec-WebSocket-Key");
        let accept = ws::accept_key(&key);
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        sock.write_all(resp.as_bytes()).unwrap();

        let send_unmasked = |s: &mut std::net::TcpStream, opcode: u8, data: &[u8]| {
            let mut frame = vec![0x80 | opcode];
            if data.len() < 126 {
                frame.push(data.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(data);
            s.write_all(&frame).unwrap();
            s.flush().unwrap();
        };

        let read_masked = |s: &mut std::net::TcpStream| -> (u8, Vec<u8>) {
            let mut h = [0u8; 2];
            s.read_exact(&mut h).unwrap();
            let opcode = h[0] & 0x0f;
            assert_ne!(h[1] & 0x80, 0, "client frames must be masked");
            let len7 = (h[1] & 0x7f) as usize;
            let len = if len7 < 126 {
                len7
            } else {
                let mut ext = [0u8; 2];
                s.read_exact(&mut ext).unwrap();
                u16::from_be_bytes(ext) as usize
            };
            let mut mask = [0u8; 4];
            s.read_exact(&mut mask).unwrap();
            let mut data = vec![0u8; len];
            if len > 0 {
                s.read_exact(&mut data).unwrap();
                for (i, byte) in data.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
            }
            (opcode, data)
        };

        // 1. Send hello
        send_unmasked(&mut sock, 0x1, br#"{"type":"hello"}"#);
        // 2. Send events_api DM /help and wait for envelope ack
        let ev = slack_dm_envelope("U_OWNER", "D_WS", "/help").to_string();
        send_unmasked(&mut sock, 0x1, ev.as_bytes());
        let (op, ack_data) = read_masked(&mut sock);
        assert_eq!(op, 0x1);
        let ack_json: Value = serde_json::from_slice(&ack_data).unwrap();
        assert_eq!(ack_json["envelope_id"], "env-1");
        acked2.fetch_add(1, Ordering::SeqCst);

        // 3. Send Ping and expect Pong
        send_unmasked(&mut sock, 0x9, b"hb");
        let (op2, pong_data) = read_masked(&mut sock);
        assert_eq!(op2, 0xA);
        assert_eq!(pong_data, b"hb");
        ponged2.fetch_add(1, Ordering::SeqCst);

        // 4. Send disconnect
        send_unmasked(
            &mut sock,
            0x1,
            br#"{"type":"disconnect","reason":"refresh_requested"}"#,
        );
    });

    let ws_url = format!("ws://{ws_addr}/link/?ticket=secret-ticket");
    assert_eq!(ws::redact_ws_url(&ws_url), format!("ws://{ws_addr}/link/"));
    let res = run_socket_session(&shared, &ws_url);
    assert!(res.is_ok(), "{res:?}");
    ws_server.join().unwrap();
    assert_eq!(acked.load(Ordering::SeqCst), 1);
    assert_eq!(ponged.load(Ordering::SeqCst), 1);

    let deadline = Instant::now() + Duration::from_secs(5);
    while posted.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = http_handle.join();
    let msgs = posted.lock().unwrap().clone();
    assert_eq!(
        msgs.len(),
        1,
        "expected /help reply posted to Slack: {msgs:?}"
    );
    assert!(msgs[0].1.contains("D_WS"), "{}", msgs[0].1);

    let health = health_status_json(
        &shared.config.read().unwrap(),
        &shared.config_path,
        Timestamp::now(),
    );
    assert_eq!(health["level"], "ok", "{health}");
}

#[test]
fn telegram_html_converts_cleanly_to_slack_mrkdwn() {
    let html = format!(
        "{}📊 <a href=\"https://atr.example/ui\">atr dashboard</a>\n<b>Bold</b> <i>Italic</i> <code>cmd</code>",
        crate::telegram::HTML_MARK
    );
    let out = format::telegram_html_to_slack_mrkdwn(&html);
    assert!(!out.contains(crate::telegram::HTML_MARK));
    assert!(
        out.contains("<https://atr.example/ui|atr dashboard>"),
        "{out}"
    );
    assert!(out.contains("*Bold*"), "{out}");
    assert!(out.contains("_Italic_"), "{out}");
    assert!(out.contains("`cmd`"), "{out}");
}

/// Write `slack-health.json` the way `atr serve` leaves it: `failures` in a
/// row (0 = connected) and the last error.
fn write_health(config_path: &std::path::Path, failures: u32, last_error: Option<&str>) {
    let now = crate::rfc3339::auto(Timestamp::now());
    let body = json!({
        "consecutive_failures": failures,
        "failing_since": (failures > 0).then(|| now.clone()),
        "last_ok": (failures == 0).then(|| now.clone()),
        "last_error": last_error,
    });
    std::fs::write(health::state_path(config_path), body.to_string()).unwrap();
}

/// Tokens for one test, in `shadow.env` next to the config (no process env,
/// so no `ENV_LOCK`). Returns `(bot, app)`.
fn write_shadow_tokens(
    config_path: &std::path::Path,
    bot_env: &str,
    app_env: &str,
    suffix: &str,
) -> (String, String) {
    let bot = fake_bot_token(&format!("{suffix}bot"));
    let app = fake_app_token(&format!("{suffix}app"));
    let shadow = crate::telegram_setup::shadow_env_path(config_path);
    std::fs::write(&shadow, format!("{bot_env}={bot}\n{app_env}={app}\n")).unwrap();
    (bot, app)
}

/// #213: `atr doctor` reads shadow.env itself, but `atr serve` only has the
/// tokens it was started with. The Slack line must say what the service sees.
#[test]
fn doctor_reports_what_the_running_service_sees() {
    let (base, _rec, _h) = start_mock_slack_http(
        200,
        r#"{"ok":true,"team":"Acme","user":"atrbot"}"#.to_string(),
        5,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_SVC_SLACK_BOT"
app_token_env = "ATR_TEST_SVC_SLACK_APP"
allowed_user_ids = ["U_OWNER"]
api_base = "{base}"
[slack.alerts]
channel = "C_ALERTS"
"#
    ));
    let path = shared.config_path.clone();
    let (bot, app) = write_shadow_tokens(
        &path,
        "ATR_TEST_SVC_SLACK_BOT",
        "ATR_TEST_SVC_SLACK_APP",
        "svc",
    );
    let cfg = shared.config.read().unwrap().clone();
    let no_secret = |c: &crate::doctor::Check| {
        let all = format!("{} {}", c.detail, c.hint.clone().unwrap_or_default());
        assert!(!all.contains(&bot) && !all.contains(&app), "{all}");
    };

    // 1. Tokens in shadow.env and Slack accepts them, but the service has
    //    recorded nothing: not ok.
    let c = doctor_check(&cfg, &path);
    assert_eq!(c.status, crate::doctor::Status::Warn, "{c:?}");
    assert!(c.detail.contains("in shadow.env"), "{}", c.detail);
    assert!(c.detail.contains("reachable (Acme/atrbot)"), "{}", c.detail);
    assert!(
        c.detail
            .contains("service: no Slack state recorded by atr serve yet"),
        "{}",
        c.detail
    );
    assert!(
        c.hint
            .as_deref()
            .unwrap_or("")
            .contains("atr service restart"),
        "{:?}",
        c.hint
    );
    no_secret(&c);

    // 2. The service was started before the token went into shadow.env.
    write_health(
        &path,
        1,
        Some(&health::missing_env_error("ATR_TEST_SVC_SLACK_APP")),
    );
    let c = doctor_check(&cfg, &path);
    assert_eq!(c.status, crate::doctor::Status::Fail, "{c:?}");
    assert!(
        c.detail
            .contains("service: ATR_TEST_SVC_SLACK_APP is not set in the atr serve environment"),
        "{}",
        c.detail
    );
    assert!(
        c.hint
            .as_deref()
            .unwrap_or("")
            .contains("atr service restart"),
        "{:?}",
        c.hint
    );
    no_secret(&c);

    // 3. Socket Mode keeps failing for a network or app reason: a warning
    //    that points at the logs, not at a restart.
    write_health(
        &path,
        3,
        Some("connect wss://wss-primary.slack.com/link: timed out"),
    );
    let c = doctor_check(&cfg, &path);
    assert_eq!(c.status, crate::doctor::Status::Warn, "{c:?}");
    assert!(
        c.detail
            .contains("service: Slack Socket Mode failing (3 in a row"),
        "{}",
        c.detail
    );
    assert!(
        c.hint
            .as_deref()
            .unwrap_or("")
            .contains("slack socket failing"),
        "{:?}",
        c.hint
    );

    // 4. Connected: ok.
    write_health(&path, 0, None);
    let c = doctor_check(&cfg, &path);
    assert_eq!(c.status, crate::doctor::Status::Ok, "{c:?}");
    assert!(
        c.detail.ends_with("alerts=C_ALERTS, socket ok"),
        "{}",
        c.detail
    );
    assert!(c.hint.is_none());

    // 5. Alerts-only: no socket, the line says the service is ok.
    let mut alerts_only = cfg.clone();
    alerts_only.slack.allowed_user_ids.clear();
    let c = doctor_check(&alerts_only, &path);
    assert_eq!(c.status, crate::doctor::Status::Ok, "{c:?}");
    assert!(c.detail.ends_with("service ok"), "{}", c.detail);
    let st = health::status_json(&alerts_only, &path, Timestamp::now());
    assert_eq!(st["level"], "ok");
    assert_eq!(
        st["message"],
        "alerts-only: bot token loaded (no Socket Mode)"
    );
}

/// Swapped tokens are named by variable; neither value is printed.
#[test]
fn doctor_flags_swapped_tokens_without_printing_them() {
    let (base, _rec, _h) = start_mock_slack_http(
        200,
        r#"{"ok":false,"error":"not_allowed_token_type"}"#.to_string(),
        1,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_SWAP_SLACK_BOT"
app_token_env = "ATR_TEST_SWAP_SLACK_APP"
allowed_user_ids = ["U_OWNER"]
api_base = "{base}"
"#
    ));
    let path = shared.config_path.clone();
    let bot = fake_bot_token("swapbot");
    let app = fake_app_token("swapapp");
    // Each token is in the other one's variable.
    std::fs::write(
        crate::telegram_setup::shadow_env_path(&path),
        format!("ATR_TEST_SWAP_SLACK_BOT={app}\nATR_TEST_SWAP_SLACK_APP={bot}\n"),
    )
    .unwrap();
    let cfg = shared.config.read().unwrap().clone();
    let c = doctor_check(&cfg, &path);
    assert_eq!(c.status, crate::doctor::Status::Fail, "{c:?}");
    let hint = c.hint.clone().unwrap_or_default();
    assert!(
        hint.contains("ATR_TEST_SWAP_SLACK_BOT holds an app-level token"),
        "{hint}"
    );
    assert!(
        hint.contains("ATR_TEST_SWAP_SLACK_APP must be the app-level token"),
        "{hint}"
    );
    let all = format!("{} {hint}", c.detail);
    assert!(!all.contains(&bot) && !all.contains(&app), "{all}");
}

#[test]
fn health_fails_at_once_for_a_token_missing_from_the_service() {
    let now = Timestamp::now();
    let since = crate::rfc3339::auto(now);
    // One failed attempt is normally "transient"…
    let transient = json!({"consecutive_failures": 1, "failing_since": since,
        "last_error": "connect: timed out"});
    assert_eq!(health::summarize(&transient, now)["level"], "ok");
    // …but a token the service does not have is a fault from the first one.
    let err = health::missing_env_error("ATR_SLACK_BOT_TOKEN");
    assert!(err.len() < 160, "must survive the 160-char cut: {err}");
    let missing = json!({"consecutive_failures": 1, "failing_since": since, "last_error": err});
    let out = health::summarize(&missing, now);
    assert_eq!(out["level"], "fail");
    assert_eq!(
        out["message"],
        "ATR_SLACK_BOT_TOKEN is not set in the atr serve environment; restart atr serve after editing shadow.env"
    );
}

/// `atr serve` started without the tokens records that, so status and
/// doctor can say so. The env names here are never set.
#[tokio::test(flavor = "multi_thread")]
async fn bot_loop_records_a_token_missing_from_its_environment() {
    for (extra, var) in [
        ("allowed_user_ids = [\"U_OWNER\"]\n", "ATR_TEST_LOOP_NO_APP"),
        (
            "[slack.alerts]\nchannel = \"C_ALERTS\"\n",
            "ATR_TEST_LOOP_NO_BOT",
        ),
    ] {
        let (shared, _dir) = shared_with(&format!(
            "[slack]\nenabled = true\nbot_token_env = \"ATR_TEST_LOOP_NO_BOT\"\napp_token_env = \"ATR_TEST_LOOP_NO_APP\"\n{extra}"
        ));
        let path = health::state_path(&shared.config_path);
        let task = tokio::spawn(bot_loop(Arc::clone(&shared)));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        task.abort();
        let cfg = shared.config.read().unwrap().clone();
        let st = health::status_json(&cfg, &shared.config_path, Timestamp::now());
        assert_eq!(st["level"], "fail", "{var}: {st}");
        assert!(
            st["message"]
                .as_str()
                .unwrap_or("")
                .starts_with(&format!("{var} is not set in the atr serve environment")),
            "{st}"
        );
    }
}

/// `atr slack test`: one auth check, one message to the alerts channel, one
/// app-level token check. Tokens come from shadow.env and are never printed.
#[test]
fn slack_test_command_posts_one_alert_and_checks_socket_mode() {
    let (base, rec, h) = start_mock_slack_http(
        200,
        r#"{"ok":true,"team":"Acme","user":"atrbot","ts":"1.2","url":"wss://example.invalid/link"}"#
            .to_string(),
        3,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_CMD_SLACK_BOT"
app_token_env = "ATR_TEST_CMD_SLACK_APP"
allowed_user_ids = ["U_OWNER"]
api_base = "{base}"
[slack.alerts]
channel = "C_ALERTS"
"#
    ));
    let path = shared.config_path.clone();
    let (bot, app) = write_shadow_tokens(
        &path,
        "ATR_TEST_CMD_SLACK_BOT",
        "ATR_TEST_CMD_SLACK_APP",
        "cmd",
    );
    let (text, ok) = check::test(&path).unwrap();
    let _ = h.join();
    assert!(ok, "{text}");
    assert!(
        text.contains("ok    bot token: accepted (Acme/atrbot)"),
        "{text}"
    );
    assert!(
        text.contains("ok    alerts: posted one test message to C_ALERTS"),
        "{text}"
    );
    assert!(
        text.contains("ok    socket mode: app-level token accepted"),
        "{text}"
    );
    assert!(text.contains("atr service restart"), "{text}");
    assert!(text.ends_with("slack test passed\n"), "{text}");
    assert!(!text.contains(&bot) && !text.contains(&app), "{text}");
    let reqs = rec.lock().unwrap().clone();
    let paths: Vec<&str> = reqs
        .iter()
        .map(|(line, _)| line.split_whitespace().nth(1).unwrap_or(""))
        .collect();
    assert_eq!(
        paths,
        ["/auth.test", "/chat.postMessage", "/apps.connections.open"]
    );
    let posted: Value = serde_json::from_str(&reqs[1].1).unwrap();
    assert_eq!(posted["channel"], "C_ALERTS");
    let body = posted["text"].as_str().unwrap();
    assert!(
        body.starts_with("atr: test alert from `atr slack test` on "),
        "{body}"
    );
}

#[test]
fn slack_test_command_names_the_fix_and_fails() {
    // The bot is not in the channel; alerts-only, so no Socket Mode call.
    let (base, _rec, h) = start_mock_slack_http(
        200,
        r#"{"ok":false,"error":"not_in_channel"}"#.to_string(),
        2,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[slack]
enabled = false
bot_token_env = "ATR_TEST_CMDF_SLACK_BOT"
app_token_env = "ATR_TEST_CMDF_SLACK_APP"
api_base = "{base}"
[slack.alerts]
channel = "C_ALERTS"
"#
    ));
    let path = shared.config_path.clone();
    let (bot, _app) = write_shadow_tokens(
        &path,
        "ATR_TEST_CMDF_SLACK_BOT",
        "ATR_TEST_CMDF_SLACK_APP",
        "cmdf",
    );
    let (text, ok) = check::test(&path).unwrap();
    let _ = h.join();
    assert!(!ok, "{text}");
    assert!(
        text.contains("FAIL  alerts: slack api error: not_in_channel"),
        "{text}"
    );
    assert!(
        text.contains("fix: invite the bot to the alerts channel"),
        "{text}"
    );
    assert!(
        text.contains("socket mode: not used (allowed_user_ids is empty, alerts-only)"),
        "{text}"
    );
    // It may run before go-live, and says the service is not using Slack yet.
    assert!(text.contains("[slack] enabled = false"), "{text}");
    assert!(text.ends_with("slack test FAILED\n"), "{text}");
    assert!(!text.contains(&bot), "{text}");

    // Nothing configured to test, or no token: a plain error, no request.
    let (empty, _d2) = shared_with("[slack]\nenabled = true\n");
    let err = check::test(&empty.config_path).unwrap_err().to_string();
    assert!(err.contains("nothing to test"), "{err}");
    let (no_tok, _d3) = shared_with(
        "[slack]\nenabled = true\nbot_token_env = \"ATR_TEST_CMDN_SLACK_BOT\"\n[slack.alerts]\nchannel = \"C_ALERTS\"\n",
    );
    let err = check::test(&no_tok.config_path).unwrap_err().to_string();
    assert!(
        err.contains("no bot token: put ATR_TEST_CMDN_SLACK_BOT"),
        "{err}"
    );
}

fn mention_envelope(
    user: &str,
    channel: &str,
    ts: &str,
    thread_ts: Option<&str>,
    text: &str,
) -> Value {
    let mut ev = json!({
        "type": "app_mention",
        "channel": channel,
        "channel_type": "channel",
        "user": user,
        "text": text,
        "ts": ts,
    });
    if let Some(t) = thread_ts {
        ev["thread_ts"] = json!(t);
    }
    json!({"envelope_id": "env-m", "type": "events_api", "payload": {"event": ev}})
}

fn thread_action_envelope(user: &str, channel: &str, thread_ts: &str, value: &str) -> Value {
    json!({
        "envelope_id": "env-ta",
        "type": "interactive",
        "payload": {
            "type": "block_actions",
            "user": {"id": user},
            "channel": {"id": channel, "is_im": false},
            "message": {"ts": "1700000000.000900", "thread_ts": thread_ts},
            "actions": [{"action_id": "atr_0_0", "value": value}]
        }
    })
}

#[test]
fn mentions_in_channels_get_one_session_per_thread() {
    // #400: an allow-listed user @mentions the bot in a channel or thread.
    let cfg = SlackConfig {
        enabled: true,
        allowed_user_ids: vec!["U_OWNER".into()],
        mention_channels: vec![
            "C42".into(),
            "G42".into(),
            "CPUB1".into(),
            "GPRIV1".into(),
            "GMPIM1".into(),
            "C_UNKNOWN1".into(),
            "D777".into(),
        ],
        ..SlackConfig::default()
    };
    let top = mention_envelope(
        "U_OWNER",
        "C42",
        "1700000000.000100",
        None,
        "<@UBOT> why is app-repo-410 stuck?",
    );
    assert_eq!(
        parse_inbound(&cfg, &top),
        Some(Inbound::Message {
            channel: "C42".into(),
            user: "U_OWNER".into(),
            text: "why is app-repo-410 stuck?".into(),
            thread: Some("1700000000.000100".into()),
        })
    );
    // A mention inside an existing thread keeps that thread's session.
    let reply = mention_envelope(
        "U_OWNER",
        "C42",
        "1700000099.000200",
        Some("1700000000.000100"),
        "<@UBOT> and now?",
    );
    let Some(Inbound::Message { thread, .. }) = parse_inbound(&cfg, &reply) else {
        panic!("mention in a thread")
    };
    assert_eq!(thread.as_deref(), Some("1700000000.000100"));
    // Strangers, bots and empty mentions are ignored.
    assert!(parse_inbound(
        &cfg,
        &mention_envelope("U_X", "C42", "1.2", None, "<@UBOT> hi")
    )
    .is_none());
    assert!(parse_inbound(
        &cfg,
        &mention_envelope("U_OWNER", "C42", "1.2", None, "<@UBOT>")
    )
    .is_none());

    let key = assistant_task_key("C42", Some("1700000000.000100"));
    assert_eq!(key, "sl_C42_t1700000000-000100");
    assert_eq!(channel_from_assistant_key(&key).as_deref(), Some("C42"));
    assert_eq!(
        thread_from_assistant_key(&key).as_deref(),
        Some("1700000000.000100")
    );
    assert!(crate::telegram::is_assistant_key(&key));
    assert_eq!(channel_from_assistant_key("sl_D1").as_deref(), Some("D1"));
    assert_eq!(thread_from_assistant_key("sl_D1"), None);
    assert_eq!(output_spec("C42", Some("1.2")), "C42/1.2");
    assert_eq!(output_spec("D1", None), "D1");

    // A Confirm card in a mention thread can be pressed; a top-level channel
    // message still cannot.
    let Some(Inbound::Action { thread, .. }) = parse_inbound(
        &cfg,
        &thread_action_envelope("U_OWNER", "C42", "1700000000.000100", "y:1"),
    ) else {
        panic!("thread action")
    };
    assert_eq!(thread.as_deref(), Some("1700000000.000100"));
    assert!(parse_inbound(&cfg, &thread_action_envelope("U_X", "C42", "1.2", "y:1")).is_none());
    assert!(parse_inbound(
        &cfg,
        &slack_action_envelope("U_OWNER", "C42", Some(false), "y:1")
    )
    .is_none());
}

#[test]
fn thread_replies_tasks_and_failures_go_back_into_the_thread() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var(
        "ATR_TEST_SLACK_THREAD_BOT",
        fake_bot_token("threadtoken0123456"),
    );
    let (base, received, handle) = start_mock_slack_http(
        200,
        r#"{"ok":true,"ts":"1700000002.000100"}"#.to_string(),
        3,
    );
    let (shared, _dir) = shared_with(&format!(
        r#"
[telegram]
report_back = true
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_THREAD_BOT"
allowed_user_ids = ["U_OWNER", "U_GUEST"]
mention_channels = ["C42"]
api_base = "{base}"
[telegram.assistant]
enabled = true
[telegram.agent]
enabled = true
name = "Atr"
[[telegram.agent.owner]]
name = "the owner"
telegram = 42
slack = "U_OWNER"
"#
    ));
    let thread = "1700000000.000100";
    // 1. A /command in a mention thread answers in that thread.
    let outs = handle_envelope(
        &shared,
        &mention_envelope(
            "U_OWNER",
            "C42",
            "1700000005.000100",
            Some(thread),
            "<@UBOT> /add host check disk",
        ),
    );
    assert_eq!(outs.len(), 1);
    assert_eq!(outs[0].thread_ts.as_deref(), Some(thread));
    let cfg = shared.config.read().unwrap().clone();
    let token = bot_token(&cfg.slack).unwrap();
    client::send_outgoing(&cfg.slack, &token, &outs[0]);
    let y = find_button_value(&outs[0], "y:").expect("confirm button");

    // A guest (allow-listed, not an owner) may not start work.
    let guest = handle_envelope(
        &shared,
        &thread_action_envelope("U_GUEST", "C42", thread, &y),
    );
    assert!(guest[0].text.contains("only an owner"), "{}", guest[0].text);
    // Only the clicker sees it; the card is not edited.
    assert_eq!(guest[0].ephemeral_user.as_deref(), Some("U_GUEST"));
    assert!(guest[0].update_ts.is_none());
    assert!(shared.db.list_tasks().unwrap().is_empty());
    // A guest's Cancel does not burn the card either.
    let n = find_button_value(&outs[0], "n:").expect("cancel button");
    let guest_n = handle_envelope(
        &shared,
        &thread_action_envelope("U_GUEST", "C42", thread, &n),
    );
    assert_eq!(guest_n[0].ephemeral_user.as_deref(), Some("U_GUEST"));

    // 2. The owner presses the same, still valid button: the task reports
    // back into the thread.
    let done = handle_envelope(
        &shared,
        &thread_action_envelope("U_OWNER", "C42", thread, &y),
    );
    assert!(
        done[0].text.contains("report back here"),
        "{}",
        done[0].text
    );
    assert_eq!(done[0].thread_ts.as_deref(), Some(thread));
    let tasks = shared.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].output_spec, format!("C42/{thread}"));
    assert_eq!(tasks[0].source_kind, "slack");

    // 3. When it fails, the failure goes into the same thread.
    let mut task = tasks[0].clone();
    task.status = "failed".into();
    let card = crate::telegram::AlertCard {
        task_key: task.key.clone(),
        state_key: "failed".into(),
        chain_key: task.key.clone(),
        text: format!("failed {}: disk check died", task.key),
        is_terminal_failure: true,
    };
    crate::telegram::report_back(&shared, &cfg, Event::Failed, &card, &task);
    // Not for a plain start event.
    crate::telegram::report_back(&shared, &cfg, Event::Start, &card, &task);

    let deadline = Instant::now() + Duration::from_secs(5);
    while received.lock().unwrap().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let msgs = received.lock().unwrap().clone();
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    for (_, body) in &msgs {
        assert!(
            body.contains(&format!("\"thread_ts\":\"{thread}\"")),
            "{body}"
        );
        assert!(body.contains("\"channel\":\"C42\""), "{body}");
    }
    assert!(msgs[1].1.contains("disk check died"), "{}", msgs[1].1);
    drop(handle);
    std::env::remove_var("ATR_TEST_SLACK_THREAD_BOT");
}

#[test]
fn one_person_across_telegram_and_slack() {
    let (shared, _dir) = shared_with(
        r#"
[telegram.agent]
enabled = true
name = "Atr"
[[telegram.agent.owner]]
name = "the owner"
telegram = 12345
slack = "U_OWNER"
"#,
    );
    let cfg = shared.config.read().unwrap().clone();
    assert_eq!(cfg.telegram.agent.owners.len(), 1);
    let tg = crate::tgagent::speaker_block(&cfg, "telegram:12345", "tg12345");
    assert!(tg.contains("the owner (owner), on Telegram."), "{tg}");
    let sl = crate::tgagent::speaker_block(&cfg, "slack:U_OWNER", "sl_C42_t1700000000-000100");
    assert!(
        sl.contains("the owner (owner), on a Slack thread in channel C42."),
        "{sl}"
    );
    let dm = crate::tgagent::speaker_block(&cfg, "slack:U_OWNER", "sl_D9");
    assert!(dm.contains("on a Slack DM"), "{dm}");
    let other = crate::tgagent::speaker_block(&cfg, "slack:U_X", "sl_D9");
    assert!(other.contains("not listed as an owner"), "{other}");
    // The block reaches the turn's variable tail for that chat.
    crate::tgagent::record_speaker(&shared, "sl_D9", "slack:U_OWNER");
    let tail = crate::tgagent::variable_tail(&shared, "sl_D9");
    assert!(
        tail.contains("## Who you are talking to\nthe owner (owner)"),
        "{tail}"
    );
    // Same persona text for both: one assistant.
    let mut prefix = String::new();
    crate::telegram::extend_assistant_prefix(&cfg, &mut prefix);
    assert!(
        prefix.contains("one assistant in Telegram and Slack"),
        "{prefix}"
    );
}

#[test]
fn slack_note_waits_for_confirm_like_remember() {
    // #400 review: on Slack a topic note (typed or `ATR: /note`) is written
    // only after the owner presses Confirm.
    let (shared, dir) = shared_with(
        r#"
[slack]
enabled = true
allowed_user_ids = ["U_OWNER"]
[telegram.agent]
enabled = true
name = "Atr"
[telegram.agent.memory]
enabled = true
dir = "{root}/mem"
"#,
    );
    let file = dir.path().join("mem/hub.md");
    let outs = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D_MAIN", "/note hub drain before upgrade"),
    );
    assert_eq!(outs.len(), 1);
    assert!(
        outs[0].text.contains("Save this note in hub.md?"),
        "{}",
        outs[0].text
    );
    assert!(!file.exists(), "nothing written before Confirm");
    let y = find_button_value(&outs[0], "y:").expect("confirm button");
    let done = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D_MAIN", Some(true), &y),
    );
    assert!(done[0].text.contains("noted in hub.md"), "{}", done[0].text);
    assert!(std::fs::read_to_string(&file)
        .unwrap()
        .contains("drain before upgrade"));

    // The assistant's `ATR: /note` line takes the same path.
    let proposed = crate::telegram::handle_slack_message(
        &shared,
        "D_MAIN",
        None,
        "U_OWNER",
        "/note ops keep logs 7 days",
    )
    .unwrap();
    assert!(
        proposed[0].markup.is_some(),
        "ATR: /note on Slack needs Confirm"
    );
    assert!(!dir.path().join("mem/ops.md").exists());
}

#[test]
fn mentions_in_dms_and_group_dms_are_ignored() {
    // #400 review: a group DM has members who are not on the allow-list.
    let cfg = SlackConfig {
        enabled: true,
        allowed_user_ids: vec!["U_OWNER".into()],
        mention_channels: vec![
            "C42".into(),
            "G42".into(),
            "CPUB1".into(),
            "GPRIV1".into(),
            "GMPIM1".into(),
            "C_UNKNOWN1".into(),
            "D777".into(),
        ],
        ..SlackConfig::default()
    };
    for ct in ["mpim", "im"] {
        let mut env = mention_envelope("U_OWNER", "G42", "1.2", None, "<@UBOT> hi");
        env["payload"]["event"]["channel_type"] = json!(ct);
        assert!(parse_inbound(&cfg, &env).is_none(), "{ct}");
    }
    let mut env = mention_envelope("U_OWNER", "C42", "1.2", None, "<@UBOT> hi");
    env["payload"]["event"]["channel_type"] = json!("channel");
    assert!(parse_inbound(&cfg, &env).is_some());
    // A card's thread must look like a Slack ts.
    let bad = thread_action_envelope("U_OWNER", "C42", "1.2/../x", "y:1");
    assert!(parse_inbound(&cfg, &bad).is_none());
}

#[test]
fn telegram_non_owner_cannot_start_or_steer_tasks() {
    let (shared, _dir) = shared_with(
        r#"
[telegram]
enabled = true
allowed_chat_ids = [42, 43]
[telegram.agent]
enabled = true
name = "Atr"
[[telegram.agent.owner]]
name = "the owner"
telegram = 42
"#,
    );
    let msg = |chat: i64, text: &str| json!({"message":{"chat":{"id":chat,"type":"private"},"from":{"id":chat},"text":text}});
    let press = |chat: i64, data: &str| json!({"callback_query":{"from":{"id":chat},"data":data,"message":{"chat":{"id":chat,"type":"private"}}}});
    let card = crate::telegram::handle_update(&shared, &msg(43, "/add host check disk")).unwrap();
    let data = card[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let r = crate::telegram::handle_update(&shared, &press(43, &data)).unwrap();
    assert!(r[0].text.contains("only an owner"), "{}", r[0].text);
    assert!(shared.db.list_tasks().unwrap().is_empty());
    let r = crate::telegram::handle_update(&shared, &msg(43, "/steer t-1 go")).unwrap();
    assert!(r[0].text.contains("only an owner"), "{}", r[0].text);
    // The owner can.
    let card = crate::telegram::handle_update(&shared, &msg(42, "/add host check disk")).unwrap();
    let data = card[0].markup.as_ref().unwrap()["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    let r = crate::telegram::handle_update(&shared, &press(42, &data)).unwrap();
    assert!(r[0].text.contains("queued"), "{}", r[0].text);
    assert_eq!(shared.db.list_tasks().unwrap().len(), 1);
}

#[test]
fn check_only_task_from_a_thread_reports_its_result_there() {
    // #400 review: `/test <repo> <prompt>` is check-only; a PASS must still
    // reach the Slack thread that asked for it.
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var(
        "ATR_TEST_SLACK_CHECK_BOT",
        fake_bot_token("checktoken01234567"),
    );
    let (base, received, handle) = start_mock_slack_http(
        200,
        r#"{"ok":true,"ts":"1700000003.000100"}"#.to_string(),
        1,
    );
    let (shared, dir) = shared_with(&format!(
        r#"
[telegram]
report_back = true
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_CHECK_BOT"
allowed_user_ids = ["U_OWNER"]
api_base = "{base}"
"#
    ));
    let thread = "1700000000.000100";
    shared
        .submit_with(
            "chk-1",
            "prove it",
            "slack",
            Some(&dir.path().display().to_string()),
            None,
            false,
            false,
            crate::app::SubmitOpts {
                workspace_kind: Some("none".into()),
                output_kind: Some("reply".into()),
                output_spec: Some(format!("C42/{thread}")),
                source_kind: Some("slack".into()),
                allow_empty_repo: true,
                check_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(shared.db.get_task("chk-1").unwrap().unwrap().check_only);
    crate::output::finalize_with_text(&shared, "chk-1", Some("VERDICT: PASS — all green")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while received.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let msgs = received.lock().unwrap().clone();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(
        msgs[0].1.contains(&format!("\"thread_ts\":\"{thread}\"")),
        "{}",
        msgs[0].1
    );
    assert!(msgs[0].1.contains("VERDICT: PASS"), "{}", msgs[0].1);
    drop(handle);
    std::env::remove_var("ATR_TEST_SLACK_CHECK_BOT");
}

#[test]
fn guests_in_a_thread_cannot_reset_repin_or_interrupt() {
    // #400 review: with owners listed, `/new`, the `as:` picker, `ix:` and
    // `cx:` are owner-only, and a thread's provider pin is that thread's.
    let (shared, _dir) = shared_with(
        r#"
[slack]
enabled = true
allowed_user_ids = ["U_OWNER", "U_GUEST"]
mention_channels = ["C42"]
[telegram.assistant]
enabled = true
[telegram.agent]
enabled = true
name = "Atr"
[[telegram.agent.owner]]
name = "the owner"
slack = "U_OWNER"
"#,
    );
    let thread = "1700000000.000100";
    let key = assistant_task_key("C42", Some(thread));
    shared
        .submit_with(
            &key,
            "hi",
            "slack",
            None,
            None,
            false,
            true,
            Default::default(),
        )
        .unwrap();
    let pref = format!("telegram.assistant.{key}");

    let guest_new = handle_envelope(
        &shared,
        &mention_envelope(
            "U_GUEST",
            "C42",
            "1700000001.000100",
            Some(thread),
            "<@UBOT> /new",
        ),
    );
    assert!(
        guest_new[0].text.contains("only an owner"),
        "{}",
        guest_new[0].text
    );
    assert!(shared.db.get_task(&key).unwrap().is_some(), "session kept");

    for data in [
        "as:claude",
        "as:new",
        &format!("ix:{key}"),
        &format!("cx:{key}"),
    ] {
        let out = handle_envelope(
            &shared,
            &thread_action_envelope("U_GUEST", "C42", thread, data),
        );
        assert_eq!(out[0].ephemeral_user.as_deref(), Some("U_GUEST"), "{data}");
        assert!(
            out[0].text.contains("only an owner"),
            "{data}: {}",
            out[0].text
        );
    }
    assert!(shared.db.get_task(&key).unwrap().is_some());
    assert_eq!(shared.db.meta_get(&pref).unwrap(), None);

    // The owner can pin a provider; it applies to this thread only.
    let out = handle_envelope(
        &shared,
        &thread_action_envelope("U_OWNER", "C42", thread, "as:claude"),
    );
    assert!(out[0].ephemeral_user.is_none());
    assert_eq!(
        shared.db.meta_get(&pref).unwrap().as_deref(),
        Some("claude")
    );
    let other = assistant_task_key("C42", Some("1700000099.000100"));
    assert_eq!(
        shared
            .db
            .meta_get(&format!("telegram.assistant.{other}"))
            .unwrap(),
        None
    );
    let chat = slack_chat_id("C42");
    assert_eq!(
        shared
            .db
            .meta_get(&format!("telegram.assistant.{chat}"))
            .unwrap(),
        None
    );
}

#[test]
fn mention_channel_kind_fails_closed() {
    // #400 review: a DM id is never a thread session, and a mention whose
    // conversation kind is unknown is ignored.
    let cfg = SlackConfig {
        enabled: true,
        allowed_user_ids: vec!["U_OWNER".into()],
        mention_channels: vec![
            "C42".into(),
            "G42".into(),
            "CPUB1".into(),
            "GPRIV1".into(),
            "GMPIM1".into(),
            "C_UNKNOWN1".into(),
            "D777".into(),
        ],
        ..SlackConfig::default()
    };
    let no_type = |ch: &str| {
        let mut env = mention_envelope("U_OWNER", ch, "1.2", None, "<@UBOT> hi");
        env["payload"]["event"]
            .as_object_mut()
            .unwrap()
            .remove("channel_type");
        env
    };
    // A DM id, with or without a type.
    assert!(parse_inbound(&cfg, &no_type("D777")).is_none());
    let mut dm = mention_envelope("U_OWNER", "D777", "1.2", None, "<@UBOT> hi");
    dm["payload"]["event"]["channel_type"] = json!("channel");
    assert!(parse_inbound(&cfg, &dm).is_none());
    // No type and no way to ask Slack (no token): ignored.
    assert!(parse_inbound(&cfg, &no_type("C_UNKNOWN1")).is_none());
    // No type, Slack says mpim: ignored; says channel: served.
    set_conversation_kind_for_test("GMPIM1", "mpim");
    assert!(parse_inbound(&cfg, &no_type("GMPIM1")).is_none());
    set_conversation_kind_for_test("CPUB1", "channel");
    assert!(parse_inbound(&cfg, &no_type("CPUB1")).is_some());
    set_conversation_kind_for_test("GPRIV1", "group");
    assert!(parse_inbound(&cfg, &no_type("GPRIV1")).is_some());
}

#[test]
fn conversation_kind_reads_conversations_info() {
    for (body, want) in [
        (
            r#"{"ok":true,"channel":{"id":"G1","is_mpim":true}}"#,
            "mpim",
        ),
        (
            r#"{"ok":true,"channel":{"id":"C1","is_channel":true}}"#,
            "channel",
        ),
        (
            r#"{"ok":true,"channel":{"id":"C2","is_channel":true,"is_private":true}}"#,
            "group",
        ),
    ] {
        let (base, received, handle) = start_mock_slack_http(200, body.to_string(), 1);
        let cfg = SlackConfig {
            api_base: base,
            ..SlackConfig::default()
        };
        assert_eq!(
            client::conversation_kind(&cfg, "xoxb-test", "C1").unwrap(),
            want
        );
        let _ = handle.join();
        assert!(received.lock().unwrap()[0]
            .0
            .contains("/conversations.info?channel=C1"));
    }
    let (base, _r, handle) = start_mock_slack_http(
        200,
        r#"{"ok":false,"error":"missing_scope"}"#.to_string(),
        1,
    );
    let cfg = SlackConfig {
        api_base: base,
        ..SlackConfig::default()
    };
    assert!(client::conversation_kind(&cfg, "xoxb-test", "C1").is_err());
    let _ = handle.join();
}

#[test]
fn report_back_is_off_by_default() {
    // Optional bot features (#400): with `[telegram] report_back` unset, a
    // chat-started task behaves exactly as before: no report-back post, no
    // check-only delivery, no "report back" wording.
    let (shared, _dir) = shared_with("[slack]\nenabled = true\nallowed_user_ids = [\"U_OWNER\"]\n");
    let cfg = shared.config.read().unwrap().clone();
    assert!(!cfg.telegram.report_back);
    let task = crate::db::Task {
        key: "t-1".into(),
        source_kind: "slack".into(),
        output_spec: "C42/1.2".into(),
        ..Default::default()
    };
    let card = crate::telegram::AlertCard {
        task_key: "t-1".into(),
        state_key: "failed".into(),
        chain_key: "t-1".into(),
        text: "failed t-1".into(),
        is_terminal_failure: true,
    };
    // No token and no api_base: a send would panic on a missing mock; the
    // gate returns first.
    crate::telegram::report_back(&shared, &cfg, Event::Failed, &card, &task);
    let outs = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D1", "/add host check disk"),
    );
    let y = find_button_value(&outs[0], "y:").expect("confirm");
    let done = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D1", Some(true), &y),
    );
    assert!(!done[0].text.contains("report back"), "{}", done[0].text);
}

#[test]
fn mentions_only_in_listed_channels() {
    // #400: team channels are opt-in, one by one.
    let mut cfg = SlackConfig {
        enabled: true,
        allowed_user_ids: vec!["U_OWNER".into()],
        ..SlackConfig::default()
    };
    let env = mention_envelope("U_OWNER", "C42", "1.2", None, "<@UBOT> hi");
    assert!(
        parse_inbound(&cfg, &env).is_none(),
        "no channel listed: ignored"
    );
    cfg.mention_channels = vec!["C99".into()];
    assert!(
        parse_inbound(&cfg, &env).is_none(),
        "another channel listed"
    );
    cfg.mention_channels = vec!["C42".into()];
    assert!(parse_inbound(&cfg, &env).is_some());
}

#[test]
fn dashboard_answers_in_slack_by_word_slash_and_mention() {
    // One command table (#400): "dashboard", "/dashboard", "/ui", "/atr
    // dashboard" and an @mention all answer with the public URL + button.
    let (shared, _dir) = shared_with(
        r#"
[slack]
enabled = true
allowed_user_ids = ["U_OWNER"]
word_commands = true
mention_channels = ["C42"]
[dashboard]
public_url = "https://dash.example.com/"
"#,
    );
    let check = |outs: &Vec<SlackOutgoing>, what: &str| {
        assert_eq!(outs.len(), 1, "{what}");
        assert!(
            outs[0].text.contains("https://dash.example.com/"),
            "{what}: {}",
            outs[0].text
        );
        let blocks = outs[0].blocks.as_ref().expect("button block").to_string();
        assert!(
            blocks.contains("\"url\":\"https://dash.example.com/\""),
            "{what}: {blocks}"
        );
    };
    for text in ["dashboard", "Dashboard", "/dashboard", "/ui", "ui"] {
        check(
            &handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D1", text)),
            text,
        );
    }
    let slash = json!({
        "envelope_id": "e-s",
        "type": "slash_commands",
        "payload": {"command": "/atr", "text": "dashboard", "user_id": "U_OWNER", "channel_id": "D1"}
    });
    check(&handle_envelope(&shared, &slash), "/atr dashboard");
    let mention = handle_envelope(
        &shared,
        &mention_envelope(
            "U_OWNER",
            "C42",
            "1700000000.000100",
            None,
            "<@UBOT> dashboard",
        ),
    );
    check(&mention, "mention");
    assert_eq!(mention[0].thread_ts.as_deref(), Some("1700000000.000100"));
    // A sentence is still chat, not a command.
    let chat = handle_envelope(
        &shared,
        &slack_dm_envelope("U_OWNER", "D1", "dashboard is slow today"),
    );
    assert!(chat
        .iter()
        .all(|o| !o.text.contains("https://dash.example.com/")));
}

#[test]
fn plain_command_words_are_off_by_default() {
    let (shared, _dir) = shared_with(
        "[slack]\nenabled = true\nallowed_user_ids = [\"U_OWNER\"]\n[dashboard]\npublic_url = \"https://dash.example.com/\"\n",
    );
    assert!(!shared.config.read().unwrap().slack.word_commands);
    let outs = handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D1", "dashboard"));
    assert!(
        outs.iter()
            .all(|o| !o.text.contains("https://dash.example.com/")),
        "a word is chat as before"
    );
    // The slash forms still work.
    let outs = handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D1", "/dashboard"));
    assert!(outs[0].text.contains("https://dash.example.com/"));
}

/// Items (#402) from a Slack DM: the slash form, the word form with
/// `[slack] word_commands`, and a quick-reply button; with items off the
/// same words are chat as before.
#[test]
fn slack_items_commands_words_and_quick_replies() {
    let extra = r#"
[telegram.items]
enabled = true
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_ITEMS_BOT"
allowed_user_ids = ["U_OWNER"]
word_commands = true
"#;
    let (shared, _dir) = shared_with(extra);
    let say = |text: &str| {
        let outs = handle_envelope(&shared, &slack_dm_envelope("U_OWNER", "D1", text));
        assert_eq!(outs.len(), 1, "{text}: {outs:?}");
        outs.into_iter().next().unwrap()
    };
    assert!(say("/items").text.contains("No open items"));
    let added = say("item new Ship the release | tag pushed");
    assert!(added.text.contains("#1 Ship the release"), "{}", added.text);
    assert_eq!(shared.db.item_get(1).unwrap().unwrap().origin, "sl:D1");
    let asked = say("needs-you 1 Cut it today? | Yes | Tomorrow");
    assert!(asked.text.contains("Cut it today?"), "{}", asked.text);
    let value = find_button_value(&asked, "iy:").expect("quick-reply button");
    let answered = handle_envelope(
        &shared,
        &slack_action_envelope("U_OWNER", "D1", Some(true), &value),
    );
    assert!(
        answered[0].text.contains("you answered: Yes"),
        "{}",
        answered[0].text
    );
    assert!(say("done 1").text.contains("#1 done"));
    // "done" alone is chat, not a command.
    assert!(!say("done").text.contains("usage: /done"));

    let (off, _dir2) = shared_with(
        r#"
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_ITEMS_BOT"
allowed_user_ids = ["U_OWNER"]
word_commands = true
"#,
    );
    let outs = handle_envelope(&off, &slack_dm_envelope("U_OWNER", "D1", "done 1"));
    assert!(
        outs.iter().all(|o| !o.text.contains("items are off")),
        "with items off a word stays chat: {outs:?}"
    );
    let outs = handle_envelope(&off, &slack_dm_envelope("U_OWNER", "D1", "/items"));
    assert!(outs[0].text.contains("items are off"), "{outs:?}");
}

/// Items (#402) driven by the assistant's reply in Slack with owners listed:
/// the reply runs with no Slack user on the transport, so the owner check
/// uses who wrote the session's latest message. The owner's DM drives its
/// items; a guest's DM does not.
#[test]
fn slack_assistant_drives_items_as_the_session_speaker() {
    let (shared, _dir) = shared_with(
        r#"
[telegram.items]
enabled = true
[slack]
enabled = true
bot_token_env = "ATR_TEST_SLACK_ITEMS_BOT"
allowed_user_ids = ["U_OWNER", "U_GUEST"]
[telegram.agent]
enabled = true
name = "Atr"
[[telegram.agent.owner]]
name = "the owner"
slack = "U_OWNER"
"#,
    );
    let reply = |channel: &str, key: &str, text: &str| {
        let run_id = shared.db.start_run(key, "grok", "").unwrap();
        shared
            .db
            .insert_event(run_id, "assistant", &json!({ "text": text }).to_string())
            .unwrap();
        shared.db.finish_run(run_id, "success", Some(0)).unwrap();
        crate::telegram::assistant_reply_for_slack(&shared, channel, key, run_id, "success")
    };
    let owner_key = crate::slack::assistant_task_key("D_OWNER", None);
    shared.db.upsert_task(&owner_key, "/r", None).unwrap();
    crate::tgagent::record_speaker(&shared, &owner_key, "slack:U_OWNER");
    let outs = reply(
        "D_OWNER",
        &owner_key,
        "I will track it.\nATR: /item new Ship the release | tag pushed",
    );
    assert!(
        outs.iter().any(|o| o.text.contains("#1 Ship the release")),
        "{outs:?}"
    );
    let it = shared.db.item_get(1).unwrap().unwrap();
    assert_eq!(it.origin, "sl:D_OWNER");
    let outs = reply("D_OWNER", &owner_key, "Here.\nATR: /items");
    assert!(
        outs.iter().any(|o| o.text.contains("Ship the release")),
        "{outs:?}"
    );

    // A guest's DM: the same lines are refused, nothing is listed or made.
    let guest_key = crate::slack::assistant_task_key("D_GUEST", None);
    shared.db.upsert_task(&guest_key, "/r", None).unwrap();
    crate::tgagent::record_speaker(&shared, &guest_key, "slack:U_GUEST");
    let outs = reply(
        "D_GUEST",
        &guest_key,
        "Sure.\nATR: /items\nATR: /item new Guest thing",
    );
    assert!(
        outs.iter().all(|o| !o.text.contains("Ship the release")),
        "{outs:?}"
    );
    assert!(
        outs.iter().any(|o| o.text.contains("only an owner")),
        "{outs:?}"
    );
    assert_eq!(shared.db.items_list(false, 10).unwrap().len(), 1);

    // A shared channel thread: the owner may have spoken last, but a guest
    // may speak between a turn and its reply, so its replies drive no items.
    let thread_key = crate::slack::assistant_task_key("C42", Some("1700000000.000100"));
    shared.db.upsert_task(&thread_key, "/r", None).unwrap();
    crate::tgagent::record_speaker(&shared, &thread_key, "slack:U_OWNER");
    let outs = reply("C42", &thread_key, "Sure.\nATR: /items");
    assert!(
        outs.iter().any(|o| o.text.contains("only an owner")),
        "{outs:?}"
    );
    assert!(
        outs.iter().all(|o| !o.text.contains("Ship the release")),
        "{outs:?}"
    );

    // The owner's DM sees and changes only the items made in that DM.
    let elsewhere = shared
        .db
        .item_create("Made in Telegram", "", "tg:7")
        .unwrap();
    let outs = reply(
        "D_OWNER",
        &owner_key,
        &format!("Ok.\nATR: /items\nATR: /item {elsewhere}\nATR: /needs_you {elsewhere} ok? | Yes\nATR: /item 1 note tag is pushed"),
    );
    let all: String = outs
        .iter()
        .map(|o| o.text.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!all.contains("Made in Telegram"), "{all}");
    assert!(all.contains(&format!("no item #{elsewhere}")), "{all}");
    assert_eq!(
        shared.db.item_get(elsewhere).unwrap().unwrap().status,
        crate::items::Status::InProgress
    );
    let note = shared.db.item_comments(1).unwrap().pop().unwrap();
    assert_eq!(
        (note.author.as_str(), note.body.as_str()),
        ("assistant", "tag is pushed")
    );
    // `/done` is never driven by a reply.
    let outs = reply("D_OWNER", &owner_key, "Closing.\nATR: /done 1");
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert_eq!(
        shared.db.item_get(1).unwrap().unwrap().status,
        crate::items::Status::InProgress
    );
}

#[test]
fn hub_held_slack_answer_is_mrkdwn() {
    let md = crate::telegram::flatten_for_chat(
        "## Providers\n| Provider | Slots |\n|---|---|\n| claude | 0/2 |\nSee [docs](https://example.com/docs).",
    );
    let text = super::hub_answer_text(&md, "host-a");
    assert_eq!(
        text,
        "*Providers*\n*Provider — Slots*\n• claude — 0/2\nSee <https://example.com/docs|docs>.\n_on worker host-a_"
    );
    assert!(!text.contains("**"), "{text}");
    assert!(!text.contains('|') || text.contains("<https://"), "{text}");
    // No worker name: no footer line.
    assert!(!super::hub_answer_text("ok", "").contains("on worker"));
}

#[test]
fn slack_keeps_strike_and_quote_markers() {
    let md = "~~old~~ new\n> first line\n> **second**\nafter";
    let text = format::assistant_markdown_to_mrkdwn(&crate::telegram::flatten_for_chat(md));
    assert_eq!(text, "~old~ new\n> first line\n> *second*\nafter");
}

#[test]
fn slack_link_label_cannot_break_the_link_token() {
    let md = "See [a | b > c](https://example.com/x).";
    let text = format::assistant_markdown_to_mrkdwn(md);
    assert_eq!(text, "See <https://example.com/x|a ∣ b &gt; c>.");
}

#[test]
fn slack_quote_around_a_code_block_stays_a_code_block() {
    let html = format!(
        "{}head\n<blockquote expandable><pre><code class=\"language-diff\">+a\n-b</code></pre></blockquote>",
        crate::telegram::HTML_MARK
    );
    let out = format::telegram_html_to_slack_mrkdwn(&html);
    assert_eq!(out, "head\n```\n+a\n-b\n```");
}

#[test]
fn slack_wrong_surface_replies_with_ephemeral_hint_for_allowed_users_only() {
    let (shared, _dir) = shared_with(
        r#"
[slack]
enabled = true
allowed_user_ids = ["U_OWNER"]
mention_channels = ["C_ALLOWED"]
"#,
    );

    // 1. Slash command in a public channel -> ephemeral hint to the caller.
    let slash_ch = json!({
        "envelope_id": "e1",
        "type": "slash_commands",
        "payload": {"command": "/atr", "text": "status", "user_id": "U_OWNER", "channel_id": "C_OTHER"}
    });
    let outs = handle_envelope(&shared, &slash_ch);
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert_eq!(outs[0].ephemeral_user.as_deref(), Some("U_OWNER"));
    assert!(outs[0].text.contains("DM"), "{}", outs[0].text);

    // 2. @mention in an unconfigured channel -> ephemeral hint.
    let mention_other = mention_envelope("U_OWNER", "C_OTHER", "1700.1", None, "<@UBOT> status");
    let outs = handle_envelope(&shared, &mention_other);
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert_eq!(outs[0].ephemeral_user.as_deref(), Some("U_OWNER"));
    assert!(
        outs[0].text.contains("mention_channels"),
        "{}",
        outs[0].text
    );

    // 3. @mention in a group DM -> ephemeral hint.
    let mut mention_mpim = mention_envelope("U_OWNER", "G_MPIM", "1700.2", None, "<@UBOT> hi");
    mention_mpim["payload"]["event"]["channel_type"] = json!("mpim");
    let outs = handle_envelope(&shared, &mention_mpim);
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert_eq!(outs[0].ephemeral_user.as_deref(), Some("U_OWNER"));
    assert!(outs[0].text.contains("group DMs"), "{}", outs[0].text);

    // 4. Plain /status typed in a channel -> ephemeral hint; ordinary channel chat stays silent.
    let slash_msg = json!({
        "envelope_id": "e2",
        "type": "events_api",
        "payload": {"event": {
            "type": "message",
            "channel_type": "channel",
            "channel": "C_ALLOWED",
            "user": "U_OWNER",
            "text": "/status"
        }}
    });
    let outs = handle_envelope(&shared, &slash_msg);
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert_eq!(outs[0].ephemeral_user.as_deref(), Some("U_OWNER"));
    assert!(outs[0].text.contains("@mention"), "{}", outs[0].text);

    let normal_chat = json!({
        "envelope_id": "e3",
        "type": "events_api",
        "payload": {"event": {
            "type": "message",
            "channel_type": "channel",
            "channel": "C_ALLOWED",
            "user": "U_OWNER",
            "text": "hey team, lunch?"
        }}
    });
    assert!(
        handle_envelope(&shared, &normal_chat).is_empty(),
        "ordinary channel chat must stay silent"
    );

    // 5. Top-level channel button click -> ephemeral hint.
    let bad_btn = slack_action_envelope("U_OWNER", "C_OTHER", Some(false), "y:1");
    let outs = handle_envelope(&shared, &bad_btn);
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert_eq!(outs[0].ephemeral_user.as_deref(), Some("U_OWNER"));
    assert!(outs[0].text.contains("DM"), "{}", outs[0].text);

    // 6. Disabled optional command groups (/memory, /remind) stay silent in channels.
    for cmd in ["/memory", "/remind 10m ping"] {
        let disabled_cmd = json!({
            "envelope_id": "e3b",
            "type": "events_api",
            "payload": {"event": {
                "type": "message",
                "channel_type": "channel",
                "channel": "C_ALLOWED",
                "user": "U_OWNER",
                "text": cmd
            }}
        });
        assert!(
            handle_envelope(&shared, &disabled_cmd).is_empty(),
            "disabled optional command {cmd} must not trigger a hint"
        );
    }
    shared.config.write().unwrap().telegram.automations.enabled = true;
    let enabled_remind = json!({
        "envelope_id": "e3c",
        "type": "events_api",
        "payload": {"event": {
            "type": "message",
            "channel_type": "channel",
            "channel": "C_ALLOWED",
            "user": "U_OWNER",
            "text": "/remind 10m ping"
        }}
    });
    let outs = handle_envelope(&shared, &enabled_remind);
    assert_eq!(
        outs.len(),
        1,
        "enabled optional command should hint: {outs:?}"
    );
    assert_eq!(outs[0].ephemeral_user.as_deref(), Some("U_OWNER"));

    // 7. Strangers on wrong surfaces stay completely silent.
    let stranger_slash = json!({
        "envelope_id": "e4",
        "type": "slash_commands",
        "payload": {"command": "/atr", "text": "status", "user_id": "U_STRANGER", "channel_id": "C_OTHER"}
    });
    assert!(handle_envelope(&shared, &stranger_slash).is_empty());
    let stranger_mention = mention_envelope("U_STRANGER", "C_OTHER", "1700.3", None, "<@UBOT> hi");
    assert!(handle_envelope(&shared, &stranger_mention).is_empty());
}

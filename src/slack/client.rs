//! Slack Web API HTTP client (`apps.connections.open`, `auth.test`,
//! `chat.postMessage`, `chat.update`). Never logs tokens.

use super::{api_base, redact, SlackOutgoing};
use crate::config::SlackConfig;
use serde_json::{json, Value};
use std::time::Duration;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct AuthInfo {
    pub team: String,
    pub user: String,
}

fn call_slack_json(
    url: &str,
    token: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> std::result::Result<Value, String> {
    let agent = crate::util::ureq_agent(timeout);
    let req = agent
        .post(url)
        .set("Authorization", &format!("Bearer {token}"));
    let resp = match body {
        Some(v) => req
            .set("Content-Type", "application/json; charset=utf-8")
            .send_json(v.clone()),
        None => req
            .set("Content-Type", "application/x-www-form-urlencoded")
            .send_string(""),
    };
    let resp = match resp {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let txt = r.into_string().unwrap_or_default();
            let clean = redact(&format!("HTTP {code}: {txt}"), &[token]);
            return Err(clean);
        }
        Err(e) => return Err(redact(&e.to_string(), &[token])),
    };
    let val: Value = crate::util::read_json(resp)
        .map_err(|e| redact(&format!("invalid json: {e}"), &[token]))?;
    if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let err = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown_error");
        return Err(redact(&format!("slack api error: {err}"), &[token]));
    }
    Ok(val)
}

/// What kind of conversation `channel` is (`conversations.info`): `channel`,
/// `group` (private channel), `mpim` or `im`. Needs `channels:read` /
/// `groups:read`; an mpim or a channel the app cannot read is an error.
pub fn conversation_kind(
    cfg: &SlackConfig,
    bot_token: &str,
    channel: &str,
) -> std::result::Result<&'static str, String> {
    if !channel.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("bad channel id".into());
    }
    let url = format!("{}/conversations.info?channel={channel}", api_base(cfg));
    let val = call_slack_json(&url, bot_token, None, HTTP_TIMEOUT)?;
    let c = val.get("channel").cloned().unwrap_or_default();
    let flag = |k: &str| c.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(if flag("is_im") {
        "im"
    } else if flag("is_mpim") {
        "mpim"
    } else if flag("is_private") || flag("is_group") {
        "group"
    } else if flag("is_channel") {
        "channel"
    } else {
        "unknown"
    })
}

/// Request a fresh Socket Mode WebSocket URL (`wss://...`) using the app-level token (`xapp-...`).
pub fn apps_connections_open(
    cfg: &SlackConfig,
    app_token: &str,
) -> std::result::Result<String, String> {
    let url = format!("{}/apps.connections.open", api_base(cfg));
    let val = call_slack_json(&url, app_token, None, HTTP_TIMEOUT)?;
    val.get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "slack apps.connections.open returned empty url".to_string())
}

/// Verify bot token reachability via `auth.test`. Never logs or returns the token.
pub fn auth_test(cfg: &SlackConfig, bot_token: &str) -> std::result::Result<AuthInfo, String> {
    let url = format!("{}/auth.test", api_base(cfg));
    let val = call_slack_json(&url, bot_token, None, Duration::from_secs(5))?;
    Ok(AuthInfo {
        team: val
            .get("team")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        user: val
            .get("user")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

pub fn post_message(
    cfg: &SlackConfig,
    bot_token: &str,
    channel: &str,
    text: &str,
    blocks: Option<&Value>,
    thread_ts: Option<&str>,
) -> std::result::Result<Option<String>, String> {
    let url = format!("{}/chat.postMessage", api_base(cfg));
    let mut payload = json!({
        "channel": channel,
        "text": text,
        "unfurl_links": false,
        "unfurl_media": false,
    });
    if let Some(b) = blocks {
        payload["blocks"] = b.clone();
    }
    if let Some(ts) = thread_ts.filter(|s| !s.is_empty()) {
        payload["thread_ts"] = json!(ts);
    }
    let val = call_slack_json(&url, bot_token, Some(&payload), HTTP_TIMEOUT)?;
    Ok(val.get("ts").and_then(|v| v.as_str()).map(str::to_string))
}

pub fn update_message(
    cfg: &SlackConfig,
    bot_token: &str,
    channel: &str,
    ts: &str,
    text: &str,
    blocks: Option<&Value>,
) -> std::result::Result<(), String> {
    let url = format!("{}/chat.update", api_base(cfg));
    let mut payload = json!({
        "channel": channel,
        "ts": ts,
        "text": text,
    });
    if let Some(b) = blocks {
        payload["blocks"] = b.clone();
    }
    let _ = call_slack_json(&url, bot_token, Some(&payload), HTTP_TIMEOUT)?;
    Ok(())
}

pub fn post_ephemeral(
    cfg: &SlackConfig,
    bot_token: &str,
    channel: &str,
    user: &str,
    text: &str,
    thread_ts: Option<&str>,
) -> std::result::Result<(), String> {
    let url = format!("{}/chat.postEphemeral", api_base(cfg));
    let mut payload = json!({"channel": channel, "user": user, "text": text});
    if let Some(ts) = thread_ts.filter(|s| !s.is_empty()) {
        payload["thread_ts"] = json!(ts);
    }
    let _ = call_slack_json(&url, bot_token, Some(&payload), HTTP_TIMEOUT)?;
    Ok(())
}

pub fn send_outgoing(cfg: &SlackConfig, bot_token: &str, out: &SlackOutgoing) {
    if let Some(user) = out.ephemeral_user.as_deref().filter(|u| !u.is_empty()) {
        if let Err(e) = post_ephemeral(
            cfg,
            bot_token,
            &out.channel,
            user,
            &out.text,
            out.thread_ts.as_deref(),
        ) {
            tracing::warn!("slack chat.postEphemeral failed: {e}");
        }
        return;
    }
    if let Some(ts) = out.update_ts.as_deref().filter(|s| !s.is_empty()) {
        if let Err(e) = update_message(
            cfg,
            bot_token,
            &out.channel,
            ts,
            &out.text,
            out.blocks.as_ref(),
        ) {
            tracing::warn!("slack chat.update failed: {e}");
        }
        return;
    }
    if out.blocks.is_some() {
        if let Err(e) = post_message(
            cfg,
            bot_token,
            &out.channel,
            &out.text,
            out.blocks.as_ref(),
            out.thread_ts.as_deref(),
        ) {
            tracing::warn!("slack chat.postMessage failed: {e}");
        }
        return;
    }
    for chunk in super::format::split_slack_text(&out.text, super::MAX_TEXT) {
        if let Err(e) = post_message(
            cfg,
            bot_token,
            &out.channel,
            &chunk,
            None,
            out.thread_ts.as_deref(),
        ) {
            tracing::warn!("slack chat.postMessage failed: {e}");
        }
    }
}

//! Slack Socket Mode transport and alert sink for atr assistant.
//!
//! Uses the same agent, commands, host-local memory, and Confirm gates as
//! Telegram (`src/telegram/`, `src/tgagent/`). Default off (`[slack] enabled = false`).

pub(crate) mod alert;
pub mod check;
pub(crate) mod client;
pub(crate) mod format;
pub(crate) mod health;
pub(crate) mod ws;

#[cfg(test)]
mod tests;

use crate::app::Shared;
use crate::config::{Config, SlackConfig};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(crate) use alert::post_alert_once_timeout;
pub use alert::{
    allows_event, deliver_task_reply, maybe_daily, notify_alert, notify_event, post_alert_once,
    post_alert_sync, send_unfiltered_alert, should_deliver,
};
pub use health::status_json as health_status_json;

pub const MAX_TEXT: usize = 3500;
const ASSISTANT_PREFIX: &str = "sl_";
const SOCKET_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlackOutgoing {
    pub channel: String,
    pub text: String,
    pub blocks: Option<Value>,
    /// When set, `chat.update` edits this message in place instead of posting a new one.
    pub update_ts: Option<String>,
    /// Post as a reply in this thread (a channel @mention session, #400).
    pub thread_ts: Option<String>,
    /// Show only to this user (`chat.postEphemeral`): a refused guest press.
    pub ephemeral_user: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inbound {
    Message {
        channel: String,
        user: String,
        text: String,
        /// Thread of a channel @mention (its root `ts`); `None` in a DM.
        thread: Option<String>,
    },
    Action {
        channel: String,
        user: String,
        data: String,
        message_ts: Option<String>,
        /// Original card text when Slack includes it, so settled cards keep context.
        message_text: Option<String>,
        /// Thread the clicked card sits in; `None` in a DM.
        thread: Option<String>,
    },
}

/// Assistant session task key: `sl_<channel>` for a DM, and for a channel
/// thread `sl_<channel>_t<thread ts, '.' as '-'>` (one session per thread, #400).
pub fn assistant_task_key(channel: &str, thread: Option<&str>) -> String {
    match thread.filter(|t| !t.is_empty()) {
        Some(t) => format!("{ASSISTANT_PREFIX}{channel}_t{}", t.replace('.', "-")),
        None => format!("{ASSISTANT_PREFIX}{channel}"),
    }
}

/// Thread `ts` of a `sl_<channel>_t<ts>` key.
pub fn thread_from_assistant_key(key: &str) -> Option<String> {
    channel_from_assistant_key(key)?;
    let (_, t) = key.strip_prefix(ASSISTANT_PREFIX)?.split_once("_t")?;
    (!t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '-'))
        .then(|| t.replace('-', "."))
}

/// `output_spec` of a task started from Slack: `<channel>` or `<channel>/<thread ts>`.
pub fn output_spec(channel: &str, thread: Option<&str>) -> String {
    match thread.filter(|t| !t.is_empty()) {
        Some(t) => format!("{channel}/{t}"),
        None => channel.to_string(),
    }
}

/// Extract the Slack channel ID from a `sl_<channel>[_t<ts>]` assistant task key.
pub fn channel_from_assistant_key(key: &str) -> Option<String> {
    let rest = key.strip_prefix(ASSISTANT_PREFIX)?;
    let rest = match rest.split_once("_t") {
        Some((ch, t)) if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '-') => ch,
        _ => rest,
    };
    if rest.is_empty()
        || !rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(rest.to_string())
}

/// Deterministic negative `i64` chat ID for a Slack DM channel so Pending
/// Confirm entries and per-chat prefs never collide with Telegram private chat
/// IDs (which are positive `i64`).
pub fn slack_chat_id(channel: &str) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in channel.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let mag = (hash & 0x7fff_ffff_ffff_ffff).max(1) as i64;
    -mag
}

pub fn bot_token(cfg: &SlackConfig) -> Option<String> {
    read_env_nonempty(&cfg.bot_token_env)
}

pub fn app_token(cfg: &SlackConfig) -> Option<String> {
    read_env_nonempty(&cfg.app_token_env)
}

pub fn bot_token_from(cfg: &SlackConfig, config_path: Option<&Path>) -> Option<String> {
    bot_token(cfg).or_else(|| {
        let shadow = crate::telegram_setup::shadow_env_path(config_path?);
        crate::telegram_setup::read_shadow_env_var(&shadow, &cfg.bot_token_env)
    })
}

pub fn app_token_from(cfg: &SlackConfig, config_path: Option<&Path>) -> Option<String> {
    app_token(cfg).or_else(|| {
        let shadow = crate::telegram_setup::shadow_env_path(config_path?);
        crate::telegram_setup::read_shadow_env_var(&shadow, &cfg.app_token_env)
    })
}

fn read_env_nonempty(var: &str) -> Option<String> {
    let var = var.trim();
    if var.is_empty() {
        return None;
    }
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn secrets_for(cfg: &SlackConfig) -> Vec<String> {
    let mut s = Vec::new();
    if let Some(t) = bot_token(cfg) {
        s.push(t);
    }
    if let Some(t) = app_token(cfg) {
        s.push(t);
    }
    s
}

pub fn api_base(cfg: &SlackConfig) -> String {
    let b = cfg.api_base.trim();
    if b.is_empty() {
        "https://slack.com/api".into()
    } else {
        b.trim_end_matches('/').to_string()
    }
}

pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut s = text.to_string();
    for sec in secrets {
        if !sec.is_empty() {
            s = s.replace(*sec, "***");
        }
    }
    crate::github_auth::redact_secrets(&s)
}

pub fn sanitize_full(text: &str, secrets: &[&str]) -> String {
    crate::telegram::sanitize_full(text, secrets)
}

pub fn sanitize(text: &str, secrets: &[&str]) -> String {
    let mut s = sanitize_full(text, secrets);
    if s.len() > MAX_TEXT {
        let keep = MAX_TEXT.saturating_sub(14);
        let mut end = keep;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push_str("…[truncated]");
    }
    s
}

fn user_allowed(cfg: &SlackConfig, user_id: &str) -> bool {
    !user_id.is_empty() && cfg.allowed_user_ids.iter().any(|u| u == user_id)
}

/// Validate a Slack Socket Mode envelope against owner-only allow-list and
/// DM-only rules. Ignores non-listed users, public/private channels, group DMs
/// (`mpim`), bot messages, edits, and unsupported envelope types.
pub fn parse_inbound(cfg: &SlackConfig, envelope: &Value) -> Option<Inbound> {
    let kind = envelope.get("type").and_then(|v| v.as_str())?;
    let payload = envelope.get("payload")?;
    match kind {
        "events_api" => {
            let event = payload.get("event")?;
            let ev_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ev_type == "app_mention" {
                return parse_mention(cfg, event);
            }
            if ev_type != "message" {
                return None;
            }
            // Ignore bot messages, edits, deletes, joins, etc.
            if event.get("bot_id").is_some() {
                return None;
            }
            if event
                .get("subtype")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            // DM only: ignore "channel", "group", "mpim", etc.
            let channel_type = event
                .get("channel_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if channel_type != "im" {
                tracing::debug!(channel_type, "slack: drop non-DM message");
                return None;
            }
            let user = event.get("user").and_then(|v| v.as_str()).unwrap_or("");
            if !user_allowed(cfg, user) {
                tracing::debug!(user, "slack: drop message from non-allowed user");
                return None;
            }
            let channel = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");
            if channel.is_empty() {
                return None;
            }
            let raw_text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let text = format::unescape_slack_text(raw_text).trim().to_string();
            if text.is_empty() {
                return None;
            }
            Some(Inbound::Message {
                channel: channel.to_string(),
                user: user.to_string(),
                text,
                thread: None,
            })
        }
        "interactive" => {
            if payload.get("type").and_then(|v| v.as_str()) != Some("block_actions") {
                return None;
            }
            let user = payload
                .pointer("/user/id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !user_allowed(cfg, user) {
                tracing::debug!(user, "slack: drop interactive action from non-allowed user");
                return None;
            }
            let channel = payload
                .pointer("/channel/id")
                .or_else(|| payload.pointer("/container/channel_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if channel.is_empty() {
                return None;
            }
            let is_im = payload.pointer("/channel/is_im").and_then(|v| v.as_bool());
            let dm_ok = match is_im {
                Some(b) => b,
                None => channel.starts_with('D'),
            };
            // A card atr posted in a channel @mention thread (#400).
            let thread = (!dm_ok)
                .then(|| {
                    payload
                        .pointer("/message/thread_ts")
                        .or_else(|| payload.pointer("/container/thread_ts"))
                        .and_then(|v| v.as_str())
                        .filter(|t| {
                            !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.')
                        })
                        .map(str::to_string)
                })
                .flatten();
            if !dm_ok && thread.is_none() {
                tracing::debug!(channel, "slack: drop non-DM interactive action");
                return None;
            }
            let action = payload.get("actions")?.as_array()?.first()?;
            let data = action
                .get("value")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if data.is_empty() {
                return None;
            }
            let message_ts = payload
                .pointer("/message/ts")
                .or_else(|| payload.pointer("/container/message_ts"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let message_text = payload
                .pointer("/message/text")
                .and_then(|v| v.as_str())
                .map(format::unescape_slack_text)
                .filter(|s| !s.trim().is_empty());
            Some(Inbound::Action {
                channel: channel.to_string(),
                user: user.to_string(),
                data: data.to_string(),
                message_ts,
                message_text,
                thread,
            })
        }
        "slash_commands" => {
            let user = payload
                .get("user_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !user_allowed(cfg, user) {
                tracing::debug!(user, "slack: drop slash command from non-allowed user");
                return None;
            }
            let channel = payload
                .get("channel_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !channel.starts_with('D') {
                tracing::debug!(channel, "slack: drop non-DM slash command");
                return None;
            }
            let command = payload
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let raw_text = payload
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let text = if command == "/atr" {
                let inner = format::unescape_slack_text(raw_text).trim().to_string();
                if inner.is_empty() {
                    "/help".to_string()
                } else if inner.starts_with('/') {
                    inner
                } else {
                    format!("/{inner}")
                }
            } else if command.starts_with('/') {
                if raw_text.is_empty() {
                    command.to_string()
                } else {
                    format!("{command} {}", format::unescape_slack_text(raw_text).trim())
                }
            } else {
                return None;
            };
            Some(Inbound::Message {
                channel: channel.to_string(),
                user: user.to_string(),
                text,
                thread: None,
            })
        }
        _ => None,
    }
}

/// `app_mention` (#400): an allow-listed user @mentions the bot in a channel
/// or thread. The session is the thread (its root `ts`, or this message's
/// `ts` when it starts one) and replies go into that thread.
fn parse_mention(cfg: &SlackConfig, event: &Value) -> Option<Inbound> {
    if event.get("bot_id").is_some()
        || event
            .get("subtype")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
    {
        return None;
    }
    // Channels only, fail closed: a group DM (`mpim`) has members who are
    // not on the allow-list, and a DM is already its own session (#400
    // review). Slack may leave `channel_type` out of `app_mention`.
    let channel_type = event
        .get("channel_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let channel_id = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");
    if !mention_channel_ok(cfg, channel_id, channel_type) {
        tracing::debug!(
            channel_type,
            channel = channel_id,
            "slack: drop mention outside a channel"
        );
        return None;
    }
    let user = event.get("user").and_then(|v| v.as_str()).unwrap_or("");
    if !user_allowed(cfg, user) {
        tracing::debug!(user, "slack: drop mention from non-allowed user");
        return None;
    }
    let channel = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");
    if channel.is_empty() || !channel.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let thread = event
        .get("thread_ts")
        .or_else(|| event.get("ts"))
        .and_then(|v| v.as_str())
        .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.'))?
        .to_string();
    let raw_text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let text = strip_mentions(&format::unescape_slack_text(raw_text));
    if text.is_empty() {
        return None;
    }
    Some(Inbound::Message {
        channel: channel.to_string(),
        user: user.to_string(),
        text,
        thread: Some(thread),
    })
}

static CONVERSATION_KINDS: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> =
    std::sync::Mutex::new(None);

/// Test seam: what `conversations.info` would say about `channel`.
pub fn set_conversation_kind_for_test(channel: &str, kind: &str) {
    CONVERSATION_KINDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Default::default)
        .insert(channel.to_string(), kind.to_string());
}

/// A mention may open a thread session only in a public or private channel.
/// A `D…` id never; a missing `channel_type` is looked up (cached), and an
/// unknown answer is a no.
fn mention_channel_ok(cfg: &SlackConfig, channel: &str, channel_type: &str) -> bool {
    if channel.starts_with('D') {
        return false;
    }
    // Team channels are opt-in, one by one (#400).
    if !cfg.mention_channels.iter().any(|c| c == channel) {
        return false;
    }
    match channel_type {
        "channel" | "group" => return true,
        "" => {}
        _ => return false,
    }
    let cached = CONVERSATION_KINDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(channel).cloned());
    let kind = match cached {
        Some(k) => k,
        None => {
            let Some(token) = bot_token(cfg) else {
                return false;
            };
            match client::conversation_kind(cfg, &token, channel) {
                Ok(k) => {
                    set_conversation_kind_for_test(channel, k);
                    k.to_string()
                }
                Err(e) => {
                    tracing::warn!(channel, "slack: cannot tell what kind of conversation a mention came from ({e}); ignoring it");
                    return false;
                }
            }
        }
    };
    matches!(kind.as_str(), "channel" | "group")
}

/// Drop leading `<@U…>` mentions of the bot (and any others before the text).
fn strip_mentions(text: &str) -> String {
    let mut rest = text.trim();
    while let Some(after) = rest.strip_prefix("<@") {
        match after.find('>') {
            Some(end) => rest = after[end + 1..].trim_start(),
            None => break,
        }
    }
    rest.trim().to_string()
}

/// Short ephemeral hint for an allow-listed user who invoked atr on a surface
/// that `parse_inbound` refuses (e.g. `/atr` in a channel, `@mention` in an
/// unconfigured channel or group DM, top-level channel button, or `/command`
/// typed directly in a non-DM). Strangers, bots, subtypes, disabled command
/// groups, and ordinary channel chat always stay silent.
pub fn wrong_surface_hint(cfg: &SlackConfig, envelope: &Value) -> Option<SlackOutgoing> {
    wrong_surface_hint_with_shown(
        cfg,
        crate::telegram::command_table::Shown::default(),
        envelope,
    )
}

pub fn wrong_surface_hint_with_shown(
    cfg: &SlackConfig,
    shown: crate::telegram::command_table::Shown,
    envelope: &Value,
) -> Option<SlackOutgoing> {
    let kind = envelope.get("type").and_then(|v| v.as_str())?;
    let payload = envelope.get("payload")?;
    let ephemeral = |channel: &str, user: &str, thread_ts: Option<String>, text: String| {
        Some(SlackOutgoing {
            channel: channel.to_string(),
            text,
            blocks: None,
            update_ts: None,
            thread_ts,
            ephemeral_user: Some(user.to_string()),
        })
    };
    match kind {
        "slash_commands" => {
            let user = payload
                .get("user_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !user_allowed(cfg, user) {
                return None;
            }
            let channel = payload
                .get("channel_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if channel.is_empty() || channel.starts_with('D') {
                return None;
            }
            let msg = if cfg.mention_channels.is_empty() {
                "atr slash commands only work in a DM with the bot."
            } else {
                "atr slash commands only work in a DM with the bot (or @mention me in an allowed channel)."
            };
            ephemeral(channel, user, None, msg.into())
        }
        "interactive" => {
            if payload.get("type").and_then(|v| v.as_str()) != Some("block_actions") {
                return None;
            }
            let user = payload
                .pointer("/user/id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !user_allowed(cfg, user) {
                return None;
            }
            let channel = payload
                .pointer("/channel/id")
                .or_else(|| payload.pointer("/container/channel_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if channel.is_empty() {
                return None;
            }
            let is_im = payload.pointer("/channel/is_im").and_then(|v| v.as_bool());
            let dm_ok = match is_im {
                Some(b) => b,
                None => channel.starts_with('D'),
            };
            if dm_ok {
                return None;
            }
            ephemeral(
                channel,
                user,
                None,
                "That button only works in a DM or an allowed channel mention thread.".into(),
            )
        }
        "events_api" => {
            let event = payload.get("event")?;
            if event.get("bot_id").is_some()
                || event
                    .get("subtype")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            let user = event.get("user").and_then(|v| v.as_str()).unwrap_or("");
            if !user_allowed(cfg, user) {
                return None;
            }
            let channel = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");
            if channel.is_empty() {
                return None;
            }
            let channel_type = event
                .get("channel_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let ev_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let thread = event
                .get("thread_ts")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.'))
                .map(str::to_string);
            match ev_type {
                "app_mention" => {
                    // DMs already receive the regular `message` event; do not double-reply.
                    if channel.starts_with('D') || channel_type == "im" {
                        return None;
                    }
                    if mention_channel_ok(cfg, channel, channel_type) {
                        return None;
                    }
                    let msg = if channel_type == "mpim" {
                        "atr does not answer in group DMs — message me in a direct message instead."
                    } else if cfg.mention_channels.is_empty() {
                        "atr only answers in a DM right now — message me in a direct message, or add this channel to [slack] mention_channels."
                    } else {
                        "atr is not enabled for @mentions in this channel — use a DM or add this channel to [slack] mention_channels."
                    };
                    ephemeral(channel, user, thread, msg.into())
                }
                "message" => {
                    if channel_type == "im" || channel.starts_with('D') {
                        return None;
                    }
                    // Never reply to ordinary channel chat; only hint when the user
                    // explicitly typed an atr `/command` (or `/atr …`) in a non-DM.
                    let raw_text = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let trimmed = format::unescape_slack_text(raw_text);
                    let trimmed = trimmed.trim();
                    let first = trimmed.split_whitespace().next().unwrap_or("");
                    let is_atr_slash = first.starts_with('/')
                        && (first.eq_ignore_ascii_case("/atr")
                            || crate::telegram::command_table::lookup(first)
                                .is_some_and(|c| shown.has(c.group)));
                    if !is_atr_slash {
                        return None;
                    }
                    let msg = if channel_type == "mpim" {
                        "atr commands only work in a direct message (not group DMs)."
                    } else if cfg.mention_channels.iter().any(|c| c == channel) {
                        "In a channel, @mention me (for example `@atr /status`) or send that command in a DM."
                    } else {
                        "atr commands work in a DM with the bot (or @mention me in an allowed channel)."
                    };
                    ephemeral(channel, user, thread, msg.into())
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Process one Socket Mode envelope through the shared Telegram/tgagent core.
/// Public for unit tests.
pub fn handle_envelope(shared: &Shared, envelope: &Value) -> Vec<SlackOutgoing> {
    let (cfg, shown) = {
        let full = crate::util::read_or_recover(&shared.config);
        (
            full.slack.clone(),
            crate::telegram::command_table::Shown::of(&full.telegram),
        )
    };
    let Some(inbound) = parse_inbound(&cfg, envelope) else {
        return wrong_surface_hint_with_shown(&cfg, shown, envelope)
            .into_iter()
            .collect();
    };
    let secrets = secrets_for(&cfg);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    match inbound {
        Inbound::Message {
            channel,
            text,
            user,
            thread,
        } => {
            let outs = crate::telegram::handle_slack_message(
                shared,
                &channel,
                thread.as_deref(),
                &user,
                &text,
            )
            .unwrap_or_default();
            outs.iter()
                .map(|o| in_thread(format::outgoing_to_slack(o, &channel, None, &refs), &thread))
                .collect()
        }
        Inbound::Action {
            channel,
            data,
            message_ts,
            message_text,
            user,
            thread,
        } => {
            let outs = crate::telegram::handle_slack_callback_with_text(
                shared,
                &channel,
                thread.as_deref(),
                &user,
                &data,
                message_ts.is_some(),
                message_text.as_deref(),
            )
            .unwrap_or_default();
            outs.iter()
                .map(|o| {
                    let mut so = in_thread(
                        format::outgoing_to_slack(o, &channel, message_ts.clone(), &refs),
                        &thread,
                    );
                    if o.callback_toast.as_deref() == Some(crate::telegram::OWNER_ONLY_TOAST) {
                        so.ephemeral_user = Some(user.clone());
                    }
                    so
                })
                .collect()
        }
    }
}

fn in_thread(mut out: SlackOutgoing, thread: &Option<String>) -> SlackOutgoing {
    out.thread_ts = thread.clone();
    out
}

/// Deliver a completed assistant turn (`sl_<channel>`) back to Slack,
/// including any Confirm cards for `ATR:` commands, and log the turn to
/// the shared host-local memory.
/// The answer of a Slack turn that the hub's bot sends (#526): the Markdown
/// as mrkdwn, as the direct path sends it, then the `_on worker …_` line
/// (added after the conversion so it stays mrkdwn italics).
pub(crate) fn hub_answer_text(md: &str, worker: &str) -> String {
    let mut text = format::assistant_markdown_to_mrkdwn(md);
    if !worker.is_empty() {
        text.push_str(&format!("\n_on worker {worker}_"));
    }
    text
}

pub fn deliver_assistant_result(
    shared: &Shared,
    channel: &str,
    key: &str,
    run_id: i64,
    outcome: &str,
) {
    let cfg = crate::util::read_or_recover(&shared.config).slack.clone();
    let secrets = secrets_for(&cfg);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let outs = crate::telegram::assistant_reply_for_slack(shared, channel, key, run_id, outcome);
    let thread = thread_from_assistant_key(key);
    // #447 part 3: the bot runs in the hub service: the answer (and its
    // Confirm buttons) rides on this worker's reports to the hub.
    let full = crate::util::read_or_recover(&shared.config).clone();
    let to = format!("sl:{}", output_spec(channel, thread.as_deref()));
    if crate::hub_report::hub_sends_replies(&full, &shared.db, &to) {
        let worker = full.hub_report.worker.trim().to_string();
        for (i, o) in outs.iter().enumerate() {
            let text = if i == 0 && outcome == "success" {
                hub_answer_text(&o.text, &worker)
            } else {
                o.text.clone()
            };
            let text = sanitize_full(&text, &refs);
            if !crate::hub_report::leave_chat_to_hub(
                shared,
                &full,
                key,
                &to,
                &text,
                o.markup.as_ref(),
            ) {
                // Not held: send it from here when this worker has a token.
                tracing::warn!(task = %key, "slack: assistant answer for the hub not held; sending it from here");
                if let Some(token) = bot_token(&cfg) {
                    let mut o = o.clone();
                    o.text = text;
                    let so =
                        in_thread(format::outgoing_to_slack(&o, channel, None, &refs), &thread);
                    client::send_outgoing(&cfg, &token, &so);
                }
            }
        }
        crate::tgagent::on_assistant_turn(shared, key, run_id, outcome);
        let (line, _queued) = crate::telegram::run_diag_followup(shared, key, run_id, outcome);
        if let Some(line) = line {
            let _ = crate::hub_report::leave_chat_to_hub(shared, &full, "", &to, &line, None);
        }
        return;
    }
    if let Some(token) = bot_token(&cfg) {
        for (i, o) in outs.iter().enumerate() {
            let mut o = o.clone();
            if i == 0 && outcome == "success" {
                // The answer is Markdown; Slack wants mrkdwn (#526).
                o.text = format::assistant_markdown_to_mrkdwn(&o.text);
            }
            let slack_out = in_thread(format::outgoing_to_slack(&o, channel, None, &refs), &thread);
            client::send_outgoing(&cfg, &token, &slack_out);
        }
    }
    crate::tgagent::on_assistant_turn(shared, key, run_id, outcome);
    // `ATR: /diag …` (#400): run the read-only commands, queue their output.
    let (line, _queued) = crate::telegram::run_diag_followup(shared, key, run_id, outcome);
    if let (Some(line), Some(token)) = (line, bot_token(&cfg)) {
        let o = crate::telegram::Outgoing {
            chat_id: slack_chat_id(channel),
            text: line,
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
        client::send_outgoing(
            &cfg,
            &token,
            &in_thread(format::outgoing_to_slack(&o, channel, None, &refs), &thread),
        );
    }
}

fn backoff_delay(err_streak: u32) -> Duration {
    let shift = err_streak.saturating_sub(1).min(5);
    Duration::from_secs((2u64 << shift).min(60))
}

/// Run one Socket Mode session until disconnect, error, or `[slack] enabled` turns false.
pub(crate) fn run_socket_session(
    shared: &Arc<Shared>,
    ws_url: &str,
) -> std::result::Result<(), String> {
    let cfg = crate::util::read_or_recover(&shared.config).slack.clone();
    let secrets = secrets_for(&cfg);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();

    let mut client = ws::WsClient::connect(ws_url, SOCKET_CONNECT_TIMEOUT, SOCKET_READ_TIMEOUT)
        .map_err(|e| {
            redact(
                &format!("connect {}: {e:#}", ws::redact_ws_url(ws_url)),
                &refs,
            )
        })?;

    loop {
        if !crate::util::read_or_recover(&shared.config).slack.enabled {
            let _ = client.send_close();
            return Ok(());
        }
        maybe_daily(shared);
        match client.read_message() {
            Ok(ws::WsMessage::Timeout) => {
                if let Err(e) = client.send_ping(b"atr") {
                    return Err(redact(&format!("ping failed: {e:#}"), &refs));
                }
            }
            Ok(ws::WsMessage::Ping(p)) => {
                if let Err(e) = client.send_pong(&p) {
                    return Err(redact(&format!("pong failed: {e:#}"), &refs));
                }
            }
            Ok(ws::WsMessage::Pong(_)) => {}
            Ok(ws::WsMessage::Close) => {
                return Ok(());
            }
            Ok(ws::WsMessage::Text(text)) => {
                let Ok(env) = serde_json::from_str::<Value>(&text) else {
                    tracing::debug!("slack: ignoring non-json socket frame");
                    continue;
                };
                // Ack immediately per Slack Socket Mode spec (must be within 3s).
                if let Some(eid) = env.get("envelope_id").and_then(|v| v.as_str()) {
                    let ack = json!({"envelope_id": eid}).to_string();
                    if let Err(e) = client.send_text(&ack) {
                        return Err(redact(&format!("ack failed: {e:#}"), &refs));
                    }
                }
                match env.get("type").and_then(|v| v.as_str()) {
                    Some("hello") => {
                        health::observe_socket(&shared.config_path, None);
                    }
                    Some("disconnect") => {
                        tracing::info!("slack socket disconnect requested; reconnecting");
                        return Ok(());
                    }
                    Some("events_api" | "interactive" | "slash_commands") => {
                        let shared2 = Arc::clone(shared);
                        spawn_off_socket(move || {
                            let slack_cfg =
                                crate::util::read_or_recover(&shared2.config).slack.clone();
                            let outs = handle_envelope(&shared2, &env);
                            if let Some(token) = bot_token(&slack_cfg) {
                                for o in outs {
                                    client::send_outgoing(&slack_cfg, &token, &o);
                                }
                            }
                        });
                    }
                    _ => {}
                }
            }
            Err(e) => {
                return Err(redact(&format!("{e:#}"), &refs));
            }
        }
    }
}

fn spawn_off_socket(work: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(work);
        }
        Err(_) => {
            std::thread::spawn(work);
        }
    }
}

pub async fn bot_loop(shared: Arc<Shared>) {
    let mut err_streak = 0u32;
    // One Socket Mode receiver per app token on this host (#447): Slack
    // hands each event to one of the open connections, so a second one
    // would take events the first never sees. See `bot_lock`.
    let mut lock = crate::bot_lock::Holder::new(crate::bot_lock::Kind::Slack);
    loop {
        let cfg = crate::util::read_or_recover(&shared.config).slack.clone();
        if !cfg.enabled {
            err_streak = 0;
            lock.release();
            tokio::time::sleep(Duration::from_secs(2)).await;
            continue;
        }
        // Alerts-only mode (no allowed_user_ids) still ticks daily summary.
        if cfg.allowed_user_ids.is_empty() {
            lock.release();
            // No socket here, so record whether this process can post at
            // all: `atr doctor` reads shadow.env, the service only has the
            // environment it was started with.
            if bot_token(&cfg).is_some() {
                health::observe_socket(&shared.config_path, None);
            } else if !cfg.alerts.channel.trim().is_empty() {
                health::observe_socket(
                    &shared.config_path,
                    Some(&health::missing_env_error(&cfg.bot_token_env)),
                );
            }
            let s2 = Arc::clone(&shared);
            let _ = tokio::task::spawn_blocking(move || maybe_daily(&s2)).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }
        let Some(atoken) = app_token(&cfg) else {
            tracing::warn!(
                env = %cfg.app_token_env,
                "slack enabled with allowed_user_ids but app token env var is unset"
            );
            health::observe_socket(
                &shared.config_path,
                Some(&health::missing_env_error(&cfg.app_token_env)),
            );
            let s2 = Arc::clone(&shared);
            let _ = tokio::task::spawn_blocking(move || maybe_daily(&s2)).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        if bot_token(&cfg).is_none() {
            tracing::warn!(
                env = %cfg.bot_token_env,
                "slack enabled but bot token env var is unset"
            );
            health::observe_socket(
                &shared.config_path,
                Some(&health::missing_env_error(&cfg.bot_token_env)),
            );
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        if !lock.may_receive(&shared.config_path, &api_base(&cfg), &atoken) {
            // Another process receives for this app token: post, never receive.
            err_streak = 0;
            let s2 = Arc::clone(&shared);
            let _ = tokio::task::spawn_blocking(move || maybe_daily(&s2)).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }

        let s2 = Arc::clone(&shared);
        let cfg_clone = cfg.clone();
        let res = tokio::task::spawn_blocking(move || {
            let url = client::apps_connections_open(&cfg_clone, &atoken)?;
            run_socket_session(&s2, &url)
        })
        .await
        .unwrap_or_else(|e| Err(format!("slack socket task failed: {e}")));

        match res {
            Ok(()) => {
                err_streak = 0;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Err(err) => {
                health::observe_socket(&shared.config_path, Some(&err));
                err_streak = err_streak.saturating_add(1);
                tokio::time::sleep(backoff_delay(err_streak)).await;
            }
        }
    }
}

/// One `atr doctor` check line for Slack: token present, reachable, allow-list set.
/// Never prints any token.
pub fn doctor_check(cfg: &Config, config_path: &Path) -> crate::doctor::Check {
    use crate::doctor::{Check, Status};
    if !cfg.slack.enabled {
        return Check {
            name: "slack".into(),
            status: Status::Ok,
            detail: "disabled".into(),
            hint: None,
        };
    }
    let sc = &cfg.slack;
    let bot_key = sc.bot_token_env.as_str();
    let app_key = sc.app_token_env.as_str();
    let bot_env = read_env_nonempty(bot_key);
    let app_env = read_env_nonempty(app_key);
    let shadow = crate::telegram_setup::shadow_env_path(config_path);
    let bot_shadow = crate::telegram_setup::read_shadow_env_var(&shadow, bot_key);
    let app_shadow = crate::telegram_setup::read_shadow_env_var(&shadow, app_key);
    let bot_val = bot_env.clone().or(bot_shadow.clone());
    let app_val = app_env.clone().or(app_shadow.clone());

    let mut raw_secrets: Vec<&str> = Vec::new();
    if let Some(ref v) = bot_val {
        raw_secrets.push(v.as_str());
    }
    if let Some(ref v) = app_val {
        raw_secrets.push(v.as_str());
    }

    let bot_part = if bot_env.is_some() {
        format!("{bot_key} set")
    } else if bot_shadow.is_some() {
        format!("{bot_key} in shadow.env")
    } else {
        format!("{bot_key} unset")
    };

    let chat_on = !sc.allowed_user_ids.is_empty();
    let alerts_on = !sc.alerts.channel.trim().is_empty();

    let app_part = if app_env.is_some() {
        format!("{app_key} set")
    } else if app_shadow.is_some() {
        format!("{app_key} in shadow.env")
    } else if chat_on {
        format!("{app_key} unset")
    } else {
        format!("{app_key} unset (alerts-only)")
    };

    let allow_part = if chat_on {
        format!("allow-list={} user(s)", sc.allowed_user_ids.len())
    } else if alerts_on {
        "allow-list=empty (alerts-only)".into()
    } else {
        "allow-list=empty".into()
    };

    let mut status = Status::Ok;
    let mut hints: Vec<String> = Vec::new();
    let reach_part = if let Some(ref tok) = bot_val {
        match client::auth_test(sc, tok) {
            Ok(info) => {
                let who = match (info.team.is_empty(), info.user.is_empty()) {
                    (false, false) => format!("reachable ({}/{})", info.team, info.user),
                    (false, true) => format!("reachable ({})", info.team),
                    (true, false) => format!("reachable ({})", info.user),
                    (true, true) => "reachable".into(),
                };
                who
            }
            Err(e) => {
                status = Status::Fail;
                hints.push("check Slack bot token and network access to slack.com/api".into());
                format!("unreachable ({})", redact(&e, &raw_secrets))
            }
        }
    } else {
        status = Status::Fail;
        hints.push(format!(
            "put {bot_key} in ~/.config/atr/shadow.env (mode 0600), never in config.toml"
        ));
        "not checked (no bot token)".into()
    };

    if chat_on && app_val.is_none() {
        status = Status::Fail;
        hints.push(format!(
            "put {app_key} (xapp-...) in ~/.config/atr/shadow.env (mode 0600) for Socket Mode"
        ));
    }
    if !chat_on && !alerts_on {
        status = Status::Fail;
        hints.push("set [slack] allowed_user_ids and/or [slack.alerts] channel".into());
    }
    // The two tokens are easy to paste into each other's variable. Only the
    // prefix is looked at; no value is printed.
    if bot_val.as_deref().is_some_and(|t| t.starts_with("xapp-")) {
        status = Status::Fail;
        hints.push(format!(
            "{bot_key} holds an app-level token (xapp-); it needs the bot token (xoxb-). The two may be swapped"
        ));
    }
    if chat_on && app_val.as_deref().is_some_and(|t| !t.starts_with("xapp-")) {
        status = Status::Fail;
        hints.push(format!(
            "{app_key} must be the app-level token (xapp-, scope connections:write) for Socket Mode"
        ));
    }

    let mut parts = vec![bot_part, app_part, reach_part, allow_part];
    if alerts_on {
        parts.push(format!("alerts={}", sc.alerts.channel.trim()));
    }
    // What the running service sees. This check reads shadow.env itself, but
    // `atr serve` only has the tokens it was started with, so "token present
    // and reachable" here does not prove the service can post or connect.
    let service_can_be_judged =
        bot_val.is_some() && (chat_on || alerts_on) && (!chat_on || app_val.is_some());
    if service_can_be_judged {
        let h = health::status_json(cfg, config_path, jiff::Timestamp::now());
        let msg = h["message"].as_str().unwrap_or("").to_string();
        let restart = "restart atr serve (atr service restart); it reads the Slack tokens from shadow.env only at start";
        match h["level"].as_str().unwrap_or("unknown") {
            "ok" => parts.push(if chat_on { "socket ok" } else { "service ok" }.into()),
            level @ ("warn" | "fail") => {
                if level == "fail" {
                    status = Status::Fail;
                } else if status == Status::Ok {
                    status = Status::Warn;
                }
                parts.push(format!("service: {msg}"));
                hints.push(if msg.contains("atr serve environment") {
                    restart.into()
                } else {
                    "atr logs shows `slack socket failing`; check the app token, Socket Mode in the Slack app, and network to slack.com".into()
                });
            }
            _ => {
                if status == Status::Ok {
                    status = Status::Warn;
                }
                parts.push("service: no Slack state recorded by atr serve yet".into());
                hints.push(format!("start atr serve, or {restart}"));
            }
        }
    }
    let detail = redact(&parts.join(", "), &raw_secrets);
    let hint = (!hints.is_empty()).then(|| redact(&hints.join("; "), &raw_secrets));
    Check {
        name: "slack".into(),
        status,
        detail,
        hint,
    }
}

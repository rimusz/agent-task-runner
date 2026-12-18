//! Slack alert sink: one event = one message, non-blocking worker pool,
//! same event names & filter semantics as Telegram.

use super::{bot_token, client, sanitize, secrets_for};
use crate::app::Shared;
use crate::config::{Config, SlackConfig};
use crate::notify::Event;
use crate::util::ResultLogExt;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const WARN_EVERY: Duration = Duration::from_secs(60);
const SLACK_QUEUE_CAP: usize = 64;
const SLACK_WORKERS: usize = 2;

static LAST_WARN: Mutex<Option<Instant>> = Mutex::new(None);
static SLACK_TX: OnceLock<std::sync::mpsc::SyncSender<Box<dyn FnOnce() + Send>>> = OnceLock::new();

fn alert_sender() -> &'static std::sync::mpsc::SyncSender<Box<dyn FnOnce() + Send>> {
    SLACK_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Box<dyn FnOnce() + Send>>(SLACK_QUEUE_CAP);
        let rx = std::sync::Arc::new(Mutex::new(rx));
        for i in 0..SLACK_WORKERS {
            let rx = std::sync::Arc::clone(&rx);
            let _ = std::thread::Builder::new()
                .name(format!("slack-notify-{i}"))
                .spawn(move || loop {
                    let job = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match job {
                        Ok(f) => f(),
                        Err(_) => break,
                    }
                });
        }
        tx
    })
}

/// Same `events` filter semantics as Telegram (`empty` = every standard event
/// except opt-in `cache_miss`; `stalled` admits `cap_reached`).
pub fn allows_event(cfg: &SlackConfig, event: Event) -> bool {
    crate::notify::names_allow(&cfg.events, event)
}

pub fn should_deliver(
    cfg: &SlackConfig,
    event: Event,
    is_terminal_failure: bool,
    shadow: bool,
) -> bool {
    if shadow || !cfg.enabled || cfg.alerts.channel.trim().is_empty() {
        return false;
    }
    allows_event(cfg, event)
        && crate::notify::alerts_allow(cfg.alerts.mode, event, is_terminal_failure)
}

pub fn format_alert_body(cfg: &SlackConfig, body: &str) -> String {
    let prefix = if cfg.prefix.is_empty() {
        "atr:"
    } else {
        cfg.prefix.as_str()
    };
    let secrets = secrets_for(cfg);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    sanitize(&format!("{prefix} {body}"), &refs)
}

/// Synchronously post one alert message to `[slack.alerts] channel` in one
/// HTTP attempt (no in-call sleeps), splitting retryable failures (DNS,
/// connect, 429, 5xx) from permanent/ambiguous ones (4xx, read timeouts after
/// send) so outbox callers never duplicate an alert whose delivery is unknown.
pub fn post_alert_once(cfg: &SlackConfig, body: &str) -> crate::notify::DeliveryOutcome {
    post_alert_once_timeout(cfg, body, Duration::from_secs(10))
}

pub(crate) fn post_alert_once_timeout(
    cfg: &SlackConfig,
    body: &str,
    timeout: Duration,
) -> crate::notify::DeliveryOutcome {
    if !cfg.enabled {
        return crate::notify::DeliveryOutcome::Delivered;
    }
    let channel = cfg.alerts.channel.trim();
    if channel.is_empty() {
        return crate::notify::DeliveryOutcome::Delivered;
    }
    let Some(token) = bot_token(cfg) else {
        return crate::notify::DeliveryOutcome::PermanentOrAmbiguous(format!(
            "{} unset",
            cfg.bot_token_env
        ));
    };
    let text = format_alert_body(cfg, body);
    let url = format!("{}/chat.postMessage", super::api_base(cfg));
    let payload = serde_json::json!({
        "channel": channel,
        "text": text,
    });
    let agent = crate::util::ureq_agent(timeout);
    let resp = agent
        .post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json; charset=utf-8")
        .send_json(payload);
    match resp {
        Ok(r) => {
            let retry_after = r
                .header("retry-after")
                .and_then(|h| h.trim().parse::<u64>().ok());
            match crate::util::read_json::<serde_json::Value>(r) {
                Ok(v) if v.get("ok").and_then(|b| b.as_bool()) == Some(true) => {
                    crate::notify::DeliveryOutcome::Delivered
                }
                Ok(v) => {
                    let err = v
                        .get("error")
                        .and_then(|s| s.as_str())
                        .unwrap_or("unknown_error");
                    let msg = super::redact(&format!("slack api error: {err}"), &[&token]);
                    // Slack reports transient rate-limit and service_unavailable
                    // as HTTP 200 with ok:false (message not posted); keep
                    // internal_error, fatal_error, request_timeout non-retryable.
                    if matches!(err, "ratelimited" | "service_unavailable") {
                        crate::notify::DeliveryOutcome::Retryable {
                            msg,
                            retry_after_secs: retry_after,
                        }
                    } else {
                        crate::notify::DeliveryOutcome::PermanentOrAmbiguous(msg)
                    }
                }
                Err(e) => crate::notify::DeliveryOutcome::PermanentOrAmbiguous(super::redact(
                    &format!("invalid json after 200 (delivery unknown; not retried): {e}"),
                    &[&token],
                )),
            }
        }
        Err(ureq::Error::Status(code, r)) => {
            let retry_after = r
                .header("retry-after")
                .and_then(|h| h.trim().parse::<u64>().ok());
            let txt = r.into_string().unwrap_or_default();
            let msg = super::redact(
                &format!("HTTP {code}: {}", txt.chars().take(300).collect::<String>()),
                &[&token],
            );
            if code == 429 || (500..600).contains(&code) {
                crate::notify::DeliveryOutcome::Retryable {
                    msg,
                    retry_after_secs: retry_after,
                }
            } else {
                crate::notify::DeliveryOutcome::PermanentOrAmbiguous(msg)
            }
        }
        Err(ureq::Error::Transport(t)) => {
            let msg = super::redact(&t.to_string(), &[&token]);
            match t.kind() {
                ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                    crate::notify::DeliveryOutcome::Retryable {
                        msg,
                        retry_after_secs: None,
                    }
                }
                _ => crate::notify::DeliveryOutcome::PermanentOrAmbiguous(format!(
                    "{msg} (delivery unknown; not retried)"
                )),
            }
        }
    }
}

/// Synchronously post one alert message to `[slack.alerts] channel`.
/// Used by the background worker pool and unit tests.
pub fn post_alert_sync(cfg: &SlackConfig, body: &str) -> std::result::Result<(), String> {
    if !cfg.enabled {
        return Ok(());
    }
    let channel = cfg.alerts.channel.trim();
    if channel.is_empty() {
        return Ok(());
    }
    let Some(token) = bot_token(cfg) else {
        return Err(format!("{} unset", cfg.bot_token_env));
    };
    let text = format_alert_body(cfg, body);
    client::post_message(cfg, &token, channel, &text, None, None).map(|_| ())
}

fn dispatch_async(cfg: SlackConfig, body: String) {
    let sent = alert_sender().try_send(Box::new(move || {
        if let Err(e) = post_alert_sync(&cfg, &body) {
            warn_fail(&e);
        }
    }));
    if let Err(e) = sent {
        warn_fail(&format!("slack alert dropped: {e}"));
    }
}

/// Task-lifecycle alert (filtered by `[slack] events` and `[slack.alerts] mode`).
/// Non-blocking; a failure to post never blocks or fails a run.
pub fn notify_event(cfg: &Config, event: Event, body: &str, shadow: bool) {
    let is_failure = event != Event::CapReached || !body.contains("resuming same session");
    if !should_deliver(&cfg.slack, event, is_failure, shadow) {
        if !shadow && cfg.slack.enabled && !cfg.slack.alerts.channel.trim().is_empty() {
            tracing::debug!(event = event.as_str(), "slack event filtered");
        }
        return;
    }
    dispatch_async(cfg.slack.clone(), body.to_string());
}

/// Task-lifecycle alert card (filtered by `[slack] events` and `[slack.alerts] mode`).
/// One event is one message; non-blocking.
pub fn notify_alert(cfg: &Config, event: Event, card: &crate::telegram::AlertCard, shadow: bool) {
    if !should_deliver(&cfg.slack, event, card.is_terminal_failure, shadow) {
        if !shadow && cfg.slack.enabled && !cfg.slack.alerts.channel.trim().is_empty() {
            tracing::debug!(event = event.as_str(), "slack event filtered");
        }
        return;
    }
    dispatch_async(cfg.slack.clone(), card.text.clone());
}

/// Unfiltered alert (token-expiry, health, selfcheck, runnerlock, daily summary).
/// Bypasses `[slack] events` and `[slack.alerts] mode`, like Telegram.
pub fn send_unfiltered_alert(cfg: &Config, body: &str) {
    if !cfg.slack.enabled || cfg.slack.alerts.channel.trim().is_empty() {
        return;
    }
    dispatch_async(cfg.slack.clone(), body.to_string());
}

/// Deliver a non-assistant task reply back to where it was queued: a DM
/// channel (`<channel>`) or a channel thread (`<channel>/<thread ts>`, #400).
/// Needs the bot token only, not `[slack] enabled` (that gates the socket):
/// a worker whose bot moved to the hub (#447) still answers the DM or thread
/// that started one of its tasks.
pub fn deliver_task_reply(cfg: &Config, channel: &str, body: &str) {
    if channel.trim().is_empty() {
        return;
    }
    if bot_token(&cfg.slack).is_none() {
        if !cfg.slack.enabled {
            tracing::warn!(
                env = %cfg.slack.bot_token_env,
                "slack task reply not sent: [slack] is off here and its bot token is not set \
                 (keep the token on a worker whose bot runs in the hub service)"
            );
        }
        return;
    }
    let slack_cfg = cfg.slack.clone();
    let (ch, thread) = match channel.trim().split_once('/') {
        Some((c, t)) => (c.to_string(), Some(t.to_string())),
        None => (channel.trim().to_string(), None),
    };
    let msg = body.to_string();
    let sent = alert_sender().try_send(Box::new(move || {
        let Some(token) = bot_token(&slack_cfg) else {
            return;
        };
        let secrets = secrets_for(&slack_cfg);
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let clean = super::sanitize_full(&msg, &refs);
        for chunk in super::format::split_slack_text(&clean, super::MAX_TEXT) {
            if let Err(e) =
                client::post_message(&slack_cfg, &token, &ch, &chunk, None, thread.as_deref())
            {
                warn_fail(&e);
            }
        }
    }));
    if let Err(e) = sent {
        warn_fail(&format!("slack task reply dropped: {e}"));
    }
}

/// Post daily summary to `[slack.alerts] channel` once per day when `[slack] daily_summary` is set.
/// Unfiltered by `[slack] events`, matching Telegram.
pub fn maybe_daily(shared: &Shared) {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let spec = cfg.slack.daily_summary.trim();
    if spec.is_empty() || !cfg.slack.enabled || cfg.slack.alerts.channel.trim().is_empty() {
        return;
    }
    let Some((h, m, tz)) = crate::telegram::parse_daily_spec(spec, &cfg.display_timezone) else {
        return;
    };
    let (ch, cm) = tz.now_local_hm();
    if (ch, cm) < (h, m) {
        return;
    }
    let today = tz.today();
    if shared.db.meta_get("slack_daily").ok().flatten().as_deref() == Some(today.as_str()) {
        return;
    }
    shared
        .db
        .meta_set("slack_daily", &today)
        .or_log("db.meta_set");
    let text = crate::telegram::daily_summary_text_for(shared, &tz);
    let Some(token) = bot_token(&cfg.slack) else {
        return;
    };
    let secrets = secrets_for(&cfg.slack);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let clean = super::sanitize_full(&text, &refs);
    for chunk in super::format::split_slack_text(&clean, super::MAX_TEXT) {
        if let Err(e) = client::post_message(
            &cfg.slack,
            &token,
            cfg.slack.alerts.channel.trim(),
            &chunk,
            None,
            None,
        ) {
            warn_fail(&e);
        }
    }
}

fn warn_fail(err: &str) {
    let text = crate::github_auth::redact_secrets(err);
    let mut g = LAST_WARN.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if g.map(|t| now.saturating_duration_since(t) >= WARN_EVERY)
        .unwrap_or(true)
    {
        tracing::warn!("slack notify failed: {text}");
        *g = Some(now);
    }
}

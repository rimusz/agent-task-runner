//! Hub-side state, deduplication, and chat notification for worker-reported
//! macOS human prompts and daily CLI login health (#510).
//!
//! Only the hub sends these alerts (via its Telegram and Slack bot, filtered
//! by `[telegram] events` / `[slack] events` and `alerts` modes). Workers
//! never send them directly.
//!
//! Open prompt state (`prompt_alert_open:<worker>`), reported unhealthy login
//! state (`login_health_state:<worker>`), and queued outgoing alerts
//! (`prompt_alert_outbox:<id>`) are all stored in the hub's SQLite `meta`
//! table so hub restarts never send duplicate alerts or lose pending ones.

use super::{LoginState, LoginStatus, PromptKind, PromptState};
use crate::app::Shared;
use crate::config::Config;
use crate::db::Db;
use crate::notify::Event;
use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

const META_PROMPTS_PREFIX: &str = "prompt_alert_open:";
const META_LOGINS_PREFIX: &str = "login_health_state:";
const META_OUTBOX_PREFIX: &str = "prompt_alert_outbox:";

/// Maximum prompt entries accepted per worker report.
const MAX_PROMPTS_PER_REPORT: usize = 16;
/// Maximum CLI login entries accepted per worker report.
const MAX_LOGINS_PER_REPORT: usize = 32;

/// One hub-side alert queued in SQLite `meta` for `flush_hub_alerts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubAlert {
    /// `Event::HumanPrompt` (`"human_prompt"`) or `Event::LoginHealth` (`"login_health"`).
    pub event: String,
    pub task_key: String,
    pub state_key: String,
    /// Alert body without the `atr:` prefix (Telegram and Slack prepend it).
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReportedLogin {
    /// `"expiring"`, `"expired"`, or `"logged_out"`.
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
}

/// Process a worker's `prompt_state` and `login_health` report fields on the
/// hub, updating durable state in `db` and queuing any new / cleared / fixed
/// alerts into the hub's outbox. Returns the number of alerts queued.
pub fn take_report(
    db: &Db,
    worker: &str,
    prompts: Option<&[PromptState]>,
    logins: Option<&[LoginStatus]>,
    now: Timestamp,
) -> Result<usize> {
    let mut queued = Vec::new();
    if let Some(prompts) = prompts {
        queued.extend(reconcile_prompts(db, worker, prompts, now)?);
    }
    if let Some(logins) = logins {
        queued.extend(reconcile_logins(db, worker, logins, now)?);
    }
    for alert in &queued {
        let id = next_outbox_id(now);
        db.meta_set(
            &format!("{META_OUTBOX_PREFIX}{id}"),
            &serde_json::to_string(alert)?,
        )?;
    }
    Ok(queued.len())
}

/// Flush all queued human-prompt and login-health alerts on the hub through
/// its chat bot (Telegram + Slack, respecting `events` and `alerts` filters).
pub fn flush_hub_alerts(shared: &Shared, cfg: &Config) {
    if !shared.role().runs_hub() || !cfg.hub.enabled {
        return;
    }
    let rows = shared
        .db
        .meta_with_prefix(META_OUTBOX_PREFIX)
        .unwrap_or_default();
    let mut sorted = rows;
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (id, raw) in sorted {
        let key = format!("{META_OUTBOX_PREFIX}{id}");
        if let Ok(alert) = serde_json::from_str::<HubAlert>(&raw) {
            if let Ok(event) = Event::parse_in(&alert.event, "prompt_alert") {
                let card = crate::telegram::AlertCard {
                    task_key: alert.task_key.clone(),
                    state_key: alert.state_key.clone(),
                    chain_key: alert.task_key.clone(),
                    text: alert.text.clone(),
                    is_terminal_failure: true,
                };
                crate::notify::emit_chat_alert(cfg, event, &card, false);
                tracing::info!(
                    event = event.as_str(),
                    key = %alert.task_key,
                    "hub: prompt/login alert emitted"
                );
            }
        }
        let _ = shared.db.meta_delete(&key);
    }
}

/// Read currently queued hub alerts without flushing (for tests).
#[cfg(test)]
pub(crate) fn pending_outbox(db: &Db) -> Vec<HubAlert> {
    let mut rows = db.meta_with_prefix(META_OUTBOX_PREFIX).unwrap_or_default();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    rows.into_iter()
        .filter_map(|(_, raw)| serde_json::from_str::<HubAlert>(&raw).ok())
        .collect()
}

fn next_outbox_id(now: Timestamp) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:016}|{:012}", now.as_millisecond().max(0), n)
}

// ------------------------------------------------------ prompt reconciliation

fn reconcile_prompts(
    db: &Db,
    worker: &str,
    reported: &[PromptState],
    now: Timestamp,
) -> Result<Vec<HubAlert>> {
    let meta_key = format!("{META_PROMPTS_PREFIX}{worker}");
    let prev: BTreeMap<String, String> = db
        .meta_get(&meta_key)?
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let now_str = crate::rfc3339::secs(now);
    let mut incoming: BTreeMap<PromptKind, String> = BTreeMap::new();
    for p in reported.iter().take(MAX_PROMPTS_PER_REPORT) {
        let Some(kind) = PromptKind::parse(&p.kind) else {
            continue;
        };
        let first_seen = crate::rfc3339::parse(&p.first_seen)
            .map(crate::rfc3339::secs)
            .unwrap_or_else(|| now_str.clone());
        incoming.entry(kind).or_insert(first_seen);
    }

    let mut next: BTreeMap<String, String> = BTreeMap::new();
    let mut alerts = Vec::new();

    for (kind, first_seen) in &incoming {
        let k = kind.as_str().to_string();
        if let Some(existing_since) = prev.get(&k) {
            // Already announced; preserve the hub's original first-seen time.
            next.insert(k, existing_since.clone());
        } else {
            next.insert(k.clone(), first_seen.clone());
            alerts.push(HubAlert {
                event: Event::HumanPrompt.as_str().to_string(),
                task_key: format!("prompt:{worker}:{k}"),
                state_key: format!("open:{first_seen}"),
                text: prompt_open_text(worker, *kind, first_seen),
            });
        }
    }

    for (kind_str, prev_since) in &prev {
        let Some(kind) = PromptKind::parse(kind_str) else {
            continue;
        };
        if !incoming.contains_key(&kind) {
            let waited_secs = crate::rfc3339::parse(prev_since)
                .map(|t| now.duration_since(t).as_secs().max(0))
                .unwrap_or(0);
            alerts.push(HubAlert {
                event: Event::HumanPrompt.as_str().to_string(),
                task_key: format!("prompt:{worker}:{kind_str}"),
                state_key: format!("cleared:{now_str}"),
                text: prompt_cleared_text(worker, kind, waited_secs, prev_since),
            });
        }
    }

    if next != prev {
        if next.is_empty() {
            db.meta_delete(&meta_key)?;
        } else {
            db.meta_set(&meta_key, &serde_json::to_string(&next)?)?;
        }
    }

    Ok(alerts)
}

// ------------------------------------------------------- login reconciliation

fn sanitize_cli_name(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.len() > 32 {
        return None;
    }
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(s.to_ascii_lowercase())
    } else {
        None
    }
}

fn reconcile_logins(
    db: &Db,
    worker: &str,
    reported: &[LoginStatus],
    now: Timestamp,
) -> Result<Vec<HubAlert>> {
    let meta_key = format!("{META_LOGINS_PREFIX}{worker}");
    let prev: BTreeMap<String, ReportedLogin> = db
        .meta_get(&meta_key)?
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut next = prev.clone();
    let mut alerts = Vec::new();
    let now_str = crate::rfc3339::secs(now);

    for entry in reported.iter().take(MAX_LOGINS_PER_REPORT) {
        let Some(cli) = sanitize_cli_name(&entry.cli) else {
            continue;
        };
        // Only accept valid RFC 3339 timestamps; never propagate arbitrary text
        // from the wire into hub state or chat messages.
        let expires_at = entry
            .expires_at
            .as_deref()
            .and_then(crate::rfc3339::parse)
            .map(crate::rfc3339::secs);

        match entry.state {
            LoginState::Unknown => {
                // Unreadable status never alerts and never clears an existing
                // reported problem.
            }
            LoginState::Ok => {
                if prev.contains_key(&cli) {
                    next.remove(&cli);
                    alerts.push(HubAlert {
                        event: Event::LoginHealth.as_str().to_string(),
                        task_key: format!("login:{worker}:{cli}"),
                        state_key: format!("fixed:{now_str}"),
                        text: login_fixed_text(worker, &cli),
                    });
                }
            }
            LoginState::Expiring | LoginState::Expired | LoginState::LoggedOut => {
                let state_str = entry.state.as_str().to_string();
                let already_same = prev.get(&cli).is_some_and(|r| r.state == state_str);
                next.insert(
                    cli.clone(),
                    ReportedLogin {
                        state: state_str.clone(),
                        expires_at: expires_at.clone(),
                    },
                );
                if !already_same {
                    alerts.push(HubAlert {
                        event: Event::LoginHealth.as_str().to_string(),
                        task_key: format!("login:{worker}:{cli}"),
                        state_key: format!("{state_str}:{now_str}"),
                        text: login_alert_text(
                            worker,
                            &cli,
                            entry.state,
                            expires_at.as_deref(),
                            now,
                        ),
                    });
                }
            }
        }
    }

    if next != prev {
        if next.is_empty() {
            db.meta_delete(&meta_key)?;
        } else {
            db.meta_set(&meta_key, &serde_json::to_string(&next)?)?;
        }
    }

    Ok(alerts)
}

// ------------------------------------------------------------ text formatting

/// Format an RFC 3339 timestamp as `YYYY-MM-DD HH:MM UTC`.
pub fn format_utc_hm(rfc3339: &str) -> String {
    match crate::rfc3339::parse(rfc3339) {
        Some(t) => t.strftime("%Y-%m-%d %H:%M UTC").to_string(),
        None => rfc3339.to_string(),
    }
}

/// Format a non-negative wait duration in compact human units (`45s`, `37m`,
/// `2h 15m`, `1d 3h`).
pub fn format_waited(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        return format!("{s}s");
    }
    let mins = s / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    if hours < 24 {
        return if rem_mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {rem_mins}m")
        };
    }
    let days = hours / 24;
    let rem_hours = hours % 24;
    if rem_hours == 0 {
        format!("{days}d")
    } else {
        format!("{days}d {rem_hours}h")
    }
}

/// Format remaining time until expiry (`in 2d`, `in 14h`, `in 30m`).
pub fn format_until(secs: i64) -> String {
    let s = secs.max(0);
    let days = s / 86_400;
    if days >= 1 {
        let rem_hours = (s % 86_400) / 3600;
        return if rem_hours == 0 {
            format!("{days}d")
        } else {
            format!("{days}d {rem_hours}h")
        };
    }
    let hours = s / 3600;
    if hours >= 1 {
        return format!("{hours}h");
    }
    let mins = (s / 60).max(1);
    format!("{mins}m")
}

/// Alert text (without the `atr:` prefix that Telegram/Slack prepend).
pub fn prompt_open_text(worker: &str, kind: PromptKind, first_seen: &str) -> String {
    format!(
        "worker {worker} is waiting on a human: {} ({}), since {}",
        kind.as_str(),
        kind.description(),
        format_utc_hm(first_seen)
    )
}

/// Cleared text (without the `atr:` prefix). Names the worker, prompt type,
/// how long it waited, and first-seen time in UTC.
pub fn prompt_cleared_text(
    worker: &str,
    kind: PromptKind,
    waited_secs: i64,
    first_seen: &str,
) -> String {
    format!(
        "worker {worker} cleared: {}, waited {} (since {})",
        kind.as_str(),
        format_waited(waited_secs),
        format_utc_hm(first_seen)
    )
}

/// Login alert text (without the `atr:` prefix).
pub fn login_alert_text(
    worker: &str,
    cli: &str,
    state: LoginState,
    expires_at: Option<&str>,
    now: Timestamp,
) -> String {
    match state {
        LoginState::Expiring => match expires_at.and_then(crate::rfc3339::parse) {
            Some(exp) => {
                let rem = exp.duration_since(now).as_secs().max(0);
                format!(
                    "worker {worker} login: {cli} expires {} (in {})",
                    exp.strftime("%Y-%m-%d %H:%M UTC"),
                    format_until(rem)
                )
            }
            None => format!("worker {worker} login: {cli} is expiring soon"),
        },
        LoginState::Expired => match expires_at.and_then(crate::rfc3339::parse) {
            Some(exp) => format!(
                "worker {worker} login: {cli} expired {}",
                exp.strftime("%Y-%m-%d %H:%M UTC")
            ),
            None => format!("worker {worker} login: {cli} is expired"),
        },
        LoginState::LoggedOut => format!("worker {worker} login: {cli} is logged out"),
        LoginState::Ok => login_fixed_text(worker, cli),
        LoginState::Unknown => format!("worker {worker} login: {cli} status unknown"),
    }
}

/// Fixed login text (without the `atr:` prefix).
pub fn login_fixed_text(worker: &str, cli: &str) -> String {
    format!("worker {worker} login fixed: {cli}")
}

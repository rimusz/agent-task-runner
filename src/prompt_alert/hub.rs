//! Hub-side state, deduplication, and chat notification for worker-reported
//! macOS human prompts and daily CLI login health (#510).
//!
//! Only the hub sends these alerts (via its Telegram and Slack bot, filtered
//! by `[telegram] events` / `[slack] events` and `alerts` modes). Workers
//! never send them directly.
//!
//! Open prompt state (`prompt_alert_open:<worker>`), reported unhealthy login
//! state (`login_health_state:<worker>`), and queued outgoing alerts
//! (`prompt_alert_outbox:<id>`) are written together in one SQLite transaction
//! (`Db::meta_tx`) so a crash or write error can never leave state advanced
//! without its outbox row. Outbox rows are deleted only after synchronous HTTP
//! delivery to every eligible channel succeeds (with per-channel progress so
//! retries never duplicate a channel that already succeeded).

use super::{LoginState, LoginStatus, PromptKind, PromptState};
use crate::app::Shared;
use crate::config::Config;
use crate::db::Db;
use crate::notify::Event;
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

const META_PROMPTS_PREFIX: &str = "prompt_alert_open:";
const META_LOGINS_PREFIX: &str = "login_health_state:";
const META_OUTBOX_PREFIX: &str = "prompt_alert_outbox:";

/// Maximum prompt entries accepted per worker report.
const MAX_PROMPTS_PER_REPORT: usize = 16;
/// Maximum CLI login entries accepted per worker report.
const MAX_LOGINS_PER_REPORT: usize = 32;
/// Drop an undeliverable outbox alert after 24 hours so transient outages do
/// not keep retrying forever.
const OUTBOX_GIVE_UP_SECS: i64 = 24 * 3600;

/// One hub-side alert queued in SQLite `meta` for [`flush_hub_alerts`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubAlert {
    /// `Event::HumanPrompt` (`"human_prompt"`) or `Event::LoginHealth` (`"login_health"`).
    pub event: String,
    pub task_key: String,
    pub state_key: String,
    /// Alert body without the `atr:` prefix (Telegram and Slack prepend it).
    pub text: String,
    /// RFC 3339 time this alert was queued.
    #[serde(default)]
    pub created_at: String,
    /// True once Telegram delivery succeeded (so a Slack retry never repeats Telegram).
    #[serde(default)]
    pub tg_done: bool,
    /// True once Slack delivery succeeded (so a Telegram retry never repeats Slack).
    #[serde(default)]
    pub sl_done: bool,
    #[serde(default)]
    pub tries: u32,
    /// RFC 3339 earliest time for the next retry; empty = now.
    #[serde(default)]
    pub next_try_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReportedLogin {
    /// `"expiring"`, `"expired"`, or `"logged_out"`.
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
}

/// Process a worker's `prompt_state` and `login_health` report fields on the
/// hub in a single SQLite `BEGIN IMMEDIATE` transaction, updating durable
/// dedupe state and queuing any new / cleared / fixed alerts atomically.
/// Returns the number of alerts queued.
pub fn take_report(
    db: &Db,
    worker: &str,
    prompts: Option<&[PromptState]>,
    logins: Option<&[LoginStatus]>,
    now: Timestamp,
) -> Result<usize> {
    if prompts.is_none() && logins.is_none() {
        return Ok(0);
    }
    db.meta_tx(|tx| {
        let mut queued = Vec::new();
        if let Some(prompts) = prompts {
            queued.extend(reconcile_prompts_tx(tx, worker, prompts, now)?);
        }
        if let Some(logins) = logins {
            queued.extend(reconcile_logins_tx(tx, worker, logins, now)?);
        }
        for alert in &queued {
            let id = next_outbox_id(now);
            Db::tx_meta_set(
                tx,
                &format!("{META_OUTBOX_PREFIX}{id}"),
                &serde_json::to_string(alert)?,
            )?;
        }
        Ok(queued.len())
    })
}

/// Flush all due human-prompt and login-health alerts on the hub through its
/// chat channels (Telegram + Slack, respecting `events` and `alerts` filters).
///
/// Each eligible channel is delivered synchronously and an outbox row is
/// removed only once every eligible channel has accepted it (or after 24 hours
/// of failed retries). Per-channel completion flags are persisted before retry
/// so a partial failure never double-sends an already-delivered channel.
pub fn flush_hub_alerts(shared: &Shared, cfg: &Config) {
    flush_hub_alerts_at(shared, cfg, Timestamp::now());
}

pub(crate) fn flush_hub_alerts_at(shared: &Shared, cfg: &Config, now: Timestamp) {
    if !shared.role().runs_hub() || !cfg.hub.enabled {
        return;
    }
    let mut rows = shared
        .db
        .meta_with_prefix(META_OUTBOX_PREFIX)
        .unwrap_or_default();
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    for (id, raw) in rows {
        let key = format!("{META_OUTBOX_PREFIX}{id}");
        let Ok(mut alert) = serde_json::from_str::<HubAlert>(&raw) else {
            let _ = shared.db.meta_delete(&key);
            continue;
        };
        let Ok(event) = Event::parse_in(&alert.event, "prompt_alert") else {
            let _ = shared.db.meta_delete(&key);
            continue;
        };
        if crate::rfc3339::parse(&alert.next_try_at).is_some_and(|t| t > now) {
            continue;
        }

        let tg_want = !alert.tg_done
            && crate::notify::allows_event(&cfg.telegram, event)
            && crate::notify::alerts_allow(cfg.telegram.alerts, event, true)
            && crate::notify::configured(&cfg.telegram);
        let sl_want =
            !alert.sl_done && crate::slack::should_deliver(&cfg.slack, event, true, false);

        let mut failed_err: Option<String> = None;

        if tg_want {
            match crate::telegram::send_alert_sync(&cfg.telegram, &alert.text) {
                Ok(_) => {
                    alert.tg_done = true;
                }
                Err(e) => {
                    failed_err = Some(format!("telegram: {e}"));
                }
            }
        }

        if sl_want {
            match crate::slack::post_alert_sync(&cfg.slack, &alert.text) {
                Ok(()) => {
                    alert.sl_done = true;
                }
                Err(e) => {
                    let msg = format!("slack: {e}");
                    failed_err = Some(match failed_err {
                        Some(prev) => format!("{prev}; {msg}"),
                        None => msg,
                    });
                }
            }
        }

        if let Some(err) = failed_err {
            let age =
                crate::rfc3339::parse(&alert.created_at).map(|t| now.duration_since(t).as_secs());
            if age.is_some_and(|a| a > OUTBOX_GIVE_UP_SECS) {
                tracing::warn!(
                    event = event.as_str(),
                    key = %alert.task_key,
                    "hub: prompt/login alert dropped after 24h of failures: {err}"
                );
                let _ = shared.db.meta_delete(&key);
            } else {
                alert.tries = alert.tries.saturating_add(1);
                let wait = (60 * i64::from(alert.tries)).min(15 * 60);
                alert.next_try_at = crate::rfc3339::secs(now + SignedDuration::from_secs(wait));
                tracing::warn!(
                    event = event.as_str(),
                    key = %alert.task_key,
                    tries = alert.tries,
                    "hub: prompt/login alert delivery failed, keeping in outbox: {err}"
                );
                if let Ok(text) = serde_json::to_string(&alert) {
                    let _ = shared.db.meta_set(&key, &text);
                }
            }
        } else {
            if tg_want || sl_want {
                tracing::info!(
                    event = event.as_str(),
                    key = %alert.task_key,
                    "hub: prompt/login alert delivered"
                );
            }
            let _ = shared.db.meta_delete(&key);
        }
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

fn make_alert(
    event: Event,
    task_key: String,
    state_key: String,
    text: String,
    now_str: &str,
) -> HubAlert {
    HubAlert {
        event: event.as_str().to_string(),
        task_key,
        state_key,
        text,
        created_at: now_str.to_string(),
        tg_done: false,
        sl_done: false,
        tries: 0,
        next_try_at: String::new(),
    }
}

// ------------------------------------------------------ prompt reconciliation

fn reconcile_prompts_tx(
    tx: &rusqlite::Transaction<'_>,
    worker: &str,
    reported: &[PromptState],
    now: Timestamp,
) -> Result<Vec<HubAlert>> {
    let meta_key = format!("{META_PROMPTS_PREFIX}{worker}");
    let prev: BTreeMap<String, String> = Db::tx_meta_get(tx, &meta_key)?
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
            alerts.push(make_alert(
                Event::HumanPrompt,
                format!("prompt:{worker}:{k}"),
                format!("open:{first_seen}"),
                prompt_open_text(worker, *kind, first_seen),
                &now_str,
            ));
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
            alerts.push(make_alert(
                Event::HumanPrompt,
                format!("prompt:{worker}:{kind_str}"),
                format!("cleared:{now_str}"),
                prompt_cleared_text(worker, kind, waited_secs, prev_since),
                &now_str,
            ));
        }
    }

    if next != prev {
        if next.is_empty() {
            Db::tx_meta_delete(tx, &meta_key)?;
        } else {
            Db::tx_meta_set(tx, &meta_key, &serde_json::to_string(&next)?)?;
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

fn reconcile_logins_tx(
    tx: &rusqlite::Transaction<'_>,
    worker: &str,
    reported: &[LoginStatus],
    now: Timestamp,
) -> Result<Vec<HubAlert>> {
    let meta_key = format!("{META_LOGINS_PREFIX}{worker}");
    let prev: BTreeMap<String, ReportedLogin> = Db::tx_meta_get(tx, &meta_key)?
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut next = prev.clone();
    let mut alerts = Vec::new();
    let mut seen_clis: HashSet<String> = HashSet::new();
    let now_str = crate::rfc3339::secs(now);

    for entry in reported.iter().take(MAX_LOGINS_PER_REPORT) {
        let Some(cli) = sanitize_cli_name(&entry.cli) else {
            continue;
        };
        seen_clis.insert(cli.clone());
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
                    alerts.push(make_alert(
                        Event::LoginHealth,
                        format!("login:{worker}:{cli}"),
                        format!("fixed:{now_str}"),
                        login_fixed_text(worker, &cli),
                        &now_str,
                    ));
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
                    alerts.push(make_alert(
                        Event::LoginHealth,
                        format!("login:{worker}:{cli}"),
                        format!("{state_str}:{now_str}"),
                        login_alert_text(worker, &cli, entry.state, expires_at.as_deref(), now),
                        &now_str,
                    ));
                }
            }
        }
    }

    // A previously reported CLI omitted from a newer full report is no longer
    // enabled on this worker: drop its stale row and send one resolved message.
    for cli in prev.keys() {
        if !seen_clis.contains(cli) {
            next.remove(cli);
            alerts.push(make_alert(
                Event::LoginHealth,
                format!("login:{worker}:{cli}"),
                format!("removed:{now_str}"),
                login_removed_text(worker, cli),
                &now_str,
            ));
        }
    }

    if next != prev {
        if next.is_empty() {
            Db::tx_meta_delete(tx, &meta_key)?;
        } else {
            Db::tx_meta_set(tx, &meta_key, &serde_json::to_string(&next)?)?;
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

/// Resolved login text when a previously unhealthy CLI is no longer enabled on
/// the worker (without the `atr:` prefix).
pub fn login_removed_text(worker: &str, cli: &str) -> String {
    format!("worker {worker} login fixed: {cli} (no longer enabled)")
}

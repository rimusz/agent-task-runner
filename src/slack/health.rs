//! Slack Socket Mode reachability state (`slack-health.json`).
//! Never stores or logs tokens.

use crate::telegram_health::{LogLevel, PollHealth, ALERT_AFTER, WARN_AFTER};
use jiff::Timestamp;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static HEALTH: Mutex<Option<PollHealth>> = Mutex::new(None);

pub fn state_path(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .map(|p| p.join("slack-health.json"))
        .unwrap_or_else(|| PathBuf::from("slack-health.json"))
}

/// Marks a `last_error` that is a missing token in the service environment,
/// not a network failure. `summarize` reports it as `fail` at once.
const MISSING_ENV_MARK: &str = "is not set in the atr serve environment";

/// The error recorded when `atr serve` was started without a Slack token.
/// `atr-serve.sh` loads `shadow.env` once, at start, so a token added later
/// is not seen until the service restarts. Names the variable, never a value.
pub fn missing_env_error(var: &str) -> String {
    format!("{var} {MISSING_ENV_MARK}; restart atr serve after editing shadow.env")
}

fn short_err(e: &str) -> String {
    let e = crate::github_auth::redact_secrets(e.trim());
    let mut s: String = e.chars().take(160).collect();
    if e.chars().count() > 160 {
        s.push('…');
    }
    s
}

/// Called by the Socket Mode loop on connect/hello (`None`) or error (`Some(redacted_err)`).
pub fn observe_socket(config_path: &Path, err: Option<&str>) {
    let now = Timestamp::now();
    let (level, changed, snapshot) = {
        let mut g = HEALTH.lock().unwrap_or_else(|e| e.into_inner());
        let h = g.get_or_insert_with(PollHealth::default);
        let (l, _ev, c) = h.record(err.is_none(), err.map(short_err).as_deref(), now);
        (l, c, h.clone())
    };
    match (level, err) {
        (LogLevel::Warn, Some(e)) => {
            tracing::warn!(
                failures = snapshot.consecutive,
                "slack socket failing: {}",
                short_err(e)
            )
        }
        (LogLevel::Info, _) => tracing::info!("slack socket recovered"),
        (_, Some(e)) => {
            tracing::debug!(
                failures = snapshot.consecutive,
                "slack socket: {}",
                short_err(e)
            )
        }
        _ => {}
    }
    // Also write when the file is missing, so the first observation for a
    // config path is always on disk for `atr doctor`.
    let path = state_path(config_path);
    if changed || !path.exists() {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, snapshot.to_json().to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// `{level, message, ...}` for `status` JSON and dashboard. Never exposes tokens.
pub fn status_json(
    cfg: &crate::config::Config,
    config_path: &Path,
    now: Timestamp,
) -> serde_json::Value {
    if !cfg.slack.enabled {
        return serde_json::json!({"level": "off", "message": "slack disabled"});
    }
    let raw: serde_json::Value = std::fs::read_to_string(state_path(config_path))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(serde_json::Value::Null);
    let mut out = summarize(&raw, now);
    // Alerts-only (no allow-list) never opens a socket; "reachable" would
    // claim more than was checked.
    if cfg.slack.allowed_user_ids.is_empty() && out["level"] == "ok" {
        out["message"] = serde_json::json!("alerts-only: bot token loaded (no Socket Mode)");
    }
    out
}

pub fn summarize(raw: &serde_json::Value, now: Timestamp) -> serde_json::Value {
    if raw.is_null() {
        return serde_json::json!({
            "level": "unknown",
            "message": "no Slack Socket Mode connection recorded yet (is atr serve running?)"
        });
    }
    let n = raw["consecutive_failures"].as_u64().unwrap_or(0);
    let since = raw["failing_since"]
        .as_str()
        .and_then(crate::rfc3339::parse);
    let mins = since.map(|s| (now - s).as_mins()).unwrap_or(0);
    let err = crate::github_auth::redact_secrets(raw["last_error"].as_str().unwrap_or(""));
    let (level, message) = if n == 0 {
        ("ok", "Slack reachable".to_string())
    } else if err.contains(MISSING_ENV_MARK) {
        // A config fault, not a flaky network: no warm-up through "transient".
        ("fail", err.clone())
    } else if mins >= (ALERT_AFTER.as_secs() / 60) as i64 {
        (
            "fail",
            format!("Slack unreachable for {mins} min ({n} failed connects): {err}"),
        )
    } else if n >= WARN_AFTER as u64 {
        (
            "warn",
            format!("Slack Socket Mode failing ({n} in a row, {mins} min): {err}"),
        )
    } else {
        (
            "ok",
            format!("Slack reachable ({n} transient connect failure(s))"),
        )
    };
    serde_json::json!({
        "level": level,
        "message": message,
        "consecutive_failures": n,
        "failing_since": raw["failing_since"],
        "last_ok": raw["last_ok"],
    })
}

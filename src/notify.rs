use crate::config::{Config, TelegramConfig, TincanConfig};
use crate::db::Task;
use anyhow::{bail, Result};

/// Stable Telegram notification kinds. `[telegram] events` filters these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    Start,
    Finished,
    VerifyRetry,
    Failed,
    NeedsAttention,
    Stalled,
    Fallback,
    Cancelled,
    Retry,
    Held,
    Planned,
    Review,
    QuotaSkip,
    Compare,
    Hook,
    /// Run wall-clock cap (`run_timeout`). Never a stall / CLI hang.
    CapReached,
    /// Avoidable prompt-cache miss on a resumed session (opt-in; off by default).
    CacheMiss,
}

impl Event {
    pub const ALL: &[Event] = &[
        Event::Start,
        Event::Finished,
        Event::VerifyRetry,
        Event::Failed,
        Event::NeedsAttention,
        Event::Stalled,
        Event::Fallback,
        Event::Cancelled,
        Event::Retry,
        Event::Held,
        Event::Planned,
        Event::Review,
        Event::QuotaSkip,
        Event::Compare,
        Event::Hook,
        Event::CapReached,
        Event::CacheMiss,
    ];

    /// True for opt-in events excluded from Telegram's default empty list.
    pub fn is_opt_in(self) -> bool {
        matches!(self, Event::CacheMiss)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Event::Start => "start",
            Event::Finished => "finished",
            Event::VerifyRetry => "verify_retry",
            Event::Failed => "failed",
            Event::NeedsAttention => "needs_attention",
            Event::Stalled => "stalled",
            Event::Fallback => "fallback",
            Event::Cancelled => "cancelled",
            Event::Retry => "retry",
            Event::Held => "held",
            Event::Planned => "planned",
            Event::Review => "review",
            Event::QuotaSkip => "quota_skip",
            Event::Compare => "compare",
            Event::Hook => "hook",
            Event::CapReached => "cap_reached",
            Event::CacheMiss => "cache_miss",
        }
    }

    pub fn parse(name: &str) -> Result<Self> {
        Self::parse_in(name, "telegram.events")
    }

    pub fn parse_in(name: &str, field: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "start" => Ok(Event::Start),
            "finished" => Ok(Event::Finished),
            "verify_retry" => Ok(Event::VerifyRetry),
            "failed" => Ok(Event::Failed),
            "needs_attention" => Ok(Event::NeedsAttention),
            "stalled" => Ok(Event::Stalled),
            "fallback" => Ok(Event::Fallback),
            "cancelled" => Ok(Event::Cancelled),
            "retry" => Ok(Event::Retry),
            "held" => Ok(Event::Held),
            "planned" => Ok(Event::Planned),
            "review" => Ok(Event::Review),
            "quota_skip" => Ok(Event::QuotaSkip),
            "compare" => Ok(Event::Compare),
            "hook" => Ok(Event::Hook),
            "cap_reached" => Ok(Event::CapReached),
            "cache_miss" => Ok(Event::CacheMiss),
            other => bail!(
                "unknown {field} value {other:?}; expected one of: {}",
                Event::ALL
                    .iter()
                    .map(|e| e.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// Default `[notify.tincan] events` when the list is omitted or empty.
pub const TINCAN_DEFAULT_EVENTS: &[Event] = &[
    Event::Finished,
    Event::Failed,
    Event::NeedsAttention,
    Event::Stalled,
    Event::CapReached,
    Event::Review,
    Event::Held,
    Event::Cancelled,
];

pub fn default_tincan_event_names() -> Vec<String> {
    TINCAN_DEFAULT_EVENTS
        .iter()
        .map(|e| e.as_str().to_string())
        .collect()
}

/// Canonicalize `[telegram] events`. Empty input stays empty (send every event).
pub fn parse_event_names(raw: &[String]) -> Result<Vec<String>> {
    parse_event_names_in(raw, "telegram.events")
}

pub fn parse_event_names_in(raw: &[String], field: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for name in raw {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let event = Event::parse_in(name, field)?;
        let canon = event.as_str().to_string();
        if !out.iter().any(|e| e == &canon) {
            out.push(canon);
        }
    }
    Ok(out)
}

pub fn names_allow(events: &[String], event: Event) -> bool {
    if events.iter().any(|e| e == event.as_str()) {
        return true;
    }
    if events.is_empty() {
        return !event.is_opt_in();
    }
    // Existing configs that list `stalled` (Mini) still receive cap alerts.
    // The Telegram text is never stall / CLI hang / heartbeat.
    event == Event::CapReached && events.iter().any(|e| e == Event::Stalled.as_str())
}

pub fn allows_event(cfg: &TelegramConfig, event: Event) -> bool {
    names_allow(&cfg.events, event)
}

pub fn alerts_allow(
    mode: crate::config::TelegramAlerts,
    event: Event,
    is_terminal_failure: bool,
) -> bool {
    match mode {
        crate::config::TelegramAlerts::All => true,
        crate::config::TelegramAlerts::Failures => {
            matches!(event, Event::Failed | Event::NeedsAttention | Event::Held)
                || (event == Event::CapReached && is_terminal_failure)
        }
    }
}

pub fn tincan_allows(cfg: &TincanConfig, event: Event) -> bool {
    // Parse fills the default set; empty here still means that subset,
    // not Telegram's empty-means-all.
    if cfg.events.is_empty() {
        return names_allow(&default_tincan_event_names(), event);
    }
    names_allow(&cfg.events, event)
}

struct TelegramDest {
    token: String,
    chat_id: String,
}

fn dest(cfg: &TelegramConfig) -> Option<TelegramDest> {
    let token = crate::telegram::bot_token(cfg)?;
    let chat_id = crate::telegram::allowed_chats(cfg)
        .first()
        .map(|id| id.to_string())?;
    Some(TelegramDest { token, chat_id })
}

pub fn notify(cfg: &TelegramConfig, body: &str) {
    notify_unless_shadow(cfg, body, false);
}

/// Task-lifecycle notify. Empty `[telegram] events` sends everything (today).
/// Token-expiry, Telegram health, the daily summary, and command replies do
/// not go through this path and stay unfiltered.
pub fn notify_event(cfg: &TelegramConfig, event: Event, body: &str, shadow: bool) {
    let is_failure = event != Event::CapReached || !body.contains("resuming same session");
    if !allows_event(cfg, event) || !alerts_allow(cfg.alerts, event, is_failure) {
        tracing::debug!(event = event.as_str(), "telegram event filtered");
        return;
    }
    notify_unless_shadow(cfg, body, shadow);
}

/// Known `needs_attention` classes, in the same order as the Telegram card.
pub const NEEDS_ATTENTION_CLASSES: &[&str] = &[
    "tests_modified",
    "cap_exhausted",
    "verify_failed",
    "review",
    "no_op",
    "check_only_modified",
    "nothing_delivered",
    "other",
];

/// `meta` key prefix holding the recorded `needs_attention` class for a task.
pub const ATTENTION_CLASS_META: &str = "attention_class:";

/// Canonicalize `[notify] human_classes`. Unknown class names fail at load.
pub fn parse_human_classes(raw: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for name in raw {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let canon = trimmed.to_ascii_lowercase();
        if !NEEDS_ATTENTION_CLASSES.contains(&canon.as_str()) {
            bail!(
                "unknown notify.human_classes value {trimmed:?}; expected one of: {}",
                NEEDS_ATTENTION_CLASSES.join(", ")
            );
        }
        if !out.iter().any(|c| c == &canon) {
            out.push(canon);
        }
    }
    Ok(out)
}

/// Canonical class name if `raw` matches [`NEEDS_ATTENTION_CLASSES`].
pub fn canonical_attention_class(raw: &str) -> Option<&'static str> {
    let norm = raw.trim().to_ascii_lowercase();
    NEEDS_ATTENTION_CLASSES
        .iter()
        .copied()
        .find(|&c| c == norm.as_str())
}

/// Classify a `needs_attention` body using the same order as the Telegram card.
pub fn needs_attention_class(body: &str) -> &'static str {
    if body.contains("tests_modified") {
        "tests_modified"
    } else if body.contains("run wall-clock cap exceeded")
        || body.contains("same-session retries exhausted")
    {
        "cap_exhausted"
    } else if body.contains("verify failed") {
        "verify_failed"
    } else if body.contains("(review)") {
        "review"
    } else if body.trim_start().starts_with("NO-OP") {
        "no_op"
    } else if body.contains("check-only") {
        "check_only_modified"
    } else if body.contains(crate::hub::NOTHING_DELIVERED) {
        "nothing_delivered"
    } else {
        "other"
    }
}

/// True when `class` is configured in `[notify] human_classes`.
pub fn is_human_class(cfg: &Config, class: &str) -> bool {
    let norm = class.trim().to_ascii_lowercase();
    cfg.notify.human_classes.iter().any(|c| c == &norm)
}

/// Owner agent for a `needs_attention` task of `repo` and `class`, unless
/// `class` is in `[notify] human_classes`.
pub fn needs_attention_owner_for_class(
    cfg: &Config,
    repo: Option<&str>,
    class: &str,
) -> Option<String> {
    if is_human_class(cfg, class) {
        return None;
    }
    repo.and_then(|r| cfg.repo_owner(r))
}

/// Owner agent and class for a `needs_attention` event, unless its class is
/// configured in `[notify] human_classes` or the repo has no `[[repo]] owner`.
pub fn needs_attention_owner(
    cfg: &Config,
    event: Event,
    body: &str,
    repo: Option<&str>,
) -> Option<(String, &'static str)> {
    if event != Event::NeedsAttention {
        return None;
    }
    let class = needs_attention_class(body);
    let owner = needs_attention_owner_for_class(cfg, repo, class)?;
    Some((owner, class))
}

/// Persist the `needs_attention` class for `key` so status/digest views keep it
/// even when `result_text` does not repeat the trigger word.
pub fn note_attention_class(db: &crate::db::Db, key: &str, class: &str) {
    let _ = db.meta_set(&format!("{ATTENTION_CLASS_META}{key}"), class);
}

/// Bulk-load recorded `needs_attention` classes keyed by task key.
pub fn attention_classes(db: &crate::db::Db) -> std::collections::HashMap<String, String> {
    db.meta_with_prefix(ATTENTION_CLASS_META)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .collect()
}

/// Determine `(sent_back_to, attention_class)` for a task given an optional
/// persisted class from `meta`.
pub fn task_sent_back_to_with(
    cfg: &Config,
    task: &Task,
    stored_class: Option<&str>,
) -> (Option<String>, &'static str) {
    let class = stored_class
        .and_then(canonical_attention_class)
        .unwrap_or_else(|| needs_attention_class(&task.result_text));
    if task.status != "needs_attention" || is_human_class(cfg, class) {
        return (None, class);
    }
    (cfg.task_owner(task), class)
}

/// Determine `sent_back_to` for a single task by looking up its persisted class.
pub fn task_sent_back_to(cfg: &Config, db: &crate::db::Db, task: &Task) -> Option<String> {
    let stored = db
        .meta_get(&format!("{ATTENTION_CLASS_META}{}", task.key))
        .ok()
        .flatten();
    task_sent_back_to_with(cfg, task, stored.as_deref()).0
}

/// True when this worker reports to a hub and the hub handles this
/// `needs_attention` alert for the repo owner instead of the worker posting to
/// Telegram, Slack, or Tincan itself.
pub fn left_to_hub(cfg: &Config, event: Event, body: &str, task: Option<&Task>) -> bool {
    // Shadow stays silent on Telegram, Slack, and Tincan. Returning here
    // would skip those checks inside `emit_alert` and hand the ping to the hub.
    if task.is_some_and(|t| t.shadow) {
        return false;
    }
    if cfg.hub_report.hub_url.trim().is_empty() || event != Event::NeedsAttention {
        return false;
    }
    let class = needs_attention_class(body);
    if is_human_class(cfg, class) {
        return false;
    }
    task.and_then(|t| cfg.task_owner(t)).is_some()
}

/// Telegram plus Slack plus `[notify.tincan]`. One call site so a task event
/// cannot reach Telegram and skip Slack or Tincan.
pub fn emit(cfg: &Config, event: Event, body: &str, shadow: bool, task: Option<&Task>) {
    if left_to_hub(cfg, event, body, task) {
        tracing::debug!(event = event.as_str(), "owned needs_attention left to hub");
        return;
    }
    notify_event(&cfg.telegram, event, body, shadow);
    crate::slack::notify_event(cfg, event, body, shadow);
    crate::tincan::notify(cfg, event, body, shadow, task);
}

/// Telegram plain-words card plus Slack alert plus `[notify.tincan]` short one-line ping.
pub fn emit_alert(
    cfg: &Config,
    event: Event,
    body: &str,
    card: &crate::telegram::AlertCard,
    shadow: bool,
    task: Option<&Task>,
) {
    if left_to_hub(cfg, event, body, task) {
        tracing::debug!(event = event.as_str(), "owned needs_attention left to hub");
        return;
    }
    if !shadow
        && allows_event(&cfg.telegram, event)
        && alerts_allow(cfg.telegram.alerts, event, card.is_terminal_failure)
    {
        if cfg.telegram.enabled {
            crate::telegram::enqueue_alert(&cfg.telegram, card);
        } else if configured(&cfg.telegram)
            && crate::telegram::should_send_alert(&card.task_key, &card.state_key)
        {
            notify_unless_shadow(&cfg.telegram, &card.text, false);
        }
    } else if !shadow {
        tracing::debug!(event = event.as_str(), "telegram event filtered");
    }
    crate::slack::notify_alert(cfg, event, card, shadow);
    crate::tincan::notify(cfg, event, body, shadow, task);
}

pub fn notify_unless_shadow(cfg: &TelegramConfig, body: &str, shadow: bool) {
    if shadow {
        tracing::debug!("shadow task; skip notify");
        return;
    }
    if cfg.enabled {
        crate::telegram::enqueue_notify(cfg, body);
        return;
    }
    if !configured(cfg) {
        tracing::debug!("telegram not configured; skip notify");
        return;
    }
    let Some(d) = dest(cfg) else {
        return;
    };
    let prefix = if cfg.prefix.is_empty() {
        "atr:"
    } else {
        cfg.prefix.as_str()
    };
    let text = crate::telegram::sanitize(&format!("{prefix} {body}"), &[&d.token]);
    let url = format!(
        "{}/bot{}/sendMessage",
        crate::telegram::api_base(cfg),
        d.token
    );
    let payload = serde_json::json!({
        "chat_id": d.chat_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    let send = crate::util::ureq_agent(std::time::Duration::from_secs(10))
        .post(&url)
        .send_json(payload);
    if let Err(e) = send {
        tracing::warn!(
            "telegram notify failed: {}",
            redact(&e.to_string(), &d.token)
        );
    } else {
        tracing::info!("telegram notify sent");
    }
}

fn redact(s: &str, secret: &str) -> String {
    if secret.is_empty() {
        return s.to_string();
    }
    s.replace(secret, "***")
}

pub fn configured(cfg: &TelegramConfig) -> bool {
    if cfg.enabled {
        crate::telegram::bot_token(cfg).is_some() && !crate::telegram::allowed_chats(cfg).is_empty()
    } else {
        dest(cfg).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TelegramConfig;

    #[test]
    fn dest_uses_allowed_chat_ids_only() {
        std::env::set_var("ATR_NOTIFY_TEST_TOKEN", "tok");
        std::env::set_var("ATR_TELEGRAM_CHAT_ID", "99");
        let mut cfg = TelegramConfig {
            enabled: false,
            bot_token_env: "ATR_NOTIFY_TEST_TOKEN".into(),
            allowed_chat_ids: vec![],
            ..TelegramConfig::default()
        };
        assert!(dest(&cfg).is_none());
        cfg.allowed_chat_ids = vec![42];
        let d = dest(&cfg).unwrap();
        assert_eq!(d.chat_id, "42");
    }

    #[test]
    fn event_parse_accepts_known_names() {
        assert_eq!(Event::parse("failed").unwrap(), Event::Failed);
        assert_eq!(
            Event::parse("Needs_Attention").unwrap(),
            Event::NeedsAttention
        );
        assert_eq!(Event::parse("verify_retry").unwrap(), Event::VerifyRetry);
        assert_eq!(Event::parse("cache_miss").unwrap(), Event::CacheMiss);
        assert_eq!(Event::ALL.len(), 17);
        let err = Event::parse("boom").unwrap_err().to_string();
        assert!(err.contains("unknown telegram.events"), "{err}");
        assert!(err.contains("failed"), "{err}");
    }

    #[test]
    fn empty_events_allows_every_kind() {
        let cfg = TelegramConfig::default();
        assert!(cfg.events.is_empty());
        for e in Event::ALL {
            assert_eq!(allows_event(&cfg, *e), !e.is_opt_in(), "{}", e.as_str());
        }
        assert!(!allows_event(&cfg, Event::CacheMiss));
    }

    #[test]
    fn cache_miss_event_is_opt_in_for_telegram_and_tincan() {
        let tg_default = TelegramConfig::default();
        assert!(!allows_event(&tg_default, Event::CacheMiss));
        let tg_opt_in = TelegramConfig {
            events: parse_event_names(&["failed".into(), "cache_miss".into()]).unwrap(),
            ..TelegramConfig::default()
        };
        assert!(allows_event(&tg_opt_in, Event::CacheMiss));

        let tc_default = TincanConfig::default();
        assert!(!tincan_allows(&tc_default, Event::CacheMiss));
        let tc_opt_in = TincanConfig {
            events: parse_event_names_in(
                &["failed".into(), "cache_miss".into()],
                "notify.tincan.events",
            )
            .unwrap(),
            ..TincanConfig::default()
        };
        assert!(tincan_allows(&tc_opt_in, Event::CacheMiss));
    }

    #[test]
    fn nonempty_events_filters() {
        let cfg = TelegramConfig {
            events: parse_event_names(&["failed".into(), "stalled".into()]).unwrap(),
            ..TelegramConfig::default()
        };
        assert!(allows_event(&cfg, Event::Failed));
        assert!(allows_event(&cfg, Event::Stalled));
        assert!(
            allows_event(&cfg, Event::CapReached),
            "stalled in events still admits cap_reached so existing filters keep working"
        );
        assert!(!allows_event(&cfg, Event::Start));
        assert!(!allows_event(&cfg, Event::Finished));
        assert!(!allows_event(&cfg, Event::Hook));
    }

    #[test]
    fn cap_reached_is_its_own_event() {
        assert_eq!(Event::parse("cap_reached").unwrap(), Event::CapReached);
        assert_eq!(Event::CapReached.as_str(), "cap_reached");
        let cfg = TelegramConfig {
            events: parse_event_names(&["failed".into(), "cap_reached".into()]).unwrap(),
            ..TelegramConfig::default()
        };
        assert!(allows_event(&cfg, Event::CapReached));
        assert!(!allows_event(&cfg, Event::Stalled));
    }

    #[test]
    fn tincan_empty_events_use_default_set_not_allow_all() {
        let cfg = TincanConfig {
            events: vec![],
            ..TincanConfig::default()
        };
        assert!(tincan_allows(&cfg, Event::Failed));
        assert!(tincan_allows(&cfg, Event::Finished));
        assert!(!tincan_allows(&cfg, Event::Start));
        assert!(!tincan_allows(&cfg, Event::Hook));
    }

    #[test]
    fn failures_alert_mode_keeps_only_terminal_failures_and_holds() {
        use crate::config::TelegramAlerts;
        assert!(alerts_allow(TelegramAlerts::All, Event::Finished, false));
        assert!(alerts_allow(TelegramAlerts::Failures, Event::Failed, true));
        assert!(alerts_allow(
            TelegramAlerts::Failures,
            Event::NeedsAttention,
            true
        ));
        assert!(alerts_allow(TelegramAlerts::Failures, Event::Held, true));
        assert!(alerts_allow(
            TelegramAlerts::Failures,
            Event::CapReached,
            true
        ));
        assert!(!alerts_allow(
            TelegramAlerts::Failures,
            Event::CapReached,
            false
        ));
        assert!(!alerts_allow(
            TelegramAlerts::Failures,
            Event::Finished,
            false
        ));
        assert!(!alerts_allow(TelegramAlerts::Failures, Event::Start, false));
        assert!(!alerts_allow(
            TelegramAlerts::Failures,
            Event::Stalled,
            false
        ));
    }
}

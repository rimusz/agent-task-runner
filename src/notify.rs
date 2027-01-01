use crate::config::{Config, TelegramConfig, TincanConfig};
use crate::db::Task;
use anyhow::{bail, Result};

/// Outcome of one synchronous single-shot alert HTTP send attempt.
///
/// Splits clearly-retryable failures (DNS/connect, HTTP 429/5xx) from
/// permanent or ambiguous ones (4xx, read/write timeouts where the server may
/// already have accepted the message) so outbox callers never duplicate an
/// alert whose delivery is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Server confirmed receipt (2xx).
    Delivered,
    /// Request did not reach the server or received a retryable status
    /// (DNS, connect failure, HTTP 429 or 5xx). Safe to retry later.
    Retryable {
        msg: String,
        retry_after_secs: Option<u64>,
    },
    /// Permanent error (4xx, missing token) or ambiguous delivery (timeout /
    /// I/O error after sending). Must NOT be retried.
    PermanentOrAmbiguous(String),
}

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
    /// The agent is blocked on a human (permission prompt, question). Once per wait.
    WaitingForInput,
    /// A worker following the hub (`[upgrade] follow_hub`) upgraded itself (#418).
    UpgradeDone,
    /// A worker's follow-the-hub upgrade failed and was rolled back (#418).
    UpgradeFailed,
    /// A macOS worker is waiting on a human prompt or cleared one (#510).
    HumanPrompt,
    /// A worker's CLI login is expiring, expired / logged out, or fixed (#510).
    LoginHealth,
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
        Event::WaitingForInput,
        Event::UpgradeDone,
        Event::UpgradeFailed,
        Event::HumanPrompt,
        Event::LoginHealth,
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
            Event::WaitingForInput => "waiting_for_input",
            Event::UpgradeDone => "upgrade_done",
            Event::UpgradeFailed => "upgrade_failed",
            Event::HumanPrompt => "human_prompt",
            Event::LoginHealth => "login_health",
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
            "waiting_for_input" => Ok(Event::WaitingForInput),
            "upgrade_done" => Ok(Event::UpgradeDone),
            "upgrade_failed" => Ok(Event::UpgradeFailed),
            "human_prompt" => Ok(Event::HumanPrompt),
            "login_health" => Ok(Event::LoginHealth),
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
    Event::WaitingForInput,
    Event::UpgradeDone,
    Event::UpgradeFailed,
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
    // Existing configs that list `stalled` (a live host) still receive cap alerts.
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
            matches!(
                event,
                Event::Failed
                    | Event::NeedsAttention
                    | Event::Held
                    | Event::WaitingForInput
                    | Event::UpgradeFailed
                    | Event::HumanPrompt
                    | Event::LoginHealth
            ) || (event == Event::CapReached && is_terminal_failure)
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

/// Telegram plus Slack plus `[notify.tincan]`. One call site so a task event
/// cannot reach Telegram and skip Slack or Tincan. Workers reporting to a hub
/// (`[hub_report] hub_url`) leave hub-reported `finish`/`fail` `[notify.tincan]`
/// pings to the hub and keep sending other events and non-reportable tasks locally.
pub fn emit(cfg: &Config, event: Event, body: &str, shadow: bool, task: Option<&Task>) {
    notify_event(&cfg.telegram, event, body, shadow);
    crate::slack::notify_event(cfg, event, body, shadow);
    if !crate::hub_report::defer_tincan_to_hub(cfg, event, task) {
        crate::tincan::notify(cfg, event, body, shadow, task);
    }
}

/// Telegram plain-words card plus Slack alert plus `[notify.tincan]` short one-line ping.
/// Workers reporting to a hub (`[hub_report] hub_url`) leave hub-reported
/// `finish`/`fail` `[notify.tincan]` pings to the hub.
pub fn emit_alert(
    cfg: &Config,
    event: Event,
    body: &str,
    card: &crate::telegram::AlertCard,
    shadow: bool,
    task: Option<&Task>,
) {
    emit_chat_alert(cfg, event, card, shadow);
    if !crate::hub_report::defer_tincan_to_hub(cfg, event, task) {
        crate::tincan::notify(cfg, event, body, shadow, task);
    }
}

/// The chat half of [`emit_alert`]: the Telegram card and the Slack alert,
/// each filtered by its own `events` and `alerts` settings. The hub sends a
/// worker's card through this (#447); `[notify.tincan]` is sent either on the
/// hub (for reported `finish`/`fail` events) or on the worker.
pub fn emit_chat_alert(
    cfg: &Config,
    event: Event,
    card: &crate::telegram::AlertCard,
    shadow: bool,
) {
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

/// Kind of a `needs_attention` outcome (#424). `[notify] human_classes`
/// names these. Read from the reason line only (the first non-empty line of
/// the notify body or stored result), by the markers atr itself writes there:
/// a report quotes model text on later lines, and a word in that text must
/// never change the class.
pub fn needs_attention_class(body: &str) -> &'static str {
    let line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.starts_with("NO-OP ") {
        return "no_op";
    }
    if line.starts_with("check-only task modified files") {
        return "check_only_modified";
    }
    if line.starts_with(crate::hub::NOTHING_DELIVERED) {
        return "nothing_delivered";
    }
    // The stored result of a cap park, and the `CapReached` body that parks.
    if line.starts_with("run wall-clock cap exceeded") || is_cap_park(line) {
        return "cap_exhausted";
    }
    // `needs_attention <key> (<reason>)`, written by the scheduler.
    if let Some(rest) = line.strip_prefix("needs_attention ") {
        if let Some((_, reason)) = rest.split_once(" (") {
            let reason = reason.strip_suffix(')').unwrap_or(reason);
            if reason == "tests_modified" {
                return "tests_modified";
            }
            if reason == "source_modified" {
                return "source_modified";
            }
            if reason == "verify failed" {
                return "verify_failed";
            }
            if reason == "review" {
                return "review";
            }
            if reason.starts_with(crate::hub::NOTHING_DELIVERED) {
                return "nothing_delivered";
            }
        }
    }
    "other"
}

/// `cap reached <key>, … marking needs_attention`: the `CapReached` event of
/// a wall-clock cap that parks the task (not the overflow to the next
/// provider, not a same-session resume).
fn is_cap_park(line: &str) -> bool {
    line.starts_with("cap reached ") && line.ends_with("marking needs_attention")
}

/// True for an event that leaves a task in `needs_attention`: the event
/// itself, or a wall-clock cap that parks the task (`CapReached`). Both take
/// the same owner / human decision (#424).
pub fn is_attention(event: Event, body: &str) -> bool {
    match event {
        Event::NeedsAttention => true,
        Event::CapReached => body.lines().next().is_some_and(|l| is_cap_park(l.trim())),
        _ => false,
    }
}

/// `[notify] human_classes`: lowercase class names, no duplicates.
pub fn parse_human_classes(raw: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for c in raw {
        let c = c.trim().to_ascii_lowercase();
        if c.is_empty() {
            continue;
        }
        if !c
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            bail!("[notify] human_classes: {c:?} is not a class name (letters, digits, '_', '-')");
        }
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(out)
}

/// True when this `needs_attention` body is a class that stays with a human.
pub fn is_human_class(cfg: &Config, body: &str) -> bool {
    is_human_class_name(cfg, needs_attention_class(body))
}

/// True when `class` (a [`needs_attention_class`] name) is in `[notify]
/// human_classes`.
pub fn is_human_class_name(cfg: &Config, class: &str) -> bool {
    cfg.notify.human_classes.iter().any(|c| c == class)
}

/// [`needs_attention_owner`] for a task row: its repo by checkout path, else
/// by key prefix (`[[repo]] name`).
pub fn task_needs_attention_owner(
    cfg: &Config,
    event: Event,
    body: &str,
    task: &Task,
) -> Option<String> {
    if !is_attention(event, body) || is_human_class(cfg, body) {
        return None;
    }
    cfg.task_owner(task)
}

/// `meta` key of the class the last needs_attention notify of a task named
/// (#424). Its result text alone does not say `tests_modified`, `review` or
/// `verify_failed`: those are in the notify body only.
pub fn class_meta_key(task_key: &str) -> String {
    format!("needs_attention_class:{task_key}")
}

/// Keep the class of a needs_attention notify for the views that read the
/// task later ([`task_class`]), stamped with the task's `finished_at`: it
/// counts only for this rest in needs_attention, not a later one that sent
/// nothing (a self-heal park, say).
pub fn record_class(db: &crate::db::Db, task: &Task, body: &str) {
    let value = format!("{}|{}", needs_attention_class(body), task.finished_at);
    if let Err(e) = db.meta_set(&class_meta_key(&task.key), &value) {
        tracing::warn!(task = %task.key, "needs_attention class not kept: {e:#}");
    }
}

/// The class the notify of this rest in needs_attention named; `None` when
/// no notify ran for it.
pub fn notified_class(db: &crate::db::Db, task: &Task) -> Option<String> {
    let value = db.meta_get(&class_meta_key(&task.key)).ok().flatten()?;
    let (class, stamp) = value.split_once('|')?;
    (!class.is_empty() && stamp == task.finished_at).then(|| class.to_string())
}

/// The needs_attention class of a stored task: the one its notify named,
/// else read from its result text.
pub fn task_class(db: &crate::db::Db, task: &Task) -> String {
    notified_class(db, task).unwrap_or_else(|| needs_attention_class(&task.result_text).to_string())
}

/// Owner a task resting in `needs_attention` was sent back to (#424). `None`
/// for any other status, a human class or a repo without `[[repo]] owner`.
/// `/status`, MCP, `atr status` and the digest show it.
pub fn task_sent_back_to(cfg: &Config, db: &crate::db::Db, task: &Task) -> Option<String> {
    // A shadow task is never sent anywhere, so it is not "sent back" either.
    if task.status != "needs_attention" || task.shadow {
        return None;
    }
    // Only one a notify went out for (or was held for the hub): a park that
    // told nobody (self-heal) is not "sent back"; it stays a person's.
    let class = notified_class(db, task)?;
    if is_human_class_name(cfg, &class) {
        return None;
    }
    cfg.task_owner(task)
}

/// Owner a needs_attention row of a worker's `/status` went back to, as this
/// host sees it (#424). This host's `[notify] human_classes` and `[[repo]]
/// owner` decide (the hub decides); the worker's `attention_class` names the
/// class (no class: no notify went out, so not sent back), and the worker's own `sent_back_to` is used when
/// this host has no owner for the repo. `cfg = None`: the worker's word.
pub fn row_sent_back_to(cfg: Option<&Config>, row: &serde_json::Value) -> Option<String> {
    let s = |k: &str| row.get(k).and_then(serde_json::Value::as_str).unwrap_or("");
    if s("status") != "needs_attention" {
        return None;
    }
    // A shadow task is never sent anywhere: it stays a person's to see.
    if row.get("shadow").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    // `attention_class` is there only when a notify went out for this rest
    // in needs_attention; without it the row is not sent back.
    let class = s("attention_class");
    if class.is_empty() {
        return None;
    }
    if let Some(cfg) = cfg {
        if is_human_class_name(cfg, class) {
            return None;
        }
        if let Some(o) = cfg.repo_owner(s("repo")) {
            return Some(o);
        }
    }
    let theirs = crate::util::truncate_utf8(s("sent_back_to").trim(), 64);
    crate::tincan::validate_agent("sent_back_to", theirs)
        .ok()
        .filter(|a| !a.is_empty())
}

/// `sent back to app-bot (2), other-bot (1)`: owners counted, most first,
/// then by name; `None` when there are none (#424).
pub fn sent_back_summary<'a>(owners: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut by: Vec<(&str, usize)> = Vec::new();
    for o in owners.into_iter().filter(|o| !o.is_empty()) {
        match by.iter_mut().find(|(n, _)| *n == o) {
            Some((_, c)) => *c += 1,
            None => by.push((o, 1)),
        }
    }
    if by.is_empty() {
        return None;
    }
    by.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let parts: Vec<String> = by.iter().map(|(o, n)| format!("{o} ({n})")).collect();
    Some(format!("sent back to {}", parts.join(", ")))
}

/// True when this worker leaves the event to its hub (#424): a
/// `needs_attention` its repo owner handles, on a host that reports to a hub
/// over HTTP (`[hub_report] hub_url`). The hub sends it on to the owner; the
/// worker posts nothing to Telegram, Slack or Tincan. Without an owner, a
/// human class or a hub, nothing changes.
pub fn left_to_hub(cfg: &Config, event: Event, body: &str, task: Option<&Task>) -> bool {
    let Some(task) = task else {
        return false;
    };
    // A shadow task stays silent on the usual path; the hub sends nothing.
    if task.shadow {
        return false;
    }
    // Only what the hub hears about: a top-level work task (the same rule
    // as `hub_report::reportable`).
    let top_level = (task.role.is_empty() || task.role == "worker")
        && task.parent_key.as_deref().is_none_or(str::is_empty)
        && !crate::telegram::is_assistant_key(&task.key)
        && !crate::tui::is_tui_key(&task.key);
    if !top_level {
        return false;
    }
    if !matches!(
        crate::hub_report::target(cfg),
        Some(crate::hub_report::Target::Http { .. })
    ) {
        return false;
    }
    let Some(owner) = task_needs_attention_owner(cfg, event, body, task) else {
        return false;
    };
    tracing::info!(
        task = %task.key,
        owner = %owner,
        "needs_attention sent back to the repo owner by the hub; no notify from this worker"
    );
    true
}

/// Owner agent a `needs_attention` task is sent back to (#424): the repo's
/// `[[repo]] owner`, unless the class is in `[notify] human_classes`. `None`
/// keeps today's routing.
///
/// `repo` is what the task row stores (its checkout path; a GitHub slug or
/// `[[repo]] name` works too), `key` the task key (a `<repo name>-…` key
/// finds the repo when the row has none).
pub fn needs_attention_owner(
    cfg: &Config,
    event: Event,
    body: &str,
    repo: Option<&str>,
    key: &str,
) -> Option<String> {
    if !is_attention(event, body) || is_human_class(cfg, body) {
        return None;
    }
    cfg.repo_owner_for(repo, key)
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
        assert_eq!(Event::ALL.len(), 22);
        assert_eq!(Event::parse("upgrade_done").unwrap(), Event::UpgradeDone);
        assert_eq!(
            Event::parse("upgrade_failed").unwrap(),
            Event::UpgradeFailed
        );
        assert_eq!(Event::parse("human_prompt").unwrap(), Event::HumanPrompt);
        assert_eq!(Event::parse("login_health").unwrap(), Event::LoginHealth);
        assert_eq!(
            Event::parse("waiting_for_input").unwrap(),
            Event::WaitingForInput
        );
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

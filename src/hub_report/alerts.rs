//! Worker task alerts sent by the hub's chat bot (#447 part 1b).
//!
//! When the hub service runs the Telegram or Slack bot (`[telegram]` /
//! `[slack] enabled` in `hub.toml`), it says so in every report reply
//! (`chat_alerts: true`). A worker that reports to it over HTTP and has no
//! chat bot of its own (`[telegram]` and `[slack] enabled = false` in its
//! config) then leaves its task alert cards to the hub: each card is held in
//! the worker's state db and rides on every report until the hub answers that
//! it stored it (`alerts_stored`) or will not send it (`alerts_refused`, sent
//! here instead). The hub keeps what it took in its outbox (its state db)
//! before it answers, and hands each card to its own bot: one sender for the
//! whole mesh. A hub that never says `chat_alerts` (one older than this, or
//! one without a bot) gets nothing to send, and a card the hub has not taken
//! after [`FALLBACK_SECS`] is sent from the worker after all. `[notify.tincan]`
//! pings and the line to the chat that started a task stay with the worker.

use super::*;

/// One task alert card a worker leaves to its hub's chat bot. Additive on
/// the wire: an older hub ignores [`Report::alerts`], an older worker never
/// sends it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAlert {
    /// `<task>|<at>`: unique per worker; the hub answers with it.
    pub id: String,
    pub task: String,
    /// A [`crate::notify::Event`] name; the hub applies its own filters.
    pub event: String,
    /// The card text the worker built (at most [`MAX_TEXT_BYTES`]).
    pub text: String,
    #[serde(default)]
    pub state_key: String,
    #[serde(default)]
    pub chain_key: String,
    #[serde(default)]
    pub terminal: bool,
}

/// Longest card text a report carries. Cards are 3 to 6 short lines.
pub(super) const MAX_TEXT_BYTES: usize = 1500;
/// Cards one report carries at most (the rest go with the next):
/// with [`MAX_TEXT_BYTES`] about 12 KiB of [`MAX_BODY`].
pub(super) const MAX_PER_REPORT: usize = 8;
/// How long a held card waits for the hub before the worker sends it itself.
pub(super) const FALLBACK_SECS: i64 = 10 * 60;

/// `meta` prefix of a card held for the hub (worker side).
pub(super) const HELD: &str = "hub_alert:";
/// `meta` key: `1` when the hub's last reply said it sends chat alerts.
pub(super) const META_CHAT: &str = "hub_chat_alerts";
/// `meta` prefix of a card the hub took and has not handed to its bot yet.
pub(super) const OUTBOX: &str = "chat_outbox:";
/// `meta` prefix of a card the hub sent: one that comes again is not sent
/// twice. Kept for a day.
pub(super) const SENT: &str = "chat_sent:";
const KEEP_SECS: i64 = 86_400;

/// A card held on the worker: the card and when it was held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct HeldAlert {
    pub at: String,
    pub alert: ChatAlert,
}

/// The card as [`crate::telegram::AlertCard`]; `who` prefixes the keys on
/// the hub, where two workers can have tasks with the same key.
fn card_of(a: &ChatAlert, who: &str) -> crate::telegram::AlertCard {
    let pre = |k: &str| {
        if who.is_empty() {
            k.to_string()
        } else {
            format!("{who}/{k}")
        }
    };
    crate::telegram::AlertCard {
        task_key: pre(&a.task),
        state_key: a.state_key.clone(),
        chain_key: pre(if a.chain_key.is_empty() {
            &a.task
        } else {
            &a.chain_key
        }),
        text: a.text.clone(),
        is_terminal_failure: a.terminal,
    }
}

// ------------------------------------------------------------ worker side

/// Whether this worker leaves its task alert cards to the hub: it reports
/// over HTTP, runs no chat bot of its own, and the hub's last reply said it
/// sends chat alerts.
pub fn hub_sends_alerts(cfg: &Config, db: &crate::db::Db) -> bool {
    matches!(target(cfg), Some(Target::Http { .. }))
        && !cfg.telegram.enabled
        && !cfg.slack.enabled
        && db.meta_get(META_CHAT).ok().flatten().as_deref() == Some("1")
}

/// Leave `card` to the hub's bot (#447). True: it is held and rides on the
/// next reports, so the caller sends it nowhere (Tincan aside). False: send
/// it the usual way (no hub that takes it, a shadow task, or it could not be
/// held).
pub fn leave_alert_to_hub(
    shared: &Shared,
    cfg: &Config,
    event: crate::notify::Event,
    card: &crate::telegram::AlertCard,
    task: &crate::db::Task,
) -> bool {
    if task.shadow || !hub_sends_alerts(cfg, &shared.db) {
        return false;
    }
    let at = crate::db::now_rfc3339();
    let task_key = clip(&task.key);
    let alert = ChatAlert {
        id: format!("{task_key}|{at}|{}", event.as_str()),
        task: task_key,
        event: event.as_str().to_string(),
        text: crate::util::truncate_utf8(&card.text, MAX_TEXT_BYTES).to_string(),
        state_key: clip(&card.state_key),
        chain_key: clip(&card.chain_key),
        terminal: card.is_terminal_failure,
    };
    let held = HeldAlert { at, alert };
    let stored = serde_json::to_string(&held)
        .map_err(anyhow::Error::from)
        .and_then(|t| shared.db.meta_set(&format!("{HELD}{}", held.alert.id), &t));
    match stored {
        Ok(()) => {
            tracing::info!(task = %task.key, event = event.as_str(), "task alert left to the hub's chat bot");
            true
        }
        Err(e) => {
            tracing::warn!(task = %task.key, "task alert for the hub not held, sending it from here: {e:#}");
            false
        }
    }
}

/// A task's alert card the usual way, or left to the hub's chat bot when it
/// sends this worker's cards (#447): the Telegram card and the Slack alert
/// here or through the hub, the `[notify.tincan]` ping here either way.
pub fn emit_task_alert(
    shared: &Shared,
    cfg: &Config,
    event: crate::notify::Event,
    body: &str,
    card: &crate::telegram::AlertCard,
    task: &crate::db::Task,
) {
    if leave_alert_to_hub(shared, cfg, event, card, task) {
        crate::tincan::notify(cfg, event, body, task.shadow, Some(task));
    } else {
        crate::notify::emit_alert(cfg, event, body, card, task.shadow, Some(task));
    }
}

pub(super) fn has_held(shared: &Shared) -> bool {
    shared
        .db
        .meta_with_prefix(HELD)
        .is_ok_and(|rows| !rows.is_empty())
}

/// Send a held card from this worker after all: its own Telegram and Slack
/// settings decide where it goes (Telegram can send without its bot on).
fn send_here(cfg: &Config, held: &HeldAlert) {
    let event = crate::notify::Event::parse_in(&held.alert.event, "held alert")
        .unwrap_or(crate::notify::Event::Failed);
    crate::notify::emit_chat_alert(cfg, event, &card_of(&held.alert, ""), false);
}

/// The held cards for the next report, oldest first. One the hub has not
/// taken after [`FALLBACK_SECS`], or every one once the hub no longer sends
/// chat alerts, is sent from here instead.
pub(super) fn held_alerts(shared: &Shared, cfg: &Config) -> Vec<ChatAlert> {
    let now = Timestamp::now();
    let hub_sends = hub_sends_alerts(cfg, &shared.db);
    let mut rows: Vec<HeldAlert> = Vec::new();
    for (id, raw) in shared.db.meta_with_prefix(HELD).unwrap_or_default() {
        let meta = format!("{HELD}{id}");
        let Ok(held) = serde_json::from_str::<HeldAlert>(&raw) else {
            let _ = shared.db.meta_delete(&meta);
            continue;
        };
        let age = crate::rfc3339::parse(&held.at).map(|t| now.duration_since(t).as_secs());
        if !hub_sends || age.is_none_or(|a| a > FALLBACK_SECS) {
            if hub_sends {
                tracing::warn!(id = %id, "the hub did not take a task alert in time; sending it from this worker");
            } else {
                tracing::info!(id = %id, "the hub no longer sends chat alerts; sending a held task alert from this worker");
            }
            send_here(cfg, &held);
            let _ = shared.db.meta_delete(&meta);
            continue;
        }
        rows.push(held);
    }
    rows.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.alert.id.cmp(&b.alert.id)));
    rows.into_iter()
        .take(MAX_PER_REPORT)
        .map(|h| h.alert)
        .collect()
}

/// What the hub answered: remember whether it sends chat alerts (an answer
/// without the key is a hub that does not), drop the cards it stored, send
/// the ones it refused from here.
pub(super) fn settle_alerts(shared: &Shared, sent: &[String], reply: &Value) {
    let takes = reply.get("chat_alerts").and_then(Value::as_bool) == Some(true);
    let _ = shared.db.meta_set(META_CHAT, if takes { "1" } else { "0" });
    let ids = |k: &str| -> Vec<String> {
        reply
            .get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (stored, refused) = (ids("alerts_stored"), ids("alerts_refused"));
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    for id in sent {
        let meta = format!("{HELD}{id}");
        if stored.contains(id) {
            let _ = shared.db.meta_delete(&meta);
        } else if refused.contains(id) {
            let held = shared
                .db
                .meta_get(&meta)
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<HeldAlert>(&raw).ok());
            if let Some(held) = held {
                tracing::warn!(id = %id, "the hub will not send this task alert; sending it from this worker");
                send_here(&cfg, &held);
            }
            let _ = shared.db.meta_delete(&meta);
        }
    }
}

// --------------------------------------------------------------- hub side

/// Whether this process sends workers' chat alerts: it runs the hub and has
/// a chat bot turned on.
pub fn hub_takes_alerts(shared: &Shared, cfg: &Config) -> bool {
    shared.role().runs_hub() && cfg.hub.enabled && (cfg.telegram.enabled || cfg.slack.enabled)
}

/// Store the cards of one report in the hub's outbox before the answer.
/// Returns the ids stored (or already sent) and the ids refused (this hub
/// has no bot, the event is unknown, or the card is empty): the worker sends
/// those itself. An outbox write that fails makes the report fail, and the
/// worker keeps the cards.
pub(super) fn take_alerts(
    takes: bool,
    db: &crate::db::Db,
    worker: &crate::hub_config::WorkerEntry,
    alerts: &[ChatAlert],
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut stored, mut refused) = (Vec::new(), Vec::new());
    for a in alerts.iter().take(MAX_PER_REPORT * 4) {
        // What the worker matches the answer on: its own id.
        let answer = crate::util::truncate_utf8(&a.id, 3 * MAX_KEY_BYTES).to_string();
        let ok_event = crate::notify::Event::parse_in(&a.event, "alert").is_ok();
        if !takes || worker.local || !ok_event || a.text.trim().is_empty() {
            refused.push(answer);
            continue;
        }
        let id = format!("{}|{}", worker.name, clean(&answer));
        if db.meta_get(&format!("{SENT}{id}"))?.is_some()
            || db.meta_get(&format!("{OUTBOX}{id}"))?.is_some()
        {
            stored.push(answer);
            continue;
        }
        let text: String = crate::util::truncate_utf8(a.text.trim(), MAX_TEXT_BYTES)
            .chars()
            .map(|c| if c.is_control() && c != '\n' { '?' } else { c })
            .collect();
        let out = ChatAlert {
            id: clean(&answer),
            task: clean(&a.task),
            event: clean(&a.event),
            text,
            state_key: clean(&a.state_key),
            chain_key: clean(&a.chain_key),
            terminal: a.terminal,
        };
        db.meta_set(&format!("{OUTBOX}{id}"), &serde_json::to_string(&out)?)?;
        stored.push(answer);
    }
    Ok((stored, refused))
}

/// Hand what the hub's outbox holds to its chat bot (Telegram's alert queue,
/// Slack's sender). The hub loop calls it on every pass (a report that
/// stored cards wakes it); nothing else does, so two never run at once.
/// A handed card leaves the outbox and is remembered for a day.
pub fn flush_chat_alerts(cfg: &Config, db: &crate::db::Db) {
    let now = Timestamp::now();
    for (id, at) in db.meta_with_prefix(SENT).unwrap_or_default() {
        let old =
            crate::rfc3339::parse(&at).is_none_or(|t| now.duration_since(t).as_secs() > KEEP_SECS);
        if old {
            let _ = db.meta_delete(&format!("{SENT}{id}"));
        }
    }
    for (id, raw) in db.meta_with_prefix(OUTBOX).unwrap_or_default() {
        let key = format!("{OUTBOX}{id}");
        let sent = db.meta_get(&format!("{SENT}{id}")).ok().flatten().is_some();
        let parsed = serde_json::from_str::<ChatAlert>(&raw).ok().and_then(|a| {
            let event = crate::notify::Event::parse_in(&a.event, "alert").ok()?;
            Some((a, event))
        });
        if let (false, Some((a, event))) = (sent, parsed) {
            let worker = id.split('|').next().unwrap_or("");
            crate::notify::emit_chat_alert(cfg, event, &card_of(&a, worker), false);
            tracing::info!(worker = %worker, task = %a.task, event = %a.event, "hub: worker task alert sent to chat");
            let _ = db.meta_set(&format!("{SENT}{id}"), &crate::db::now_rfc3339());
        }
        let _ = db.meta_delete(&key);
    }
}

#[cfg(test)]
mod tests;

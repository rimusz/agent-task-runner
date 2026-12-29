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
//! pings for hub-reported `finish`/`fail` events are sent from the hub, while
//! other events and non-reportable tasks stay with the worker. The reply to the
//! chat that started a task
//! (#447 part 2) goes the same way when the hub says `chat_replies` for that
//! front end; one the worker must send itself keeps its row until it went
//! out (a worker without a bot token waits for the hub), for a day at most.
//! #447 part 3: the assistant's answers, watch cards, reminders and item
//! questions of a worker whose chat comes through the hub go the same way
//! ([`leave_chat_to_hub`]); a report that carries the hub's key keeps all
//! their buttons, one without keeps only a task card's own.

use super::*;
use crate::app::{ConfigHandle, FleetState, ServeState};
use crate::db::Db;
use crate::util::ResultLogExt;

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
    /// #447 part 2: not an alert card but the reply to the chat that started
    /// the task (`tg:<chat>`, `sl:<channel>[/<thread>]`): the task's result,
    /// its pull request link, or the report-back line. Sent only to a hub
    /// that named that front end in `chat_replies`; an older hub never gets
    /// one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reply_to: String,
    /// The reply's buttons (Telegram `inline_keyboard`); the hub keeps their
    /// data so a tap comes back to this worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markup: Option<Value>,
    /// #513: on a watch card of this worker, the incident it is about
    /// (`<task>|<kind>`, kind as `watch::Kind::tag`). A hub that runs watch
    /// itself sends one message per incident: a card for one it already
    /// told is not sent again, and one it takes keeps the hub's watch quiet
    /// for that incident. An older hub ignores it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub incident: String,
    /// #540: on the rows of one assistant answer (its parts, its Confirm
    /// card), the same `<task>:<run>`. The hub ends the "thinking" message
    /// for the first of them only, so a later row, in that pass or a later
    /// one, never ends the next turn's. An older hub ignores it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub answer: String,
    /// #673: on an item question, reminder or wait, the roster bot that owns
    /// it (`""` = the default assistant). The hub sends it only while `reply_to` still
    /// belongs to that bot in its own config, so a chat that moved to
    /// another bot meanwhile never gets it through that bot's token. An
    /// older hub ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot: Option<String>,
}

/// Longest card text a report carries. Cards are 3 to 6 short lines.
pub(super) const MAX_TEXT_BYTES: usize = 1500;
/// Longest reply text (a task's answer to its chat) a report carries.
pub(crate) const MAX_REPLY_BYTES: usize = 3500;
/// Most bytes of cards and replies one report carries (the hub reads at most
/// 64 KiB; the heartbeat and task events need the rest).
pub(super) const MAX_ALERT_BYTES: usize = 32 * 1024;
/// Largest reply `markup` (serialized) a report carries.
pub(super) const MAX_MARKUP_BYTES: usize = 2000;
/// `meta` key: the front ends (`telegram`, `slack`, comma-separated) whose
/// task replies the hub's last answer said it sends.
pub(super) const META_REPLIES: &str = "hub_chat_replies";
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
    db: &Db,
    cfg: &Config,
    event: crate::notify::Event,
    card: &crate::telegram::AlertCard,
    task: &crate::db::Task,
) -> bool {
    if task.shadow || !hub_sends_alerts(cfg, db) {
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
        ..ChatAlert::default()
    };
    let held = HeldAlert { at, alert };
    let stored = serde_json::to_string(&held)
        .map_err(anyhow::Error::from)
        .and_then(|t| db.meta_set(&format!("{HELD}{}", held.alert.id), &t));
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

/// Whether this worker leaves the reply of a chat-started task for `to`
/// (`tg:<chat>` or `sl:<channel>[/<thread>]`) to the hub's chat bot (#447
/// part 2): it leaves its cards there, and the hub's last answer named that
/// front end in `chat_replies`.
pub fn hub_sends_replies(cfg: &Config, db: &crate::db::Db, to: &str) -> bool {
    let front = if to.starts_with("tg:") {
        "telegram"
    } else if to.starts_with("sl:") {
        "slack"
    } else {
        return false;
    };
    hub_sends_alerts(cfg, db)
        && db
            .meta_get(META_REPLIES)
            .ok()
            .flatten()
            .is_some_and(|v| v.split(',').any(|f| f == front))
}

/// The front ends whose task replies this hub sends (`chat_replies` in its
/// answer to a report).
pub(super) fn reply_fronts(takes: bool, cfg: &Config) -> Vec<&'static str> {
    let mut out = Vec::new();
    if takes && cfg.telegram.enabled {
        out.push("telegram");
    }
    if takes && cfg.slack.enabled {
        out.push("slack");
    }
    out
}

/// Leave the reply to the chat that started `task` (`to`: `tg:<chat>` or
/// `sl:<channel>[/<thread>]`) to the hub's bot (#447 part 2). True: it is
/// held and rides on the next reports, so the caller sends nothing. False:
/// send it the usual way.
pub fn leave_reply_to_hub(
    db: &Db,
    fleet: &FleetState,
    cfg: &Config,
    task: &crate::db::Task,
    to: &str,
    text: &str,
    markup: Option<&Value>,
) -> bool {
    if task.shadow || text.trim().is_empty() || !hub_sends_replies(cfg, db, to) {
        return false;
    }
    hold_reply(db, fleet, &task.key, to, text, markup, "", None)
}

/// Leave a message of the assistant, watch, items or automations for `to`
/// (`tg:<chat>` or `sl:<channel>[/<thread>]`) to the hub's bot (#447 part
/// 3), as [`leave_reply_to_hub`] does for a task's reply. `key`: the
/// assistant session the message answers (the hub then clears its
/// "thinking" message), or empty for a message that answers no session (a
/// watch card, a reminder, an item's question): the hub binds it to no
/// task. True: it is held and rides on the next reports; false: send it the
/// usual way.
pub fn leave_chat_to_hub(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    to: &str,
    text: &str,
    markup: Option<&Value>,
) -> bool {
    leave_watch_to_hub_keyed(shared, cfg, key, to, text, markup, "", None)
}

/// An item question for `to`, left to the hub's bot like
/// [`leave_chat_to_hub`] (no session), with the bot that owns the item
/// (#673): the hub drops it if `to` has moved to another bot by then.
pub fn leave_item_question_to_hub(
    shared: &Shared,
    cfg: &Config,
    to: &str,
    text: &str,
    markup: Option<&Value>,
    bot: &str,
) -> bool {
    leave_watch_to_hub_keyed(shared, cfg, "", to, text, markup, "", Some(bot))
}

/// A reminder or wait of a roster bot for `to`, left to the hub's bot like
/// [`leave_item_question_to_hub`]: the hub drops it if `to` has moved to
/// another bot by then (#673).
pub fn leave_bot_notice_to_hub(
    shared: &Shared,
    cfg: &Config,
    to: &str,
    text: &str,
    bot: &str,
) -> bool {
    leave_watch_to_hub_keyed(shared, cfg, "", to, text, None, "", Some(bot))
}

/// A watch card for `to`, left to the hub's bot like [`leave_chat_to_hub`]
/// (no session), with the `<task>|<kind>` of its incident (#513).
pub fn leave_watch_to_hub(
    shared: &Shared,
    cfg: &Config,
    to: &str,
    text: &str,
    markup: Option<&Value>,
    incident: &str,
) -> bool {
    leave_watch_to_hub_keyed(shared, cfg, "", to, text, markup, incident, None)
}

#[allow(clippy::too_many_arguments)]
fn leave_watch_to_hub_keyed(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    to: &str,
    text: &str,
    markup: Option<&Value>,
    incident: &str,
    bot: Option<&str>,
) -> bool {
    if text.trim().is_empty() || !hub_sends_replies(cfg, &shared.db, to) {
        return false;
    }
    hold_reply(
        &shared.db,
        &shared.fleet,
        key,
        to,
        text,
        markup,
        incident,
        bot,
    )
}

#[allow(clippy::too_many_arguments)]
fn hold_reply(
    db: &Db,
    fleet: &FleetState,
    key: &str,
    to: &str,
    text: &str,
    markup: Option<&Value>,
    incident: &str,
    bot: Option<&str>,
) -> bool {
    let markup = markup
        .filter(|m| serde_json::to_string(m).is_ok_and(|t| t.len() <= MAX_MARKUP_BYTES))
        .cloned();
    let at = crate::db::now_rfc3339();
    let task_key = clip(key);
    let alert = ChatAlert {
        // Two replies of one task can be held in the same millisecond (the
        // answer, then the report-back line): each gets its own id.
        id: format!("{task_key}|{at}|reply-{}", reply_suffix(to, text)),
        task: task_key,
        event: crate::notify::Event::Finished.as_str().to_string(),
        text: crate::util::truncate_utf8(text, MAX_REPLY_BYTES).to_string(),
        reply_to: to.to_string(),
        markup,
        incident: clip(incident),
        answer: clip(&fleet.hub_link.batch_answer()),
        bot: bot.map(clip),
        ..ChatAlert::default()
    };
    let held = HeldAlert { at, alert };
    let stored = serde_json::to_string(&held)
        .map_err(anyhow::Error::from)
        .and_then(|t| db.meta_set(&format!("{HELD}{}", held.alert.id), &t));
    match stored {
        Ok(()) => {
            tracing::info!(task = %key, "chat reply left to the hub's chat bot");
            // The report loop sends it now, not on its next tick (#540).
            fleet.hub_link.reply_held();
            true
        }
        Err(e) => {
            tracing::warn!(task = %key, "chat reply for the hub not held, sending it from here: {e:#}");
            false
        }
    }
}

/// What makes a held reply's id its own: a counter first (zero-padded, so
/// the parts of one long answer held in the same millisecond keep their
/// order on both sides, which sort by id), then a hash of where it goes and
/// what it says.
fn reply_suffix(to: &str, text: &str) -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let h = crate::util::sha256_hex(format!("{to}\n{text}").as_bytes());
    format!("{n:012}{}", &h[..8])
}

/// A task's alert card the usual way, or left to the hub's chat bot when it
/// sends this worker's cards (#447): the Telegram card and the Slack alert
/// here or through the hub. Workers with `[hub_report] hub_url` leave
/// hub-reported `finish`/`fail` `[notify.tincan]` pings to the hub and keep
/// sending other events and non-reportable tasks locally.
pub fn emit_task_alert(
    db: &Db,
    cfg: &Config,
    event: crate::notify::Event,
    body: &str,
    card: &crate::telegram::AlertCard,
    task: &crate::db::Task,
) {
    if leave_alert_to_hub(db, cfg, event, card, task) {
        if !defer_tincan_to_hub(cfg, event, Some(task)) {
            crate::tincan::notify(cfg, event, body, task.shadow, Some(task));
        }
    } else {
        crate::notify::emit_alert(cfg, event, body, card, task.shadow, Some(task));
    }
}

pub(super) fn has_held(db: &Db) -> bool {
    db.meta_with_prefix(HELD).is_ok_and(|rows| !rows.is_empty())
}

/// Send a held card from this worker after all: its own Telegram and Slack
/// settings decide where it goes (Telegram can send without its bot on).
/// A held reply goes to its chat the way this worker sends replies.
/// A held reply goes without its buttons: the hub's bot receives the taps,
/// and it knows nothing of a button this worker made. False: it could not
/// be sent from here (no bot token, a send that failed); keep it.
fn send_here(cfg: &Config, held: &HeldAlert) -> bool {
    if !held.alert.reply_to.is_empty() {
        return crate::telegram::send_task_reply_here(cfg, &held.alert.reply_to, &held.alert.text);
    }
    let event = crate::notify::Event::parse_in(&held.alert.event, "held alert")
        .unwrap_or(crate::notify::Event::Failed);
    crate::notify::emit_chat_alert(cfg, event, &card_of(&held.alert, ""), false);
    true
}

/// After a send from here was tried: drop the row when it went out, or when
/// it is older than a day (nobody could send it); else keep it.
fn settle_here(db: &Db, meta: &str, held: &HeldAlert, sent: bool, now: Timestamp) -> bool {
    let age = crate::rfc3339::parse(&held.at).map(|t| now.duration_since(t).as_secs());
    if sent {
        db.meta_delete(meta).or_log("db.meta_delete");
        return true;
    }
    if age.is_none_or(|a| a > KEEP_SECS) {
        tracing::warn!(task = %held.alert.task, "a task reply could not be sent for a day (no hub took it and this worker has no bot token); dropping it");
        db.meta_delete(meta).or_log("db.meta_delete");
        return true;
    }
    tracing::debug!(task = %held.alert.task, "task reply not sent from this worker; kept for the hub");
    false
}

/// The held cards for the next report, oldest first. One the hub has not
/// taken after [`FALLBACK_SECS`], or every one once the hub no longer sends
/// chat alerts, is sent from here instead.
pub(super) fn held_alerts(db: &Db, cfg: &Config) -> Vec<ChatAlert> {
    let now = Timestamp::now();
    let hub_sends = hub_sends_alerts(cfg, db);
    let mut rows: Vec<HeldAlert> = Vec::new();
    for (id, raw) in db.meta_with_prefix(HELD).unwrap_or_default() {
        let meta = format!("{HELD}{id}");
        let Ok(held) = serde_json::from_str::<HeldAlert>(&raw) else {
            db.meta_delete(&meta).or_log("db.meta_delete");
            continue;
        };
        let age = crate::rfc3339::parse(&held.at).map(|t| now.duration_since(t).as_secs());
        if !hub_sends || age.is_none_or(|a| a > FALLBACK_SECS) {
            let sent = send_here(cfg, &held);
            if sent && hub_sends {
                tracing::warn!(id = %id, "the hub did not take a task alert in time; sent it from this worker");
            } else if sent {
                tracing::info!(id = %id, "the hub no longer sends chat alerts; sent a held task alert from this worker");
            }
            if settle_here(db, &meta, &held, sent, now) || !hub_sends {
                continue;
            }
            // Not sent from here: the hub may still take it.
        }
        rows.push(held);
    }
    rows.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.alert.id.cmp(&b.alert.id)));
    // A report stays well under the hub's limit: the rest go with the next.
    let mut bytes = 0usize;
    rows.into_iter()
        .take(MAX_PER_REPORT)
        .map(|h| h.alert)
        .take_while(|a| {
            let first = bytes == 0;
            bytes += serde_json::to_string(a).map_or(MAX_ALERT_BYTES, |t| t.len());
            first || bytes <= MAX_ALERT_BYTES
        })
        .collect()
}

/// What the hub answered: remember whether it sends chat alerts (an answer
/// without the key is a hub that does not), drop the cards it stored, send
/// the ones it refused from here.
pub(super) fn settle_alerts(config: &ConfigHandle, db: &Db, sent: &[String], reply: &Value) {
    let takes = reply.get("chat_alerts").and_then(Value::as_bool) == Some(true);
    db.meta_set(META_CHAT, if takes { "1" } else { "0" })
        .or_log("db.meta_set");
    let fronts: Vec<&str> = if takes {
        reply
            .get("chat_replies")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|f| matches!(*f, "telegram" | "slack"))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    db.meta_set(META_REPLIES, &fronts.join(","))
        .or_log("db.meta_set");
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
    let cfg = config.snapshot();
    for id in sent {
        let meta = format!("{HELD}{id}");
        if stored.contains(id) {
            db.meta_delete(&meta).or_log("db.meta_delete");
        } else if refused.contains(id) {
            let held = db
                .meta_get(&meta)
                .ok()
                .flatten()
                .and_then(|raw| serde_json::from_str::<HeldAlert>(&raw).ok());
            match held {
                Some(held) => {
                    let sent = send_here(&cfg, &held);
                    if sent {
                        tracing::warn!(id = %id, "the hub will not send this task alert; sent it from this worker");
                    }
                    settle_here(db, &meta, &held, sent, Timestamp::now());
                }
                None => {
                    db.meta_delete(&meta).or_log("db.meta_delete");
                }
            }
        }
    }
}

// --------------------------------------------------------------- hub side

/// Whether this process sends workers' chat alerts: it runs the hub and has
/// a chat bot turned on.
pub fn hub_takes_alerts(serve: &ServeState, cfg: &Config) -> bool {
    serve.role().runs_hub() && cfg.hub.enabled && (cfg.telegram.enabled || cfg.slack.enabled)
}

/// Store the cards of one report in the hub's outbox before the answer.
/// Returns the ids stored (or already sent) and the ids refused (this hub
/// has no bot, the event is unknown, or the card is empty): the worker sends
/// those itself. An outbox write that fails makes the report fail, and the
/// worker keeps the cards.
pub(super) fn take_alerts(
    takes: bool,
    cfg: &Config,
    db: &crate::db::Db,
    worker: &crate::hub_config::WorkerEntry,
    alerts: &[ChatAlert],
    keyed: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut stored, mut refused) = (Vec::new(), Vec::new());
    for a in alerts.iter().take(MAX_PER_REPORT * 4) {
        // What the worker matches the answer on: its own id.
        let answer = crate::util::truncate_utf8(&a.id, 3 * MAX_KEY_BYTES).to_string();
        let ok_event = crate::notify::Event::parse_in(&a.event, "alert").is_ok();
        let reply_ok = a.reply_to.is_empty() || reply_target_ok(cfg, &a.reply_to);
        if !takes || worker.local || !ok_event || a.text.trim().is_empty() || !reply_ok {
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
        let limit = if a.reply_to.is_empty() {
            MAX_TEXT_BYTES
        } else {
            MAX_REPLY_BYTES
        };
        let text: String = crate::util::truncate_utf8(a.text.trim(), limit)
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
            reply_to: a.reply_to.clone(),
            markup: a
                .markup
                .as_ref()
                .filter(|_| !a.reply_to.is_empty())
                .filter(|m| serde_json::to_string(m).is_ok_and(|t| t.len() <= MAX_MARKUP_BYTES))
                .and_then(|m| {
                    // A task's reply keeps its task card's buttons either
                    // way (#447 part 2); a chat message only with the key.
                    let chat = a.task.is_empty() || crate::telegram::is_assistant_key(&a.task);
                    if keyed && chat {
                        chat_buttons_only(m)
                    } else {
                        task_buttons_only(m, &clean(&a.task))
                    }
                }),
            incident: clean(&a.incident),
            answer: clean(&a.answer),
            bot: a.bot.as_deref().map(clean),
        };
        db.meta_set(&format!("{OUTBOX}{id}"), &serde_json::to_string(&out)?)?;
        stored.push(answer);
    }
    Ok((stored, refused))
}

/// Put a worker's card back on the way to the hub's chat (#513): the hub's
/// watch took it in place of an incident, then did not tell that incident
/// (watch went off, or the worker runs watch itself now). It goes through
/// [`take_alerts`] as if it had just come, so it is checked and sent once.
pub fn requeue_worker_card(
    db: &Db,
    serve: &ServeState,
    cfg: &Config,
    worker: &str,
    card: &ChatAlert,
) {
    let Ok(w) = crate::hub_config::find_worker(&cfg.workers, worker) else {
        return;
    };
    let takes = hub_takes_alerts(serve, cfg);
    if let Err(e) = take_alerts(takes, cfg, db, w, std::slice::from_ref(card), false) {
        tracing::warn!(worker = %worker, "hub: a worker card the watch held was not put back: {e:#}");
    }
}

/// The buttons of a reply's `markup` a report may carry (#447 part 2): the
/// task card's own actions on that task (`tk`, `df`, `dl`, `rt`, `cn`, `pr`,
/// `sp`) and https links. A report takes no key, so anything else (a
/// Confirm `y:<n>`, an interrupt `ix:`, another task) is dropped: a tap on
/// a kept button is sent to the worker with the hub's key. `None` when no
/// button is left.
pub(super) fn task_buttons_only(markup: &Value, task: &str) -> Option<Value> {
    buttons_where(markup, |d| crate::telegram::task_button_ok(d, task))
}

/// The buttons of a reply that came in a report with the hub's key (#447
/// part 3): every button with callback data (the hub keeps it, so a tap
/// goes back to that worker with the key: an assistant's Confirm, watch's
/// Retry, an item's quick reply) and https links. `None` when none is left.
pub(super) fn chat_buttons_only(markup: &Value) -> Option<Value> {
    buttons_where(markup, |d| !d.is_empty() && d.len() <= 64)
}

fn buttons_where(markup: &Value, data_ok: impl Fn(&str) -> bool) -> Option<Value> {
    let rows = markup.get("inline_keyboard")?.as_array()?;
    let keep: Vec<Value> = rows
        .iter()
        .filter_map(Value::as_array)
        .map(|row| {
            row.iter()
                .filter(|b| {
                    let text_ok = b.get("text").and_then(Value::as_str).is_some();
                    let cb = b.get("callback_data").and_then(Value::as_str);
                    let url = b.get("url").and_then(Value::as_str);
                    let ok = match (cb, url) {
                        (Some(d), None) => data_ok(d),
                        (None, Some(u)) => {
                            u.starts_with("https://") && !u.contains(['"', '<', '>', ' '])
                        }
                        _ => false,
                    };
                    text_ok && ok
                })
                .map(|b| {
                    let mut o = serde_json::Map::new();
                    for k in ["text", "callback_data", "url"] {
                        if let Some(v) = b.get(k) {
                            o.insert(k.into(), v.clone());
                        }
                    }
                    Value::Object(o)
                })
                .collect::<Vec<_>>()
        })
        .filter(|r: &Vec<Value>| !r.is_empty())
        .map(Value::Array)
        .collect();
    (!keep.is_empty()).then(|| json!({ "inline_keyboard": keep }))
}

/// Where a worker's task reply may go on this hub (#447 part 2): one of its
/// own Telegram chats, or a Slack DM or a `mention_channels` thread. A report
/// carries no token, so it cannot aim the hub's bot anywhere else.
fn reply_target_ok(cfg: &Config, to: &str) -> bool {
    if to.starts_with("tg:") {
        // `tg:<chat>` or, for a private-chat topic, `tg:<chat>/t<thread>`.
        return cfg.telegram.enabled
            && crate::telegram::parse_tg_target(to)
                .is_some_and(|(c, _)| crate::telegram::served_chats(&cfg.telegram).contains(&c));
    }
    let Some(spec) = to.strip_prefix("sl:") else {
        return false;
    };
    let channel = spec.split('/').next().unwrap_or("");
    let plain = |s: &str| {
        !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.')
    };
    cfg.slack.enabled
        && plain(channel)
        && spec.split('/').skip(1).all(plain)
        && spec.split('/').count() <= 2
        && (channel.starts_with('D') || cfg.slack.mention_channels.iter().any(|c| c == channel))
}

/// Hand what the hub's outbox holds to its chat bot (Telegram's alert queue,
/// Slack's sender). The hub loop calls it on every pass (a report that
/// stored cards wakes it), and the hub's chat-reply loop as soon as a report
/// stored a chat reply; a lock keeps two from running at once, so a card is
/// never sent twice. True when a chat reply was kept for another try.
/// A handed card leaves the outbox and is remembered for a day. A task
/// reply goes to the chat that started the task, its buttons kept for the
/// worker (#447 part 2).
pub fn flush_chat_alerts(shared: &Shared, cfg: &Config) -> bool {
    let _one = crate::util::lock_or_recover(&shared.fleet.hub_link.flush);
    let db = &shared.db;
    crate::hub_chat::prune(db);
    if crate::hub_chat::routes_here(&shared.config, &shared.serve) {
        crate::telegram::expire_hub_interims(
            &shared.db,
            &cfg.telegram,
            Timestamp::now().as_second(),
        );
    }
    let now = Timestamp::now();
    for (id, at) in db.meta_with_prefix(SENT).unwrap_or_default() {
        let old =
            crate::rfc3339::parse(&at).is_none_or(|t| now.duration_since(t).as_secs() > KEEP_SECS);
        if old {
            db.meta_delete(&format!("{SENT}{id}"))
                .or_log("db.meta_delete");
        }
    }
    let mut kept = std::collections::HashSet::new();
    // Chats with a reply kept for another try: their later replies wait
    // behind it, so the chat gets them in order (#540).
    let mut held_back = std::collections::HashSet::new();
    let mut kept_any = false;
    for (id, raw) in db.meta_with_prefix(OUTBOX).unwrap_or_default() {
        let key = format!("{OUTBOX}{id}");
        let sent = db.meta_get(&format!("{SENT}{id}")).ok().flatten().is_some();
        let parsed = serde_json::from_str::<ChatAlert>(&raw).ok().and_then(|a| {
            let event = crate::notify::Event::parse_in(&a.event, "alert").ok()?;
            Some((a, event))
        });
        if let (false, Some((a, event))) = (sent, parsed) {
            let worker = id.split('|').next().unwrap_or("");
            if a.reply_to.is_empty() {
                crate::notify::emit_chat_alert(cfg, event, &card_of(&a, worker), false);
                tracing::info!(worker = %worker, task = %a.task, event = %a.event, "hub: worker task alert sent to chat");
            } else {
                if held_back.contains(&a.reply_to) {
                    kept_any = true;
                    continue;
                }
                // #673: an item question, reminder or wait whose chat has
                // moved to another bot since the worker routed it is not
                // sent there.
                let moved = a.bot.as_deref().is_some_and(|bot| {
                    !crate::telegram::target_is_bots(&shared.config.read(), &a.reply_to, bot)
                });
                if moved {
                    tracing::warn!(worker = %worker, task = %a.task, "hub: bot notice dropped: its chat belongs to another bot now");
                    db.meta_set(&format!("{SENT}{id}"), &crate::db::now_rfc3339())
                        .or_log("db.meta_set");
                    db.meta_delete(&key).or_log("db.meta_delete");
                    continue;
                }
                let markup = a
                    .markup
                    .as_ref()
                    .map(|m| crate::hub_chat::keep_markup(db, worker, m));
                // #447 part 3: neither an assistant answer nor a watch card,
                // reminder or item question is a task: no binding, so a
                // reply to it is chat for the assistant.
                let assistant = crate::telegram::is_assistant_key(&a.task);
                let task_ref = if a.task.is_empty() || assistant {
                    String::new()
                } else {
                    format!("{worker}/{}", a.task)
                };
                // The "thinking" message this answer may end, as it was
                // before the send (#540).
                let target = assistant
                    .then(|| crate::telegram::parse_tg_target(&a.reply_to))
                    .flatten();
                let mark = target
                    .map(|(chat, thread)| crate::telegram::interim_mark(&shared.db, chat, thread));
                let sending = std::time::Instant::now();
                let delivery = crate::telegram::send_task_reply(
                    &shared.config,
                    &shared.db,
                    cfg,
                    &a.reply_to,
                    &a.text,
                    markup,
                    &task_ref,
                );
                let send_ms = sending.elapsed().as_millis() as u64;
                // Only a reply that never reached Telegram is sent again: one
                // whose delivery is unknown could be posted twice (#540).
                let gave_up = delivery == crate::telegram::Delivery::NotDelivered;
                if gave_up && keep_for_retry(db, &id) {
                    // Kept in the outbox, the "thinking" message up meanwhile.
                    tracing::warn!(worker = %worker, task = %a.task, send_ms, "hub: worker chat reply not delivered; trying again shortly");
                    held_back.insert(a.reply_to.clone());
                    kept_any = true;
                    continue;
                }
                db.meta_delete(&format!("{TRIES}{id}"))
                    .or_log("db.meta_delete");
                // Not in the chat for sure: given up, or refused (never
                // sent again either: it would be refused again).
                let refused = delivery == crate::telegram::Delivery::Refused;
                if gave_up {
                    tracing::error!(
                        worker = %worker,
                        task = %a.task,
                        tries = MAX_SEND_TRIES,
                        "hub: worker chat reply could not be delivered; dropped"
                    );
                } else if refused {
                    tracing::error!(
                        worker = %worker,
                        task = %a.task,
                        send_ms,
                        "hub: worker chat reply refused by the chat; dropped"
                    );
                } else {
                    tracing::info!(
                        worker = %worker,
                        task = %a.task,
                        delivery = ?delivery,
                        send_ms,
                        "hub: worker chat reply sent to chat"
                    );
                }
                // #447 part 3: an assistant answer takes the place of the
                // "thinking" message this bot sent for it. The answer goes
                // first (#540): the chat is never left with neither. One
                // that could not be delivered leaves a short line there.
                if let (Some((chat, thread)), Some(mark)) = (target, mark.as_ref()) {
                    // One answer ends at most one turn: its first row here.
                    // A later row (same answer id), in this pass or a later
                    // one, leaves the next turn alone (#540).
                    let seen = format!("{ANSWER_SEEN}{}", a.reply_to);
                    let again = !a.answer.is_empty()
                        && db.meta_get(&seen).ok().flatten().as_deref() == Some(a.answer.as_str());
                    if !again {
                        if !a.answer.is_empty() {
                            db.meta_set(&seen, &a.answer).or_log("db.meta_set");
                        }
                        // #525: kept for a follow-up that waited behind it.
                        if crate::hub_chat::placement::answer_ends_interim(
                            &shared.config,
                            &shared.db,
                            chat,
                            thread,
                            &mut kept,
                        ) {
                            if gave_up || refused {
                                crate::telegram::fail_hub_interim(
                                    &shared.db,
                                    &cfg.telegram,
                                    chat,
                                    thread,
                                    mark,
                                );
                            } else {
                                crate::telegram::end_hub_interim_for(
                                    &shared.db,
                                    &cfg.telegram,
                                    chat,
                                    thread,
                                    mark,
                                );
                            }
                        }
                    }
                }
            }
            db.meta_set(&format!("{SENT}{id}"), &crate::db::now_rfc3339())
                .or_log("db.meta_set");
        }
        db.meta_delete(&key).or_log("db.meta_delete");
    }
    kept_any
}

/// `meta` prefix: the assistant answer (`ChatAlert::answer`) whose first row
/// last came through for a chat (`<prefix><reply_to>`).
const ANSWER_SEEN: &str = "chat_answer_seen:";

/// `meta` prefix: failed sends of one chat reply in the hub's outbox.
const TRIES: &str = "chat_outbox_tries:";
/// Sends of one chat reply before the hub gives up on it.
const MAX_SEND_TRIES: u32 = 3;

/// A chat reply Telegram did not take: count the try, and true while it
/// stays in the outbox for another one. The last try drops the count.
fn keep_for_retry(db: &crate::db::Db, id: &str) -> bool {
    let meta = format!("{TRIES}{id}");
    let tries = db
        .meta_get(&meta)
        .ok()
        .flatten()
        .and_then(|t| t.parse::<u32>().ok())
        .unwrap_or(0)
        + 1;
    if tries >= MAX_SEND_TRIES {
        db.meta_delete(&meta).or_log("db.meta_delete");
        return false;
    }
    db.meta_set(&meta, &tries.to_string()).is_ok()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) fn age_held_for_test(db: &Db, secs: i64) {
    let at = Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_secs(secs))
        .unwrap();
    for (id, raw) in db.meta_with_prefix(HELD).unwrap() {
        let mut held: HeldAlert = serde_json::from_str(&raw).unwrap();
        held.at = crate::rfc3339::secs(at);
        let _ = db.meta_set(
            &format!("{HELD}{id}"),
            &serde_json::to_string(&held).unwrap(),
        );
    }
}

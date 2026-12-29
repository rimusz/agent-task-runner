use crate::util::ResultLogExt;
pub(crate) mod alert;
mod assistant;
mod automations_cmds;
mod bot_mail_cmds;
pub mod budget;
mod chat_md;
mod client;
pub mod command_table;
mod commands;
mod confirm;
pub mod diag;
mod escalation;
pub mod features;
mod format;
pub(crate) mod health;
mod hub_cmds;
mod items_cmds;
pub(crate) mod knowledge;
mod markdown;
mod model_cmd;
mod notify_batch;
mod roster;
pub mod setup;
mod shared_cmds;
mod skills_cmds;
pub(crate) mod suggestions;
mod task_card;
pub(crate) mod turn;
pub(crate) mod watch;

#[cfg(test)]
mod tests;

use crate::app::{ConfigHandle, ServeState, Shared, SubmitOutcome};
use crate::config::{Config, TelegramConfig};
use crate::db::Db;
use crate::providers::hit_ratio_from_sums;
use crate::status;
use anyhow::Result;
use jiff::civil::Date;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use alert::AlertCard;
pub(crate) use assistant::assistant_reply_for_slack;
#[cfg(test)]
use assistant::is_driveable_command;
pub use assistant::{
    apply_assistant_timeout, assistant_reply, assistant_retrying, assistant_snapshot,
    assistant_snapshot_timed, assistant_stable_suffix, assistant_task_key, chat_from_assistant_key,
    commit_snapshot_hash, deliver_assistant_result, ensure_assistant_repo, ensure_host_dir,
    extend_assistant_prefix, is_assistant_key, note_doctor_report, parse_atr_commands,
    reconcile_bot, run_diag_followup, thread_from_assistant_key,
};
use assistant::{
    handle_assistant, handle_assistant_cmd, handle_at_provider, handle_new, parse_at_provider,
};
pub use client::assistant_footer_html;
pub(crate) use client::send_alert_to_chat_once_timeout;
pub use client::Delivery;
pub use client::{agent_name_for_key, agent_name_of, configured_agent_name};
pub use client::{
    assistant_started, cancel_markup, doctor_markup, edit_hub_interim, hub_interim,
    interim_done_text, interim_working_text, is_working_text, provider_label, send_alert,
    send_alert_to_chat_once, send_from_hub, INTERIM_PREFIX, INTERIM_QUEUED_TEXT,
};
#[cfg(test)]
pub(crate) use client::{classify_status, classify_transport, retry_send, SendOutcome, SendPolicy};
use client::{
    current_thread, drafts_supported, finish_interim, inflight_provider, send_all,
    send_chat_action, send_message_draft, send_one, send_one_markdown_footer, send_outgoing,
    with_thread,
};
pub use commands::handle_update;

/// Send `o` with the live Telegram settings, as the poll loop does.
#[cfg(test)]
pub(crate) fn send_outgoing_for_test(config: &ConfigHandle, db: &Db, o: Outgoing) {
    let cfg = config.read().telegram.clone();
    send_outgoing(config, db, &cfg, o);
}
/// The Confirm owner check for a Telegram chat (#549 tests).
#[cfg(test)]
pub(crate) fn owner_refusal_for_test(cfg: &crate::config::Config, chat: i64) -> Option<String> {
    commands::owner_refusal(cfg, chat)
}
pub(crate) use chat_md::flatten_for_chat;
#[cfg(test)]
pub(crate) use commands::handle_slack_callback;
use commands::{
    assistant_off_outgoing, bind_task_message, handle_add, handle_command, help_outgoing,
    propose_add,
};
pub(crate) use commands::{
    handle_slack_callback_with_text, handle_slack_message,
    normalize_leading_flag_dashes as normalize_flag_dashes, run_forwarded, strip_bot_mention,
};
#[cfg(test)]
use commands::{parse_add_command, AddWorkspace};
pub(crate) use confirm::confirm_agent;
#[cfg(test)]
pub(crate) use confirm::expire_pending_for_test;
pub use confirm::OWNER_ONLY_TOAST;
use confirm::{confirm, fail, handle_callback_with_text, handle_config, handle_providers};
#[cfg(test)]
use confirm::{handle_callback, insert_pending, next_id, pending, take_pending};
pub use format::daily_summary_text;
pub(crate) use format::daily_summary_text_for;
pub use format::{chat_providers_line, CHAT_PROVIDERS_PREFIX};
use format::{
    format_providers, format_repos, format_shadow, format_status, format_usage_card, nav_outgoing,
    parse_status_args, status_messages, status_outgoing, tasks_command_outgoing,
};
#[cfg(test)]
use format::{format_status_body, human_reset_date, nonempty, repo_bullet};
pub(crate) use items_cmds::target_is_bots;
use markdown::html_escape;
pub(crate) use markdown::markdown_to_telegram_html;
use notify_batch::maybe_daily;
pub(crate) use notify_batch::parse_daily_spec;
#[cfg(test)]
pub(crate) use notify_batch::pending_notify_lines;
pub use notify_batch::{
    clear_notify_batch, enqueue_alert, enqueue_notify, flush_due, should_send_alert,
};
pub(crate) use task_card::{
    deliver_slack_task_reply, deliver_task_reply, send_document_to, send_task_reply,
    send_task_reply_here, task_button_ok,
};

/// The item origin (`tg:<chat>`, `sl:<channel>[/<thread>]`) of a chat
/// session key, so a turn sees only the items asked for in that chat.
pub(crate) fn item_origin_of_session(key: &str) -> Option<String> {
    if let Some(channel) = crate::slack::channel_from_assistant_key(key) {
        let thread = crate::slack::thread_from_assistant_key(key);
        return Some(watch::Target::Slack { channel, thread }.encode());
    }
    chat_from_assistant_key(key).map(|c| watch::Target::Telegram(c).encode())
}

/// Where an automation is told and the config it is sent with (#673): the
/// chat or thread it was set in while that chat still belongs to its bot
/// (without a roster, always), else a chat of its own bot (as for items),
/// and the config as that bot sees it, so a chat of a bot with its own
/// Telegram token hears it through that token. None = nowhere (an origin
/// that does not decode, or no chat of its bot).
fn automation_route(
    shared: &Shared,
    cfg: &Config,
    a: &crate::automations::Automation,
) -> Option<(watch::Target, Config)> {
    // With a roster, the bots and chats as they are at this send, not as
    // the caller's copy had them: a reload during a tick may have moved a
    // chat. Without one, the caller's config as before.
    // Its own statement: the read guard must be gone before `snapshot()`
    // takes the same lock again.
    let live_has_bots = shared.config.read().has_bots();
    let live;
    let cfg = if cfg.has_bots() || live_has_bots {
        live = shared.config.snapshot();
        &live
    } else {
        cfg
    };
    let target = items_cmds::notice_target_of(cfg, &a.origin, &a.bot, |t| {
        items_cmds::deliverable(shared, cfg, t)
    });
    let Some(target) = target else {
        if !a.origin.is_empty() && cfg.has_bots() {
            tracing::warn!(automation = a.id, bot = %a.bot, "automations: no chat of its bot to tell");
        }
        return None;
    };
    Some((target, cfg.for_bot(cfg.bot(&a.bot))))
}

/// #447 part 3: this worker's chat comes through the hub's bot. With a
/// roster the hub is told the bot too and drops it if the chat has moved to
/// another bot by then (#673).
fn leave_automation_to_hub(
    shared: &Shared,
    cfg: &Config,
    a: &crate::automations::Automation,
    to: &watch::Target,
    text: &str,
) -> bool {
    if cfg.has_bots() {
        crate::hub_report::leave_bot_notice_to_hub(shared, cfg, &to.encode(), text, &a.bot)
    } else {
        crate::hub_report::leave_chat_to_hub(shared, cfg, "", &to.encode(), text, None)
    }
}

/// Send an automation's plain text as its bot ([`automation_route`]), on
/// this thread (#402). Nothing for an origin that does not decode or a
/// front end that is off.
pub(crate) fn send_automation(
    shared: &Shared,
    cfg: &Config,
    a: &crate::automations::Automation,
    text: &str,
) {
    let Some((target, as_bot)) = automation_route(shared, cfg, a) else {
        return;
    };
    if leave_automation_to_hub(shared, &as_bot, a, &target, text) {
        return;
    }
    #[cfg(test)]
    record_automation_send(&as_bot, &target, text);
    #[cfg(not(test))]
    items_cmds::send(&as_bot, &target, text.to_string(), None);
}

/// [`send_automation`] on its own thread, for a caller on the scheduler's
/// path (a task event): a slow Telegram or Slack never holds it.
pub(crate) fn send_automation_async(
    shared: &Shared,
    cfg: &Config,
    a: &crate::automations::Automation,
    text: &str,
) {
    #[cfg(test)]
    send_automation(shared, cfg, a, text);
    #[cfg(not(test))]
    {
        let Some((target, as_bot)) = automation_route(shared, cfg, a) else {
            return;
        };
        // Held for the hub's bot here (a db write), not on the thread.
        if leave_automation_to_hub(shared, &as_bot, a, &target, text) {
            return;
        }
        let text = text.to_string();
        let spawned = std::thread::Builder::new()
            .name("atr-automation-send".into())
            .spawn(move || items_cmds::send(&as_bot, &target, text, None));
        if let Err(e) = spawned {
            tracing::warn!("automations: message not sent: {e}");
        }
    }
}

/// Send `text` as roster bot `bot` to its chat session `session` (#673, a
/// message between bots): with the config as that bot sees it, so through its
/// own Telegram token when it has one, in the session's topic or thread. Left
/// to the hub with the bot when the hub's bot sends this chat. Off the
/// caller's thread: a slow Telegram or Slack never holds a turn.
pub(super) fn send_as_bot(shared: &Shared, cfg: &Config, bot: &str, session: &str, text: String) {
    let Some(target) = item_origin_of_session(session).and_then(|o| watch::Target::decode(&o))
    else {
        return;
    };
    let as_bot = cfg.for_bot(cfg.bot(bot));
    let topic = thread_from_assistant_key(session);
    let to = match &target {
        watch::Target::Telegram(chat) => tg_target(*chat, topic),
        t => t.encode(),
    };
    if crate::hub_report::leave_bot_notice_to_hub(shared, &as_bot, &to, &text, bot) {
        return;
    }
    #[cfg(test)]
    record_automation_send(&as_bot, &target, &text);
    #[cfg(not(test))]
    {
        let spawned = std::thread::Builder::new()
            .name("atr-bot-message".into())
            .spawn(move || {
                with_thread(topic, || items_cmds::send(&as_bot, &target, text, None));
            });
        if let Err(e) = spawned {
            tracing::warn!("bot messages: notice not sent: {e}");
        }
    }
}

/// What [`send_automation`] would have sent, in a unit test (target, text).
#[cfg(test)]
pub(crate) static SENT_TO_ORIGIN: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

/// One automation send in a unit test, with the bot it went out as (#673).
#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct SentAsBot {
    pub target: String,
    pub text: String,
    /// `active_bot` of the config it was sent with; empty = the default.
    pub bot: String,
    /// The persona name and file of that config.
    pub persona: String,
    pub persona_file: std::path::PathBuf,
    /// The memory folder and provider of that config.
    pub memory_dir: std::path::PathBuf,
    pub provider: String,
    /// The Telegram token it would have used (none for Slack).
    pub token: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// What [`send_automation`] sent on this thread, with its bot.
    pub(crate) static SENT_AS_BOT: std::cell::RefCell<Vec<SentAsBot>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_automation_send(as_bot: &Config, target: &watch::Target, text: &str) {
    SENT_TO_ORIGIN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((target.encode(), text.to_string()));
    let token = match target {
        watch::Target::Telegram(chat) => token_for_chat(&as_bot.telegram, *chat),
        watch::Target::Slack { .. } => None,
    };
    let t = &as_bot.telegram;
    SENT_AS_BOT.with_borrow_mut(|v| {
        v.push(SentAsBot {
            target: target.encode(),
            text: text.to_string(),
            bot: t.active_bot.clone(),
            persona: t.agent.name.clone(),
            persona_file: t.agent.persona_file.clone(),
            memory_dir: t.agent.memory.dir.clone(),
            provider: t.assistant.provider.clone(),
            token,
        })
    });
}

/// Ask the owner about an item (#402), off the caller's thread.
pub(crate) fn ask_owner_about_item(shared: &Shared, item: &crate::items::Item) {
    items_cmds::ask_owner(shared, item)
}

/// #447 part 3, hub side: an assistant answer a worker sent through this
/// bot takes the place of the "thinking" message the bot sent for it (in
/// that topic).
pub(crate) fn end_hub_interim(db: &Db, cfg: &TelegramConfig, chat: i64, thread: Option<i64>) {
    with_thread(thread, || {
        let _ = finish_interim(db, cfg, chat, None, true);
    });
}

/// #541, hub side: how long a "thinking" message waits for its answer
/// before it says none came (seconds).
pub(crate) const NO_ANSWER_SECS: i64 = 60 * 60;

/// What the hub's "thinking" message says after [`NO_ANSWER_SECS`].
pub(crate) const NO_ANSWER_TEXT: &str =
    "⚠️ No answer came from the worker within an hour. It may still come; ask again if it does not.";

/// #541, hub side: every "thinking" message up longer than
/// [`NO_ANSWER_SECS`] (its worker went away, or its answer never reached
/// the hub) says so instead of "thinking" for good. A late answer is still
/// sent; it finds no message to end. The number of messages changed.
pub(crate) fn expire_hub_interims(db: &Db, cfg: &TelegramConfig, now: i64) -> usize {
    let prefix = "telegram_interim:";
    let mut n = 0;
    for (rest, raw) in db.meta_with_prefix(prefix).unwrap_or_default() {
        // A record an answer already ended: nothing to keep.
        if raw.is_empty() {
            db.meta_delete(&format!("{prefix}{rest}"))
                .or_log("db.meta_delete");
            continue;
        }
        let mut it = raw.splitn(3, ':');
        let (Some(Ok(id)), Some(Ok(t))) = (
            it.next().map(str::parse::<i64>),
            it.next().map(str::parse::<i64>),
        ) else {
            continue;
        };
        if now - t <= NO_ANSWER_SECS {
            continue;
        }
        // A turn the hub still tends (queued, or a long run) keeps its
        // message: the tending ends it, and a follow-up must still find
        // that turn's worker. Only one no one tends any more is expired.
        if crate::hub_chat::placement::tends(db, &rest) {
            continue;
        }
        let mut parts = rest.split(':');
        let Ok(chat) = parts.next().unwrap_or("").parse::<i64>() else {
            continue;
        };
        let thread = parts
            .next()
            .and_then(|t| t.strip_prefix('t'))
            .and_then(|t| t.parse::<i64>().ok());
        let token = bot_token(cfg);
        // The message says so, without its Cancel button (nothing is left
        // to cancel here).
        let mut told = token.as_deref().is_some_and(|token| {
            let clear = json!({"inline_keyboard": []});
            client::edit_message(cfg, token, chat, id, NO_ANSWER_TEXT, Some(clear), None)
        });
        // An edit that keeps failing (the message is gone, or cannot be
        // edited) for another hour: take it down and say so in a new
        // message, never leave the "thinking" text silently.
        if !told && now - t > 2 * NO_ANSWER_SECS {
            if let Some(token) = token.as_deref() {
                client::delete_message(cfg, token, chat, id);
                told = with_thread(thread, || {
                    client::send_message_mode(cfg, token, chat, NO_ANSWER_TEXT, None, None).is_ok()
                });
            }
        }
        if !told {
            if now - t <= 24 * 3600 {
                continue;
            }
            tracing::error!(
                chat,
                "hub: a \"thinking\" message with no answer could not be changed for a day; let go"
            );
        }
        db.meta_delete(&format!("{prefix}{rest}"))
            .or_log("db.meta_delete");
        disarm_typing(chat);
        if told {
            tracing::warn!(
                chat,
                "hub: no answer came for a chat turn within an hour; the chat is told so"
            );
            n += 1;
        }
    }
    n
}

/// What the hub's "thinking" message says when the answer could not be
/// delivered (#540).
pub(crate) const UNDELIVERED_TEXT: &str =
    "⚠️ The answer could not be delivered to this chat. Ask again.";

/// #540, hub side: the "thinking" message of a chat as it was before an
/// answer row went out (the answer goes first). Only that one is ended for
/// the answer: a message posted while the row was being sent belongs to the
/// next turn.
#[derive(Debug, Clone, Default)]
pub(crate) struct InterimMark {
    id: Option<i64>,
}

/// The [`InterimMark`] of `chat` (topic `thread`) now.
pub(crate) fn interim_mark(db: &Db, chat: i64, thread: Option<i64>) -> InterimMark {
    with_thread(thread, || InterimMark {
        id: client::interim_get(db, chat).map(|(id, _, _)| id),
    })
}

/// #540, hub side: [`end_hub_interim`] for the message `mark` saw. A newer
/// "thinking" message is left alone. With none seen, whatever is up now is
/// ended, as before.
pub(crate) fn end_hub_interim_for(
    db: &Db,
    cfg: &TelegramConfig,
    chat: i64,
    thread: Option<i64>,
    mark: &InterimMark,
) {
    with_thread(thread, || {
        let now = client::interim_get(db, chat).map(|(id, _, _)| id);
        match mark.id {
            Some(id) if now != Some(id) => {
                // The record holds a newer message: take down only this one.
                if let Some(token) = bot_token(cfg) {
                    client::delete_message(cfg, &token, chat, id);
                }
            }
            _ => {
                let _ = finish_interim(db, cfg, chat, None, true);
            }
        }
    });
}

/// #540, hub side: the answer for the "thinking" message `mark` saw could
/// not be delivered: that message says so instead of being removed. A newer
/// message is left alone.
pub(crate) fn fail_hub_interim(
    db: &Db,
    cfg: &TelegramConfig,
    chat: i64,
    thread: Option<i64>,
    mark: &InterimMark,
) {
    with_thread(thread, || {
        let Some(id) = mark.id else {
            return;
        };
        if client::interim_get(db, chat).map(|(i, _, _)| i) == Some(id) {
            disarm_typing(chat);
            db.meta_set(&client::interim_meta_key(chat), "")
                .or_log("db.meta_set");
        }
        if let Some(token) = bot_token(cfg) {
            client::edit_message(cfg, &token, chat, id, UNDELIVERED_TEXT, None, None);
        }
    });
}

/// #525: the assistant session key of Telegram chat `chat` (topic `thread`).
pub(crate) fn tg_assistant_key(chat: i64, thread: Option<i64>) -> String {
    with_thread(thread.filter(|t| *t > 0), || assistant_task_key(chat))
}

/// The Telegram private-chat topic of the message being handled, if any.
pub(crate) fn current_topic() -> Option<i64> {
    current_thread()
}

/// A Telegram reply target with its topic (#447 part 3): `tg:<chat>` or
/// `tg:<chat>/t<thread>`.
pub(crate) fn tg_target(chat: i64, thread: Option<i64>) -> String {
    match thread.filter(|t| *t > 0) {
        Some(t) => format!("tg:{chat}/t{t}"),
        None => format!("tg:{chat}"),
    }
}

/// The chat and topic of a `tg:<chat>[/t<thread>]` target.
pub(crate) fn parse_tg_target(to: &str) -> Option<(i64, Option<i64>)> {
    let rest = to.strip_prefix("tg:")?;
    match rest.split_once("/t") {
        Some((c, t)) => Some((
            c.parse().ok()?,
            Some(t.parse().ok().filter(|t: &i64| *t > 0)?),
        )),
        None => Some((rest.parse().ok()?, None)),
    }
}
pub(crate) use task_card::{report_back, report_back_watched};

pub(super) const MAX_TEXT: usize = 3500;
/// Full `/help` guide, generated from [`command_table::TABLE`].
pub(super) fn commands_text(shown: command_table::Shown) -> String {
    command_table::help_text(shown)
}

/// Marks an `Outgoing` text as Telegram HTML; stripped before sending.
pub(crate) const HTML_MARK: &str = "\u{2063}html\u{2063}";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Transport {
    #[default]
    Telegram,
    Slack {
        channel: String,
        /// Channel @mention thread (#400); `None` in a DM.
        thread: Option<String>,
        /// Slack user who wrote (for the owner mapping); empty when unknown.
        user: String,
    },
}

thread_local! {
    static CURRENT_TRANSPORT: std::cell::RefCell<Transport> = const { std::cell::RefCell::new(Transport::Telegram) };
}

pub(crate) fn with_transport<T>(transport: Transport, f: impl FnOnce() -> T) -> T {
    let prev = CURRENT_TRANSPORT.with(|t| t.replace(transport));
    let out = f();
    CURRENT_TRANSPORT.with(|t| t.replace(prev));
    out
}

pub(crate) fn current_transport() -> Transport {
    CURRENT_TRANSPORT.with(|t| t.borrow().clone())
}

pub(crate) fn is_slack_transport() -> bool {
    matches!(current_transport(), Transport::Slack { .. })
}

pub(crate) fn current_slack_channel() -> Option<String> {
    match current_transport() {
        Transport::Slack { channel, .. } => Some(channel),
        Transport::Telegram => None,
    }
}

pub(crate) fn current_slack_thread() -> Option<String> {
    match current_transport() {
        Transport::Slack { thread, .. } => thread,
        Transport::Telegram => None,
    }
}

pub(crate) fn current_slack_user() -> Option<String> {
    match current_transport() {
        Transport::Slack { user, .. } => Some(user).filter(|u| !u.is_empty()),
        Transport::Telegram => None,
    }
}

/// Whose dashboard `/ui` and the `/help` button link to: the hub's on a host
/// that runs a hub service beside this process (#258), else this process's.
pub(super) fn dashboard_link_source(shared: &Shared) -> crate::ui::LinkSource {
    let cfg = shared.config.snapshot();
    crate::ui::link_source(&cfg, &shared.config.path, shared.role())
}

/// `/ui` text for a link from [`crate::ui::shareable_url`]. `local`: nothing
/// shareable was found. `hub`: the dashboard is the hub service's, so the key
/// to set is in `hub.toml`.
pub(super) fn ui_reply(url: &str, local: bool, hub: bool) -> String {
    let href = html_escape(url).replace('"', "&quot;");
    let mut s = format!(
        "{HTML_MARK}📊 <a href=\"{href}\">atr dashboard</a>\n{}",
        html_escape(url)
    );
    if local && hub {
        s.push_str(
            "\nLocal only. Set [dashboard] public_url in hub.toml or put the hub's port on Tailscale Serve.",
        );
    } else if local {
        s.push_str("\nLocal only. Set [dashboard] public_url or use Tailscale Serve.");
    }
    s
}

/// `[Open Dashboard ↗]` URL button; only for a shareable (non-local) URL,
/// since Telegram rejects localhost button URLs.
pub(super) fn ui_markup(url: &str, local: bool) -> Option<Value> {
    if local || !url.starts_with("https://") {
        return None;
    }
    Some(json!({"inline_keyboard": [[{"text": "Open Dashboard ↗", "url": url}]]}))
}

/// Shown for free-text when `[telegram.assistant] enabled = false`.
pub(super) const ASSISTANT_OFF_TIP: &str = "\
Assistant is off.

Enable:
/config set telegram.assistant.enabled true

Or /help for commands.";
pub(super) const ASSISTANT_PREFIX: &str = "tg";

#[derive(Debug, Clone)]
pub struct Outgoing {
    pub chat_id: i64,
    pub text: String,
    pub markup: Option<Value>,
    /// When set, `send_outgoing` edits this message instead of posting a new one.
    pub edit_message_id: Option<i64>,
    /// Toast for `answerCallbackQuery`. Empty means acknowledge with no text.
    pub callback_toast: Option<String>,
    /// When set, a successful send stores `tg_msg_task:<chat>:<message_id>`.
    pub task_key: Option<String>,
    /// Forum-topic thread in a private chat; `None` is the main thread.
    pub thread_id: Option<i64>,
}

#[derive(Clone)]
pub(super) enum Action {
    Cancel {
        key: String,
        force: bool,
    },
    Retry {
        key: String,
    },
    /// Retry on another provider (watch's Switch provider, #402).
    RetryOn {
        key: String,
        provider: String,
    },
    Approve {
        key: String,
    },
    Pause,
    Resume,
    Enable(String),
    Disable(String),
    ConfigSet {
        key: String,
        value: String,
    },
    ProviderAdd {
        name: String,
        kind: Option<String>,
        model: Option<String>,
        key: Option<String>,
        url: Option<String>,
    },
    ProviderEnable(String),
    ProviderDisable(String),
    ProviderMove {
        name: String,
        to: usize,
    },
    ProviderModel {
        name: String,
        model: String,
    },
    Add {
        raw: String,
    },
    /// Push the task branch and open a PR (runs off the poll loop).
    OpenPr {
        key: String,
    },
    /// Stop a running `tg<chat>` turn and drop that chat's CLI session.
    ResetAssistant,
    /// Hub operations (`/worker ...`, `/hub reassign|reset`).
    Hub(hub_cmds::HubAction),
    /// Shared config edits (`/config class ...`, `/config repo ...`).
    Shared(shared_cmds::SharedAction),
    /// Telegram agent Confirm (`/forget`, `/label`). Only built when the agent is on.
    /// The second field is the roster bot (#673) whose memory the preview
    /// showed; the tap is refused when the chat has moved to another bot.
    Agent(crate::tgagent::AgentAction, String),
    /// A command a roster bot proposed that applies at once when run
    /// (`/steer`, `/config pull`, `/assistant <provider>`), held by its
    /// escalation rule (#676). Runs the proposed command as `ran_as`.
    Proposed {
        cmd: String,
        ran_as: String,
    },
}

pub(super) struct Pending {
    pub(super) chat_id: i64,
    pub(super) action: Action,
    pub(super) prompt: String,
    pub(super) expires: Instant,
}

/// Confirm buttons stay valid long enough to tap on a phone. Lost on restart.
/// Single source of truth for both enforcement and card expiry labels.
pub(super) const PENDING_TTL: Duration = Duration::from_secs(10 * 60);

/// Human-readable form of [`PENDING_TTL`], e.g. `"10 min"`.
pub(super) fn pending_ttl_label() -> String {
    let secs = PENDING_TTL.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// Footer line appended to Confirm cards, derived from [`PENDING_TTL`].
pub(super) fn pending_expiry_line(html: bool) -> String {
    let ttl = pending_ttl_label();
    if html {
        format!("<i>Expires in {ttl}.</i>")
    } else {
        format!("Expires in {ttl}.")
    }
}

/// `sendChatAction` lasts about 5s. Pulse again before it expires.
pub(super) const TYPING_INTERVAL: Duration = Duration::from_secs(4);

pub fn bot_token(cfg: &TelegramConfig) -> Option<String> {
    std::env::var(&cfg.bot_token_env)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| read_secret_file(&cfg.token_file))
}

/// The token to reach `chat` with (#673): the own token of the roster bot
/// that owns `chat` when it has one, else `token`. `None` when that bot's
/// own token is missing: its chats are never reached through the shared bot.
/// With no roster this is always `token`.
pub(crate) fn chat_token<'a>(
    cfg: &TelegramConfig,
    token: &'a str,
    chat: i64,
) -> Option<Cow<'a, str>> {
    match own_token_bot(cfg, chat) {
        Some(bot) => bot.own_token().map(Cow::Owned),
        None => Some(Cow::Borrowed(token)),
    }
}

/// [`bot_token`] for a send to `chat` (#673): a roster bot's own token for
/// its chats (`None` when it is missing), else the shared token.
pub(crate) fn token_for_chat(cfg: &TelegramConfig, chat: i64) -> Option<String> {
    match own_token_bot(cfg, chat) {
        Some(bot) => bot.own_token(),
        None => bot_token(cfg),
    }
}

fn own_token_bot(cfg: &TelegramConfig, chat: i64) -> Option<&crate::config::AssistantBot> {
    cfg.bots
        .iter()
        .find(|b| b.has_own_token() && b.telegram_chats.contains(&chat))
}

pub(super) fn read_secret_file(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let expanded = crate::config::expand_path(path);
    std::fs::read_to_string(expanded)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn allowed_chats(cfg: &TelegramConfig) -> Vec<i64> {
    let mut ids = cfg.allowed_chat_ids.clone();
    if let Some(s) = read_secret_file(&cfg.chat_id_file) {
        if let Ok(n) = s.parse::<i64>() {
            if !ids.contains(&n) {
                ids.push(n);
            }
        }
    }
    ids
}

/// Chats this process talks with: [`allowed_chats`] plus the Telegram chats
/// of the assistant roster (#673). Broadcasts (alerts, the daily summary)
/// still go to [`allowed_chats`] only. With no roster this is
/// [`allowed_chats`].
pub fn served_chats(cfg: &TelegramConfig) -> Vec<i64> {
    let mut ids = allowed_chats(cfg);
    for b in &cfg.bots {
        for c in &b.telegram_chats {
            if !ids.contains(c) {
                ids.push(*c);
            }
        }
    }
    ids
}

/// `from.id` allow-list. Empty `allowed_user_ids` reuses `allowed_chats`.
pub fn allowed_users(cfg: &TelegramConfig) -> Vec<i64> {
    if cfg.allowed_user_ids.is_empty() {
        allowed_chats(cfg)
    } else {
        cfg.allowed_user_ids.clone()
    }
}

pub(super) fn update_origin(update: &Value) -> Option<(i64, String, i64)> {
    if let Some(cb) = update.get("callback_query") {
        let chat_id = cb.pointer("/message/chat/id")?.as_i64()?;
        let chat_type = cb
            .pointer("/message/chat/type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let from_id = cb.pointer("/from/id")?.as_i64()?;
        return Some((chat_id, chat_type, from_id));
    }
    if let Some(msg) = update.get("message") {
        let chat_id = msg.pointer("/chat/id")?.as_i64()?;
        let chat_type = msg
            .pointer("/chat/type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let from_id = msg.pointer("/from/id")?.as_i64()?;
        return Some((chat_id, chat_type, from_id));
    }
    None
}

/// Private chat, chat.id in `allowed_chats`, from.id in `allowed_users`.
pub fn update_allowed(cfg: &TelegramConfig, update: &Value) -> bool {
    let Some((chat_id, chat_type, from_id)) = update_origin(update) else {
        tracing::debug!("telegram: drop update missing chat/from");
        return false;
    };
    if chat_type != "private" {
        tracing::debug!(
            chat_id,
            chat_type,
            from_id,
            "telegram: drop non-private update"
        );
        return false;
    }
    if !served_chats(cfg).contains(&chat_id) {
        tracing::debug!(
            chat_id,
            from_id,
            "telegram: drop chat not in allowed_chat_ids"
        );
        return false;
    }
    // #673: a roster bot's chat is a private chat, so its id is the person's
    // own user id: that person may write there.
    let roster_chat = cfg.bots.iter().any(|b| b.telegram_chats.contains(&chat_id));
    if !(allowed_users(cfg).contains(&from_id) || roster_chat && from_id == chat_id) {
        tracing::debug!(chat_id, from_id, "telegram: drop user not in allowed users");
        return false;
    }
    true
}

pub fn api_base(cfg: &TelegramConfig) -> String {
    let b = cfg.api_base.trim();
    if b.is_empty() {
        "https://api.telegram.org".into()
    } else {
        b.trim_end_matches('/').to_string()
    }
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

/// Like [`sanitize`] but without truncation (long replies are split instead).
pub fn sanitize_full(text: &str, secrets: &[&str]) -> String {
    let mut s = text.replace('\u{0000}', "");
    for sec in secrets {
        if !sec.is_empty() {
            s = s.replace(*sec, "***");
        }
    }
    for needle in [
        "ATR_TELEGRAM_TOKEN",
        "ATR_SLACK_BOT_TOKEN",
        "ATR_SLACK_APP_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "ATR_SHADOW_GH_TOKEN",
        "ATR_GH_TOKEN",
    ] {
        s = s.replace(needle, "***");
    }
    if s.contains("----- atr variable -----") || s.contains("## Messages") {
        s = "(prompt omitted)".into();
    }
    crate::github_auth::redact_secrets(&s)
}

pub(super) fn redact(s: &str, secret: &str) -> String {
    if secret.is_empty() {
        s.to_string()
    } else {
        s.replace(secret, "***")
    }
}

pub async fn bot_loop(shared: Arc<Shared>) {
    ensure_typing_ticker(shared.clone());
    // #673: roster bots with their own token poll it beside this loop.
    tokio::spawn(roster::run(shared.clone()));
    let mut err_streak = 0u32;
    // One poller per bot token on this host (#447): see `bot_lock`.
    let mut lock = crate::bot_lock::Holder::new(crate::bot_lock::Kind::Telegram);
    loop {
        let cfg = shared.config.read().telegram.clone();
        if !cfg.enabled {
            err_streak = 0;
            lock.release();
            tokio::time::sleep(Duration::from_secs(2)).await;
            let shared2 = shared.clone();
            let _ = tokio::task::spawn_blocking(move || {
                maybe_daily(&shared2.config, &shared2.db);
                flush_due(&shared2);
            })
            .await;
            continue;
        }
        if bot_token(&cfg).is_none() || served_chats(&cfg).is_empty() {
            tracing::warn!("telegram enabled but bot_token_env or allowed_chat_ids is missing");
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        }
        let token = bot_token(&cfg).unwrap_or_default();
        if !lock.may_receive(&shared.config.path, &api_base(&cfg), &token) {
            // Another process polls this token: send, never poll.
            err_streak = 0;
            let shared2 = shared.clone();
            let _ = tokio::task::spawn_blocking(move || {
                maybe_daily(&shared2.config, &shared2.db);
                flush_due(&shared2);
            })
            .await;
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }
        let shared2 = shared.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            register_commands_once(&shared2.config.read().telegram.clone());
            let out = poll_once(&shared2);
            maybe_daily(&shared2.config, &shared2.db);
            flush_due(&shared2);
            out
        })
        .await
        .unwrap_or(PollOutcome::Backoff(None));
        match outcome {
            PollOutcome::Ok => {
                err_streak = 0;
                // Yield so a fast getUpdates (tests / empty inbox) cannot busy-loop the runtime.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            PollOutcome::Backoff(retry_after) => {
                err_streak = err_streak.saturating_add(1);
                backoff_while_on(&shared.config, poll_backoff_delay(err_streak, retry_after)).await;
            }
        }
    }
}

/// Sleep `dur` (a poll backoff), but stop within a second once the config
/// turns the bot off, so the loop lets the receiver lock go. Without this a
/// 409 backoff ([`CONFLICT_BACKOFF_SECS`]) holds the lock as long as
/// `atr service move-bot` waits for it, and the move warns for nothing.
/// True when it stopped early.
pub(super) async fn backoff_while_on(config: &ConfigHandle, dur: Duration) -> bool {
    let end = tokio::time::Instant::now() + dur;
    loop {
        if !config.read().telegram.enabled {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= end {
            return false;
        }
        tokio::time::sleep((end - now).min(Duration::from_secs(1))).await;
    }
}

/// How long a poller waits after Telegram's 409 (another poller, or a
/// webhook, has the token) before it tries again.
pub(super) const CONFLICT_BACKOFF_SECS: u64 = 60;

/// Telegram answered `getUpdates` with 409: another process polls this bot
/// token (on this host or any other), or a webhook is set. Updates go to one
/// of them at random, so this is an error, said once per
/// [`crate::bot_lock::REPEAT`].
fn say_conflict(msg: &str) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < crate::bot_lock::REPEAT) {
        return;
    }
    *last = Some(Instant::now());
    tracing::error!("{}", conflict_text(msg));
}

pub(super) fn conflict_text(msg: &str) -> String {
    format!(
        "telegram: {msg}. Another process polls this bot token (or a webhook is set). \
         One bot token has one poller: set [telegram] enabled = false in every config that uses it but one, \
         on every host (with a hub service: on in hub.toml or in config.toml, never both)."
    )
}

pub(super) enum PollOutcome {
    Ok,
    Backoff(Option<u64>),
}

pub(super) fn poll_backoff_delay(err_streak: u32, retry_after: Option<u64>) -> Duration {
    if let Some(secs) = retry_after {
        return Duration::from_secs(secs.clamp(1, 120));
    }
    let shift = err_streak.saturating_sub(1).min(5);
    let secs = (2u64 << shift).min(60);
    Duration::from_secs(secs)
}

/// Telegram long-poll timeout (seconds) passed to getUpdates.
pub(super) const LONG_POLL_SECS: u64 = 25;

/// Client timeout for getUpdates: must exceed the long poll so an idle poll is not a "timeout".
pub(crate) fn poll_http_timeout() -> Duration {
    Duration::from_secs(LONG_POLL_SECS + 15)
}

struct TypingSlot {
    armed: bool,
    /// When it was armed: typing stops after [`TYPING_MAX`] even when no
    /// answer came to disarm it.
    armed_at: Instant,
    last_sent: Option<Instant>,
}

/// Longest time one armed chat shows "typing".
const TYPING_MAX: Duration = Duration::from_secs(15 * 60);

fn typing_slots() -> &'static Mutex<HashMap<i64, TypingSlot>> {
    static SLOTS: OnceLock<Mutex<HashMap<i64, TypingSlot>>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn arm_typing(chat: i64) {
    let mut map = typing_slots().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        chat,
        TypingSlot {
            armed: true,
            armed_at: Instant::now(),
            last_sent: None,
        },
    );
}

pub(super) fn disarm_typing(chat: i64) {
    if let Some(slot) = typing_slots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&chat)
    {
        slot.armed = false;
    }
}

pub(super) fn mark_typing_sent(chat: i64, now: Instant) {
    if let Some(slot) = typing_slots()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&chat)
    {
        slot.last_sent = Some(now);
    }
}

/// Chats that should receive `typing` now: armed, and never pulsed or last pulse
/// is at least [`TYPING_INTERVAL`] ago.
pub(super) fn typing_due(now: Instant) -> Vec<i64> {
    let map = typing_slots().lock().unwrap_or_else(|e| e.into_inner());
    let mut chats: Vec<i64> = map
        .iter()
        .filter(|(_, slot)| {
            slot.armed
                && now.saturating_duration_since(slot.armed_at) < TYPING_MAX
                && slot
                    .last_sent
                    .map(|t| now.saturating_duration_since(t) >= TYPING_INTERVAL)
                    .unwrap_or(true)
        })
        .map(|(chat, _)| *chat)
        .collect();
    chats.sort_unstable();
    chats
}

/// Per-run stream state for `sendMessageDraft`: last send time and last text.
struct DraftState {
    run_id: i64,
    last: Option<Instant>,
    text: String,
}

fn draft_states() -> &'static Mutex<HashMap<String, DraftState>> {
    static S: OnceLock<Mutex<HashMap<String, DraftState>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Stable non-zero draft id for one run of one session.
pub(super) fn draft_id_for(run_id: i64) -> i64 {
    run_id.max(0).wrapping_add(1)
}

/// Stream the in-flight assistant text of every private chat into a draft.
/// No-op unless `[telegram] stream_drafts`; stops quietly when Telegram does
/// not know `sendMessageDraft` (the interim message keeps working).
pub(super) fn pulse_drafts(shared: &Shared) {
    let cfg = shared.config.read().telegram.clone();
    if !cfg.stream_drafts || !drafts_supported() {
        return;
    }
    let Some(token) = bot_token(&cfg) else {
        return;
    };
    let allowed = served_chats(&cfg);
    let live: Vec<(String, i64)> = shared
        .run
        .inflight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(k, _)| is_assistant_key(k))
        .map(|(k, f)| (k.clone(), f.run_id))
        .collect();
    let mut states = draft_states().lock().unwrap_or_else(|e| e.into_inner());
    states.retain(|k, _| live.iter().any(|(lk, _)| lk == k));
    for (key, run_id) in live {
        let Some(chat) = chat_from_assistant_key(&key).filter(|c| allowed.contains(c)) else {
            continue;
        };
        let events = shared.db.events_for_run(run_id).unwrap_or_default();
        let Some(text) = crate::handoff::last_assistant_text(&events) else {
            continue;
        };
        let text = sanitize(&text, &[&token]);
        let st = states.entry(key.clone()).or_insert(DraftState {
            run_id,
            last: None,
            text: String::new(),
        });
        if st.run_id != run_id {
            *st = DraftState {
                run_id,
                last: None,
                text: String::new(),
            };
        }
        if text.trim().is_empty() || text == st.text {
            continue;
        }
        let sent = with_thread(thread_from_assistant_key(&key), || {
            send_message_draft(
                &cfg,
                &token,
                chat,
                draft_id_for(run_id),
                &text,
                None,
                &mut st.last,
            )
        });
        if sent {
            st.text = text;
        }
    }
}

pub(super) fn pulse_typing(config: &ConfigHandle) {
    let cfg = config.read().telegram.clone();
    let Some(token) = bot_token(&cfg) else {
        return;
    };
    let allowed = served_chats(&cfg);
    let now = Instant::now();
    for chat in typing_due(now) {
        if !allowed.contains(&chat) {
            disarm_typing(chat);
            continue;
        }
        let _ = send_chat_action(&cfg, &token, chat, "typing");
        mark_typing_sent(chat, now);
    }
}

fn ensure_typing_ticker(shared: Arc<Shared>) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(TYPING_INTERVAL).await;
            let shared2 = shared.clone();
            let _ = tokio::task::spawn_blocking(move || {
                pulse_typing(&shared2.config);
                pulse_drafts(&shared2);
            })
            .await;
        }
    });
}

/// `/doctor` and `/label` shell out (`atr doctor`, `gh`). `/pr` and `/diff` join
/// this list when those commands exist. Callback `doctor` is the alert button.
pub(crate) fn update_is_slow(update: &Value) -> bool {
    if matches!(
        update
            .pointer("/callback_query/data")
            .and_then(|v| v.as_str()),
        // `ho:refresh` may ask the hub over HTTP.
        Some("doctor" | "ho:refresh")
    ) {
        return true;
    }
    if confirm_is_open_pr(update) || confirm_is_hub(update) {
        return true;
    }
    let Some(text) = update
        .pointer("/message/text")
        .and_then(|v| v.as_str())
        .map(str::trim)
    else {
        return false;
    };
    if !text.starts_with('/') {
        // Plain `drain <worker>`: may wait on the hub over HTTP.
        return commands::plain_drain_text(text).is_some();
    }
    let cmd = strip_bot_mention(text);
    matches!(
        cmd.split_whitespace().next().unwrap_or(""),
        // `/drain`, `/undrain`, `/hosts`, `/hub`: HTTP to the
        // hub or the workers.
        "/doctor" | "/label" | "/diag" | "/drain" | "/undrain" | "/hosts" | "/hub" | "/swarm"
    )
}

/// A bot in the hub service hands this update to a worker (#447): a task
/// command, a reply to a worker's task message, or a tap on a worker's
/// button.
fn update_goes_to_worker(shared: &Shared, update: &Value) -> bool {
    if !crate::hub_chat::routes_here(&shared.config, &shared.serve) {
        return false;
    }
    if let Some(data) = update
        .pointer("/callback_query/data")
        .and_then(|v| v.as_str())
    {
        return data.starts_with(crate::hub_chat::CB_PREFIX);
    }
    let Some(text) = update
        .pointer("/message/text")
        .and_then(|v| v.as_str())
        .map(str::trim)
    else {
        return false;
    };
    if text.starts_with('/') {
        let cmd = strip_bot_mention(text);
        let word = cmd.split_whitespace().next().unwrap_or("");
        // #447 part 3: the assistant's commands go to its worker too.
        let rest = cmd
            .split_once(char::is_whitespace)
            .map_or("", |(_, r)| r.trim());
        // #494: the listings and provider switches go to the workers too.
        // #549: not when the hub runs the assistant itself.
        return crate::hub_chat::route_of(word).is_some()
            || (crate::hub_chat::assistant_word(word)
                && !crate::hub_chat::assistant::answers_here(&shared.config, &shared.serve, &cmd))
            || crate::hub_chat::fanout::reach_of(word, rest).is_some();
    }
    // #447 part 3: chat with the assistant goes to the worker that runs it.
    if commands::goes_to_assistant(&shared.config, &shared.serve, text)
        && !crate::hub_chat::assistant::answers_here(&shared.config, &shared.serve, text)
    {
        return true;
    }
    let chat = update_chat_id(update).unwrap_or(0);
    update
        .pointer("/message/reply_to_message/message_id")
        .and_then(|v| v.as_i64())
        .is_some_and(|mid| commands::remote_task_message(&shared.db, chat, mid).is_some())
}

/// Run an update a worker answers (#447), then answer its button tap with
/// the worker's toast and send what the worker said.
fn run_worker_update(shared: Arc<Shared>, update: Value) {
    let cfg = telegram_cfg_for_update(&shared.config, &update);
    let outs = handle_update(&shared, &update).unwrap_or_default();
    #[cfg(test)]
    if let Some(id) = update.get("update_id").and_then(|n| n.as_i64()) {
        if let Some(tx) = slow_capture()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            let _ = tx.send(outs);
            if let Some(chat) = update_chat_id(&update) {
                disarm_typing(chat);
            }
            return;
        }
    }
    if let Some(token) = bot_token(&cfg) {
        if let Some(id) = update
            .pointer("/callback_query/id")
            .and_then(|v| v.as_str())
        {
            let toast = outs.iter().find_map(|o| o.callback_toast.as_deref());
            answer_callback(&cfg, &token, id, toast);
        }
    }
    // A "thinking" message keeps "typing" on until the answer replaces it
    // (`finish_interim` stops it then).
    let thinking = outs.iter().any(|o| o.text.starts_with(INTERIM_PREFIX));
    for o in outs {
        send_outgoing(&shared.config, &shared.db, &cfg, o);
    }
    if let Some(chat) = update_chat_id(&update).filter(|_| !thinking) {
        disarm_typing(chat);
    }
}

/// A `y:<id>` tap on a `/hub reassign` or `/hub reset` card, or a drain the
/// assistant proposed (#549): may be sent to the hub over HTTP.
fn confirm_is_hub(update: &Value) -> bool {
    confirm_tap_matches(update, |a| {
        matches!(
            a,
            Action::Hub(
                hub_cmds::HubAction::Reassign { .. }
                    | hub_cmds::HubAction::Reset { .. }
                    | hub_cmds::HubAction::DrainNow { .. }
            )
        )
    })
}

/// A `y:<id>` tap whose pending action pushes a branch and calls `gh`, or
/// pulls and pushes the shared brain (#400 review): run off the poll thread.
fn confirm_is_open_pr(update: &Value) -> bool {
    confirm_tap_matches(update, |a| {
        matches!(
            a,
            Action::OpenPr { .. } | Action::Agent(crate::tgagent::AgentAction::BrainNote { .. }, _)
        )
    })
}

fn confirm_tap_matches(update: &Value, f: impl Fn(&Action) -> bool) -> bool {
    let Some(data) = update
        .pointer("/callback_query/data")
        .and_then(|v| v.as_str())
    else {
        return false;
    };
    let Some(id) = data.strip_prefix("y:").and_then(|n| n.parse::<u64>().ok()) else {
        return false;
    };
    let Some(chat) = update
        .pointer("/callback_query/message/chat/id")
        .and_then(|v| v.as_i64())
    else {
        return false;
    };
    confirm::pending()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .is_some_and(|p| p.chat_id == chat && f(&p.action))
}

pub(super) fn update_chat_id(update: &Value) -> Option<i64> {
    update
        .pointer("/callback_query/message/chat/id")
        .and_then(|v| v.as_i64())
        .or_else(|| update.pointer("/message/chat/id").and_then(|v| v.as_i64()))
}

fn spawn_off_poll(work: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(work);
        }
        Err(_) => {
            std::thread::spawn(work);
        }
    }
}

#[cfg(test)]
fn slow_gates() -> &'static Mutex<HashMap<i64, Arc<std::sync::Barrier>>> {
    static GATES: OnceLock<Mutex<HashMap<i64, Arc<std::sync::Barrier>>>> = OnceLock::new();
    GATES.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn slow_capture() -> &'static Mutex<HashMap<i64, std::sync::mpsc::Sender<Vec<Outgoing>>>> {
    static CAP: OnceLock<Mutex<HashMap<i64, std::sync::mpsc::Sender<Vec<Outgoing>>>>> =
        OnceLock::new();
    CAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
pub(super) fn hold_slow_update(update_id: i64, barrier: Arc<std::sync::Barrier>) {
    slow_gates()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(update_id, barrier);
}

#[cfg(test)]
pub(super) fn capture_slow_update(update_id: i64, tx: std::sync::mpsc::Sender<Vec<Outgoing>>) {
    slow_capture()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(update_id, tx);
}

fn run_slow_update(shared: Arc<Shared>, update: Value) {
    #[cfg(test)]
    let update_id = update.get("update_id").and_then(|n| n.as_i64());
    #[cfg(test)]
    if let Some(id) = update_id {
        if let Some(barrier) = slow_gates()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            barrier.wait();
        }
    }
    let cfg = shared.config.read().telegram.clone();
    let outs = handle_update(&shared, &update).unwrap_or_default();
    #[cfg(test)]
    if let Some(id) = update_id {
        if let Some(tx) = slow_capture()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            let _ = tx.send(outs);
            if let Some(chat) = update_chat_id(&update) {
                disarm_typing(chat);
            }
            return;
        }
    }
    for o in outs {
        send_outgoing(&shared.config, &shared.db, &cfg, o);
    }
    if let Some(chat) = update_chat_id(&update) {
        disarm_typing(chat);
    }
}

/// Handle one polled update. Slow commands return immediately after arming
/// typing; the result is sent from a blocking task.
/// The `[telegram]` settings an update is answered with: the shared ones,
/// or, for a chat of a roster bot with its own token (#673), that bot's (its
/// token answers the button taps and sends the replies).
pub(super) fn telegram_cfg_for_update(config: &ConfigHandle, update: &Value) -> TelegramConfig {
    let cfg = config.read();
    match update_chat_id(update).and_then(|c| cfg.own_token_bot_for_chat(c)) {
        Some(bot) => cfg.for_bot(Some(bot)).telegram,
        None => cfg.telegram.clone(),
    }
}

pub(super) fn dispatch_polled_update(shared: &Arc<Shared>, update: &Value) -> bool {
    let cfg = telegram_cfg_for_update(&shared.config, update);
    let allowed = update_allowed(&cfg, update);
    if allowed && update_goes_to_worker(shared, update) {
        // #540: when the update reached this bot, and how old Telegram says
        // the message is (whole seconds).
        let age_s = update
            .pointer("/message/date")
            .and_then(|v| v.as_i64())
            .map(|d| (Timestamp::now().as_second() - d).max(0));
        tracing::info!(
            update_id = update
                .get("update_id")
                .and_then(|v| v.as_i64())
                .unwrap_or(0),
            age_s = age_s.unwrap_or(-1),
            "telegram: update received for a worker"
        );
        // #447: the hub's bot hands it to a worker over HTTP; the poll
        // thread does not wait for that.
        if let Some(chat) = update_chat_id(update) {
            arm_typing(chat);
        }
        let shared2 = Arc::clone(shared);
        let update = update.clone();
        spawn_off_poll(move || run_worker_update(shared2, update));
        return true;
    }
    if allowed && update_is_slow(update) {
        if let Some(token) = bot_token(&cfg) {
            if let Some(chat) = update_chat_id(update) {
                if served_chats(&cfg).contains(&chat) {
                    arm_typing(chat);
                    let _ = send_chat_action(&cfg, &token, chat, "typing");
                    mark_typing_sent(chat, Instant::now());
                }
            }
            if let Some(id) = update
                .pointer("/callback_query/id")
                .and_then(|v| v.as_str())
            {
                let toast = if confirm_is_open_pr(update) {
                    "Opening PR"
                } else if confirm_is_hub(update) {
                    "Sending"
                } else if update
                    .pointer("/callback_query/data")
                    .and_then(|v| v.as_str())
                    == Some("ho:refresh")
                {
                    "Refreshing"
                } else {
                    "Running doctor"
                };
                answer_callback(&cfg, &token, id, Some(toast));
            }
        } else if let Some(chat) = update_chat_id(update) {
            arm_typing(chat);
        }
        let shared2 = Arc::clone(shared);
        let update = update.clone();
        spawn_off_poll(move || run_slow_update(shared2, update));
        return true;
    }
    if let Ok(outs) = handle_update(shared, update) {
        if allowed {
            if let Some(token) = bot_token(&cfg) {
                if let Some(id) = update
                    .pointer("/callback_query/id")
                    .and_then(|v| v.as_str())
                {
                    let toast = outs.iter().find_map(|o| o.callback_toast.as_deref());
                    answer_callback(&cfg, &token, id, toast);
                }
            }
        }
        for o in outs {
            send_outgoing(&shared.config, &shared.db, &cfg, o);
        }
    }
    false
}

pub(super) fn poll_once(shared: &Arc<Shared>) -> PollOutcome {
    let cfg = shared.config.read().telegram.clone();
    let Some(token) = bot_token(&cfg) else {
        return PollOutcome::Ok;
    };
    poll_token_once(shared, &cfg, &token, crate::config::DEFAULT_BOT)
}

/// One `getUpdates` long poll on `token`. `poller` is the roster bot that
/// owns the token (#673), [`crate::config::DEFAULT_BOT`] for the shared
/// token. An update from a chat another poller owns is skipped (its offset
/// still moves), so a chat is always answered by exactly one bot.
pub(super) fn poll_token_once(
    shared: &Arc<Shared>,
    cfg: &TelegramConfig,
    token: &str,
    poller: &str,
) -> PollOutcome {
    let offset_key = roster::offset_key(poller);
    let shared_token = poller == crate::config::DEFAULT_BOT;
    let mut offset = shared
        .db
        .meta_get(&offset_key)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let url = format!(
        "{}/bot{}/getUpdates?timeout={}&offset={}",
        api_base(cfg),
        token,
        LONG_POLL_SECS,
        offset
    );
    let agent = crate::util::ureq_agent(poll_http_timeout());
    let full_cfg = shared.config.snapshot();
    let resp = match agent.get(&url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let body_val = crate::util::read_json::<Value>(r).ok();
            let retry_after = (code == 429)
                .then(|| {
                    body_val.as_ref().and_then(|v| {
                        v.pointer("/parameters/retry_after")
                            .and_then(|n| n.as_u64())
                    })
                })
                .flatten();
            let desc = body_val
                .as_ref()
                .and_then(|v| v.get("description").and_then(|d| d.as_str()))
                .unwrap_or("http error");
            let msg = redact(&format!("getUpdates status {code}: {desc}"), token);
            if shared_token {
                crate::telegram_health::observe_poll(&full_cfg, &shared.config.path, Some(&msg));
            }
            if code == 409 {
                say_conflict(&msg);
                return PollOutcome::Backoff(Some(CONFLICT_BACKOFF_SECS));
            }
            return PollOutcome::Backoff(retry_after);
        }
        Err(e) => {
            let msg = redact(&e.to_string(), token);
            if shared_token {
                crate::telegram_health::observe_poll(&full_cfg, &shared.config.path, Some(&msg));
            } else {
                tracing::debug!(bot = poller, "telegram roster poll failed: {msg}");
            }
            return PollOutcome::Backoff(None);
        }
    };
    if shared_token {
        crate::telegram_health::observe_poll(&full_cfg, &shared.config.path, None);
    }
    let v: Value = match crate::util::read_json(resp) {
        Ok(v) => v,
        Err(_) => return PollOutcome::Backoff(None),
    };
    if v.get("ok") != Some(&Value::Bool(true)) {
        let retry_after = v
            .pointer("/parameters/retry_after")
            .and_then(|n| n.as_u64());
        return PollOutcome::Backoff(retry_after);
    }
    let Some(arr) = v.get("result").and_then(|r| r.as_array()) else {
        return PollOutcome::Backoff(None);
    };
    for upd in arr {
        // #673: one bot per chat. A chat of a bot with its own token is
        // answered only through that token; every other chat only through
        // the shared one. With no roster every chat belongs here.
        let owner = update_chat_id(upd).map(|c| full_cfg.telegram_poller_for_chat(c));
        if owner.is_none_or(|o| o == poller) {
            dispatch_polled_update(shared, upd);
        } else {
            tracing::debug!(
                poller,
                owner = owner.unwrap_or_default(),
                "telegram: update from a chat another bot answers; skipped"
            );
        }
        if let Some(id) = upd.get("update_id").and_then(|n| n.as_i64()) {
            let next = id + 1;
            if next > offset {
                offset = next;
                shared
                    .db
                    .meta_set(&offset_key, &offset.to_string())
                    .or_log("db.meta_set");
            }
        }
    }
    PollOutcome::Ok
}

pub(super) fn answer_callback(cfg: &TelegramConfig, token: &str, id: &str, toast: Option<&str>) {
    let url = format!("{}/bot{}/answerCallbackQuery", api_base(cfg), token);
    let mut body = json!({"callback_query_id": id});
    if let Some(t) = toast.map(str::trim).filter(|t| !t.is_empty()) {
        let short: String = t.chars().take(180).collect();
        body["text"] = json!(redact(&short, token));
    }
    let _ = crate::util::ureq_agent(Duration::from_secs(10))
        .post(&url)
        .send_json(body);
}

/// `setMyCommands` payload (the `/` menu): every command in
/// [`command_table::TABLE`], the agent and items ones only while on.
pub fn bot_commands_payload(shown: command_table::Shown) -> Value {
    json!({"commands": command_table::menu(shown)
        .into_iter()
        .map(|(c, d)| json!({"command": c, "description": d}))
        .collect::<Vec<_>>()})
}

pub(super) fn agent_commands_payload(cfg: &TelegramConfig) -> Value {
    bot_commands_payload(command_table::Shown::of(cfg))
}

pub(super) static COMMANDS_SET: OnceLock<()> = OnceLock::new();

pub(super) fn register_commands_once(cfg: &TelegramConfig) {
    if COMMANDS_SET.get().is_some() {
        return;
    }
    let Some(token) = bot_token(cfg) else {
        return;
    };
    if set_commands(cfg, &token) {
        let _ = COMMANDS_SET.set(());
    }
}

/// `setMyCommands` on `token` (the `/` menu). True when Telegram took it.
pub(super) fn set_commands(cfg: &TelegramConfig, token: &str) -> bool {
    let url = format!("{}/bot{}/setMyCommands", api_base(cfg), token);
    let payload = agent_commands_payload(cfg);
    match crate::util::ureq_agent(Duration::from_secs(10))
        .post(&url)
        .send_json(payload)
    {
        Ok(_) => {
            tracing::info!("telegram: registered bot commands");
            true
        }
        Err(e) => {
            tracing::debug!("telegram setMyCommands: {}", redact(&e.to_string(), token));
            false
        }
    }
}

/// `atr doctor` warn/FAIL lines only (for /doctor and the "Run doctor" button).
pub fn doctor_problems_text(report: &crate::doctor::Report) -> String {
    let bad: Vec<&crate::doctor::Check> = report
        .checks
        .iter()
        .filter(|c| c.status != crate::doctor::Status::Ok)
        .collect();
    if bad.is_empty() {
        return format!("doctor: all {} checks ok", report.checks.len());
    }
    let mut out = format!("doctor: {} problem(s)\n", bad.len());
    for c in bad {
        let tag = if c.status == crate::doctor::Status::Fail {
            "FAIL"
        } else {
            "warn"
        };
        out.push_str(&format!("\n{tag} {} — {}", c.name, c.detail));
        if let Some(h) = &c.hint {
            out.push_str(&format!("\n  fix: {h}"));
        }
    }
    out
}

pub(super) fn run_doctor_text(config: &ConfigHandle, serve: &ServeState) -> String {
    let cfg = config.snapshot();
    let path = config.path.clone();
    let listen = crate::doctor::ListenCheck::held_if(serve.http_bound.load(Ordering::Relaxed));
    let fut = async move { crate::doctor::run_with_listen(&cfg, &path, false, None, listen).await };
    let report = match tokio::runtime::Handle::try_current() {
        Ok(h) => std::thread::scope(|s| s.spawn(|| h.block_on(fut)).join()),
        Err(_) => match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => Ok(rt.block_on(fut)),
            Err(e) => return format!("doctor failed: {e}"),
        },
    };
    match report {
        Ok(r) => doctor_problems_text(&r),
        Err(_) => "doctor failed".into(),
    }
}

pub(super) fn tokens_text(config: &ConfigHandle) -> String {
    match crate::gh_token_cli::list(&config.path) {
        Ok(t) => format!("GitHub tokens (values never shown)\n\n{t}"),
        Err(e) => format!("tokens: {e:#}"),
    }
}

//! `ATR: /ask`, `/handoff` and `/reply` (#673, part 4): one roster bot
//! writes to another, and the mailbox delivers it as a normal turn in the
//! recipient's chat, so with that bot's persona, memory, items, budget,
//! escalation rules and provider. See [`crate::bot_mail`].
//!
//! - **Sending** happens only from an assistant turn of a roster bot, never
//!   for the default assistant, and with owners listed only from an owner's
//!   chat to an owner's chat, so a guest cannot reach another bot's memory or
//!   rules through a colleague of it.
//! - **Loop guard**: what a turn sends while it handles a bot message (also
//!   after `/diag` rounds of that turn) stays in that message's thread.
//! - **Delivery** waits until the recipient's chat has no turn queued or
//!   running and its bot is under its daily budget; the notify tick tries
//!   again. A message is taken before its turn is queued, so it comes once;
//!   one whose process died in between is settled by the tick.

use super::*;
use crate::bot_mail::{self, BotMessage, Kind};
use crate::db::{BotSend, NewBotMessage};
use crate::util::ResultLogExt;

/// A message still being sent after this long was left by a dead process.
const SENDING_MAX: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);

/// Held from the check that a recipient is free and under its budget until its
/// turn is queued, so two messages never both see it free. All bots run in
/// this one process.
static DELIVERY: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The `ATR:` lines a roster bot may write to another with.
pub(super) fn extra_commands(text: &str) -> Vec<String> {
    super::items_cmds::atr_lines(text, &["/ask", "/handoff", "/reply"])
}

fn reply(chat: i64, text: impl Into<String>) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: text.into(),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

/// One parsed line.
struct Line<'a> {
    kind: Kind,
    /// The bot's name; empty for `/reply`, which goes to the asker.
    to: String,
    /// `/reply`: the message it answers.
    answers: Option<i64>,
    text: &'a str,
}

fn parse(cmd: &str) -> std::result::Result<Line<'_>, String> {
    let (name, rest) = cmd
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((cmd.trim(), ""));
    let (first, text) = rest
        .trim()
        .split_once(char::is_whitespace)
        .map(|(a, b)| (a, b.trim()))
        .unwrap_or((rest.trim(), ""));
    let (kind, usage) = match name {
        "/ask" => (Kind::Question, "usage: /ask <bot> <question>"),
        "/handoff" => (
            Kind::Handoff,
            "usage: /handoff <bot> <title> | <what is needed>",
        ),
        _ => (Kind::Reply, "usage: /reply <message number> <text>"),
    };
    if first.is_empty() || text.is_empty() {
        return Err(usage.into());
    }
    let answers = match kind {
        Kind::Reply => Some(
            first
                .trim_start_matches('#')
                .parse()
                .map_err(|_| usage.to_string())?,
        ),
        _ => None,
    };
    Ok(Line {
        kind,
        to: if answers.is_some() {
            String::new()
        } else {
            first
                .trim_start_matches('@')
                .trim_end_matches([':', ','])
                .to_ascii_lowercase()
        },
        answers,
        text,
    })
}

/// The bot message the turn of `run_id` handles, if any: one it took itself,
/// or, for a turn no person wrote to (the output of its `/diag`, a restart),
/// the one of the turn before it. Of several, the one deepest in its thread.
fn handled_by(db: &Db, key: &str, run_id: i64) -> Option<BotMessage> {
    let runs = db.list_runs(Some(key)).unwrap_or_default();
    for r in runs.iter().rev().skip_while(|r| r.id != run_id) {
        let msgs = db.messages_for_run(r.id).unwrap_or_default();
        let found = msgs
            .iter()
            .filter(|m| m.source == bot_mail::SOURCE)
            .filter_map(|m| bot_mail::message_of_body(&m.body))
            .filter_map(|id| db.bot_message_get(id).ok().flatten())
            .max_by_key(|m| m.hop);
        if found.is_some() {
            return found;
        }
        // Someone wrote here: a turn of its own.
        if msgs.iter().any(|m| {
            matches!(m.source.as_str(), "telegram" | "slack")
                || m.source == super::watch::WATCH_SOURCE
                || m.source == super::suggestions::SOURCE
        }) {
            return None;
        }
    }
    None
}

/// Where a session key's front end is reached.
fn target_of(session: &str) -> Option<super::watch::Target> {
    super::watch::Target::decode(&super::item_origin_of_session(session)?)
}

/// The chat session `bot` reads a message in: `preferred` (where it wrote
/// from) while that chat is still its own, else its first Telegram chat, else
/// its first Slack entry. It must be deliverable from here and, with owners
/// listed, an owner's.
fn session_for(
    shared: &Shared,
    cfg: &Config,
    bot: &str,
    preferred: Option<&str>,
) -> Option<String> {
    let entry = cfg.bot(bot)?;
    preferred
        .map(str::to_string)
        .into_iter()
        .chain(
            entry
                .telegram_chats
                .iter()
                .map(|c| super::watch::Target::Telegram(*c).assistant_key_pub()),
        )
        .chain(
            entry
                .slack_channels
                .iter()
                .filter_map(|c| super::watch::Target::decode(&format!("sl:{c}")))
                .map(|t| t.assistant_key_pub()),
        )
        .find(|key| {
            cfg.bot_name_for_key(key) == bot
                && target_of(key).is_some_and(|t| super::items_cmds::deliverable(shared, cfg, &t))
                && super::items_cmds::session_is_owners(shared, cfg, key)
        })
}

/// The bot-to-bot lines of one answer, in order. `ran_as` is the bot the run
/// ran as: the sender. Returns what the sender's chat is told.
pub(super) fn handle_turn(
    shared: &Shared,
    chat: i64,
    session: &str,
    run_id: i64,
    cmds: &[String],
    ran_as: &str,
) -> Vec<Outgoing> {
    if cmds.is_empty() {
        return Vec::new();
    }
    let cfg = shared.config.snapshot();
    let no = |why: String| vec![reply(chat, format!("✉️ Not sent: {why}"))];
    if !cfg.bot_messages_on() {
        return no("messages between assistants are off".into());
    }
    if cfg.bot(ran_as).is_none() {
        return no("only an assistant of the roster can message another one".into());
    }
    if !super::items_cmds::session_is_owners(shared, &cfg, session) {
        return no("only from an owner's chat ([[telegram.agent.owner]])".into());
    }
    let handling = handled_by(&shared.db, session, run_id);
    let mut outs = Vec::new();
    for (i, cmd) in cmds.iter().enumerate() {
        if i == bot_mail::MAX_PER_TURN {
            outs.extend(no(format!(
                "{} more; one answer sends at most {} messages",
                cmds.len() - i,
                bot_mail::MAX_PER_TURN
            )));
            break;
        }
        let from = Sender {
            bot: ran_as,
            session,
            handling: handling.as_ref(),
        };
        outs.push(reply(
            chat,
            match send(shared, &cfg, &from, cmd) {
                Ok(text) => text,
                Err(e) => format!("✉️ Not sent: {e:#}"),
            },
        ));
    }
    outs
}

/// Who sends, from which chat, and the bot message its turn handles.
struct Sender<'a> {
    bot: &'a str,
    session: &'a str,
    handling: Option<&'a BotMessage>,
}

fn send(shared: &Shared, cfg: &Config, from: &Sender<'_>, cmd: &str) -> Result<String> {
    let cmd = strip_bot_mention(cmd);
    let line = parse(&cmd).map_err(anyhow::Error::msg)?;
    // What it follows: the message a `/reply` names (one written to this
    // bot), else the message this turn handles.
    let follows = match line.answers {
        Some(id) => Some(
            shared
                .db
                .bot_message_get(id)?
                .filter(|m| m.to == from.bot)
                .ok_or_else(|| anyhow::anyhow!("no message #{id} to {}", from.bot))?,
        ),
        None => from.handling.cloned(),
    };
    // A turn that handles a bot message sends only in that thread, whatever
    // number it names, so its limits hold.
    if let (Some(h), Some(m)) = (from.handling, &follows) {
        if m.thread != h.thread {
            anyhow::bail!(
                "message #{} is of thread #{}; this turn handles thread #{}",
                m.id,
                m.thread,
                h.thread
            );
        }
    }
    let to = match (line.answers, &follows) {
        (Some(_), Some(m)) => m.from.clone(),
        _ => line.to.clone(),
    };
    if to == from.bot {
        anyhow::bail!("{to} cannot message itself");
    }
    if cfg.bot(&to).is_none() {
        let others: Vec<&str> = cfg
            .telegram
            .bots
            .iter()
            .map(|b| b.name.as_str())
            .filter(|n| *n != from.bot)
            .collect();
        anyhow::bail!(
            "no assistant {to:?} in the roster (there are: {})",
            others.join(", ")
        );
    }
    let back = follows
        .as_ref()
        .filter(|m| m.from == to)
        .map(|m| m.from_session.as_str());
    let Some(to_session) = session_for(shared, cfg, &to, back) else {
        anyhow::bail!("{to} has no chat to read it in (with owners listed, an owner's chat)");
    };
    let (title, details) = line
        .text
        .split_once('|')
        .map(|(t, d)| (t.trim(), d.trim()))
        .unwrap_or((line.text, ""));
    let (item, body);
    if line.kind == Kind::Handoff {
        if title.is_empty() {
            anyhow::bail!("usage: /handoff <bot> <title> | <what is needed>");
        }
        body = format!("{title}\n{details}");
        item = crate::items::enabled(cfg)
            .then(|| super::item_origin_of_session(&to_session))
            .flatten();
    } else {
        body = line.text.to_string();
        item = None;
    }
    let limits = &cfg.telegram.bot_messages;
    let sent = shared.db.bot_message_send(
        &NewBotMessage {
            kind: line.kind,
            from: from.bot,
            to: &to,
            body: &body,
            from_session: from.session,
            to_session: &to_session,
            reply_to: follows.as_ref().map(|m| m.id),
            item: item.as_deref().map(|origin| (title, details, origin)),
        },
        limits.max_hops,
        limits.max_messages,
    )?;
    let (m, stopped) = match sent {
        BotSend::Stored { message, stopped } => (*message, stopped),
        BotSend::Stopped { thread, why } => anyhow::bail!("thread #{thread} is stopped ({why})"),
    };
    if let Some(id) = m.item {
        shared
            .db
            .item_comment(
                id,
                "atr",
                &format!("handed over by {} (message #{})", m.from, m.id),
            )
            .or_log("db.item_comment");
    }
    tracing::info!(message = m.id, thread = m.thread, from = %m.from, to = %m.to, kind = m.kind.as_str(), "bot message");
    let mut shown = format!("✉️ {}\n{}", m.label(), m.body);
    if let Some(why) = stopped {
        let stop = format!(
            "🛑 Thread #{} between assistants reached [telegram.bot_messages] {why} and is stopped after message #{}. \
Write to either assistant to go on; that starts a new thread.",
            m.thread, m.id
        );
        tell_the_others(shared, cfg, &m, &stop);
        shown = format!("{stop}\n\n{shown}");
    }
    // The recipient's chat sees it now, also when its turn comes later.
    super::send_as_bot(shared, cfg, &m.to, &m.to_session, shown.clone());
    Ok(match deliver(shared, cfg, &m) {
        Ok(None) => shown,
        Ok(Some(why)) => format!("{shown}\n({} reads it later: {why})", m.to),
        Err(e) => format!("{shown}\n(not delivered: {e:#})"),
    })
}

/// Tell the bots of a stopped thread that are in neither chat of its last
/// message `m` (those two get the line with the message itself).
fn tell_the_others(shared: &Shared, cfg: &Config, m: &BotMessage, text: &str) {
    let msgs = shared.db.bot_thread_messages(m.thread).unwrap_or_default();
    let mut told = vec![m.from.as_str(), m.to.as_str()];
    // Newest first: the chat each bot used last. Every bot of a thread but
    // the first message's sender got into it as a recipient.
    let places = msgs.iter().rev().flat_map(|m| {
        [
            (m.from.as_str(), m.from_session.as_str()),
            (m.to.as_str(), m.to_session.as_str()),
        ]
    });
    for (bot, session) in places {
        if told.contains(&bot) {
            continue;
        }
        told.push(bot);
        if let Some(s) = session_for(shared, cfg, bot, Some(session)) {
            super::send_as_bot(shared, cfg, bot, &s, text.to_string());
        }
    }
}

/// The provider and model settings of a turn nobody typed in chat session
/// `key`, as for a typed one without `@provider`: the chat's own `/assistant`
/// and `/model` choice, else none, so a one-off `@provider` of an earlier
/// message is gone and the bot's own provider comes first.
fn turn_opts(shared: &Shared, cfg: &Config, key: &str) -> crate::app::SubmitOpts {
    let read = |chat: i64| {
        let hint = super::assistant::chat_assistant_provider(&shared.db, chat);
        let model = cfg
            .telegram
            .model_commands
            .then(|| super::model_cmd::chat_model(&shared.db, chat))
            .flatten();
        (hint, model)
    };
    let (source, (hint, model)) = match crate::slack::channel_from_assistant_key(key) {
        Some(channel) => {
            let chat = crate::slack::slack_chat_id(&channel);
            let transport = Transport::Slack {
                channel,
                thread: crate::slack::thread_from_assistant_key(key),
                user: String::new(),
            };
            ("slack", with_transport(transport, || read(chat)))
        }
        None => (
            "telegram",
            read(chat_from_assistant_key(key).unwrap_or_default()),
        ),
    };
    crate::app::SubmitOpts {
        source_kind: Some(source.into()),
        clear_provider_hint: hint.is_none(),
        provider_hint: hint,
        soft_model: Some(model.unwrap_or_default()),
        ..Default::default()
    }
}

/// Queue the recipient's turn for `m`. `Ok(Some(why))` = not yet; the tick
/// tries again. `Ok(None)` = queued, by this call or by another one before
/// it. An error is final: the message is marked failed, so the tick never
/// repeats it, and the recipient's chat, which has seen it, is told.
pub(super) fn deliver(shared: &Shared, cfg: &Config, m: &BotMessage) -> Result<Option<String>> {
    let _one = DELIVERY.lock().unwrap_or_else(|e| e.into_inner());
    // The caller may have read it before another delivery took it.
    if shared
        .db
        .bot_message_get(m.id)?
        .is_none_or(|m| m.state != bot_mail::State::Queued)
    {
        return Ok(None);
    }
    let done = try_deliver(shared, cfg, m);
    if let Err(e) = &done {
        match shared.db.bot_message_settle(m.id, false) {
            Ok(true) => {}
            // Its turn is queued all the same.
            Ok(false) => return Ok(None),
            Err(e) => tracing::warn!(message = m.id, "db.bot_message_settle: {e:#}"),
        }
        if let Some(s) = session_for(shared, cfg, &m.to, Some(&m.to_session)) {
            let text = format!("✉️ {}\nnot delivered: {e:#}", m.label());
            super::send_as_bot(shared, cfg, &m.to, &s, text);
        }
        if let Some(id) = m.item {
            shared
                .db
                .item_comment(id, "atr", &format!("message #{} was not delivered", m.id))
                .or_log("db.item_comment");
        }
    }
    done
}

fn try_deliver(shared: &Shared, cfg: &Config, m: &BotMessage) -> Result<Option<String>> {
    let later = |why: &str| Ok(Some(why.to_string()));
    let Some(key) = session_for(shared, cfg, &m.to, Some(&m.to_session)) else {
        return later("it has no chat to read it in");
    };
    let slack = crate::slack::channel_from_assistant_key(&key).is_some();
    let t = &cfg.telegram;
    if !t.assistant.enabled && !(slack && t.agent.enabled) {
        return later("the assistant is off");
    }
    if !super::watch::session_is_free(&shared.db, &shared.run, &key) {
        return later("it is busy");
    }
    // #675: its own daily budget, as for a typed message.
    if let Some(why) = super::budget::refusal_for_key(shared, &key, super::budget::Gate::Turn) {
        return Ok(Some(why));
    }
    // A turn that waits in another chat of the bot is not in that count yet.
    if cfg.bot(&m.to).is_some_and(|b| !b.budget.is_unlimited())
        && shared.db.bot_turn_waits(&m.to)?
    {
        return later("it is busy");
    }
    let bot_cfg = cfg.for_key(&key);
    let repo = super::assistant::ensure_assistant_repo(&bot_cfg)?;
    if !super::assistant::reconcile_bot(&shared.db, &bot_cfg, &key)? {
        return later("it is busy");
    }
    if !shared.db.bot_message_claim(m.id, &key)? {
        return Ok(None);
    }
    let parent = match m.reply_to {
        Some(id) => shared.db.bot_message_get(id)?,
        None => None,
    };
    let last = shared
        .db
        .bot_thread_get(m.thread)?
        .is_some_and(|t| t.stopped.is_some());
    shared.submit_with(
        &key,
        &bot_mail::turn_body(m, parent.as_ref(), last),
        bot_mail::SOURCE,
        Some(&repo.display().to_string()),
        None,
        false,
        true,
        turn_opts(shared, cfg, &key),
    )?;
    shared
        .db
        .bot_message_settle(m.id, true)
        .or_log("db.bot_message_settle");
    // The turn is queued; its prepare sets the bot again.
    shared
        .db
        .set_task_bot(&key, &bot_cfg.telegram.active_bot)
        .or_log("db.set_task_bot");
    Ok(None)
}

/// One notify tick: deliver what waited for a free chat or a new day's
/// budget. With fewer than two bots this returns before any read. A message
/// to a bot that is gone from the config waits until it is back.
pub(super) fn on_tick(shared: &Shared) {
    if !shared.config.read().bot_messages_on()
        || !crate::hub_chat::assistant::turns_here(&shared.config, &shared.serve)
    {
        return;
    }
    let before = crate::rfc3339::millis(jiff::Timestamp::now() - SENDING_MAX);
    shared
        .db
        .bot_messages_recover(&before)
        .or_log("db.bot_messages_recover");
    let queued = match shared.db.bot_messages_queued() {
        Ok(q) if q.is_empty() => return,
        Ok(q) => q,
        Err(e) => {
            tracing::warn!("bot messages: cannot read the mailbox: {e:#}");
            return;
        }
    };
    let cfg = shared.config.snapshot();
    for m in queued {
        match deliver(shared, &cfg, &m) {
            Ok(None) => {}
            Ok(Some(why)) => {
                tracing::debug!(message = m.id, to = %m.to, "bot message waits: {why}")
            }
            Err(e) => {
                tracing::warn!(message = m.id, to = %m.to, "bot message not delivered: {e:#}");
                if let Some(s) = session_for(shared, &cfg, &m.from, Some(&m.from_session)) {
                    let text = format!("✉️ {}\nnot delivered: {e:#}", m.label());
                    super::send_as_bot(shared, &cfg, &m.from, &s, text);
                }
            }
        }
    }
}

//! `/items`, `/item`, `/done`, `/needs_you` (#402, part A): the owner's view
//! of the assistant's items, in Telegram and Slack (one command table).
//!
//! With `[telegram.items]` off every command answers that items are off and
//! nothing touches the db. With owners listed (`[[telegram.agent.owner]]`)
//! only an owner may use them; otherwise the chat allow-list decides, as for
//! every other command. Items live in this process's state db, so the bot
//! serves them where it runs (worker or hub service) and nothing is
//! forwarded. With a roster (#673) a chat sees and changes only the items of
//! its own bot; a chat of no bot has those of the default assistant, which
//! are all of them without a roster. Nothing here labels, merges or comments
//! on GitHub, and nothing touches tasks.

use super::*;
use crate::app::ConfigHandle;
use crate::db::Db;
use crate::items::{self, Item, Status};
use crate::util::ResultLogExt;

pub(super) const ITEMS_OFF: &str = "items are off; set [telegram.items] enabled = true";
const OWNER_ONLY: &str = "only an owner ([[telegram.agent.owner]]) can use items";
/// How many items `/items` lists.
const LIST_MAX: usize = 30;
/// How many of the newest comments `/item <n>` shows.
const COMMENTS_SHOWN: usize = 5;
/// At most this many characters of each note shown, so the card stays one
/// message.
const NOTE_SHOWN: usize = 300;
/// Callback prefix of a needs-you quick reply: `iy:<item>:<index>:<check>`
/// (`<index>` is the option's place in the list).
pub(super) const QUICK_REPLY_PREFIX: &str = "iy:";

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

/// Run one items command (`name` from the command table, without the slash).
pub(super) fn handle(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    name: &str,
    args: &[&str],
) -> Outgoing {
    let cfg = config.snapshot();
    if !items::enabled(&cfg) {
        return reply(chat, ITEMS_OFF);
    }
    if super::commands::owner_refusal(&cfg, chat).is_some() {
        return reply(chat, OWNER_ONLY);
    }
    let bot = bot_here(&cfg, chat);
    let scope = Scope {
        bot: &bot,
        origin: None,
        author: "owner",
    };
    run(db, chat, name, args, scope)
}

/// The bot of the chat or Slack thread the current message came from
/// (#673); empty = the default assistant.
pub(super) fn bot_here(cfg: &Config, chat: i64) -> String {
    cfg.bot_name_for_key(&super::watch::Target::here(chat).assistant_key_pub())
}

/// An items command from an `ATR:` line of the assistant's reply in the
/// chat session `session_key`. It sees and changes only the items made in
/// that same chat or thread (their origin) that belong to `ran_as`, the bot
/// the run ran as (#673; the chat may have moved to another bot since), and
/// notes are by `assistant`.
/// With owners listed, it runs only in an owner's own chat: a Telegram chat
/// whose id is an owner's, or a Slack DM whose person is an owner. A Slack
/// channel thread is shared (anyone allowed may speak between a turn and
/// its reply), so with owners listed its replies drive no items.
pub(super) fn handle_for_session(
    shared: &Shared,
    chat: i64,
    session_key: &str,
    cmd: &str,
    ran_as: &str,
) -> Outgoing {
    let cfg = shared.config.snapshot();
    if !items::enabled(&cfg) {
        return reply(chat, ITEMS_OFF);
    }
    if !session_is_owners(shared, &cfg, session_key) {
        return reply(chat, OWNER_ONLY);
    }
    let Some(origin) = super::item_origin_of_session(session_key) else {
        return reply(chat, OWNER_ONLY);
    };
    if ran_as != crate::config::DEFAULT_BOT && cfg.bot(ran_as).is_none() {
        return reply(
            chat,
            format!("the assistant {ran_as:?} is no longer configured; nothing was changed"),
        );
    }
    let text = strip_bot_mention(cmd);
    let mut parts = text.split_whitespace();
    let name = parts
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .replace('-', "_");
    let scope = Scope {
        bot: ran_as,
        origin: Some(&origin),
        author: "assistant",
    };
    run(&shared.db, chat, &name, &parts.collect::<Vec<_>>(), scope)
}

/// With owners listed (and the agent on), whether a chat session belongs to
/// an owner alone. Without owners everyone allowed passes, as for every
/// command.
pub(super) fn session_is_owners(shared: &Shared, cfg: &Config, session_key: &str) -> bool {
    let owners = &cfg.telegram.agent.owners;
    if !cfg.telegram.agent.enabled || owners.is_empty() {
        return true;
    }
    let speaker = shared
        .db
        .meta_get(&crate::tgagent::speaker_key(session_key))
        .ok()
        .flatten()
        .unwrap_or_default();
    if let Some(channel) = crate::slack::channel_from_assistant_key(session_key) {
        // A DM has one person; a channel thread is shared.
        let dm = channel.starts_with('D')
            && crate::slack::thread_from_assistant_key(session_key).is_none();
        let user = speaker.strip_prefix("slack:").unwrap_or("");
        return dm && !user.is_empty() && owners.iter().any(|o| o.slack == user);
    }
    match chat_from_assistant_key(session_key) {
        Some(c) => c != 0 && owners.iter().any(|o| o.telegram == c),
        None => false,
    }
}

/// Which items a command may see and who its notes are by: every item of
/// the chat's bot and the owner for a typed command, that bot's items from
/// one chat and the assistant for an `ATR:` line.
#[derive(Clone, Copy)]
struct Scope<'a> {
    bot: &'a str,
    origin: Option<&'a str>,
    author: &'a str,
}

impl Scope<'_> {
    /// The item, when this scope may see it.
    fn get(&self, db: &Db, id: i64) -> Result<Option<Item>> {
        Ok(db
            .item_get(id)?
            .filter(|it| it.bot == self.bot)
            .filter(|it| self.origin.is_none_or(|o| it.origin == o)))
    }
}

fn run(db: &Db, chat: i64, name: &str, args: &[&str], scope: Scope<'_>) -> Outgoing {
    let out = match name {
        "items" => list(db, chat, args, scope),
        "item" => item(db, chat, args, scope),
        // The owner closes items; never an `ATR:` line.
        "done" if scope.origin.is_none() => done(db, chat, args, scope),
        "needs_you" => needs_you(db, chat, args, scope),
        _ => Ok(reply(chat, "usage: /items [all]")),
    };
    out.unwrap_or_else(|e| {
        tracing::warn!("items command /{name} failed: {e:#}");
        reply(chat, format!("items: {e:#}"))
    })
}

/// `3` or `#3`.
fn item_number(s: &str) -> Option<i64> {
    s.trim_start_matches('#').parse().ok().filter(|n| *n > 0)
}

fn status_mark(s: Status) -> &'static str {
    match s {
        Status::InProgress => "▶",
        Status::Waiting => "⏳",
        Status::NeedsYou => "❓",
        Status::Done => "✅",
        Status::Cancelled => "✖",
    }
}

/// `2026-12-11T17:40:12.345Z` as `2026-12-11 17:40 UTC`.
fn short_time(t: &str) -> String {
    match t.get(..16) {
        Some(head) => format!("{} UTC", head.replace('T', " ")),
        None => t.to_string(),
    }
}

fn line(it: &Item) -> String {
    let mut s = format!(
        "#{} {} {} · {}",
        it.id,
        status_mark(it.status),
        it.status.label(),
        it.title
    );
    if it.status == Status::NeedsYou && !it.question.is_empty() {
        s.push_str(" — ");
        s.push_str(&it.question);
    }
    s
}

fn list(db: &Db, chat: i64, args: &[&str], scope: Scope<'_>) -> Result<Outgoing> {
    let all = match args {
        [] => false,
        ["all"] => true,
        _ => return Ok(reply(chat, "usage: /items [all]")),
    };
    let (rows, counts) = match scope.origin {
        None => (
            db.items_list_of(scope.bot, !all, LIST_MAX)?,
            db.item_counts_of(scope.bot)?,
        ),
        // One chat's open items (an `ATR:` line).
        Some(o) => {
            let rows = db.items_open_from(scope.bot, o, LIST_MAX)?;
            let mut c = items::Counts::default();
            for it in &rows {
                c.add(it.status, 1);
            }
            (rows, c)
        }
    };
    if rows.is_empty() {
        return Ok(reply(
            chat,
            if scope.origin.is_some() {
                "No open items in this chat."
            } else if all {
                "No items yet. /item new <title> adds one."
            } else {
                "No open items. /items all shows closed ones; /item new <title> adds one."
            },
        ));
    }
    let mut text = format!(
        "Items · {} open ({} need you)\n",
        counts.open(),
        counts.needs_you
    );
    for it in &rows {
        text.push_str(&line(it));
        text.push('\n');
    }
    text.push_str("/item <n> · /done <n> · /needs_you <n>");
    if !all {
        text.push_str(" · /items all");
    }
    Ok(reply(chat, text))
}

fn item_usage() -> &'static str {
    "usage: /item <n> · /item <n> note <text> · /item new <title> [| what done means]"
}

fn item(db: &Db, chat: i64, args: &[&str], scope: Scope<'_>) -> Result<Outgoing> {
    match args {
        ["new", rest @ ..] => {
            let text = rest.join(" ");
            let (title, done_means) = match text.split_once('|') {
                Some((t, d)) => (t.trim(), d.trim()),
                None => (text.trim(), ""),
            };
            if title.is_empty() {
                return Ok(reply(chat, item_usage()));
            }
            let origin = super::watch::Target::here(chat).encode();
            let id = db.item_create_for(scope.bot, title, done_means, &origin)?;
            detail(db, chat, id, Some("Added."))
        }
        [n] => match item_number(n) {
            Some(id) if scope.get(db, id)?.is_some() => detail(db, chat, id, None),
            Some(id) => Ok(reply(chat, format!("no item #{id}"))),
            None => Ok(reply(chat, item_usage())),
        },
        [n, "note", rest @ ..] if !rest.is_empty() => {
            let Some(id) = item_number(n) else {
                return Ok(reply(chat, item_usage()));
            };
            if scope.get(db, id)?.is_none() {
                return Ok(reply(chat, format!("no item #{id}")));
            }
            match db.item_comment(id, scope.author, &rest.join(" "))? {
                Some(_) => detail(db, chat, id, Some("Noted.")),
                None => Ok(reply(chat, format!("no item #{id}"))),
            }
        }
        _ => Ok(reply(chat, item_usage())),
    }
}

fn done(db: &Db, chat: i64, args: &[&str], scope: Scope<'_>) -> Result<Outgoing> {
    let Some(id) = args
        .first()
        .and_then(|n| item_number(n))
        .filter(|_| args.len() == 1)
    else {
        return Ok(reply(chat, "usage: /done <n>"));
    };
    let Some(it) = scope.get(db, id)? else {
        return Ok(reply(chat, format!("no item #{id}")));
    };
    if !db.item_set_status(id, Status::Done)? {
        return Ok(reply(chat, format!("no item #{id}")));
    }
    Ok(reply(chat, format!("✅ #{id} done: {}", it.title)))
}

fn needs_you(db: &Db, chat: i64, args: &[&str], scope: Scope<'_>) -> Result<Outgoing> {
    let Some(id) = args.first().and_then(|n| item_number(n)) else {
        return Ok(reply(
            chat,
            "usage: /needs_you <n> [question [| option | option …]]",
        ));
    };
    if scope.get(db, id)?.is_none() {
        return Ok(reply(chat, format!("no item #{id}")));
    }
    let rest = args[1..].join(" ");
    let mut pieces = rest.split('|').map(str::trim);
    let question = pieces.next().unwrap_or("");
    let options: Vec<String> = pieces.map(String::from).collect();
    let found = if question.is_empty() && options.is_empty() {
        db.item_set_status(id, Status::NeedsYou)?
    } else {
        db.item_needs_you(id, question, &options)?
    };
    if !found {
        return Ok(reply(chat, format!("no item #{id}")));
    }
    detail(db, chat, id, None)
}

/// One item: status, what done means, the open question with its quick
/// replies, links and the newest comments.
fn detail(db: &Db, chat: i64, id: i64, head: Option<&str>) -> Result<Outgoing> {
    let Some(it) = db.item_get(id)? else {
        return Ok(reply(chat, format!("no item #{id}")));
    };
    let mut text = String::new();
    if let Some(h) = head {
        text.push_str(h);
        text.push('\n');
    }
    text.push_str(&format!("#{} {}\n", it.id, it.title));
    text.push_str(&format!(
        "{} {} · since {} · changed {}\n",
        status_mark(it.status),
        it.status.label(),
        short_time(&it.created),
        short_time(&it.updated)
    ));
    if !it.done_means.is_empty() {
        text.push_str(&format!("done means: {}\n", it.done_means));
    }
    if it.status == Status::NeedsYou && !it.question.is_empty() {
        text.push_str(&format!("needs you: {}\n", it.question));
    }
    let links = db.item_links(id)?;
    if !links.is_empty() {
        let l: Vec<String> = links
            .iter()
            .map(|l| format!("{} {}", l.kind.as_str(), l.reference))
            .collect();
        text.push_str(&format!("links: {}\n", l.join(" · ")));
    }
    let comments = db.item_comments(id)?;
    if !comments.is_empty() {
        let skip = comments.len().saturating_sub(COMMENTS_SHOWN);
        text.push_str("notes:\n");
        for c in &comments[skip..] {
            text.push_str(&format!(
                "- {} {}: {}\n",
                short_time(&c.at),
                c.author,
                crate::items::clean(&c.body, NOTE_SHOWN)
            ));
        }
    }
    let mut actions = Vec::new();
    if !it.status.is_closed() {
        actions.push(format!("/done {id}"));
    }
    if it.status != Status::NeedsYou {
        actions.push(format!("/needs_you {id}"));
    }
    actions.push(format!("/item {id} note <text>"));
    text.push_str(&actions.join(" · "));
    let mut out = reply(chat, text);
    out.markup = quick_reply_markup(&it);
    Ok(out)
}

/// A short check of the question and its options, so a button from an
/// older question never answers a newer one.
fn question_check(it: &Item) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for b in it
        .question
        .bytes()
        .chain(std::iter::once(0))
        .chain(it.options.join("\u{1f}").bytes())
    {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    format!("{h:08x}")
}

/// One button per quick-reply option while the item needs you.
pub(super) fn quick_reply_markup(it: &Item) -> Option<Value> {
    if it.status != Status::NeedsYou || it.options.is_empty() {
        return None;
    }
    let check = question_check(it);
    let row: Vec<Value> = it
        .options
        .iter()
        .enumerate()
        .map(|(i, o)| {
            json!({
                "text": o,
                "callback_data": format!("{QUICK_REPLY_PREFIX}{}:{i}:{check}", it.id),
            })
        })
        .collect();
    Some(json!({ "inline_keyboard": [row] }))
}

/// An answer of `Done` (any case) closes the item; any other answer puts it
/// back to in progress.
pub(crate) fn answer_status(choice: &str) -> Status {
    if choice.trim().eq_ignore_ascii_case("done") {
        Status::Done
    } else {
        Status::InProgress
    }
}

/// A quick-reply button: the owner's answer is kept as a note and the item
/// goes to [`answer_status`]. A button of a question that was answered
/// or changed since, or of an item of another bot than this chat's (#673),
/// changes nothing.
pub(super) fn quick_reply(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
) -> Outgoing {
    let cfg = config.snapshot();
    let settle = |text: String, toast: &str| Outgoing {
        chat_id: chat,
        text,
        markup: Some(json!({"inline_keyboard": []})),
        edit_message_id: message_id,
        callback_toast: Some(toast.to_string()),
        task_key: None,
        thread_id: None,
    };
    if !items::enabled(&cfg) {
        return reply(chat, ITEMS_OFF);
    }
    if super::commands::owner_refusal(&cfg, chat).is_some() {
        let mut o = reply(chat, OWNER_ONLY);
        o.callback_toast = Some(super::OWNER_ONLY_TOAST.into());
        return o;
    }
    let mut parts = data
        .strip_prefix(QUICK_REPLY_PREFIX)
        .unwrap_or("")
        .split(':');
    let (Some(id), Some(idx), Some(check)) = (
        parts.next().and_then(|s| s.parse::<i64>().ok()),
        parts.next().and_then(|s| s.parse::<usize>().ok()),
        parts.next(),
    ) else {
        return settle("that button is not valid".into(), "Invalid");
    };
    let bot = bot_here(&cfg, chat);
    let mut other_bot = false;
    let answered = (|| -> Result<Option<(Item, String, Status)>> {
        let Some(it) = db.item_get(id)? else {
            return Ok(None);
        };
        if it.bot != bot {
            other_bot = true;
            return Ok(None);
        }
        if it.status != Status::NeedsYou || question_check(&it) != check {
            return Ok(None);
        }
        let Some(choice) = it.options.get(idx).cloned() else {
            return Ok(None);
        };
        let then = answer_status(&choice);
        if !db.item_answer(id, &it.question, &it.options, &choice, then)? {
            return Ok(None);
        }
        Ok(Some((it, choice, then)))
    })();
    match answered {
        Ok(Some((it, choice, then))) => settle(
            format!(
                "#{} {}\nneeds you: {}\nyou answered: {choice} ({})",
                it.id,
                it.title,
                it.question,
                if then == Status::Done {
                    "done"
                } else {
                    "back to in progress"
                }
            ),
            "Answered",
        ),
        // The title stays hidden: the item belongs to another bot (#673).
        Ok(None) if other_bot => settle(
            format!("#{id} belongs to another bot; answer it in that bot's chat"),
            "Other bot",
        ),
        Ok(None) => settle(
            format!("#{id}: that question was already answered or has changed; /item {id}"),
            "Not current",
        ),
        Err(e) => {
            tracing::warn!("items quick reply failed: {e:#}");
            settle(format!("items: {e:#}"), "Failed")
        }
    }
}

/// A new item for a task just started from this chat (by the owner's
/// `/add`, `/code`, `/test`, or a Confirm of the assistant's proposal),
/// linked to the task and owned by this chat's bot (#673). None while items are off, or when it could not be
/// made: the task is queued either way, and an error is only logged.
pub(super) fn item_for_new_task(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    key: &str,
    title: &str,
) -> Option<i64> {
    let bot = {
        let cfg = config.read();
        if !items::enabled(&cfg) {
            return None;
        }
        bot_here(&cfg, chat)
    };
    let origin = super::watch::Target::here(chat).encode();
    let title = if title.trim().is_empty() { key } else { title };
    let made = db.item_create_linked(&bot, title, "", &origin, items::LinkKind::Task, key);
    match made {
        Ok(id) => Some(id),
        Err(e) => {
            tracing::warn!(task = %key, "items: no item for the new task: {e:#}");
            db.meta_set(
                items::LAST_ERROR_KEY,
                &format!(
                    "{} {}",
                    crate::db::now_rfc3339(),
                    items::clean(&format!("{e:#}"), 300)
                ),
            )
            .or_log("db.meta_set");
            None
        }
    }
}

/// The item made for a task that then could not be queued: cancelled with
/// a note, so it does not stay open. Errors are only logged.
pub(super) fn cancel_unqueued_item(db: &Db, item: Option<i64>, key: &str) {
    let Some(id) = item else {
        return;
    };
    let done = db
        .item_set_status(id, Status::Cancelled)
        .and_then(|_| db.item_comment(id, "atr", &format!("task {key} was not queued")));
    if let Err(e) = done {
        tracing::warn!(task = %key, "items: item #{id} not cancelled: {e:#}");
    }
}

/// Where a notice about an item goes: its origin (the chat or thread it was
/// asked for in) while that chat still belongs to the item's bot, which
/// without a roster is always. A chat that has moved to another bot since
/// (#673) must not hear of it, so the notice goes to the bot's own chat
/// ([`home_target`]). None = nowhere: no origin, or a bot that is no longer
/// configured (the item keeps its state).
fn notice_target(
    cfg: &Config,
    it: &Item,
    usable: impl Fn(&super::watch::Target) -> bool,
) -> Option<super::watch::Target> {
    let home = notice_target_of(cfg, &it.origin, &it.bot, usable);
    if home.is_none() && !it.origin.is_empty() {
        tracing::warn!(item = it.id, bot = %it.bot, "items: no chat of the item's bot to tell");
    }
    home
}

/// [`notice_target`] for anything a bot sends unasked to the chat it was
/// asked in (`origin`): an item question, or a reminder or wait (#673).
pub(super) fn notice_target_of(
    cfg: &Config,
    origin: &str,
    bot: &str,
    usable: impl Fn(&super::watch::Target) -> bool,
) -> Option<super::watch::Target> {
    let origin = super::watch::Target::decode(origin)?;
    if cfg.bot_name_for_key(&origin.assistant_key_pub()) == bot {
        return Some(origin);
    }
    home_target(cfg, bot, usable)
}

/// True when chat `to` (`tg:<chat>[/t<topic>]`, `sl:<channel>[/<thread>]`) belongs to
/// `bot` in `cfg` (`""` = the default assistant). The hub checks it before
/// it sends a worker's item question (#673).
pub(crate) fn target_is_bots(cfg: &Config, to: &str, bot: &str) -> bool {
    super::parse_tg_target(to)
        .map(|(chat, _)| super::watch::Target::Telegram(chat))
        .or_else(|| super::watch::Target::decode(to))
        .is_some_and(|t| cfg.bot_name_for_key(&t.assistant_key_pub()) == bot)
}

/// The chat a bot is reached in when no request names one (#673): the first
/// Telegram chat that is its own (for the default assistant, an owner's or
/// allowed chat of no roster bot), else its first Slack entry. Only a chat
/// `usable` says can be delivered to (this process or its hub sends on that
/// front end) counts. With owners listed only an owner's Telegram chat
/// counts, as items are the owner's.
fn home_target(
    cfg: &Config,
    bot: &str,
    usable: impl Fn(&super::watch::Target) -> bool,
) -> Option<super::watch::Target> {
    use super::watch::Target;
    let agent = &cfg.telegram.agent;
    let entry = cfg.bot(bot);
    if entry.is_none() && bot != crate::config::DEFAULT_BOT {
        return None;
    }
    if agent.enabled && !agent.owners.is_empty() {
        return agent
            .owners
            .iter()
            .map(|o| o.telegram)
            .filter(|c| *c != 0)
            .map(Target::Telegram)
            .filter(|t| usable(t))
            .find(|t| cfg.bot_name_for_key(&t.assistant_key_pub()) == bot);
    }
    match entry {
        Some(b) => b
            .telegram_chats
            .first()
            .map(|c| Target::Telegram(*c))
            .filter(|t| usable(t))
            .or_else(|| Target::decode(&format!("sl:{}", b.slack_channels.first()?)))
            .filter(|t| usable(t)),
        None => super::allowed_chats(&cfg.telegram)
            .into_iter()
            .find(|c| cfg.bot_for_telegram_chat(*c).is_none())
            .map(Target::Telegram)
            .filter(|t| usable(t)),
    }
}

/// True when a notice to `t` can be delivered: this process sends on its
/// front end, or its hub sends replies there for it (#447).
pub(super) fn deliverable(shared: &Shared, cfg: &Config, t: &super::watch::Target) -> bool {
    let local = match t {
        super::watch::Target::Telegram(_) => cfg.telegram.enabled,
        super::watch::Target::Slack { .. } => cfg.slack.enabled,
    };
    local || crate::hub_report::hub_sends_replies(cfg, &shared.db, &t.encode())
}

/// Ask the owner about an item in its bot's chat ([`notice_target`]: where
/// the request came from): the item with its quick-reply buttons. A chat of
/// a bot with its own Telegram token is reached with that token. Sent on
/// its own thread, so a slow or broken Telegram/Slack never holds the
/// caller (a task event on the scheduler's path). An item with no origin is
/// not sent anywhere. Routed with the live config, not the caller's copy: a
/// task's config can predate a reload that moved its chat to another bot.
pub(crate) fn ask_owner(shared: &Shared, it: &Item) {
    let cfg = shared.config.snapshot();
    let Some(target) = notice_target(&cfg, it, |t| deliverable(shared, &cfg, t)) else {
        return;
    };
    let mut text = format!("❓ #{} {}\n{}", it.id, it.title, it.question);
    if it.options.is_empty() {
        text.push_str(&format!("\n/item {} · /done {}", it.id, it.id));
    }
    let markup = quick_reply_markup(it);
    // #447 part 3: this worker's chat comes through the hub's bot.
    if crate::hub_report::leave_item_question_to_hub(
        shared,
        &cfg,
        &target.encode(),
        &text,
        markup.as_ref(),
        &it.bot,
    ) {
        return;
    }
    #[cfg(test)]
    {
        let _ = cfg;
        ASKED.with_borrow_mut(|a| a.push((target.encode(), text, markup)));
    }
    #[cfg(not(test))]
    {
        let spawned = std::thread::Builder::new()
            .name("atr-items-ask".into())
            .spawn(move || send(&cfg, &target, text, markup));
        if let Err(e) = spawned {
            tracing::warn!("items: question not sent: {e}");
        }
    }
}

#[cfg(not(test))]
pub(super) fn send(
    cfg: &Config,
    target: &super::watch::Target,
    text: String,
    markup: Option<Value>,
) {
    use super::watch::Target;
    match target {
        Target::Telegram(chat) => {
            if cfg.telegram.enabled {
                send_one(&cfg.telegram, *chat, &text, markup);
            }
        }
        Target::Slack { channel, thread } => {
            if !cfg.slack.enabled {
                return;
            }
            let Some(token) = crate::slack::bot_token(&cfg.slack) else {
                return;
            };
            let o = Outgoing {
                chat_id: crate::slack::slack_chat_id(channel),
                text,
                markup,
                edit_message_id: None,
                callback_toast: None,
                task_key: None,
                thread_id: None,
            };
            let secrets = crate::slack::secrets_for(&cfg.slack);
            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            let mut so = crate::slack::format::outgoing_to_slack(&o, channel, None, &refs);
            so.thread_ts = thread.clone();
            crate::slack::client::send_outgoing(&cfg.slack, &token, &so);
        }
    }
}

#[cfg(test)]
thread_local! {
    /// What [`ask_owner`] would have sent, in a unit test (target, text,
    /// markup). Per thread, so tests running side by side never take each
    /// other's.
    pub(crate) static ASKED: std::cell::RefCell<Vec<(String, String, Option<Value>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// `ATR:` lines for items that the assistant may drive while items are on:
/// `/items`, `/item` and `/needs_you` (never `/done`: the owner closes an
/// item). Read like [`super::parse_atr_commands`], fenced code ignored.
pub(super) fn extra_commands(text: &str) -> Vec<String> {
    atr_lines(text, &["/items", "/item", "/needs_you", "/needs-you"])
}

/// The `ATR:` lines of `text` whose command is one of `names`, once each,
/// in order; fenced code is ignored (as [`super::parse_atr_commands`]).
pub(super) fn atr_lines(text: &str, names: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let Some(rest) = line
            .strip_prefix("ATR:")
            .or_else(|| line.strip_prefix("atr:"))
        else {
            continue;
        };
        let cmd = rest.trim();
        let name = cmd.split_whitespace().next().unwrap_or("");
        if names.contains(&name) && !out.iter().any(|c| c == cmd) {
            out.push(cmd.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_times_read_as_people_write_them() {
        assert_eq!(item_number("3"), Some(3));
        assert_eq!(item_number("#12"), Some(12));
        assert_eq!(item_number("0"), None);
        assert_eq!(item_number("x"), None);
        assert_eq!(
            short_time("2026-12-11T17:40:12.345Z"),
            "2026-12-11 17:40 UTC"
        );
    }

    #[test]
    fn a_changed_question_changes_the_check() {
        let mut it = Item {
            id: 1,
            title: "t".into(),
            done_means: String::new(),
            status: Status::NeedsYou,
            question: "Merge?".into(),
            options: vec!["Yes".into(), "No".into()],
            origin: String::new(),
            created: String::new(),
            updated: String::new(),
            closed_at: None,
            bot: String::new(),
        };
        let a = question_check(&it);
        assert_eq!(a.len(), 8);
        assert_eq!(a, question_check(&it.clone()));
        it.options[1] = "Later".into();
        assert_ne!(a, question_check(&it));
        let m = quick_reply_markup(&it).unwrap();
        let data = m["inline_keyboard"][0][1]["callback_data"]
            .as_str()
            .unwrap();
        assert!(data.starts_with("iy:1:1:") && data.len() <= 64, "{data}");
        it.status = Status::Waiting;
        assert!(quick_reply_markup(&it).is_none());
    }
}

//! `/items`, `/item`, `/done`, `/needs_you` (#402, part A): the owner's view
//! of the assistant's items, in Telegram and Slack (one command table).
//!
//! With `[telegram.items]` off every command answers that items are off and
//! nothing touches the db. With owners listed (`[[telegram.agent.owner]]`)
//! only an owner may use them; otherwise the chat allow-list decides, as for
//! every other command. Items live in this process's state db, so the bot
//! serves them where it runs (worker or hub service) and nothing is
//! forwarded. Nothing here labels, merges or comments on GitHub, and nothing
//! touches tasks.

use super::*;
use crate::items::{self, Item, Status};

pub(super) const ITEMS_OFF: &str = "items are off; set [telegram.items] enabled = true";
const OWNER_ONLY: &str = "only an owner ([[telegram.agent.owner]]) can use items";
/// How many items `/items` lists.
const LIST_MAX: usize = 30;
/// How many of the newest comments `/item <n>` shows.
const COMMENTS_SHOWN: usize = 5;
/// Callback prefix of a needs-you quick reply: `iy:<item>:<option>:<check>`.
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
pub(super) fn handle(shared: &Shared, chat: i64, name: &str, args: &[&str]) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    if !items::enabled(&cfg) {
        return reply(chat, ITEMS_OFF);
    }
    if super::commands::owner_refusal(&cfg, chat).is_some() {
        return reply(chat, OWNER_ONLY);
    }
    let out = match name {
        "items" => list(shared, chat, args),
        "item" => item(shared, chat, args),
        "done" => done(shared, chat, args),
        "needs_you" => needs_you(shared, chat, args),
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

fn list(shared: &Shared, chat: i64, args: &[&str]) -> Result<Outgoing> {
    let all = match args {
        [] => false,
        ["all"] => true,
        _ => return Ok(reply(chat, "usage: /items [all]")),
    };
    let rows = shared.db.items_list(!all, LIST_MAX)?;
    let counts = shared.db.item_counts()?;
    if rows.is_empty() {
        return Ok(reply(
            chat,
            if all {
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

fn item(shared: &Shared, chat: i64, args: &[&str]) -> Result<Outgoing> {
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
            let id = shared.db.item_create(title, done_means, &origin)?;
            detail(shared, chat, id, Some("Added."))
        }
        [n] => match item_number(n) {
            Some(id) => detail(shared, chat, id, None),
            None => Ok(reply(chat, item_usage())),
        },
        [n, "note", rest @ ..] if !rest.is_empty() => {
            let Some(id) = item_number(n) else {
                return Ok(reply(chat, item_usage()));
            };
            match shared.db.item_comment(id, "owner", &rest.join(" "))? {
                Some(_) => detail(shared, chat, id, Some("Noted.")),
                None => Ok(reply(chat, format!("no item #{id}"))),
            }
        }
        _ => Ok(reply(chat, item_usage())),
    }
}

fn done(shared: &Shared, chat: i64, args: &[&str]) -> Result<Outgoing> {
    let Some(id) = args
        .first()
        .and_then(|n| item_number(n))
        .filter(|_| args.len() == 1)
    else {
        return Ok(reply(chat, "usage: /done <n>"));
    };
    if !shared.db.item_set_status(id, Status::Done)? {
        return Ok(reply(chat, format!("no item #{id}")));
    }
    let title = shared
        .db
        .item_get(id)?
        .map(|it| it.title)
        .unwrap_or_default();
    Ok(reply(chat, format!("✅ #{id} done: {title}")))
}

fn needs_you(shared: &Shared, chat: i64, args: &[&str]) -> Result<Outgoing> {
    let Some(id) = args.first().and_then(|n| item_number(n)) else {
        return Ok(reply(
            chat,
            "usage: /needs_you <n> [question [| option | option …]]",
        ));
    };
    let rest = args[1..].join(" ");
    let mut pieces = rest.split('|').map(str::trim);
    let question = pieces.next().unwrap_or("");
    let options: Vec<String> = pieces.map(String::from).collect();
    let found = if question.is_empty() && options.is_empty() {
        shared.db.item_set_status(id, Status::NeedsYou)?
    } else {
        shared.db.item_needs_you(id, question, &options)?
    };
    if !found {
        return Ok(reply(chat, format!("no item #{id}")));
    }
    detail(shared, chat, id, None)
}

/// One item: status, what done means, the open question with its quick
/// replies, links and the newest comments.
fn detail(shared: &Shared, chat: i64, id: i64, head: Option<&str>) -> Result<Outgoing> {
    let Some(it) = shared.db.item_get(id)? else {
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
    let links = shared.db.item_links(id)?;
    if !links.is_empty() {
        let l: Vec<String> = links
            .iter()
            .map(|l| format!("{} {}", l.kind.as_str(), l.reference))
            .collect();
        text.push_str(&format!("links: {}\n", l.join(" · ")));
    }
    let comments = shared.db.item_comments(id)?;
    if !comments.is_empty() {
        let skip = comments.len().saturating_sub(COMMENTS_SHOWN);
        text.push_str("notes:\n");
        for c in &comments[skip..] {
            text.push_str(&format!(
                "- {} {}: {}\n",
                short_time(&c.at),
                c.author,
                c.body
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

/// A quick-reply button: the owner's answer is kept as a comment and the
/// item goes back to in progress. A button of a question that was answered
/// or changed since changes nothing.
pub(super) fn quick_reply(
    shared: &Shared,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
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
    let answered = (|| -> Result<Option<(Item, String)>> {
        let Some(it) = shared.db.item_get(id)? else {
            return Ok(None);
        };
        if it.status != Status::NeedsYou || question_check(&it) != check {
            return Ok(None);
        }
        let Some(choice) = it.options.get(idx).cloned() else {
            return Ok(None);
        };
        shared
            .db
            .item_comment(id, "owner", &format!("answered: {choice}"))?;
        shared.db.item_set_status(id, Status::InProgress)?;
        Ok(Some((it, choice)))
    })();
    match answered {
        Ok(Some((it, choice))) => settle(
            format!(
                "#{} {}\nneeds you: {}\nyou answered: {choice} (back to in progress)",
                it.id, it.title, it.question
            ),
            "Answered",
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

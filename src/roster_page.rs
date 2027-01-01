//! The assistant roster's page in the web dashboard (#673, part 5):
//! `GET /roster` has one card per `[[telegram.bot]]` (its chats, open items,
//! automations and recent tasks) and the list of threads between the bots;
//! `GET /roster/thread/<n>` is one thread on its own.
//!
//! Off by default: with no `[[telegram.bot]]` both answer 404 and the other
//! pages are served byte for byte as before ([`with_link`]).
//!
//! Read-only server-rendered HTML built here, like [`crate::worker_page`]: no
//! form and no JSON route. Without JavaScript `/roster` still renders in full
//! with a manual Refresh link; with JavaScript a small inline script fetches
//! `/roster?fragment=1` every 30 seconds while visible (pausing on
//! `visibilitychange`) instead of reloading the whole page. A thread page
//! never refreshes automatically. `dashboard::roster` decides who may read it,
//! by the same rule as `dashboard.json`. [`cards`] and [`thread`] read the
//! state db and blank secret values, [`render_roster`] and [`render_thread`]
//! only escape and lay out. The layout is one column on a phone, and long
//! words wrap, so nothing scrolls sideways.

use crate::app::Shared;
use crate::bot_mail::{BotMessage, BotThread, State};
use crate::config::{AssistantBot, Config};
use crate::db::Db;
use crate::hub::dash::{clip, http_url, When};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use jiff::Timestamp;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;

/// Rows of a list on a card; the rest is a count.
const ROWS: usize = 8;
/// No limit on a read: "needs you" is sorted first and the rest is counted
/// over every open row.
const ALL: usize = i64::MAX as usize;
/// Threads listed, newest change first.
const THREADS: usize = 30;
/// Longest one-line text (a title, a reminder), in characters.
const LINE_MAX: usize = 200;
/// Seconds between in-place updates of the roster page while the tab is
/// visible. A thread page never updates by itself: it is read from top to
/// bottom.
const REFRESH_SECS: u32 = 30;

/// One line of a list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub text: String,
    /// The smaller line under it.
    pub sub: String,
    /// `ok`, `info`, `warn`, `fail` or empty: how `sub` starts.
    pub level: &'static str,
    /// An `http(s)` link for `text`; empty = none.
    pub url: String,
}

/// One list of a card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    pub rows: Vec<Row>,
    /// Rows that are not listed.
    pub more: usize,
    /// Said instead of rows: why there are none.
    pub note: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Card {
    pub name: String,
    /// `Today: 3 chat turns of 50 · 1200 tokens · 1 task`.
    pub today: String,
    pub sections: Vec<Section>,
}

/// A thread in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
    pub id: i64,
    /// `alpha → beta`: who opened it with whom.
    pub between: String,
    /// First line of its first message.
    pub about: String,
    pub open: bool,
    /// `open` or `stopped: max_hops = 4`.
    pub state: String,
    /// `hop 1 of 4 · 2 of 8 messages`.
    pub limits: String,
    pub changed: String,
}

/// The threads between the bots. `None` on [`Page`] while the bots do not
/// message each other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Threads {
    pub rows: Vec<ThreadRow>,
    pub more: bool,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub as_of: String,
    pub cards: Vec<Card>,
    pub threads: Option<Threads>,
}

/// One message on a thread's own page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: i64,
    pub from: String,
    pub to: String,
    /// `question`, `handoff` or `reply`.
    pub kind: &'static str,
    /// `reply to #1 · hop 1 · item #3`.
    pub refs: String,
    pub state: &'static str,
    pub level: &'static str,
    pub when: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadPage {
    pub as_of: String,
    pub head: ThreadRow,
    pub messages: Vec<Message>,
}

/// What a page is built from.
pub struct Input<'a> {
    pub cfg: &'a Config,
    pub db: &'a Db,
    pub now: Timestamp,
    /// Secret values to blank in every text that comes from the state db.
    pub secrets: &'a [String],
}

impl Input<'_> {
    fn when(&self) -> When<'_> {
        When {
            tz: &self.cfg.display_timezone,
            now: self.now,
        }
    }

    fn ago(&self, t: &str) -> String {
        crate::rfc3339::parse(t)
            .map(|t| self.when().ago(t))
            .unwrap_or_default()
    }

    fn stamp(&self, t: &str) -> String {
        crate::rfc3339::parse(t)
            .map(|t| self.when().stamp(t))
            .unwrap_or_default()
    }

    fn safe(&self, text: &str) -> String {
        crate::dashboard::redact_secret_values(text, self.secrets)
    }

    /// One line, blanked before it is cut (a cut secret would not match).
    fn line(&self, text: &str) -> String {
        clip(&self.safe(text), LINE_MAX)
    }
}

/// A list that could not be read says so; it is never shown as empty.
fn unread(what: &str, e: &anyhow::Error) -> String {
    tracing::warn!("roster page: {what} not read: {e:#}");
    format!("The {what} cannot be read right now; see atr doctor.")
}

fn joined(parts: &[String]) -> String {
    let parts: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .collect();
    parts.join(" · ")
}

/// A bot's rows in `tasks` ([`Db::bot_task_rows`]).
type TaskRows = Vec<(String, String, String)>;

/// The configured chats, each with when it was last active. `sessions` is
/// `None` when they could not be read: then nothing is said of a chat.
fn chats(i: &Input<'_>, bot: &AssistantBot, sessions: Option<&TaskRows>) -> Section {
    let mut s = Section {
        title: "Chats",
        ..Section::default()
    };
    let row = |text: String, mine: &dyn Fn(&str) -> bool| {
        let mut row = Row {
            text,
            ..Row::default()
        };
        let Some(sessions) = sessions else {
            return row;
        };
        let mine: Vec<_> = sessions.iter().filter(|(k, _, _)| mine(k)).collect();
        let is = |want: &str| mine.iter().any(|(_, status, _)| status == want);
        let last = mine.iter().map(|(_, _, t)| t.as_str()).max();
        (row.sub, row.level) = match last {
            _ if is("running") => ("answering now".into(), "info"),
            _ if is("queued") => ("a turn waits to start".into(), "info"),
            Some(t) => (format!("last active {}", i.ago(t)), ""),
            None => ("no messages yet".into(), ""),
        };
        row
    };
    for id in &bot.telegram_chats {
        s.rows.push(row(format!("Telegram {id}"), &|k| {
            crate::telegram::chat_from_assistant_key(k) == Some(*id)
        }));
    }
    for entry in &bot.slack_channels {
        let (channel, thread) = match entry.split_once('/') {
            Some((c, t)) => (c, Some(t)),
            None => (entry.as_str(), None),
        };
        let text = match thread {
            Some(t) => format!("Slack {channel}, thread {t}"),
            None => format!("Slack {channel}"),
        };
        s.rows.push(row(text, &|k| {
            crate::slack::channel_from_assistant_key(k).as_deref() == Some(channel)
                && (thread.is_none()
                    || crate::slack::thread_from_assistant_key(k).as_deref() == thread)
        }));
    }
    if s.rows.is_empty() {
        s.note = "No chat is set for it.".into();
    } else if sessions.is_none() {
        s.note = "When they were last active cannot be read right now; see atr doctor.".into();
    }
    s
}

fn items(i: &Input<'_>, bot: &str) -> Section {
    use crate::items::Status;
    let mut s = Section {
        title: "Open items",
        ..Section::default()
    };
    if !crate::items::enabled(i.cfg) {
        s.note = "Items are off.".into();
        return s;
    }
    let mut open = match i.db.items_list_of(bot, true, ALL) {
        Ok(v) => v,
        Err(e) => {
            s.note = unread("items", &e);
            return s;
        }
    };
    // Needs you first; the list is already newest change first.
    open.sort_by_key(|it| it.status != Status::NeedsYou);
    s.more = open.len().saturating_sub(ROWS);
    for it in open.iter().take(ROWS) {
        let asks = it.status == Status::NeedsYou;
        s.rows.push(Row {
            text: format!("#{} {}", it.id, i.line(&it.title)),
            sub: joined(&[
                it.status.label().to_string(),
                if asks {
                    i.line(&it.question)
                } else {
                    String::new()
                },
                i.ago(&it.updated),
            ]),
            level: if asks { "warn" } else { "" },
            url: String::new(),
        });
    }
    if s.rows.is_empty() {
        s.note = "No open items.".into();
    }
    s
}

fn automations(i: &Input<'_>, bot: &str) -> Section {
    use crate::automations::{pr_short, Kind, Schedule};
    let mut s = Section {
        title: "Automations",
        ..Section::default()
    };
    if !crate::automations::enabled(i.cfg) {
        s.note = "Automations are off.".into();
        return s;
    }
    let rows = match i.db.automations_list_of(bot, false, ALL) {
        Ok(v) => v,
        Err(e) => {
            s.note = unread("automations", &e);
            return s;
        }
    };
    s.more = rows.len().saturating_sub(ROWS);
    for a in rows.iter().take(ROWS) {
        let next = a.next_at.as_deref().map(|t| i.stamp(t)).unwrap_or_default();
        let what = match a.kind {
            Kind::Remind => format!("reminder at {next}"),
            Kind::Every => format!(
                "{}, next {next}",
                Schedule::from_spec(&a.spec)
                    .map(|s| s.words())
                    .unwrap_or_else(|| format!("every {}", a.spec))
            ),
            Kind::WhenTask => format!("waits until task {} ends", a.spec),
            Kind::WhenPr => format!("waits for {}", pr_short(&a.spec)),
        };
        // A wait without words of its own stores what it waits for.
        let own = !a.text.is_empty() && a.text != a.spec;
        let (text, sub) = if own {
            (a.text.as_str(), i.line(&what))
        } else {
            (what.as_str(), String::new())
        };
        s.rows.push(Row {
            text: format!("#{} {}", a.id, i.line(text)),
            sub,
            ..Row::default()
        });
    }
    if s.rows.is_empty() {
        s.note = "No active automations.".into();
    }
    s
}

/// A task's status in plain words, with its level.
fn task_state(status: &str) -> (String, &'static str) {
    match status {
        "waiting" | "done" => ("finished".into(), "ok"),
        "running" => ("running".into(), "info"),
        "held" => ("on hold".into(), "warn"),
        "needs_attention" => ("needs attention".into(), "warn"),
        "failed" => ("failed".into(), "fail"),
        other => (other.replace('_', " "), ""),
    }
}

fn tasks(i: &Input<'_>, rows: anyhow::Result<TaskRows>) -> Section {
    let mut s = Section {
        title: "Recent tasks",
        ..Section::default()
    };
    // The chat sessions are rows too; they are not tasks.
    let read = rows.and_then(|mut rows| {
        rows.retain(|(key, _, _)| !crate::telegram::is_assistant_key(key));
        let more = rows.len().saturating_sub(ROWS);
        let tasks = rows
            .iter()
            .take(ROWS)
            .filter_map(|(key, _, _)| i.db.get_task(key).transpose())
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok((tasks, more))
    });
    let tasks = match read {
        Ok((tasks, more)) => {
            s.more = more;
            tasks
        }
        Err(e) => {
            s.note = unread("tasks", &e);
            return s;
        }
    };
    for t in &tasks {
        let title = i.line(&t.title);
        let (state, level) = task_state(&t.status);
        s.rows.push(Row {
            text: if title.is_empty() {
                i.line(&t.key)
            } else {
                title
            },
            sub: joined(&[
                state,
                i.line(t.provider.as_deref().unwrap_or("")),
                i.ago(t.finished_time().unwrap_or(&t.updated)),
            ]),
            level,
            url: http_url(&i.safe(&t.result_pr_url))
                .unwrap_or("")
                .to_string(),
        });
    }
    if s.rows.is_empty() {
        s.note = "No tasks started from its chats yet.".into();
    }
    s
}

/// Today's use, from the same numbers as `dashboard.json` `roster_budgets`.
fn today(budgets: &Value, bot: &str) -> String {
    let Some(b) = budgets["bots"]
        .as_array()
        .and_then(|v| v.iter().find(|b| b["name"] == bot))
    else {
        return String::new();
    };
    let part = |key: &str, one: &str, many: &str| {
        let used = b[key]["used"].as_u64()?;
        let noun = if used == 1 { one } else { many };
        Some(match b[key]["limit"].as_u64() {
            Some(max) => format!("{used} of {max} {many}"),
            None => format!("{used} {noun}"),
        })
    };
    let parts: Vec<String> = [
        part("turns", "chat turn", "chat turns"),
        part("tokens", "token", "tokens"),
        part("tasks", "task started", "tasks started"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if parts.is_empty() {
        "Today's use cannot be read right now.".into()
    } else {
        format!("Today: {}", parts.join(" · "))
    }
}

/// A thread for the list and for the head of its own page. `messages` are
/// all of the thread's.
fn thread_row(i: &Input<'_>, t: &BotThread, messages: &[BotMessage]) -> ThreadRow {
    let max = &i.cfg.telegram.bot_messages;
    let hop = messages.iter().map(|m| m.hop).max().unwrap_or(0);
    ThreadRow {
        id: t.id,
        between: format!("{} → {}", t.started_by, t.started_with),
        about: messages
            .first()
            .map(|m| i.line(&m.body))
            .unwrap_or_default(),
        open: t.stopped.is_none(),
        state: match &t.stopped {
            // The limit it hit, as it was then; a raised one opens nothing.
            Some(why) => format!("stopped: {why}"),
            None => "open".into(),
        },
        limits: match &t.stopped {
            Some(_) => format!("hop {hop} · {} messages", t.messages),
            None => format!(
                "hop {hop} of {} · {} of {} messages",
                max.max_hops, t.messages, max.max_messages
            ),
        },
        changed: i.ago(&t.updated),
    }
}

fn threads(i: &Input<'_>) -> Option<Threads> {
    if !i.cfg.bot_messages_on() {
        return None;
    }
    let read = || -> anyhow::Result<Threads> {
        let mut list = i.db.bot_threads(THREADS + 1)?;
        let more = list.len() > THREADS;
        list.truncate(THREADS);
        let rows = list
            .iter()
            .map(|t| Ok(thread_row(i, t, &i.db.bot_thread_messages(t.id)?)))
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Threads {
            note: if rows.is_empty() {
                "The assistants have not written to each other yet.".into()
            } else {
                String::new()
            },
            rows,
            more,
        })
    };
    Some(read().unwrap_or_else(|e| Threads {
        note: unread("messages between the assistants", &e),
        ..Threads::default()
    }))
}

/// The roster page. `None` without a roster.
pub fn cards(i: &Input<'_>) -> Option<Page> {
    let budgets = crate::telegram::budget::dashboard_view(i.cfg, i.db)?;
    Some(Page {
        as_of: i.when().stamp(i.now),
        cards: i
            .cfg
            .telegram
            .bots
            .iter()
            .map(|b| {
                let rows = i.db.bot_task_rows(&b.name);
                Card {
                    name: b.name.clone(),
                    today: today(&budgets, &b.name),
                    sections: vec![
                        chats(i, b, rows.as_ref().ok()),
                        items(i, &b.name),
                        automations(i, &b.name),
                        tasks(i, rows),
                    ],
                }
            })
            .collect(),
        threads: threads(i),
    })
}

/// How a message's delivery stands, in plain words.
fn delivery(state: State) -> (&'static str, &'static str) {
    match state {
        State::Queued => ("waiting to be read", "info"),
        State::Sending => ("being delivered", "info"),
        State::Delivered => ("delivered", "ok"),
        State::Failed => ("not delivered", "fail"),
    }
}

/// One thread's page. `None` when there is no such thread, or the bots do
/// not message each other.
pub fn thread(i: &Input<'_>, id: i64) -> anyhow::Result<Option<ThreadPage>> {
    if !i.cfg.bot_messages_on() {
        return Ok(None);
    }
    let Some(t) = i.db.bot_thread_get(id)? else {
        return Ok(None);
    };
    let messages = i.db.bot_thread_messages(id)?;
    Ok(Some(ThreadPage {
        as_of: i.when().stamp(i.now),
        head: thread_row(i, &t, &messages),
        messages: messages
            .iter()
            .map(|m| {
                let (state, level) = delivery(m.state);
                Message {
                    id: m.id,
                    from: m.from.clone(),
                    to: m.to.clone(),
                    kind: m.kind.as_str(),
                    refs: joined(&[
                        m.reply_to
                            .map(|n| format!("answers #{n}"))
                            .unwrap_or_default(),
                        format!("hop {}", m.hop),
                        m.item.map(|n| format!("item #{n}")).unwrap_or_default(),
                    ]),
                    state,
                    level,
                    when: i.stamp(&m.created),
                    body: i.safe(&m.body),
                }
            })
            .collect(),
    }))
}

// ------------------------------------------------------------------- layout

/// The hub dashboard's colours and card look.
const STYLE: &str = r#":root{color-scheme:light;--page:#f9f9f7;--surface:#fcfcfb;--ink:#0b0b0b;--ink-2:#52514e;--muted:#6f6d68;--hairline:#e1e0d9;--border:rgba(11,11,11,.10);--accent:#2a78d6;--good:#0ca30c;--warning:#fab219;--critical:#d03b3b}
@media (prefers-color-scheme:dark){:root{color-scheme:dark;--page:#0d0d0d;--surface:#1a1a19;--ink:#f0efec;--ink-2:#c3c2b7;--muted:#9a9892;--hairline:#2c2c2a;--border:rgba(255,255,255,.10);--accent:#3987e5}}
*,*::before,*::after{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:16px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;-webkit-text-size-adjust:100%;overflow-wrap:anywhere}
a{color:inherit;text-decoration-color:var(--muted);text-underline-offset:2px}
.page{--gutter:clamp(12px,2.5vw,24px);max-width:1320px;margin:0 auto;padding:0 max(var(--gutter),env(safe-area-inset-right)) calc(40px + env(safe-area-inset-bottom)) max(var(--gutter),env(safe-area-inset-left))}
.top{display:flex;flex-wrap:wrap;align-items:center;gap:0 14px;padding:max(8px,env(safe-area-inset-top)) 0 8px;border-bottom:1px solid var(--hairline)}
.top h1{font-size:1.15rem;margin:0}
.top nav{display:flex;flex-wrap:wrap;gap:0 14px;margin-left:auto}
.top nav a{display:inline-flex;align-items:center;min-height:44px}
.when{color:var(--ink-2);font-size:.88rem;margin:8px 0 12px}
.fail{color:var(--critical)}
h2{font-size:1.05rem;margin:26px 0 10px}
h3{color:var(--muted);font-size:.8rem;text-transform:uppercase;letter-spacing:.04em;margin:14px 0 2px}
.cards{display:grid;grid-template-columns:repeat(auto-fill,minmax(min(100%,340px),1fr));gap:10px;align-items:start}
.card{background:var(--surface);border:1px solid var(--border);border-radius:10px;padding:14px 16px;min-width:0}
.card h2{margin:0;font-size:1.2rem}
ul,ol{list-style:none;margin:0;padding:0}
li{padding:7px 0;border-top:1px solid var(--hairline)}
li:first-child{border-top:0}
.sub{color:var(--ink-2);font-size:.88rem}
.none{color:var(--muted);font-size:.92rem;margin:4px 0 0}
.mark{display:inline-flex;align-items:center;justify-content:center;width:1.3em;height:1.3em;margin-right:5px;border-radius:50%;font-size:.75em;font-weight:700;color:#fff;background:var(--muted)}
.mark.ok{background:var(--good)}.mark.info{background:var(--accent)}.mark.warn{background:var(--warning);color:#0b0b0b}.mark.fail{background:var(--critical)}
.threads{padding:0 16px}
.threads a{display:block;min-height:44px;text-decoration:none}
.threads b{text-decoration:underline;text-decoration-color:var(--muted);text-underline-offset:2px}
.msg{margin:0 0 10px;border-left:4px solid var(--accent)}
.msg:first-child{border-top:1px solid var(--border)}
.msg p{margin:8px 0 0;white-space:pre-wrap}"#;

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// A level is an icon beside its word; colour never stands alone.
fn mark(level: &str) -> String {
    let icon = match level {
        "ok" => "✓",
        "info" => "i",
        "warn" => "!",
        "fail" => "✕",
        _ => return String::new(),
    };
    format!("<span class=\"mark {level}\" aria-hidden=\"true\">{icon}</span>")
}

/// `<head>` and the top bar. `nav` are (href, words). The links are relative,
/// so a path prefix of a proxy in front holds. An app saved to a home screen
/// has no browser bar: the links are its way back and its reload.
fn open(title: &str, auto_update: bool, nav: &[(&str, &str)]) -> String {
    let mut h = String::with_capacity(8192);
    h.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    h.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1, viewport-fit=cover\">\n");
    h.push_str("<meta name=\"mobile-web-app-capable\" content=\"yes\">\n<meta name=\"apple-mobile-web-app-capable\" content=\"yes\">\n<meta name=\"apple-mobile-web-app-title\" content=\"atr roster\">\n");
    h.push_str("<meta name=\"theme-color\" content=\"#f9f9f7\" media=\"(prefers-color-scheme: light)\">\n<meta name=\"theme-color\" content=\"#0d0d0d\" media=\"(prefers-color-scheme: dark)\">\n");
    let title = esc(title);
    h.push_str(&format!(
        "<title>{title}</title>\n<style>\n{STYLE}\n</style>\n"
    ));
    if auto_update {
        h.push_str("<noscript><style>.auto-note{display:none}</style></noscript>\n");
    }
    h.push_str(&format!(
        "</head>\n<body>\n<div class=\"page\">\n<header class=\"top\">\n<h1>{title}</h1>\n<nav>"
    ));
    for (href, words) in nav {
        h.push_str(&format!("<a href=\"{href}\">{words}</a>"));
    }
    h.push_str("</nav>\n</header>\n");
    h
}

const CLOSE: &str = "</div>\n</body>\n</html>\n";

fn push_section(h: &mut String, s: &Section) {
    h.push_str(&format!("<h3>{}</h3>\n", esc(s.title)));
    if !s.note.is_empty() {
        h.push_str(&format!("<p class=\"none\">{}</p>\n", esc(&s.note)));
    }
    if s.rows.is_empty() {
        return;
    }
    h.push_str("<ul>\n");
    for r in &s.rows {
        let text = if r.url.is_empty() {
            esc(&r.text)
        } else {
            format!(
                "<a href=\"{}\" rel=\"noreferrer noopener\">{}</a>",
                esc(&r.url),
                esc(&r.text)
            )
        };
        h.push_str(&format!("<li>{text}"));
        if !r.sub.is_empty() {
            h.push_str(&format!(
                "<div class=\"sub\">{}{}</div>",
                mark(r.level),
                esc(&r.sub)
            ));
        }
        h.push_str("</li>\n");
    }
    if s.more > 0 {
        h.push_str(&format!("<li class=\"sub\">and {} more</li>\n", s.more));
    }
    h.push_str("</ul>\n");
}

fn thread_state(t: &ThreadRow) -> String {
    format!(
        "{}{} · {}",
        mark(if t.open { "info" } else { "warn" }),
        esc(&t.state),
        esc(&t.limits)
    )
}

/// The inner HTML fragment replaced in place by `GET /roster?fragment=1`, and
/// also embedded into [`render_roster`] so the page renders in full without JS.
pub fn render_roster_fragment(p: &Page) -> String {
    let mut h = String::with_capacity(6144);
    h.push_str(&format!(
        "<p class=\"when\">As of {}. <span class=\"auto-note\">Updates every {REFRESH_SECS} seconds while visible.</span></p>\n<div class=\"cards\">\n",
        esc(&p.as_of)
    ));
    for c in &p.cards {
        h.push_str(&format!(
            "<section class=\"card\">\n<h2>{}</h2>\n",
            esc(&c.name)
        ));
        if !c.today.is_empty() {
            h.push_str(&format!("<div class=\"sub\">{}</div>\n", esc(&c.today)));
        }
        for s in &c.sections {
            push_section(&mut h, s);
        }
        h.push_str("</section>\n");
    }
    h.push_str("</div>\n");
    if let Some(t) = &p.threads {
        h.push_str("<h2>Messages between assistants</h2>\n");
        if !t.note.is_empty() {
            h.push_str(&format!("<p class=\"none\">{}</p>\n", esc(&t.note)));
        }
        if !t.rows.is_empty() {
            h.push_str("<ul class=\"card threads\">\n");
            for r in &t.rows {
                h.push_str(&format!(
                    "<li><a href=\"roster/thread/{0}\"><b>#{0} {1}</b> {2}<div class=\"sub\">{3} · {4}</div></a></li>\n",
                    r.id,
                    esc(&r.between),
                    esc(&r.about),
                    thread_state(r),
                    esc(&r.changed)
                ));
            }
            if t.more {
                h.push_str(&format!(
                    "<li class=\"sub\">Only the newest {THREADS} threads are listed.</li>\n"
                ));
            }
            h.push_str("</ul>\n");
        }
    }
    h
}

/// The roster page as HTML. Every value is escaped; a small inline script
/// updates `#content` in place while visible instead of reloading the page.
pub fn render_roster(p: &Page) -> String {
    let mut h = open(
        "Assistants",
        true,
        &[("roster", "Refresh"), ("./", "Dashboard")],
    );
    h.push_str(
        "<p id=\"err\" class=\"when fail\" role=\"status\" hidden></p>\n<noscript><p class=\"when\">JavaScript is off; tap Refresh to update.</p></noscript>\n<div id=\"content\">\n",
    );
    h.push_str(&render_roster_fragment(p));
    h.push_str("</div>\n</div>\n");
    h.push_str(&crate::dashboard::fragment_refresh_script(REFRESH_SECS));
    h.push_str("</body>\n</html>\n");
    h
}

/// One thread as HTML, oldest message first.
pub fn render_thread(p: &ThreadPage) -> String {
    let t = &p.head;
    let me = t.id.to_string();
    let mut h = open(
        &format!("Thread #{}: {}", t.id, t.between),
        false,
        &[(&me, "Refresh"), ("../../roster", "All assistants")],
    );
    h.push_str(&format!(
        "<p class=\"when\">{}<br>As of {}.</p>\n<ol>\n",
        thread_state(t),
        esc(&p.as_of)
    ));
    for m in &p.messages {
        h.push_str(&format!(
            "<li class=\"card msg\" id=\"m{0}\"><b>{1} → {2}</b> · {3} #{0}<div class=\"sub\">{4}</div><div class=\"sub\">{5}{6} · {7}</div><p>{8}</p></li>\n",
            m.id,
            esc(&m.from),
            esc(&m.to),
            m.kind,
            esc(&m.refs),
            mark(m.level),
            m.state,
            esc(&m.when),
            esc(&m.body)
        ));
    }
    h.push_str("</ol>\n");
    h.push_str(CLOSE);
    h
}

/// `page` (the hub or machine dashboard) with a link to the roster put before
/// `marker`. Without a roster it is `page` itself, unchanged.
pub fn with_link<'a>(page: &'a str, marker: &str, roster: bool) -> Cow<'a, str> {
    if !roster {
        return Cow::Borrowed(page);
    }
    Cow::Owned(page.replacen(
        marker,
        &format!("<a href=\"roster\" style=\"display:inline-flex;align-items:center;min-height:44px\">Assistants</a>\n{marker}"),
        1,
    ))
}

const NO_ROSTER: &str = "no assistant roster: [[telegram.bot]] entries in the config add this page";

/// The roster page (or its `?fragment=1` inner HTML), or thread `id` on its
/// own. 404 without a roster.
pub async fn response(shared: Arc<Shared>, id: Option<i64>, fragment: bool) -> Response {
    // State db and secret file reads are blocking work.
    let built =
        tokio::task::spawn_blocking(move || -> anyhow::Result<Result<String, &'static str>> {
            let cfg = shared.config.snapshot();
            if !cfg.has_bots() {
                return Ok(Err(NO_ROSTER));
            }
            let secrets =
                crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config.path));
            let input = Input {
                cfg: &cfg,
                db: &shared.db,
                now: Timestamp::now(),
                secrets: &secrets,
            };
            Ok(match id {
                None if fragment => cards(&input)
                    .map(|p| render_roster_fragment(&p))
                    .ok_or(NO_ROSTER),
                None => cards(&input).map(|p| render_roster(&p)).ok_or(NO_ROSTER),
                Some(id) => thread(&input, id)?
                    .map(|p| render_thread(&p))
                    .ok_or("no such thread"),
            })
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    match built {
        Ok(Ok(page)) if id.is_none() && fragment => (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::X_FRAME_OPTIONS, "DENY"),
                (header::REFERRER_POLICY, "no-referrer"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; frame-ancestors 'none'",
                ),
                (crate::dashboard::FRAGMENT_HEADER, "1"),
            ],
            Html(page),
        )
            .into_response(),
        Ok(Ok(page)) => {
            let csp = if id.is_none() {
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'"
            } else {
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'"
            };
            (
                StatusCode::OK,
                [
                    (header::CACHE_CONTROL, "no-store"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::X_FRAME_OPTIONS, "DENY"),
                    (header::REFERRER_POLICY, "no-referrer"),
                    (header::CONTENT_SECURITY_POLICY, csp),
                ],
                Html(page),
            )
                .into_response()
        }
        Ok(Err(why)) => (StatusCode::NOT_FOUND, why).into_response(),
        Err(e) => {
            tracing::warn!("roster page: {e:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "the roster page cannot be read right now; see atr logs",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests;

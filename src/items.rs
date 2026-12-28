//! The assistant's items (#402, part A): a small durable list of what the
//! assistant took on for the owner, each with what "done" means, a status,
//! links to tasks, pull requests and issues, and comments.
//!
//! Optional and off by default (`[telegram.items] enabled = false`). With it
//! off nothing here runs: the items tables are never created, read or
//! written, and no background work starts. Callers check [`enabled`] first.
//!
//! The tables live in the state db of the process that runs the chat bot
//! (the worker's `config.toml` in a default install, `hub.toml` when the bot
//! was moved to the hub service). They are created on first use with
//! `CREATE TABLE IF NOT EXISTS` and are not a schema step: `user_version`
//! does not change, so an older atr still opens the db and never sees them
//! (see `db/items.rs`).

use crate::config::Config;
use crate::util::ResultLogExt;

/// Longest stored title, in characters.
pub const TITLE_MAX: usize = 200;
/// Longest stored "done means" and needs-you question, in characters.
pub const TEXT_MAX: usize = 1000;
/// Longest stored comment, in characters.
pub const COMMENT_MAX: usize = 2000;
/// Longest stored link reference or origin, in characters.
pub const REF_MAX: usize = 300;
/// At most this many quick-reply options on a needs-you item.
pub const OPTIONS_MAX: usize = 4;
/// Longest quick-reply option, in characters.
pub const OPTION_MAX: usize = 40;

/// Whether the items feature is on in this config.
pub fn enabled(cfg: &Config) -> bool {
    cfg.telegram.items.enabled
}

/// Where an item stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    InProgress,
    Waiting,
    NeedsYou,
    Done,
    Cancelled,
}

impl Status {
    pub const ALL: [Status; 5] = [
        Status::InProgress,
        Status::Waiting,
        Status::NeedsYou,
        Status::Done,
        Status::Cancelled,
    ];

    /// The value stored in the db.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::InProgress => "in_progress",
            Status::Waiting => "waiting",
            Status::NeedsYou => "needs_you",
            Status::Done => "done",
            Status::Cancelled => "cancelled",
        }
    }

    /// Plain words for a chat or a page.
    pub fn label(self) -> &'static str {
        match self {
            Status::InProgress => "in progress",
            Status::Waiting => "waiting",
            Status::NeedsYou => "needs you",
            Status::Done => "done",
            Status::Cancelled => "cancelled",
        }
    }

    /// Done or cancelled: the item is closed.
    pub fn is_closed(self) -> bool {
        matches!(self, Status::Done | Status::Cancelled)
    }

    /// Reads the stored value and the word forms a person types
    /// (`in progress`, `in-progress`, `needs you`, `needs-you`, `canceled`).
    pub fn parse(s: &str) -> Option<Status> {
        let norm: String = s
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c == ' ' || c == '-' { '_' } else { c })
            .collect();
        match norm.as_str() {
            "in_progress" | "inprogress" | "open" => Some(Status::InProgress),
            "waiting" => Some(Status::Waiting),
            "needs_you" | "needsyou" => Some(Status::NeedsYou),
            "done" => Some(Status::Done),
            "cancelled" | "canceled" => Some(Status::Cancelled),
            _ => None,
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// What a link points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkKind {
    /// An atr task key.
    Task,
    /// A pull request (`owner/repo#N` or its URL).
    Pr,
    /// An issue (`owner/repo#N` or its URL).
    Issue,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::Task => "task",
            LinkKind::Pr => "pr",
            LinkKind::Issue => "issue",
        }
    }

    pub fn parse(s: &str) -> Option<LinkKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "task" => Some(LinkKind::Task),
            "pr" | "pull" | "pull_request" => Some(LinkKind::Pr),
            "issue" => Some(LinkKind::Issue),
            _ => None,
        }
    }
}

/// One item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: i64,
    pub title: String,
    /// What has to be true for the item to be done, in the owner's words.
    pub done_means: String,
    pub status: Status,
    /// The question while the item needs the owner; empty otherwise.
    pub question: String,
    /// Quick-reply options for that question (at most [`OPTIONS_MAX`]).
    pub options: Vec<String>,
    /// Where the request came from (a chat or thread), so a later reply can
    /// go back there. Empty when unknown.
    pub origin: String,
    pub created: String,
    pub updated: String,
    /// When it was done or cancelled.
    pub closed_at: Option<String>,
    /// The roster bot that owns it (#673); empty = the default assistant.
    /// The owner decides who sees the item and which chat hears about it;
    /// `origin` only says where the request came from.
    pub bot: String,
}

/// A task, pull request or issue an item follows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub kind: LinkKind,
    pub reference: String,
}

/// A note on an item: from the owner, the assistant or atr itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comment {
    pub id: i64,
    pub item_id: i64,
    pub at: String,
    pub author: String,
    pub body: String,
}

/// How many items are in each status.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub in_progress: u64,
    pub waiting: u64,
    pub needs_you: u64,
    pub done: u64,
    pub cancelled: u64,
}

impl Counts {
    pub fn open(&self) -> u64 {
        self.in_progress + self.waiting + self.needs_you
    }

    pub(crate) fn add(&mut self, status: Status, n: u64) {
        match status {
            Status::InProgress => self.in_progress += n,
            Status::Waiting => self.waiting += n,
            Status::NeedsYou => self.needs_you += n,
            Status::Done => self.done += n,
            Status::Cancelled => self.cancelled += n,
        }
    }
}

/// Text as it is stored: trimmed, token-shaped strings replaced (secrets
/// never go into the db), cut to `max` characters.
pub fn clean(text: &str, max: usize) -> String {
    let redacted = crate::github_auth::redact_secrets(text.trim());
    let mut out: String = redacted.chars().take(max).collect();
    if redacted.chars().count() > max {
        out.pop();
        out.push('…');
    }
    out
}

/// Quick-reply options as stored: cleaned, empty and repeated ones (any
/// case) dropped, at most [`OPTIONS_MAX`].
pub fn clean_options(options: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for o in options {
        let o = clean(o, OPTION_MAX);
        if !o.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(&o)) {
            out.push(o);
        }
        if out.len() == OPTIONS_MAX {
            break;
        }
    }
    out
}

/// The message of a stored last error (`<time> <message>`) when it is from
/// the last 24 hours.
pub(crate) fn recent_error(stored: &str, now: jiff::Timestamp) -> Option<String> {
    let (at, msg) = stored.split_once(' ')?;
    let at: jiff::Timestamp = at.parse().ok()?;
    (now.duration_since(at) < jiff::SignedDuration::from_hours(24)).then(|| msg.to_string())
}

/// `atr doctor` detail while items are on: open items and how many need
/// you, or why they cannot be read (a warning, never a failure). None while
/// items are off or before the state db exists: nothing is opened then.
pub fn doctor_detail(cfg: &Config) -> Option<Result<String, String>> {
    if !enabled(cfg) || !cfg.state_db.exists() {
        return None;
    }
    let read = crate::db::Db::open(&cfg.state_db).and_then(|db| {
        let counts = db.item_counts()?;
        let last = db.meta_get(LAST_ERROR_KEY)?;
        Ok((counts, last))
    });
    Some(match read {
        Ok((c, last)) => match last.and_then(|l| recent_error(&l, jiff::Timestamp::now())) {
            Some(e) => Err(format!(
                "items: {} open, {} need you; last error (last 24 hours): {e}",
                c.open(),
                c.needs_you
            )),
            None => Ok(format!(
                "items: {} open, {} need you",
                c.open(),
                c.needs_you
            )),
        },
        Err(e) => Err(format!("items cannot be read: {e:#}")),
    })
}

/// Meta key of the last error of the items hooks (`<time> <message>`), for
/// `atr doctor`.
pub const LAST_ERROR_KEY: &str = "items.last_error";

/// Update the items that link a task from one of its events (#402): start
/// puts them in progress, a finish that rests asks the owner whether the
/// item is done (quick replies `Done` / `Not yet`), a failure or needs
/// attention marks them as needing you. Each change leaves a note by `atr`.
///
/// Off, this returns at once and reads nothing. On, it never fails or
/// panics into the caller (the scheduler): an error is logged and kept for
/// `atr doctor`, and the question to the owner is sent off this thread.
pub fn on_task_event(
    shared: &crate::app::Shared,
    cfg: &Config,
    event: crate::notify::Event,
    body: &str,
    task: &crate::db::Task,
) {
    if !enabled(cfg) || task.shadow {
        return;
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        apply_task_event(&shared.db, event, body, task)
    }));
    let err = match run {
        Ok(Ok(asks)) => {
            for it in asks {
                crate::telegram::ask_owner_about_item(shared, cfg, &it);
            }
            return;
        }
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "the items hook panicked".to_string(),
    };
    tracing::warn!(task = %task.key, "items: task event not applied: {err}");
    shared
        .db
        .meta_set(
            LAST_ERROR_KEY,
            &format!("{} {}", crate::db::now_rfc3339(), clean(&err, 300)),
        )
        .or_log("db.meta_set");
}

/// The question asked when a linked task finished.
pub fn done_question(item: &Item, key: &str) -> String {
    if item.done_means.is_empty() {
        format!("Task {key} finished. Is this done?")
    } else {
        format!(
            "Task {key} finished. Is this done? (done means: {})",
            item.done_means
        )
    }
}

/// Answers to the done question.
pub fn done_options() -> Vec<String> {
    vec!["Done".to_string(), "Not yet".to_string()]
}

/// The db side of [`on_task_event`]: the items to ask the owner about.
pub(crate) fn apply_task_event(
    db: &crate::db::Db,
    event: crate::notify::Event,
    body: &str,
    task: &crate::db::Task,
) -> anyhow::Result<Vec<Item>> {
    use crate::notify::Event;
    if !matches!(
        event,
        Event::Start | Event::Finished | Event::Failed | Event::NeedsAttention | Event::Cancelled
    ) {
        return Ok(Vec::new());
    }
    let key = task.key.as_str();
    let mut asks = Vec::new();
    for id in db.items_linked_to(LinkKind::Task, key)? {
        let Some(it) = db.item_get(id)? else {
            continue;
        };
        match event {
            Event::Start => {
                let note = format!("task {key} started");
                let noted = db.item_comments(id)?.iter().any(|c| c.body == note);
                if it.status != Status::InProgress {
                    db.item_set_status(id, Status::InProgress)?;
                    db.item_comment(id, "atr", &note)?;
                } else if !noted {
                    // The first start of a task the item was made for.
                    db.item_comment(id, "atr", &note)?;
                }
            }
            Event::Finished if task.status == "waiting" => {
                let q = done_question(&it, key);
                db.item_needs_you(id, &q, &done_options())?;
                db.item_comment(id, "atr", &format!("task {key} finished"))?;
                if let Some(now) = db.item_get(id)? {
                    asks.push(now);
                }
            }
            Event::Failed | Event::NeedsAttention => {
                let what = if event == Event::Failed {
                    "failed"
                } else {
                    "needs attention"
                };
                let why = body.lines().next().unwrap_or("").trim();
                db.item_needs_you(id, &format!("Task {key} {what}; see /task {key}"), &[])?;
                db.item_comment(id, "atr", &format!("task {key} {what}: {why}"))?;
            }
            Event::Cancelled => {
                db.item_comment(id, "atr", &format!("task {key} cancelled"))?;
            }
            _ => {}
        }
    }
    Ok(asks)
}

/// Open items for the assistant's turn, after `VARIABLE_MARKER` (only while
/// items are on): the open items of `bot` (the one the turn runs as) whose
/// request came from this chat or thread (`origin`, as stored on the item),
/// one line each, newest change first, at most 10. Never another chat's items: with owners listed a
/// guest may talk to the assistant in another allowed chat, and the items
/// are the owner's. Empty when there is none, or `origin` is empty.
pub fn prompt_block(db: &crate::db::Db, bot: &str, origin: &str) -> String {
    if origin.is_empty() {
        return String::new();
    }
    let rows = match db.items_open_from(bot, origin, 10) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("items: open items not read for the chat: {e:#}");
            return String::new();
        }
    };
    if rows.is_empty() {
        return String::new();
    }
    let mut out = String::from("## Your items (open)\n");
    for it in rows {
        out.push_str(&format!("#{} {} · {}", it.id, it.status.label(), it.title));
        if !it.done_means.is_empty() {
            out.push_str(&format!(" (done means: {})", it.done_means));
        }
        if it.status == Status::NeedsYou && !it.question.is_empty() {
            out.push_str(&format!(" — asked: {}", it.question));
        }
        if let Ok(links) = db.item_links(it.id) {
            let tasks: Vec<&str> = links
                .iter()
                .filter(|l| l.kind == LinkKind::Task)
                .map(|l| l.reference.as_str())
                .collect();
            if !tasks.is_empty() {
                out.push_str(&format!(" [task {}]", tasks.join(", ")));
            }
        }
        // The newest note by the owner or the assistant (atr's own notes are
        // the status changes shown above, and carry task output).
        if let Some(last) = db
            .item_comments(it.id)
            .ok()
            .and_then(|c| c.into_iter().rev().find(|c| c.author != "atr"))
        {
            out.push_str(&format!(
                " — last note ({}): {}",
                last.author,
                clean(&last.body, 160)
            ));
        }
        out.push('\n');
    }
    out
}

/// How many open items the dashboard lists, and closed ones (of the last
/// [`DASH_CLOSED_DAYS`] days).
const DASH_OPEN_MAX: usize = 100;
const DASH_CLOSED_MAX: usize = 20;
const DASH_CLOSED_DAYS: i64 = 7;

/// The `items` block of a dashboard (#402), only while items are on (the
/// caller checks [`enabled`]; the key is absent while off): counts, the
/// open items (needs you first, then newest change), and those closed in
/// the last 7 days. Plain words: no task keys. `stamp` writes a time the
/// way that page does. Reads only; nothing is created. A read error is a
/// line on the page, never a failed page.
pub fn dashboard_view(
    db: &crate::db::Db,
    now: jiff::Timestamp,
    stamp: &dyn Fn(jiff::Timestamp) -> String,
) -> serde_json::Value {
    use serde_json::json;
    let all = match db.items_list(false, 1000) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("items: not read for the dashboard: {e:#}");
            return json!({"error": "items cannot be read; see atr doctor"});
        }
    };
    let since = now - jiff::SignedDuration::from_hours(24 * DASH_CLOSED_DAYS);
    let when = |t: &str| -> String {
        t.parse::<jiff::Timestamp>()
            .map(stamp)
            .unwrap_or_else(|_| t.to_string())
    };
    let mut open: Vec<&Item> = all.iter().filter(|it| !it.status.is_closed()).collect();
    // Needs you first; the list is already newest change first.
    open.sort_by_key(|it| it.status != Status::NeedsYou);
    let needs_you = open
        .iter()
        .filter(|it| it.status == Status::NeedsYou)
        .count();
    let closed: Vec<&Item> = all
        .iter()
        .filter(|it| {
            it.status.is_closed()
                && it
                    .closed_at
                    .as_deref()
                    .and_then(|t| t.parse::<jiff::Timestamp>().ok())
                    .is_some_and(|t| t >= since)
        })
        .take(DASH_CLOSED_MAX)
        .collect();
    let row = |it: &Item| {
        let links = db.item_links(it.id).unwrap_or_default();
        let count = |k: LinkKind| links.iter().filter(|l| l.kind == k).count();
        json!({
            "id": it.id,
            "title": it.title,
            "status": it.status.as_str(),
            "status_label": it.status.label(),
            "done_means": it.done_means,
            "question": if it.status == Status::NeedsYou { it.question.as_str() } else { "" },
            "options": if it.status == Status::NeedsYou { it.options.clone() } else { Vec::new() },
            "changed": when(&it.updated),
            "closed": it.closed_at.as_deref().map(when),
            "tasks": count(LinkKind::Task),
            "prs": count(LinkKind::Pr),
            "issues": count(LinkKind::Issue),
        })
    };
    json!({
        "open": open.len(),
        "needs_you": needs_you,
        "rows": open.iter().take(DASH_OPEN_MAX).map(|it| row(it)).collect::<Vec<_>>(),
        "more_open": open.len().saturating_sub(DASH_OPEN_MAX),
        "closed": closed.iter().map(|it| row(it)).collect::<Vec<_>>(),
        "closed_days": DASH_CLOSED_DAYS,
    })
}

/// Stable instructions for the assistant while items are on (part of the
/// cached prompt prefix; absent while off, so the prefix is unchanged).
pub const PROMPT_INSTRUCTIONS: &str = "\n## Items\n\
Items are the owner's list of what you took on. atr makes one for every task started from this chat and \
updates it from the task's events; `## Your items (open)` lists the open ones each turn. For a request you \
take on that is not a task, add `ATR: /item new <title> | <what done means>`. To ask the owner for a decision \
about an item, add `ATR: /needs_you <n> <question> | <option> | <option>` (at most four short options; \
`Done` as an answer closes it). Add a note with `ATR: /item <n> note <text>`. Never mark an item done \
yourself: the owner does (`/done <n>` or the Done button).\n";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_round_trips_and_reads_word_forms() {
        for s in Status::ALL {
            assert_eq!(Status::parse(s.as_str()), Some(s));
            assert_eq!(Status::parse(s.label()), Some(s));
        }
        assert_eq!(Status::parse("Needs-You"), Some(Status::NeedsYou));
        assert_eq!(Status::parse(" in progress "), Some(Status::InProgress));
        assert_eq!(Status::parse("canceled"), Some(Status::Cancelled));
        assert_eq!(Status::parse("later"), None);
        assert!(Status::Done.is_closed() && Status::Cancelled.is_closed());
        assert!(!Status::NeedsYou.is_closed());
    }

    #[test]
    fn link_kinds_parse() {
        for k in [LinkKind::Task, LinkKind::Pr, LinkKind::Issue] {
            assert_eq!(LinkKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(LinkKind::parse("pull"), Some(LinkKind::Pr));
        assert_eq!(LinkKind::parse("commit"), None);
    }

    #[test]
    fn clean_trims_cuts_and_redacts() {
        assert_eq!(clean("  ship it  ", 50), "ship it");
        assert_eq!(clean("abcdef", 4), "abc…");
        assert_eq!(clean("abcd", 4), "abcd");
        let token = format!("ghp_{}", "a".repeat(36));
        let stored = clean(&format!("use {token} now"), 200);
        assert!(!stored.contains(&token), "{stored}");
        assert!(stored.contains("***"), "{stored}");
    }

    #[test]
    fn options_drop_empty_and_repeats_and_keep_four() {
        let opts: Vec<String> = ["Yes", " yes ", "", "Yes", "No", "Later", "Skip", "More"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            clean_options(&opts),
            vec!["Yes", "No", "Later", "Skip"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    fn task(key: &str, status: &str) -> crate::db::Task {
        crate::db::Task {
            key: key.into(),
            status: status.into(),
            ..Default::default()
        }
    }

    #[test]
    fn task_events_move_linked_items_and_leave_others_alone() {
        use crate::notify::Event;
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        // No tables yet: an event reads nothing and makes nothing.
        assert!(
            apply_task_event(&db, Event::Start, "", &task("k1", "running"))
                .unwrap()
                .is_empty()
        );
        let a = db.item_create("Fix login", "PR merged", "tg:1").unwrap();
        let other = db.item_create("Other", "", "").unwrap();
        db.item_link(a, LinkKind::Task, "k1").unwrap();
        db.item_set_status(a, Status::Waiting).unwrap();

        // A new item (in progress) gets its first start noted, once.
        let fresh = db.item_create("New", "", "").unwrap();
        db.item_link(fresh, LinkKind::Task, "k3").unwrap();
        apply_task_event(&db, Event::Start, "", &task("k3", "running")).unwrap();
        assert_eq!(db.item_comments(fresh).unwrap()[0].body, "task k3 started");
        apply_task_event(&db, Event::Start, "", &task("k3", "running")).unwrap();
        assert_eq!(db.item_comments(fresh).unwrap().len(), 1);

        apply_task_event(&db, Event::Start, "start k1", &task("k1", "running")).unwrap();
        assert_eq!(db.item_get(a).unwrap().unwrap().status, Status::InProgress);
        // A second start (a resumed turn) adds no second note.
        apply_task_event(&db, Event::Start, "start k1", &task("k1", "running")).unwrap();
        assert_eq!(db.item_comments(a).unwrap().len(), 1);

        // A finish with more messages queued is not the end yet.
        let asks = apply_task_event(&db, Event::Finished, "", &task("k1", "queued")).unwrap();
        assert!(asks.is_empty());
        assert_eq!(db.item_get(a).unwrap().unwrap().status, Status::InProgress);

        let asks = apply_task_event(&db, Event::Finished, "", &task("k1", "waiting")).unwrap();
        assert_eq!(asks.len(), 1);
        let it = db.item_get(a).unwrap().unwrap();
        assert_eq!(it.status, Status::NeedsYou);
        assert_eq!(
            it.question,
            "Task k1 finished. Is this done? (done means: PR merged)"
        );
        assert_eq!(it.options, done_options());

        apply_task_event(
            &db,
            Event::Failed,
            "failed k1 provider=claude (exit 1)\nmore",
            &task("k1", "failed"),
        )
        .unwrap();
        let it = db.item_get(a).unwrap().unwrap();
        assert_eq!(it.status, Status::NeedsYou);
        assert_eq!(it.question, "Task k1 failed; see /task k1");
        assert!(it.options.is_empty());
        let last = db.item_comments(a).unwrap().pop().unwrap();
        assert_eq!(last.author, "atr");
        assert_eq!(
            last.body,
            "task k1 failed: failed k1 provider=claude (exit 1)"
        );

        apply_task_event(
            &db,
            Event::NeedsAttention,
            "needs_attention k1 (verify failed)",
            &task("k1", "needs_attention"),
        )
        .unwrap();
        assert_eq!(
            db.item_get(a).unwrap().unwrap().question,
            "Task k1 needs attention; see /task k1"
        );
        apply_task_event(&db, Event::Cancelled, "", &task("k1", "cancelled")).unwrap();
        assert_eq!(
            db.item_comments(a).unwrap().pop().unwrap().body,
            "task k1 cancelled"
        );
        // Unlinked tasks, other events and closed items: nothing.
        apply_task_event(&db, Event::Start, "", &task("k2", "running")).unwrap();
        apply_task_event(&db, Event::Review, "", &task("k1", "running")).unwrap();
        assert_eq!(
            db.item_get(other).unwrap().unwrap().status,
            Status::InProgress
        );
        assert!(db.item_comments(other).unwrap().is_empty());
        db.item_set_status(a, Status::Done).unwrap();
        apply_task_event(&db, Event::Start, "", &task("k1", "running")).unwrap();
        assert_eq!(db.item_get(a).unwrap().unwrap().status, Status::Done);
    }

    #[test]
    fn the_prompt_block_lists_open_items_with_their_question_task_and_last_note() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        assert_eq!(prompt_block(&db, "", "tg:1"), "");
        let a = db.item_create("Fix login", "PR merged", "tg:1").unwrap();
        db.item_link(a, LinkKind::Task, "k1").unwrap();
        db.item_needs_you(a, "Merge?", &["Yes".to_string()])
            .unwrap();
        db.item_comment(a, "owner", "looks fine").unwrap();
        db.item_comment(a, "atr", "task k1 failed: output text")
            .unwrap();
        let closed = db.item_create("Old", "", "tg:1").unwrap();
        db.item_set_status(closed, Status::Done).unwrap();
        db.item_create("Guest chat item", "", "tg:2").unwrap();
        db.item_create("No origin", "", "").unwrap();
        let block = prompt_block(&db, "", "tg:1");
        assert!(block.starts_with("## Your items (open)\n"), "{block}");
        assert!(
            block.contains(
                "#1 needs you · Fix login (done means: PR merged) — asked: Merge? [task k1] — last note (owner): looks fine"
            ),
            "{block}"
        );
        assert!(!block.contains("Old"), "{block}");
        assert!(
            !block.contains("Guest chat item") && !block.contains("No origin"),
            "{block}"
        );
        assert!(
            !block.contains("output text"),
            "atr notes stay out: {block}"
        );
        assert!(prompt_block(&db, "", "tg:2").contains("Guest chat item"));
        assert_eq!(prompt_block(&db, "", ""), "");
    }

    #[test]
    fn only_a_recent_error_is_shown() {
        let now = crate::clock::utc(2026, 12, 11, 12, 0, 0);
        assert_eq!(
            recent_error("2026-12-11T10:00:00.000Z no such table", now).as_deref(),
            Some("no such table")
        );
        assert_eq!(recent_error("2026-12-09T10:00:00.000Z old", now), None);
        assert_eq!(recent_error("garbage", now), None);
    }

    #[test]
    fn the_dashboard_view_lists_open_items_needs_you_first_and_recent_closed_ones() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        let stamp = |t: jiff::Timestamp| format!("at {}", t.as_second());
        let now = jiff::Timestamp::now();
        // Before the first item: empty, and nothing is made.
        let v = dashboard_view(&db, now, &stamp);
        assert_eq!(
            (v["open"].as_u64(), v["needs_you"].as_u64()),
            (Some(0), Some(0))
        );
        assert_eq!(v["rows"].as_array().unwrap().len(), 0);
        let a = db
            .item_create_linked("", "Fix login", "PR merged", "tg:1", LinkKind::Task, "k1")
            .unwrap();
        db.item_link(a, LinkKind::Pr, "example/app-repo#7").unwrap();
        let b = db.item_create("Decide", "", "tg:1").unwrap();
        db.item_needs_you(b, "Which?", &["A".to_string(), "B".to_string()])
            .unwrap();
        let c = db.item_create("Old one", "", "").unwrap();
        db.item_set_status(c, Status::Done).unwrap();
        let gone = db.item_create("Long ago", "", "").unwrap();
        db.item_set_status(gone, Status::Cancelled).unwrap();
        db.execute_batch_for_test(&format!(
            "UPDATE items SET closed_at = '2020-01-01T00:00:00.000Z' WHERE id = {gone}"
        ))
        .unwrap();
        // Touch `a` last: it is the newest change, but needs-you comes first.
        db.item_comment(a, "owner", "bump").unwrap();

        let v = dashboard_view(&db, now, &stamp);
        assert_eq!(v["open"], 2);
        assert_eq!(v["needs_you"], 1);
        let rows = v["rows"].as_array().unwrap();
        assert_eq!(rows[0]["id"], b);
        assert_eq!(rows[0]["question"], "Which?");
        assert_eq!(rows[0]["options"], serde_json::json!(["A", "B"]));
        assert_eq!(rows[1]["id"], a);
        assert_eq!(rows[1]["done_means"], "PR merged");
        assert_eq!(rows[1]["question"], "");
        assert_eq!(
            (rows[1]["tasks"].as_u64(), rows[1]["prs"].as_u64()),
            (Some(1), Some(1))
        );
        assert!(rows[1]["changed"].as_str().unwrap().starts_with("at "));
        assert!(
            !v.to_string().contains("k1"),
            "no task keys on the page: {v}"
        );
        let closed = v["closed"].as_array().unwrap();
        assert_eq!(closed.len(), 1, "only the last 7 days: {closed:?}");
        assert_eq!(closed[0]["id"], c);
        assert!(closed[0]["closed"].as_str().unwrap().starts_with("at "));
    }

    #[test]
    fn a_broken_items_store_is_a_line_on_the_page() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        db.execute_batch_for_test(
            "CREATE TABLE items (x TEXT); CREATE TABLE item_links (y TEXT);
             CREATE TABLE item_comments (z TEXT)",
        )
        .unwrap();
        let v = dashboard_view(&db, jiff::Timestamp::now(), &|t| t.to_string());
        assert_eq!(v["error"], "items cannot be read; see atr doctor");
    }
}

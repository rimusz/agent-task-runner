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

/// `atr doctor` detail while items are on: open items and how many need
/// you, or why they cannot be read (a warning, never a failure). None while
/// items are off or before the state db exists: nothing is opened then.
pub fn doctor_detail(cfg: &Config) -> Option<Result<String, String>> {
    if !enabled(cfg) || !cfg.state_db.exists() {
        return None;
    }
    let counts = crate::db::Db::open(&cfg.state_db).and_then(|db| db.item_counts());
    Some(match counts {
        Ok(c) => Ok(format!(
            "items: {} open, {} need you",
            c.open(),
            c.needs_you
        )),
        Err(e) => Err(format!("items cannot be read: {e:#}")),
    })
}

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
}

//! Turn rules for the chat assistant (Telegram `tg<chat>`, Slack `sl_<channel>`), #400:
//!
//! - a run that ends `success` with no answer text is `empty_reply`, never
//!   success (the chat once got the bare word "success");
//! - a stored CLI session that has been idle longer than
//!   `[telegram.assistant] session_max_idle`, or whose stable prompt prefix
//!   changed since its last run, is not resumed: the turn starts a fresh
//!   session with a short summary of the chat instead.

use crate::db::{Db, EventRow};
use std::time::{Duration, Instant};

/// Per-stage times of one assistant turn on the worker (#540), for one log
/// line before its CLI starts: `setup=12ms session=1ms … total=40ms`.
#[derive(Debug)]
pub struct Stages {
    start: Instant,
    last: Instant,
    parts: Vec<(&'static str, Duration)>,
}

impl Stages {
    pub fn start() -> Self {
        Self::start_at(Instant::now())
    }

    pub fn start_at(at: Instant) -> Self {
        Stages {
            start: at,
            last: at,
            parts: Vec::new(),
        }
    }

    /// The stage `name` ended now.
    pub fn mark(&mut self, name: &'static str) {
        self.mark_at(name, Instant::now());
    }

    pub fn mark_at(&mut self, name: &'static str, at: Instant) {
        self.parts
            .push((name, at.saturating_duration_since(self.last)));
        self.last = at;
    }

    /// Time since [`Self::start`].
    pub fn total(&self) -> Duration {
        self.last.saturating_duration_since(self.start)
    }

    /// `name=Nms` for every stage, then `total=Nms`.
    pub fn line(&self) -> String {
        let mut out: Vec<String> = self
            .parts
            .iter()
            .map(|(n, d)| format!("{n}={}ms", d.as_millis()))
            .collect();
        out.push(format!("total={}ms", self.total().as_millis()));
        out.join(" ")
    }
}

/// Run outcome of an assistant turn whose CLI exited cleanly without an answer.
pub const EMPTY_REPLY_OUTCOME: &str = "empty_reply";

/// Earlier exchanges carried into a fresh session.
const SUMMARY_TURNS: usize = 4;
/// Per user message / per answer in the summary (characters).
const SUMMARY_ITEM_CHARS: usize = 300;

/// True when the run left answer text (prose or `ATR:` lines) for the chat.
pub fn run_has_answer(events: &[EventRow]) -> bool {
    crate::handoff::last_assistant_text(events).is_some_and(|t| !t.trim().is_empty())
}

/// How long a chat session may sit idle and still be resumed: the smaller of
/// `[telegram.assistant] session_max_idle` and the provider's prompt-cache
/// lifetime (`cache_window`, or the keep-warm ttl). Resuming past the cache
/// window re-reads the whole session cold; a fresh session with a short
/// summary is cheaper (#400 prompt caching). Zero `session_max_idle` turns
/// the age rule off.
pub fn resume_window(session_max_idle: Duration, cache_lifetime: Duration) -> Duration {
    if session_max_idle.is_zero() || cache_lifetime.is_zero() {
        return session_max_idle;
    }
    session_max_idle.min(cache_lifetime)
}

/// Why a stored session must not be resumed, or `None` to resume it.
/// `idle` is the time since the session's last run (or warm ping) ended;
/// `prev_prefix` is the prefix hash that session last ran with.
pub fn stale_reason(
    idle: Option<Duration>,
    max_idle: Duration,
    prev_prefix: Option<&str>,
    prefix: &str,
) -> Option<String> {
    if let Some(idle) = idle {
        if !max_idle.is_zero() && idle > max_idle {
            return Some(format!(
                "idle {} (session_max_idle {})",
                crate::duration::format_duration(idle),
                crate::duration::format_duration(max_idle)
            ));
        }
    }
    match prev_prefix {
        Some(prev) if !prev.is_empty() && prev != prefix => Some("prompt prefix changed".into()),
        _ => None,
    }
}

/// Time from the end of the session's last run (or a later warm ping) to `now`.
pub fn session_idle(
    db: &Db,
    key: &str,
    provider: &str,
    session: &str,
    now: jiff::Timestamp,
) -> Option<Duration> {
    let prev = db.last_session_run(session, provider, 0).ok().flatten()?;
    let ended = crate::rfc3339::parse(&prev.ended)?;
    let warm = db
        .last_warm_keepwarm_ping(key, provider, session, &prev.ended)
        .ok()
        .flatten()
        .as_deref()
        .and_then(crate::rfc3339::parse);
    let from = warm.map_or(ended, |w| w.max(ended));
    Duration::try_from(now.duration_since(from)).ok()
}

/// Short summary of the chat's last few answered turns, for a fresh session
/// (stale session or provider switch). `None` when there is nothing to carry.
pub fn context_summary(db: &Db, key: &str, except_run: i64) -> Option<String> {
    let runs = db.list_runs(Some(key)).ok()?;
    let mut turns: Vec<(String, String)> = Vec::new();
    for run in runs.iter().rev() {
        if turns.len() >= SUMMARY_TURNS {
            break;
        }
        if run.id == except_run || run.outcome.as_deref() != Some("success") {
            continue;
        }
        let events = db.events_for_run(run.id).unwrap_or_default();
        let Some(answer) = crate::handoff::last_assistant_text(&events) else {
            continue;
        };
        let asked = db
            .messages_for_run(run.id)
            .unwrap_or_default()
            .into_iter()
            .map(|m| m.body)
            .collect::<Vec<_>>()
            .join("\n");
        turns.push((asked, answer));
    }
    if turns.is_empty() {
        return None;
    }
    turns.reverse();
    let mut out = String::from(
        "## Earlier in this chat (short summary; the previous CLI session was not resumed)\n",
    );
    for (asked, answer) in turns {
        out.push_str(&format!(
            "- user: {}\n  you: {}\n",
            one_line(&asked),
            one_line(&answer)
        ));
    }
    out.push_str("Answer the new message below; use the summary only as background.\n");
    Some(out)
}

fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= SUMMARY_ITEM_CHARS {
        return flat;
    }
    let mut cut: String = flat.chars().take(SUMMARY_ITEM_CHARS).collect();
    cut.push('…');
    cut
}

/// Chat text for an assistant turn that did not answer and is not retried.
pub fn not_answered_text(outcome: &str) -> String {
    match outcome {
        "stalled" | "run_timeout" => "assistant timed out. Try again or /status.".into(),
        EMPTY_REPLY_OUTCOME => {
            "assistant gave an empty answer. Try again, or /new for a fresh chat.".into()
        }
        other => format!("assistant run {other}. Try again or /status."),
    }
}

/// Chat text when the turn was queued again (next provider, a fresh session,
/// or a wait for a provider to come back).
pub fn retrying_text(provider: &str, outcome: &str) -> String {
    let why = match outcome {
        EMPTY_REPLY_OUTCOME => "gave an empty answer",
        "limit" => "hit a usage limit",
        "auth" => "is not logged in",
        "unavailable" => "is unavailable",
        _ => "did not finish",
    };
    format!("{provider} {why}; trying again…")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(raw: &str) -> EventRow {
        EventRow {
            run_id: 1,
            kind: String::new(),
            raw: raw.to_string(),
        }
    }

    #[test]
    fn stages_name_each_part_and_the_total() {
        let t0 = Instant::now();
        let mut s = Stages::start_at(t0);
        s.mark_at("setup", t0 + Duration::from_millis(12));
        s.mark_at("snapshot", t0 + Duration::from_millis(40));
        assert_eq!(s.line(), "setup=12ms snapshot=28ms total=40ms");
        assert_eq!(s.total(), Duration::from_millis(40));
    }

    #[test]
    fn grok_run_without_text_has_no_answer() {
        // Run 743 (#400): thoughts, a tool call, usage, end; no text delta.
        let events = vec![
            ev(r#"{"type":"thought","data":"the user says hello"}"#),
            ev(r#"{"type":"tool_call","name":"read_file"}"#),
            ev(r#"{"type":"usage","usage":{"input_tokens":12000}}"#),
            ev(r#"{"type":"end","usage":{"input_tokens":12000}}"#),
        ];
        assert!(!run_has_answer(&events));
        assert!(!run_has_answer(&[]));
        let answered = vec![
            ev(r#"{"type":"text","data":"Hi! I can"}"#),
            ev(r#"{"type":"text","data":" help."}"#),
            ev(r#"{"type":"end","usage":{"input_tokens":1}}"#),
        ];
        assert!(run_has_answer(&answered));
        let blank = vec![ev(r#"{"type":"text","data":"  \n"}"#)];
        assert!(!run_has_answer(&blank));
    }

    #[test]
    fn stale_by_idle_or_prefix() {
        let hour = Duration::from_secs(3600);
        assert_eq!(
            stale_reason(Some(Duration::from_secs(105 * 3600)), hour, Some("a"), "a").as_deref(),
            Some("idle 105h (session_max_idle 1h)")
        );
        assert_eq!(
            stale_reason(Some(Duration::from_secs(60)), hour, Some("a"), "b").as_deref(),
            Some("prompt prefix changed")
        );
        assert_eq!(
            stale_reason(Some(Duration::from_secs(60)), hour, Some("a"), "a"),
            None
        );
        // Zero = never by age; no earlier run = nothing to compare.
        assert_eq!(
            stale_reason(
                Some(Duration::from_secs(9 * 3600)),
                Duration::ZERO,
                None,
                "a"
            ),
            None
        );
        assert_eq!(stale_reason(None, hour, Some(""), "a"), None);
    }

    #[test]
    fn resume_window_is_the_shorter_of_idle_and_cache() {
        let m = |s| Duration::from_secs(s);
        assert_eq!(resume_window(m(3600), m(300)), m(300), "claude 5m cache");
        assert_eq!(resume_window(m(3600), m(3600)), m(3600));
        assert_eq!(resume_window(m(600), m(3600)), m(600));
        assert_eq!(
            resume_window(Duration::ZERO, m(300)),
            Duration::ZERO,
            "age rule off"
        );
        assert_eq!(resume_window(m(3600), Duration::ZERO), m(3600));
    }

    #[test]
    fn chat_texts_never_say_success() {
        assert!(not_answered_text(EMPTY_REPLY_OUTCOME).contains("empty answer"));
        assert!(not_answered_text("stalled").contains("timed out"));
        assert_eq!(
            retrying_text("grok", EMPTY_REPLY_OUTCOME),
            "grok gave an empty answer; trying again…"
        );
        assert_eq!(
            retrying_text("grok", "limit"),
            "grok hit a usage limit; trying again…"
        );
        let long = "word ".repeat(200);
        assert!(one_line(&long).ends_with('…'));
        assert_eq!(one_line("a\n  b"), "a b");
    }
}

//! Automations for the assistant (#402, part B): reminders first ("remind
//! me at 17:00 to …"), kept in the state db of the process that runs the
//! chat bot and sent by its notify tick to the chat or thread that asked.
//!
//! Optional and off by default (`[telegram.automations] enabled = false`).
//! With it off nothing here runs: the table is never created, read or
//! written, and the tick returns before any read. A reminder is plain text
//! from atr: no LLM runs for it, so it uses no tokens and no slot.

use crate::config::Config;
use anyhow::{bail, Result};
use jiff::Timestamp;

/// Longest stored text, in characters.
pub const TEXT_MAX: usize = 1000;
/// At most this many automations fire in one tick (the rest on the next).
const FIRE_PER_TICK: usize = 20;
/// A reminder sent this much after its time says it is late.
const LATE_AFTER_SECS: i64 = 120;
/// A reminder may be set at most this far ahead.
const MAX_AHEAD_DAYS: i64 = 366;
/// Meta key of the last error of the automations tick, for `atr doctor`.
pub const LAST_ERROR_KEY: &str = "automations.last_error";

pub fn enabled(cfg: &Config) -> bool {
    cfg.telegram.automations.enabled
}

/// What an automation does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Send a text at a time.
    Remind,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Remind => "remind",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "remind" => Some(Kind::Remind),
            _ => None,
        }
    }
}

/// Where an automation stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Active,
    Done,
    Cancelled,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Active => "active",
            State::Done => "done",
            State::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<State> {
        match s {
            "active" => Some(State::Active),
            "done" => Some(State::Done),
            "cancelled" => Some(State::Cancelled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Automation {
    pub id: i64,
    pub kind: Kind,
    /// How it was asked for (`17:00`, `in 30m`), for the list.
    pub spec: String,
    pub text: String,
    /// The chat or thread it answers in (`tg:<chat>`, `sl:<channel>[/<thread>]`).
    pub origin: String,
    pub state: State,
    pub next_at: Option<String>,
    pub fired_at: Option<String>,
    pub fired_count: i64,
    pub created: String,
    pub updated: String,
}

/// Text as it is stored: trimmed, token-shaped strings replaced, cut.
pub fn clean(text: &str, max: usize) -> String {
    crate::items::clean(text, max)
}

/// `1h30m`, `45m`, `2h`, `90s`, `1d`: the sum of number+unit pairs.
fn parse_span(s: &str) -> Option<i64> {
    let mut total: i64 = 0;
    let mut num = String::new();
    let mut any = false;
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: i64 = num.parse().ok()?;
        num.clear();
        let mult = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86400,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(mult)?)?;
        any = true;
    }
    (any && num.is_empty() && total > 0).then_some(total)
}

fn parse_hm(s: &str) -> Option<jiff::civil::Time> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (i8, i8) = (h.parse().ok()?, m.parse().ok()?);
    jiff::civil::Time::new(h, m, 0, 0).ok()
}

/// When a reminder is due, read from the front of `text`, and the rest (the
/// reminder's own text). Times are in the display time zone. Takes, after
/// an optional `me` and `at`:
/// `in 30m` / `in 1h30m`; `17:00` (today, or tomorrow when it has passed);
/// `today 17:00`; `tomorrow 09:00`; `2026-12-24 09:00`. A leading `to` of
/// the rest is dropped ("remind me at 17:00 to call back").
pub fn parse_when(
    text: &str,
    tz: &crate::tz::DisplayTz,
    now: Timestamp,
) -> Result<(Timestamp, String, String)> {
    let mut words: Vec<&str> = text.split_whitespace().collect();
    if words.first().is_some_and(|w| w.eq_ignore_ascii_case("me")) {
        words.remove(0);
    }
    if words.first().is_some_and(|w| w.eq_ignore_ascii_case("at")) {
        words.remove(0);
    }
    let first = words.first().copied().unwrap_or("").to_ascii_lowercase();
    let today = tz.local(now).date();
    let (at, used) = if first == "in" {
        let Some(secs) = words
            .get(1)
            .and_then(|w| parse_span(&w.to_ascii_lowercase()))
        else {
            bail!("say how long: in 30m, in 2h, in 1h30m");
        };
        if secs > MAX_AHEAD_DAYS * 86400 {
            bail!("that is too far ahead (at most {MAX_AHEAD_DAYS} days)");
        }
        let Ok(at) = now.checked_add(jiff::SignedDuration::from_secs(secs)) else {
            bail!("that is too far ahead (at most {MAX_AHEAD_DAYS} days)");
        };
        (at, 2)
    } else if let Some(t) = parse_hm(&first) {
        let mut at = tz.instant(today.to_datetime(t))?;
        if at <= now {
            at = tz.instant(today.tomorrow()?.to_datetime(t))?;
        }
        (at, 1)
    } else if first == "today" || first == "tomorrow" {
        let Some(t) = words.get(1).and_then(|w| parse_hm(w)) else {
            bail!("say a time: {first} 09:00");
        };
        let day = if first == "today" {
            today
        } else {
            today.tomorrow()?
        };
        (tz.instant(day.to_datetime(t))?, 2)
    } else if let Ok(day) = first.parse::<jiff::civil::Date>() {
        let Some(t) = words.get(1).and_then(|w| parse_hm(w)) else {
            bail!("say a time: {first} 09:00");
        };
        (tz.instant(day.to_datetime(t))?, 2)
    } else {
        bail!("say when: 17:00, tomorrow 09:00, 2026-12-24 09:00 or in 30m");
    };
    if at <= now {
        bail!("that time has passed");
    }
    if (at - now).as_secs() > MAX_AHEAD_DAYS * 86400 {
        bail!("that is too far ahead (at most {MAX_AHEAD_DAYS} days)");
    }
    let spec = words[..used].join(" ");
    let mut rest: Vec<&str> = words[used..].to_vec();
    if rest.first().is_some_and(|w| w.eq_ignore_ascii_case("to")) {
        rest.remove(0);
    }
    let rest = rest.join(" ");
    if rest.trim().is_empty() {
        bail!("say what to remind you of");
    }
    Ok((at, spec, rest))
}

/// Whether `text` starts like a reminder time (after an optional `me` and
/// `at`), without a clock: for a Slack plain word (`remind me at 17:00 …`),
/// so `remind me what we did` stays chat.
pub fn looks_like_when(text: &str) -> bool {
    let mut words = text
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .skip_while(|w| w == "me")
        .peekable();
    if words.peek().is_some_and(|w| w == "at") {
        words.next();
    }
    let first = words.next().unwrap_or_default();
    let second = words.next().unwrap_or_default();
    match first.as_str() {
        "in" => parse_span(&second).is_some(),
        "today" | "tomorrow" => parse_hm(&second).is_some(),
        _ => {
            parse_hm(&first).is_some()
                || (first.parse::<jiff::civil::Date>().is_ok() && parse_hm(&second).is_some())
        }
    }
}

/// `2h 10m`, `45m`, `3d 4h`: how long until `at`, for a reply.
pub fn until(now: Timestamp, at: Timestamp) -> String {
    let secs = (at - now).as_secs().max(0);
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    match (d, h, m) {
        (0, 0, 0) => "under a minute".into(),
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

/// One notify tick: send every reminder that is due to its chat, then mark
/// it done. Off, this returns before any read. Errors are logged and kept
/// for `atr doctor`. A reminder is marked sent before it is sent, so it
/// goes at most once: a send that Telegram or Slack drops is not retried.
pub fn on_tick(shared: &crate::app::Shared) {
    let cfg = shared.config.read().unwrap().clone();
    if !enabled(&cfg) {
        return;
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fire_due(shared, &cfg)));
    let err = match run {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "the automations tick panicked".to_string(),
    };
    tracing::warn!("automations: tick failed: {err}");
    let _ = shared.db.meta_set(
        LAST_ERROR_KEY,
        &format!("{} {}", crate::db::now_rfc3339(), clean(&err, 300)),
    );
}

fn fire_due(shared: &crate::app::Shared, cfg: &Config) -> Result<()> {
    let now = Timestamp::now();
    for a in shared
        .db
        .automations_due(&crate::rfc3339::millis(now), FIRE_PER_TICK)?
    {
        // Marked first: a send never repeats, even when it fails.
        if !shared.db.automation_fired(a.id, None)? {
            continue;
        }
        let due = a.next_at.as_deref().and_then(crate::rfc3339::parse);
        let late = due
            .filter(|d| (now - *d).as_secs() > LATE_AFTER_SECS)
            .map(|d| {
                format!(
                    "\n(late: it was due at {})",
                    cfg.display_timezone.format_short(d)
                )
            })
            .unwrap_or_default();
        let text = format!("⏰ Reminder #{}: {}{late}", a.id, a.text);
        crate::telegram::send_to_origin(cfg, &a.origin, &text);
    }
    Ok(())
}

/// `atr doctor` detail while automations are on: how many are active, and
/// the last tick error of the last 24 hours (a warning, never a failure).
pub fn doctor_detail(cfg: &Config) -> Option<Result<String, String>> {
    if !enabled(cfg) || !cfg.state_db.exists() {
        return None;
    }
    let read = crate::db::Db::open(&cfg.state_db)
        .and_then(|db| Ok((db.automations_active()?, db.meta_get(LAST_ERROR_KEY)?)));
    Some(match read {
        Ok((n, last)) => {
            let line = format!("automations: {n} active");
            match last.and_then(|l| crate::items::recent_error(&l, Timestamp::now())) {
                Some(e) => Err(format!("{line}; last error (last 24 hours): {e}")),
                None => Ok(line),
            }
        }
        Err(e) => Err(format!("automations cannot be read: {e:#}")),
    })
}

/// Stable instructions for the assistant while automations are on (part of
/// the cached prompt prefix; absent while off).
pub const PROMPT_INSTRUCTIONS: &str = "\n## Reminders\n\
When the owner asks to be reminded of something at a time, add `ATR: /remind <when> <text>`; <when> is \
`17:00`, `tomorrow 09:00`, `2026-12-24 09:00` or `in 30m` (times in the display time zone). atr sends the \
reminder to this chat itself, with no turn of yours. `ATR: /automations` lists them.\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn tz(name: &str) -> crate::tz::DisplayTz {
        crate::tz::DisplayTz::parse(name).unwrap()
    }

    #[test]
    fn spans_add_up_and_reject_junk() {
        assert_eq!(parse_span("30m"), Some(1800));
        assert_eq!(parse_span("1h30m"), Some(5400));
        assert_eq!(parse_span("2d"), Some(172800));
        assert_eq!(parse_span("90s"), Some(90));
        assert_eq!(parse_span("30"), None);
        assert_eq!(parse_span("0m"), None);
        assert_eq!(parse_span("5x"), None);
        assert_eq!(parse_span(""), None);
    }

    #[test]
    fn when_reads_times_in_the_display_zone() {
        // 10:00 UTC is 14:00 in Dubai.
        let now = crate::clock::utc(2026, 12, 12, 10, 0, 0);
        let dubai = tz("Asia/Dubai");
        let (at, spec, text) = parse_when("me at 17:00 to call back", &dubai, now).unwrap();
        assert_eq!(at, crate::clock::utc(2026, 12, 12, 13, 0, 0));
        assert_eq!((spec.as_str(), text.as_str()), ("17:00", "call back"));
        // A time that has passed today is tomorrow.
        let (at, _, _) = parse_when("09:00 standup", &dubai, now).unwrap();
        assert_eq!(at, crate::clock::utc(2026, 12, 13, 5, 0, 0));
        let (at, spec, text) = parse_when("in 1h30m check the build", &dubai, now).unwrap();
        assert_eq!(at, crate::clock::utc(2026, 12, 12, 11, 30, 0));
        assert_eq!(
            (spec.as_str(), text.as_str()),
            ("in 1h30m", "check the build")
        );
        let (at, _, _) = parse_when("tomorrow 09:00 x", &dubai, now).unwrap();
        assert_eq!(at, crate::clock::utc(2026, 12, 13, 5, 0, 0));
        let (at, _, _) = parse_when("2026-12-24 09:00 gifts", &tz("UTC"), now).unwrap();
        assert_eq!(at, crate::clock::utc(2026, 12, 24, 9, 0, 0));
        for bad in [
            "",
            "soon call",
            "in x call",
            "17:00",
            "today 08:00 too late",
            "2026-12-01 09:00 past",
            "in 3000000d far",
            "in 99999999999999h far",
            "in 400d far",
            "2030-01-01 09:00 far",
            "25:00 x",
            "tomorrow call",
        ] {
            assert!(parse_when(bad, &dubai, now).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_reminder_word_needs_a_time() {
        for yes in [
            "me at 17:00 to call",
            "in 30m check",
            "me tomorrow 09:00 x",
            "2026-12-24 09:00 gifts",
            "17:00 x",
        ] {
            assert!(looks_like_when(yes), "{yes}");
        }
        for no in ["me what we did", "in a bit", "tomorrow please", "", "me"] {
            assert!(!looks_like_when(no), "{no}");
        }
    }

    #[test]
    fn until_reads_short() {
        let now = crate::clock::utc(2026, 12, 12, 10, 0, 0);
        let at = |s: i64| now + jiff::SignedDuration::from_secs(s);
        assert_eq!(until(now, at(30)), "under a minute");
        assert_eq!(until(now, at(45 * 60)), "45m");
        assert_eq!(until(now, at(2 * 3600)), "2h");
        assert_eq!(until(now, at(2 * 3600 + 600)), "2h 10m");
        assert_eq!(until(now, at(3 * 86400 + 4 * 3600)), "3d 4h");
    }
}

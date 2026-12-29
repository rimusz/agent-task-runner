//! Automations for the assistant (#402, part B): reminders first ("remind
//! me at 17:00 to …"), kept in the state db of the process that runs the
//! chat bot and sent by its notify tick to the chat or thread that asked.
//!
//! Optional and off by default (`[telegram.automations] enabled = false`).
//! With it off nothing here runs: the table is never created, read or
//! written, and the tick returns before any read. A reminder is plain text
//! from atr: no LLM runs for it, so it uses no tokens and no slot.

use crate::config::Config;
use crate::util::ResultLogExt;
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
    /// Tell the chat when a task ends (`spec` is the task key).
    WhenTask,
    /// Tell the chat when a pull request's checks are all green, or it
    /// failed, was merged or closed (`spec` is its URL).
    WhenPr,
    /// Send a text on a repeating schedule (`spec` is the schedule).
    Every,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Remind => "remind",
            Kind::WhenTask => "when_task",
            Kind::WhenPr => "when_pr",
            Kind::Every => "every",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "remind" => Some(Kind::Remind),
            "when_task" => Some(Kind::WhenTask),
            "when_pr" => Some(Kind::WhenPr),
            "every" => Some(Kind::Every),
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
    /// The roster bot it belongs to (#673); empty = the default assistant.
    pub bot: String,
}

/// The bots whose automations this process sends (#673): the default
/// assistant and every `[[telegram.bot]]`. One of a bot that is gone from
/// the config stays in the db, unsent, until a bot of that name is back.
pub fn sending_bots(cfg: &Config) -> Vec<&str> {
    std::iter::once(crate::config::DEFAULT_BOT)
        .chain(cfg.telegram.bots.iter().map(|b| b.name.as_str()))
        .collect()
}

/// Whether `bot` is configured in the live config right now (#673; always
/// for the default assistant). Checked just before a due row is marked
/// fired: a reload during a tick may have removed the bot, and its row must
/// then stay unsent rather than be used up.
fn bot_still_there(shared: &crate::app::Shared, bot: &str) -> bool {
    bot == crate::config::DEFAULT_BOT || shared.config.read().bot(bot).is_some()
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
    let cfg = shared.config.snapshot();
    if !enabled(&cfg) {
        return;
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fire_due(shared, &cfg)?;
        fire_every(shared, &cfg)?;
        check_prs(shared, &cfg)?;
        catch_up_task_waits(shared, &cfg)
    }));
    let err = match run {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "the automations tick panicked".to_string(),
    };
    tracing::warn!("automations: tick failed: {err}");
    shared
        .db
        .meta_set(
            LAST_ERROR_KEY,
            &format!("{} {}", crate::db::now_rfc3339(), clean(&err, 300)),
        )
        .or_log("db.meta_set");
}

fn fire_due(shared: &crate::app::Shared, cfg: &Config) -> Result<()> {
    let now = Timestamp::now();
    for a in shared.db.automations_due(
        Kind::Remind,
        &crate::rfc3339::millis(now),
        FIRE_PER_TICK,
        &sending_bots(cfg),
    )? {
        // Marked first: a send never repeats, even when it fails.
        if !bot_still_there(shared, &a.bot)
            || !shared
                .db
                .automation_fired(a.id, a.next_at.as_deref(), None)?
        {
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
        crate::telegram::send_automation(shared, cfg, &a, &text);
    }
    Ok(())
}

/// The shortest repeat of an interval schedule.
const EVERY_MIN_SECS: i64 = 15 * 60;
/// The longest repeat of an interval schedule.
const EVERY_MAX_SECS: i64 = 7 * 86400;

/// A repeating schedule, in the display time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    /// Every day at a time.
    Daily(jiff::civil::Time),
    /// Monday to Friday at a time.
    Weekdays(jiff::civil::Time),
    /// One day of the week at a time.
    Weekly(jiff::civil::Weekday, jiff::civil::Time),
    /// Every so many seconds (15m to 7d).
    Interval(i64),
}

fn weekday_of(s: &str) -> Option<jiff::civil::Weekday> {
    use jiff::civil::Weekday::*;
    Some(match s {
        "monday" | "mon" => Monday,
        "tuesday" | "tue" | "tues" => Tuesday,
        "wednesday" | "wed" => Wednesday,
        "thursday" | "thu" | "thurs" => Thursday,
        "friday" | "fri" => Friday,
        "saturday" | "sat" => Saturday,
        "sunday" | "sun" => Sunday,
        _ => return None,
    })
}

fn weekday_name(w: jiff::civil::Weekday) -> &'static str {
    use jiff::civil::Weekday::*;
    match w {
        Monday => "monday",
        Tuesday => "tuesday",
        Wednesday => "wednesday",
        Thursday => "thursday",
        Friday => "friday",
        Saturday => "saturday",
        Sunday => "sunday",
    }
}

fn hm(t: jiff::civil::Time) -> String {
    format!("{:02}:{:02}", t.hour(), t.minute())
}

impl Schedule {
    /// A schedule from the front of `words` and how many words it used:
    /// `day 09:00` (also `daily`), `weekday 09:00` (Monday to Friday),
    /// `monday 10:00` (any day, short names too), or `2h` / `30m` / `1h30m`
    /// (15 minutes to 7 days). An `at` before the time is read too.
    fn parse_words(words: &[String]) -> Result<(Schedule, usize)> {
        let first = words.first().map(String::as_str).unwrap_or("");
        let time_at = |i: usize| -> Result<(jiff::civil::Time, usize)> {
            let (j, w) = match words.get(i).map(String::as_str) {
                Some("at") => (i + 1, words.get(i + 1)),
                _ => (i, words.get(i)),
            };
            match w.and_then(|w| parse_hm(w)) {
                Some(t) => Ok((t, j + 1)),
                None => bail!("say a time: {first} 09:00"),
            }
        };
        match first {
            "day" | "daily" => {
                let (t, n) = time_at(1)?;
                Ok((Schedule::Daily(t), n))
            }
            "weekday" | "weekdays" => {
                let (t, n) = time_at(1)?;
                Ok((Schedule::Weekdays(t), n))
            }
            w if weekday_of(w).is_some() => {
                let (t, n) = time_at(1)?;
                Ok((Schedule::Weekly(weekday_of(w).unwrap(), t), n))
            }
            w => match parse_span(w) {
                Some(s) if s % 60 != 0 => bail!("repeat in whole minutes: 15m, 1h30m"),
                Some(s) if (EVERY_MIN_SECS..=EVERY_MAX_SECS).contains(&s) => {
                    Ok((Schedule::Interval(s), 1))
                }
                Some(_) => bail!("repeat between every 15m and every 7d"),
                None => bail!("say how often: day 09:00, weekday 09:00, monday 10:00 or 2h"),
            },
        }
    }

    /// How it is stored and shown: `day 09:00`, `weekday 09:00`,
    /// `monday 10:00`, `2h` (`90m` for an odd interval).
    pub fn spec(&self) -> String {
        match self {
            Schedule::Daily(t) => format!("day {}", hm(*t)),
            Schedule::Weekdays(t) => format!("weekday {}", hm(*t)),
            Schedule::Weekly(w, t) => format!("{} {}", weekday_name(*w), hm(*t)),
            Schedule::Interval(s) if s % 86400 == 0 => format!("{}d", s / 86400),
            Schedule::Interval(s) if s % 3600 == 0 => format!("{}h", s / 3600),
            Schedule::Interval(s) => format!("{}m", s / 60),
        }
    }

    /// Read back a stored [`Schedule::spec`].
    pub fn from_spec(spec: &str) -> Option<Schedule> {
        let words: Vec<String> = spec
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        match Schedule::parse_words(&words) {
            Ok((s, n)) if n == words.len() => Some(s),
            _ => None,
        }
    }

    /// The first time strictly after `after`.
    pub fn next_after(&self, tz: &crate::tz::DisplayTz, after: Timestamp) -> Result<Timestamp> {
        use jiff::civil::Weekday;
        let (time, fits): (jiff::civil::Time, Box<dyn Fn(Weekday) -> bool>) = match *self {
            Schedule::Interval(s) => {
                return Ok(after.checked_add(jiff::SignedDuration::from_secs(s))?);
            }
            Schedule::Daily(t) => (t, Box::new(|_| true)),
            Schedule::Weekdays(t) => (
                t,
                Box::new(|w| !matches!(w, Weekday::Saturday | Weekday::Sunday)),
            ),
            Schedule::Weekly(day, t) => (t, Box::new(move |w| w == day)),
        };
        let mut day = tz.local(after).date();
        for _ in 0..9 {
            if fits(day.weekday()) {
                let at = tz.instant(day.to_datetime(time))?;
                if at > after {
                    return Ok(at);
                }
            }
            day = day.tomorrow()?;
        }
        bail!("no next time for {}", self.spec())
    }

    /// Plain words: `every day at 09:00`, `every weekday at 09:00`,
    /// `every monday at 10:00`, `every 2h`.
    pub fn words(&self) -> String {
        match self {
            Schedule::Daily(t) => format!("every day at {}", hm(*t)),
            Schedule::Weekdays(t) => format!("every weekday at {}", hm(*t)),
            Schedule::Weekly(w, t) => format!("every {} at {}", weekday_name(*w), hm(*t)),
            Schedule::Interval(_) => format!("every {}", self.spec()),
        }
    }
}

/// A schedule from the front of `text` and the rest (the text to send); a
/// leading `to` of the rest is dropped.
pub fn parse_every(text: &str) -> Result<(Schedule, String)> {
    let words: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    let lower: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
    let (schedule, used) = Schedule::parse_words(&lower)?;
    let mut rest: Vec<&str> = words[used..].iter().map(String::as_str).collect();
    if rest.first().is_some_and(|w| w.eq_ignore_ascii_case("to")) {
        rest.remove(0);
    }
    let rest = rest.join(" ");
    if rest.trim().is_empty() {
        bail!("say what to send");
    }
    Ok((schedule, rest))
}

/// Whether `text` starts like a schedule (for a Slack plain word `every …`;
/// "every time I ask" stays chat).
pub fn looks_like_schedule(text: &str) -> bool {
    let lower: Vec<String> = text
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    Schedule::parse_words(&lower).is_ok()
}

fn fire_every(shared: &crate::app::Shared, cfg: &Config) -> Result<()> {
    let now = Timestamp::now();
    for a in shared.db.automations_due(
        Kind::Every,
        &crate::rfc3339::millis(now),
        FIRE_PER_TICK,
        &sending_bots(cfg),
    )? {
        // The next time counts from now: after downtime it is sent once,
        // never once for every time it missed.
        let next = Schedule::from_spec(&a.spec)
            .and_then(|s| s.next_after(&cfg.display_timezone, now).ok())
            .map(crate::rfc3339::millis);
        if !bot_still_there(shared, &a.bot)
            || !shared
                .db
                .automation_fired(a.id, a.next_at.as_deref(), next.as_deref())?
        {
            continue;
        }
        let text = format!("🔁 #{}: {}", a.id, a.text);
        crate::telegram::send_automation(shared, cfg, &a, &text);
    }
    Ok(())
}

/// How long a pull request wait goes on before it gives up.
const PR_WAIT_DAYS: i64 = 14;
/// At most this many pull requests are checked in one tick (each is one
/// `gh` call; the rest wait for the next tick).
const PR_CHECKS_PER_TICK: usize = 3;

/// A pull request reference as a URL: a GitHub pull request URL,
/// `owner/repo#12`, `<[[repo]] name>#12`, or `#12` when exactly one
/// `[[repo]]` has a GitHub slug.
pub fn parse_pr_ref(cfg: &Config, text: &str) -> Result<String> {
    let t = text.trim().trim_end_matches('/');
    if let Some(rest) = t.strip_prefix("https://github.com/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if let [owner, repo, "pull", n, ..] = parts.as_slice() {
            if let (Ok(n), true) = (n.parse::<u64>(), slug_ok(&format!("{owner}/{repo}"))) {
                return Ok(format!("https://github.com/{owner}/{repo}/pull/{n}"));
            }
        }
        bail!("not a pull request URL");
    }
    let Some((repo, n)) = t.rsplit_once('#') else {
        bail!("say which pull request: owner/repo#12, <repo>#12, #12 or its URL");
    };
    let Ok(n) = n.parse::<u64>() else {
        bail!("say which pull request: owner/repo#12, <repo>#12, #12 or its URL");
    };
    let slug = if repo.contains('/') {
        repo.to_string()
    } else if repo.is_empty() {
        let slugs: Vec<String> = cfg
            .effective_repos()
            .into_iter()
            .map(|r| r.github)
            .filter(|g| !g.trim().is_empty())
            .collect();
        match slugs.as_slice() {
            [one] => one.clone(),
            _ => bail!("more than one repo here: say <repo>#{n} or owner/repo#{n}"),
        }
    } else {
        match cfg.repo_by_name(repo).map(|r| r.github) {
            Some(g) if !g.trim().is_empty() => g,
            _ => bail!("no [[repo]] named {repo} with a GitHub repo"),
        }
    };
    if !slug_ok(&slug) {
        bail!("not a GitHub repo: {slug}");
    }
    Ok(format!("https://github.com/{slug}/pull/{n}"))
}

/// `owner/repo`: two parts of letters, digits, `-`, `_` and `.`, neither
/// empty nor a dot path.
fn slug_ok(slug: &str) -> bool {
    let parts: Vec<&str> = slug.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && !p.chars().all(|c| c == '.')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
}

/// `owner/repo#12` for a pull request URL (for messages).
pub fn pr_short(url: &str) -> String {
    url.strip_prefix("https://github.com/")
        .map(|r| r.replacen("/pull/", "#", 1))
        .unwrap_or_else(|| url.to_string())
}

/// Where a pull request stands for a wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrOutcome {
    /// Checks still running (or none yet): keep waiting.
    Pending,
    /// Every check and commit status passed.
    Green {
        checks: usize,
        sha: String,
    },
    /// Every check finished and some failed.
    Failed {
        failed: Vec<String>,
        sha: String,
    },
    Merged,
    Closed,
}

/// The outcome from `gh pr view --json state,headRefOid,statusCheckRollup`.
pub fn pr_outcome_from_json(v: &serde_json::Value) -> PrOutcome {
    match v.get("state").and_then(|s| s.as_str()) {
        Some("MERGED") => return PrOutcome::Merged,
        Some("CLOSED") => return PrOutcome::Closed,
        _ => {}
    }
    let sha: String = v
        .get("headRefOid")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .chars()
        .take(7)
        .collect();
    let rollup = v
        .get("statusCheckRollup")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    if rollup.is_empty() {
        return PrOutcome::Pending;
    }
    let mut failed = Vec::new();
    let mut pending = false;
    for c in &rollup {
        let name = c
            .get("name")
            .or_else(|| c.get("context"))
            .and_then(|x| x.as_str())
            .unwrap_or("check")
            .to_string();
        if c.get("context").and_then(|x| x.as_str()).is_some() {
            match c.get("state").and_then(|x| x.as_str()).unwrap_or("") {
                "SUCCESS" => {}
                "PENDING" | "EXPECTED" | "" => pending = true,
                _ => failed.push(name),
            }
        } else {
            let status = c.get("status").and_then(|x| x.as_str()).unwrap_or("");
            let concl = c.get("conclusion").and_then(|x| x.as_str()).unwrap_or("");
            if status != "COMPLETED" {
                pending = true;
            } else if !matches!(concl, "SUCCESS" | "NEUTRAL" | "SKIPPED") {
                failed.push(name);
            }
        }
    }
    if pending {
        PrOutcome::Pending
    } else if failed.is_empty() {
        PrOutcome::Green {
            checks: rollup.len(),
            sha,
        }
    } else {
        PrOutcome::Failed { failed, sha }
    }
}

/// One `gh pr view` for a wait; `None` when it cannot be read (checked
/// again next time).
fn pr_outcome(cfg: &Config, config_path: &std::path::Path, url: &str) -> Option<PrOutcome> {
    let slug = url
        .strip_prefix("https://github.com/")?
        .split("/pull/")
        .next()?
        .to_string();
    let cli = if cfg.github.cli.trim().is_empty() {
        "gh"
    } else {
        cfg.github.cli.trim()
    };
    let mut cmd = std::process::Command::new(cli);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), Some(&slug));
    cmd.args([
        "pr",
        "view",
        url,
        "--json",
        "state,headRefOid,statusCheckRollup",
    ])
    .stdin(std::process::Stdio::null());
    let out =
        crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(20)).ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(pr_outcome_from_json(&v))
}

/// The message for a finished pull request wait, or `None` to keep waiting.
pub fn pr_message(a: &Automation, outcome: &PrOutcome) -> Option<String> {
    let pr = pr_short(&a.spec);
    let note = if a.text.is_empty() || a.text == a.spec {
        String::new()
    } else {
        format!("\n{}", a.text)
    };
    let line = match outcome {
        PrOutcome::Pending => return None,
        PrOutcome::Green { checks, sha } => {
            format!("🟢 {pr}: all {checks} checks passed (head {sha})")
        }
        PrOutcome::Failed { failed, sha } => format!(
            "🔴 {pr}: {} failed (head {sha}): {}",
            if failed.len() == 1 {
                "1 check".to_string()
            } else {
                format!("{} checks", failed.len())
            },
            failed.join(", ")
        ),
        PrOutcome::Merged => format!("🟣 {pr} was merged"),
        PrOutcome::Closed => format!("⚪ {pr} was closed"),
    };
    Some(format!("🔔 #{} {line}{note}\n{}", a.id, a.spec))
}

fn check_prs(shared: &crate::app::Shared, cfg: &Config) -> Result<()> {
    let now = Timestamp::now();
    let next = crate::rfc3339::millis(
        now + jiff::SignedDuration::try_from(cfg.telegram.automations.pr_check_interval)
            .unwrap_or(jiff::SignedDuration::from_mins(5)),
    );
    for a in shared.db.automations_due(
        Kind::WhenPr,
        &crate::rfc3339::millis(now),
        PR_CHECKS_PER_TICK,
        &sending_bots(cfg),
    )? {
        let expired = crate::rfc3339::parse(&a.created)
            .is_some_and(|c| (now - c).as_secs() > PR_WAIT_DAYS * 86400);
        let msg = if expired {
            Some(format!(
                "🔔 #{} stopped waiting for {} after {PR_WAIT_DAYS} days",
                a.id,
                pr_short(&a.spec)
            ))
        } else {
            pr_outcome(cfg, &shared.config.path, &a.spec).and_then(|o| pr_message(&a, &o))
        };
        match msg {
            Some(text) => {
                if bot_still_there(shared, &a.bot)
                    && shared
                        .db
                        .automation_fired(a.id, a.next_at.as_deref(), None)?
                {
                    crate::telegram::send_automation(shared, cfg, &a, &text);
                }
            }
            None => {
                shared.db.automation_reschedule(a.id, &next)?;
            }
        }
    }
    Ok(())
}

/// The message for a task wait from one of the task's events, or `None`
/// when the event does not end it (a start, a finish with more queued).
pub fn task_message(
    a: &Automation,
    event: crate::notify::Event,
    body: &str,
    task: &crate::db::Task,
) -> Option<String> {
    use crate::notify::Event;
    let key = &task.key;
    let line = match event {
        Event::Finished if matches!(task.status.as_str(), "waiting" | "done") => {
            let head = match crate::lane_verdict::noted_in(body) {
                Some(v) => format!("⚠️ task {key} finished, proof {}", v.as_str()),
                None => format!("✅ task {key} finished"),
            };
            match Some(task.result_pr_url.as_str()).filter(|u| !u.is_empty()) {
                Some(pr) => format!("{head}: {pr}"),
                None => head,
            }
        }
        Event::Failed => format!(
            "❌ task {key} failed: {}",
            body.lines().next().unwrap_or("").trim()
        ),
        Event::NeedsAttention => format!(
            "⚠️ task {key} needs attention: {}",
            body.lines().next().unwrap_or("").trim()
        ),
        Event::Cancelled => format!("✖ task {key} was cancelled"),
        _ => return None,
    };
    let note = if a.text.is_empty() || a.text == a.spec {
        String::new()
    } else {
        format!("\n{}", a.text)
    };
    Some(format!("🔔 #{} {line}{note}\n/task {key}", a.id))
}

/// `meta` key of the text of a `/when task` wait whose end came while its
/// bot was gone from the config (#673).
pub fn missed_key(id: i64) -> String {
    format!("automations.missed.{id}")
}

/// The roster bots' `/when task` waits whose end came while their bot was
/// gone (#673). The event hook marked each (`next_at` = the time of the
/// end, which a task wait never has otherwise) and kept the text it would
/// have sent; once the bot is back the tick sends that text, once. Nothing
/// else is read: a task parked in `waiting` that never sent an end event
/// is not an end. Without a roster this reads nothing.
fn catch_up_task_waits(shared: &crate::app::Shared, cfg: &Config) -> Result<()> {
    if !cfg.has_bots() {
        return Ok(());
    }
    let now = crate::rfc3339::millis(Timestamp::now());
    for a in shared
        .db
        .automations_due(Kind::WhenTask, &now, FIRE_PER_TICK, &sending_bots(cfg))?
    {
        let key = missed_key(a.id);
        let text = shared.db.meta_get(&key)?;
        if !bot_still_there(shared, &a.bot)
            || !shared
                .db
                .automation_fired(a.id, a.next_at.as_deref(), None)?
        {
            continue;
        }
        shared.db.meta_delete(&key).or_log("db.meta_delete");
        let text =
            text.unwrap_or_else(|| format!("🔔 #{} task {} ended\n/task {}", a.id, a.spec, a.spec));
        crate::telegram::send_automation(shared, cfg, &a, &text);
    }
    Ok(())
}

/// Task events for `/when task` waits (called from `scheduler::notify_run`,
/// after items). Off, this returns at once. On, it never fails or panics
/// into the scheduler, and sends on its own thread.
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
    // #673: the bots and their chats as they are now, not as the task's
    // config had them (a reload may have moved a chat to another bot).
    // Its own statement: the read guard must be gone before `snapshot()`
    // takes the same lock again.
    let live_has_bots = shared.config.read().has_bots();
    let live;
    let route = if cfg.has_bots() || live_has_bots {
        live = shared.config.snapshot();
        &live
    } else {
        cfg
    };
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        let sending = sending_bots(route);
        for a in shared
            .db
            .automations_waiting(Kind::WhenTask, &task.key, None)?
        {
            let Some(text) = task_message(&a, event, body, task) else {
                continue;
            };
            if !sending.contains(&a.bot.as_str()) {
                // #673: its bot is gone from the config. Keep the first end
                // and its text (as the first end would have used the wait
                // up); the tick tells it once the bot is back.
                if a.next_at.is_none() {
                    let key = missed_key(a.id);
                    shared.db.meta_set(&key, &text)?;
                    // Cancelled meanwhile: keep nothing.
                    if !shared
                        .db
                        .automation_reschedule(a.id, &crate::db::now_rfc3339())?
                    {
                        shared.db.meta_delete(&key)?;
                    }
                }
                continue;
            }
            if shared
                .db
                .automation_fired(a.id, a.next_at.as_deref(), None)?
            {
                if a.next_at.is_some() {
                    // A kept end from before is replaced by this one.
                    shared
                        .db
                        .meta_delete(&missed_key(a.id))
                        .or_log("db.meta_delete");
                }
                crate::telegram::send_automation_async(shared, route, &a, &text);
            }
        }
        Ok(())
    }));
    let err = match run {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "the automations task hook panicked".to_string(),
    };
    tracing::warn!(task = %task.key, "automations: task event not applied: {err}");
    shared
        .db
        .meta_set(
            LAST_ERROR_KEY,
            &format!("{} {}", crate::db::now_rfc3339(), clean(&err, 300)),
        )
        .or_log("db.meta_set");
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
reminder to this chat itself, with no turn of yours. `ATR: /automations` lists them.\n\
For a repeating ask (every day at 09:00, remind me to …) add `ATR: /every <schedule> <text>`; <schedule> is `day 09:00`, \
`weekday 09:00`, `monday 10:00` or `2h` (15m to 7d).\n\
When the owner asks to be told when a task ends or a pull request's checks are green, add \
`ATR: /when task <key>` or `ATR: /when pr <owner/repo#N>`; atr tells this chat once, by itself.\n";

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

    fn cfg_with(extra: &str) -> Config {
        crate::config::parse_config_toml(&format!(
            "repo_path = \"/tmp/x\"\n{extra}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n"
        ))
        .unwrap()
    }

    #[test]
    fn pull_request_refs_read_as_urls() {
        let one = cfg_with("[github]\nrepo = \"example/app-repo\"\n");
        let url = "https://github.com/example/app-repo/pull/12";
        assert_eq!(parse_pr_ref(&one, url).unwrap(), url);
        assert_eq!(parse_pr_ref(&one, &format!("{url}/files")).unwrap(), url);
        assert_eq!(parse_pr_ref(&one, "example/app-repo#12").unwrap(), url);
        assert_eq!(parse_pr_ref(&one, "#12").unwrap(), url);
        assert_eq!(pr_short(url), "example/app-repo#12");
        for bad in [
            "12",
            "#x",
            "https://github.com/a/b/issues/3",
            "bad repo/x#1",
            "nope#3",
        ] {
            assert!(parse_pr_ref(&one, bad).is_err(), "{bad}");
        }
        let two = cfg_with(
            "[[repo]]\nname = \"app\"\npath = \"/tmp/a\"\ngithub = \"example/app-repo\"\n\
             [[repo]]\nname = \"web\"\npath = \"/tmp/b\"\ngithub = \"example/web-repo\"\n",
        );
        assert!(parse_pr_ref(&two, "#12").is_err(), "two repos: say which");
        assert_eq!(
            parse_pr_ref(&two, "web#7").unwrap(),
            "https://github.com/example/web-repo/pull/7"
        );
    }

    #[test]
    fn a_pull_request_is_green_failed_pending_merged_or_closed() {
        use serde_json::json;
        let v = |rollup: serde_json::Value| json!({"state": "OPEN", "headRefOid": "abcdef1234", "statusCheckRollup": rollup});
        assert_eq!(
            pr_outcome_from_json(&v(json!([
                {"name": "linux", "status": "COMPLETED", "conclusion": "SUCCESS"},
                {"name": "docs", "status": "COMPLETED", "conclusion": "SKIPPED"},
                {"context": "atr/review-cli", "state": "SUCCESS"}
            ]))),
            PrOutcome::Green {
                checks: 3,
                sha: "abcdef1".into()
            }
        );
        assert_eq!(
            pr_outcome_from_json(&v(json!([
                {"name": "linux", "status": "COMPLETED", "conclusion": "FAILURE"},
                {"context": "atr/review-cli", "state": "FAILURE"}
            ]))),
            PrOutcome::Failed {
                failed: vec!["linux".into(), "atr/review-cli".into()],
                sha: "abcdef1".into()
            }
        );
        // Anything still running keeps waiting, even beside a failure.
        assert_eq!(
            pr_outcome_from_json(&v(json!([
                {"name": "linux", "status": "IN_PROGRESS", "conclusion": ""},
                {"name": "mac", "status": "COMPLETED", "conclusion": "FAILURE"}
            ]))),
            PrOutcome::Pending
        );
        assert_eq!(pr_outcome_from_json(&v(json!([]))), PrOutcome::Pending);
        assert_eq!(
            pr_outcome_from_json(&json!({"state": "MERGED"})),
            PrOutcome::Merged
        );
        assert_eq!(
            pr_outcome_from_json(&json!({"state": "CLOSED"})),
            PrOutcome::Closed
        );
    }

    fn wait(kind: Kind, spec: &str, text: &str) -> Automation {
        Automation {
            id: 4,
            kind,
            spec: spec.into(),
            text: text.into(),
            origin: "tg:1".into(),
            state: State::Active,
            next_at: None,
            fired_at: None,
            fired_count: 0,
            created: String::new(),
            updated: String::new(),
            bot: String::new(),
        }
    }

    #[test]
    fn wait_messages_read_plainly() {
        use crate::notify::Event;
        let url = "https://github.com/example/app-repo/pull/12";
        let a = wait(Kind::WhenPr, url, url);
        assert_eq!(pr_message(&a, &PrOutcome::Pending), None);
        assert_eq!(
            pr_message(
                &a,
                &PrOutcome::Green {
                    checks: 7,
                    sha: "abc1234".into()
                }
            )
            .unwrap(),
            format!("🔔 #4 🟢 example/app-repo#12: all 7 checks passed (head abc1234)\n{url}")
        );
        let noted = wait(Kind::WhenPr, url, "then merge it");
        assert!(pr_message(&noted, &PrOutcome::Merged)
            .unwrap()
            .contains("was merged\nthen merge it"));
        let t = wait(Kind::WhenTask, "k1", "k1");
        let task = |status: &str| crate::db::Task {
            key: "k1".into(),
            status: status.into(),
            ..Default::default()
        };
        assert_eq!(task_message(&t, Event::Start, "", &task("running")), None);
        assert_eq!(
            task_message(&t, Event::Finished, "", &task("queued")),
            None,
            "more queued: not the end"
        );
        assert_eq!(
            task_message(&t, Event::Finished, "", &task("waiting")).unwrap(),
            "🔔 #4 ✅ task k1 finished\n/task k1"
        );
        let flaky = "finished k1 provider=p outcome=proof_flaky";
        assert_eq!(
            task_message(&t, Event::Finished, flaky, &task("waiting")).unwrap(),
            "🔔 #4 ⚠️ task k1 finished, proof FLAKY\n/task k1"
        );
        assert!(task_message(
            &t,
            Event::Failed,
            "failed k1 (exit 1)\nmore",
            &task("failed")
        )
        .unwrap()
        .contains("❌ task k1 failed: failed k1 (exit 1)"));
        assert!(
            task_message(&t, Event::NeedsAttention, "x", &task("needs_attention"))
                .unwrap()
                .contains("⚠️ task k1 needs attention")
        );
        assert!(task_message(&t, Event::Cancelled, "", &task("cancelled"))
            .unwrap()
            .contains("✖ task k1 was cancelled"));
    }

    #[test]
    fn schedules_read_round_trip_and_find_their_next_time() {
        let dubai = tz("Asia/Dubai");
        // Friday 2026-12-11 10:00 UTC = 14:00 in Dubai.
        let now = crate::clock::utc(2026, 12, 11, 10, 0, 0);
        let (s, text) = parse_every("day at 09:00 to stand up").unwrap();
        assert_eq!(
            (s.spec().as_str(), text.as_str()),
            ("day 09:00", "stand up")
        );
        assert_eq!(s.words(), "every day at 09:00");
        // 09:00 Dubai has passed today: tomorrow, 05:00 UTC.
        assert_eq!(
            s.next_after(&dubai, now).unwrap(),
            crate::clock::utc(2026, 12, 12, 5, 0, 0)
        );
        // Weekdays skip Saturday and Sunday.
        let (w, _) = parse_every("weekday 09:00 x").unwrap();
        assert_eq!(
            w.next_after(&dubai, now).unwrap(),
            crate::clock::utc(2026, 12, 14, 5, 0, 0)
        );
        let (m, _) = parse_every("Mon at 10:30 sync").unwrap();
        assert_eq!(m.spec(), "monday 10:30");
        assert_eq!(
            m.next_after(&dubai, now).unwrap(),
            crate::clock::utc(2026, 12, 14, 6, 30, 0)
        );
        // Later today still counts.
        let (late, _) = parse_every("friday 18:00 x").unwrap();
        assert_eq!(
            late.next_after(&dubai, now).unwrap(),
            crate::clock::utc(2026, 12, 11, 14, 0, 0)
        );
        let (i, _) = parse_every("1h30m check").unwrap();
        assert_eq!(i.spec(), "90m");
        assert_eq!(i.words(), "every 90m");
        assert_eq!(
            i.next_after(&dubai, now).unwrap(),
            crate::clock::utc(2026, 12, 11, 11, 30, 0)
        );
        for spec in [
            "day 09:00",
            "weekday 09:00",
            "monday 10:30",
            "2h",
            "90m",
            "1d",
        ] {
            assert_eq!(Schedule::from_spec(spec).unwrap().spec(), spec);
        }
        assert_eq!(Schedule::from_spec("day 09:00 extra"), None);
        for bad in [
            "",
            "day",
            "day x",
            "5m too often",
            "8d too rare",
            "sometimes x",
            "day 09:00",
            "monday 25:00 x",
            "15m30s x",
        ] {
            assert!(parse_every(bad).is_err(), "{bad:?}");
        }
        assert!(looks_like_schedule("day at 09:00 standup"));
        assert!(looks_like_schedule("2h stretch"));
        assert!(!looks_like_schedule("time I ask"));
        assert!(!looks_like_schedule("day is long"));
    }

    #[test]
    fn a_dotted_or_odd_url_slug_is_not_a_pull_request() {
        let one = cfg_with("[github]\nrepo = \"example/app-repo\"\n");
        for bad in [
            "https://github.com/../x/pull/1",
            "https://github.com/a/../pull/1",
            "https://github.com/a b/c/pull/1",
        ] {
            assert!(parse_pr_ref(&one, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_check_run_with_a_null_context_is_a_check_run() {
        let v = serde_json::json!({"state": "OPEN", "headRefOid": "abcdef1", "statusCheckRollup": [
            {"name": "linux", "context": null, "status": "COMPLETED", "conclusion": "SUCCESS"}
        ]});
        assert_eq!(
            pr_outcome_from_json(&v),
            PrOutcome::Green {
                checks: 1,
                sha: "abcdef1".into()
            }
        );
    }
}

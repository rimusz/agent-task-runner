//! The one range definition (#390): the windows every front end offers.
//!
//! The hub dashboard picker and `/hub.json?period=`, the machine page,
//! `atr usage`, the MCP usage tool, Telegram and Slack `/usage`, `/status` and
//! `/tasks`, and the assistant's queue line all take their list, order,
//! labels and default from here, and a test checks each of them against
//! [`CHOICES`] so they cannot drift apart again.
//!
//! The windows are rolling: "24 hours" is the last 24 hours, not the calendar
//! day. The longer windows count whole days where a report is kept per day
//! (usage history), ending today. "Today" and "This month" are gone; the old
//! words are still read ([`Choice::parse`]) so an old button, bookmark or
//! saved choice gets an answer.

use jiff::{SignedDuration, Timestamp};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Hours24,
    Days7,
    Days30,
    /// From and to dates (UTC days, both included).
    Custom,
}

/// Every choice, in the order every front end shows them.
pub const CHOICES: [Choice; 4] = [
    Choice::Hours24,
    Choice::Days7,
    Choice::Days30,
    Choice::Custom,
];

/// What a front end opens on when nobody picked anything.
pub const DEFAULT: Choice = Choice::Hours24;

/// The fixed windows (all but custom), for button rows.
pub const FIXED: [Choice; 3] = [Choice::Hours24, Choice::Days7, Choice::Days30];

impl Choice {
    /// The value a URL, a flag or a button carries: `24h`, `7d`, `30d`, `custom`.
    pub fn token(self) -> &'static str {
        match self {
            Choice::Hours24 => "24h",
            Choice::Days7 => "7d",
            Choice::Days30 => "30d",
            Choice::Custom => "custom",
        }
    }

    /// The word a picker or a button shows: `24 hours`, `7 days`, `30 days`, `Custom`.
    pub fn label(self) -> &'static str {
        match self {
            Choice::Hours24 => "24 hours",
            Choice::Days7 => "7 days",
            Choice::Days30 => "30 days",
            Choice::Custom => "Custom",
        }
    }

    /// What a heading or a sentence says: `last 24 hours`; custom says its dates.
    pub fn phrase(self) -> &'static str {
        match self {
            Choice::Hours24 => "last 24 hours",
            Choice::Days7 => "last 7 days",
            Choice::Days30 => "last 30 days",
            Choice::Custom => "chosen dates",
        }
    }

    /// The length of a fixed window.
    pub fn span(self) -> Option<SignedDuration> {
        match self {
            Choice::Hours24 => Some(SignedDuration::from_hours(24)),
            Choice::Days7 => Some(SignedDuration::from_hours(24 * 7)),
            Choice::Days30 => Some(SignedDuration::from_hours(24 * 30)),
            Choice::Custom => None,
        }
    }

    /// Days a day-bucketed report covers (today included): 1, 7, 30.
    pub fn days(self) -> Option<u32> {
        match self {
            Choice::Hours24 => Some(1),
            Choice::Days7 => Some(7),
            Choice::Days30 => Some(30),
            Choice::Custom => None,
        }
    }

    /// The start of a fixed window that ends now.
    pub fn since(self, now: Timestamp) -> Option<Timestamp> {
        self.span().map(|s| now - s)
    }

    /// A token, a label, or one of the old words: `today` / `day` / `1d` read
    /// as 24 hours, `week` as 7 days, `month` / `this month` as 30 days.
    /// Case and spaces do not matter.
    pub fn parse(raw: &str) -> Option<Choice> {
        // `this_month` and `this-month` are one old word; a leading `-` is not.
        let s = raw.trim().to_ascii_lowercase().replace('_', " ");
        let s = s
            .strip_prefix("this-")
            .map_or(s.clone(), |r| format!("this {r}"));
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Some(c) = CHOICES
            .into_iter()
            .find(|c| s == c.token() || s == c.label().to_ascii_lowercase())
        {
            return Some(c);
        }
        match s.as_str() {
            "today" | "day" | "1d" | "24 h" | "24hours" => Some(Choice::Hours24),
            "week" | "7 d" | "7" => Some(Choice::Days7),
            "month" | "this month" | "30 d" | "30" => Some(Choice::Days30),
            // A bare 7 or 30 was `/tasks 7`; it stays a window, not a repo name.
            _ => None,
        }
    }
}

/// `24h, 7d, 30d or custom`, for help and error text.
pub fn tokens_line() -> String {
    let t: Vec<&str> = CHOICES.iter().map(|c| c.token()).collect();
    match t.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => t.join(""),
    }
}

/// `atr usage --period` help: the tokens, the default, and how custom works.
pub fn cli_help() -> String {
    format!(
        "Window: {} (default {}); custom is --from/--to or YYYY-MM-DD..YYYY-MM-DD",
        tokens_line(),
        DEFAULT.token()
    )
}

/// `24 hours, 7 days, 30 days or Custom`, for text a person reads.
pub fn labels_line() -> String {
    let t: Vec<&str> = CHOICES.iter().map(|c| c.label()).collect();
    match t.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => t.join(""),
    }
}

#[cfg(test)]
mod tests;

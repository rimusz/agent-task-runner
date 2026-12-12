//! The suggestions pass (#402, part D): every `[telegram.suggestions] every`
//! (default 24h) the assistant looks at the live status, read-only, and
//! sends the owner chat at most three short next steps.
//!
//! Optional and off by default. Off: the tick returns before any read, no
//! turn is queued and no token is spent. On: at most `max_turns_per_day`
//! turns a UTC day (the token budget; default 2), never while that chat has
//! a turn queued or running, only when the assistant itself is on. The turn
//! is a normal chat turn (slot-exempt, never counted toward a provider's
//! `max_parallel`), and its reply drives no command: no `ATR:` line runs,
//! so it can only suggest.

use super::watch::Target;
use super::*;

/// Message source of a suggestions turn (its reply drives no command).
pub const SOURCE: &str = "suggestions";
const META_ON: &str = "suggestions.on";
const META_TARGET: &str = "suggestions.target";
const META_NEXT: &str = "suggestions.next_at";
/// Meta key of the last error, for `atr doctor`.
pub const LAST_ERROR_KEY: &str = "suggestions.last_error";

fn meta(shared: &Shared, key: &str) -> Option<String> {
    shared
        .db
        .meta_get(key)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
}

fn turns_key(now: jiff::Timestamp) -> String {
    format!("suggestions.turns.{}", now.strftime("%Y-%m-%d"))
}

fn turns_today(shared: &Shared, now: jiff::Timestamp) -> u32 {
    meta(shared, &turns_key(now))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// On in the config and not paused with `/suggestions off`.
fn active(shared: &Shared, cfg: &Config) -> bool {
    cfg.telegram.suggestions.enabled && meta(shared, META_ON).as_deref() != Some("off")
}

/// Where suggestions go: where `/suggestions on` was typed, else the first
/// owner's Telegram chat, else the first allowed chat.
pub(super) fn target(shared: &Shared, cfg: &Config) -> Option<Target> {
    if let Some(t) = meta(shared, META_TARGET).and_then(|s| Target::decode(&s)) {
        return Some(t);
    }
    if let Some(o) = cfg.telegram.agent.owners.iter().find(|o| o.telegram != 0) {
        return Some(Target::Telegram(o.telegram));
    }
    allowed_chats(&cfg.telegram)
        .first()
        .map(|c| Target::Telegram(*c))
}

/// A run that answered a suggestions pass: its reply drives no command and
/// no `/diag` follow-up (read-only, and no turn beyond the budget).
pub fn run_has_suggestions(shared: &Shared, run_id: i64) -> bool {
    shared
        .db
        .messages_for_run(run_id)
        .unwrap_or_default()
        .iter()
        .any(|m| m.source == SOURCE)
}

/// The message of a suggestions turn.
pub fn body(cfg: &Config) -> String {
    let focus = if cfg.telegram.suggestions.focus.is_empty() {
        "the whole host: failing, stuck or waiting tasks, open pull requests, providers near a limit, \
doctor warnings, and the owner's open items and reminders when they are on"
            .to_string()
    } else {
        cfg.telegram.suggestions.focus.clone()
    };
    format!(
        "## atr suggestions pass\nFocus: {focus}\n\
Using only the live status in this turn and your knowledge files, suggest at most three next steps for the owner, \
most useful first, one short line each, with the task key, pull request or provider it is about. \
If nothing stands out, answer exactly: Nothing to suggest right now. \
This pass is read-only: do not add ATR: lines; atr runs no command from it."
    )
}

fn queue(shared: &Shared, cfg: &Config, target: &Target) -> Result<()> {
    let key = target.assistant_key_pub();
    let repo = super::assistant::ensure_assistant_repo(cfg)?;
    let source_kind = match target {
        Target::Telegram(_) => "telegram",
        Target::Slack { .. } => "slack",
    };
    shared.submit_with(
        &key,
        &body(cfg),
        SOURCE,
        Some(&repo.display().to_string()),
        None,
        false,
        true,
        crate::app::SubmitOpts {
            source_kind: Some(source_kind.into()),
            ..Default::default()
        },
    )?;
    Ok(())
}

/// Queue a pass now when there is budget and the chat is free. `Ok(false)`
/// with the reason when it does not.
fn run_pass(
    shared: &Shared,
    cfg: &Config,
    now: jiff::Timestamp,
) -> Result<std::result::Result<(), String>> {
    if !cfg.telegram.assistant.enabled {
        return Ok(Err("the assistant is off ([telegram.assistant])".into()));
    }
    let Some(target) = target(shared, cfg) else {
        return Ok(Err("no chat to send to".into()));
    };
    if !super::watch::can_ask(shared, &target) {
        return Ok(Err("that chat has a turn queued or running".into()));
    }
    let used = turns_today(shared, now);
    if used >= cfg.telegram.suggestions.max_turns_per_day {
        return Ok(Err(format!(
            "today's budget is used ({used} of {} turns)",
            cfg.telegram.suggestions.max_turns_per_day
        )));
    }
    queue(shared, cfg, &target)?;
    shared
        .db
        .meta_set(&turns_key(now), &(used + 1).to_string())?;
    Ok(Ok(()))
}

fn every(cfg: &Config) -> jiff::SignedDuration {
    jiff::SignedDuration::try_from(cfg.telegram.suggestions.every)
        .unwrap_or(jiff::SignedDuration::from_hours(24))
}

/// One notify tick. Off (or paused), this returns before queuing anything.
/// The first pass is one `every` after it is switched on; a chat that is
/// busy is tried again on the next tick; a used-up budget waits a full
/// `every`. Errors go to the log and `atr doctor`, never to a task.
pub fn on_tick(shared: &Shared) {
    let cfg = shared.config.read().unwrap().clone();
    if !cfg.telegram.suggestions.enabled {
        return;
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        if !active(shared, &cfg) {
            return Ok(());
        }
        let now = jiff::Timestamp::now();
        let next = meta(shared, META_NEXT).and_then(|s| crate::rfc3339::parse(&s));
        let Some(next) = next else {
            shared
                .db
                .meta_set(META_NEXT, &crate::rfc3339::millis(now + every(&cfg)))?;
            return Ok(());
        };
        if now < next {
            return Ok(());
        }
        match run_pass(shared, &cfg, now)? {
            Err(why) if why.contains("queued or running") => return Ok(()),
            Err(why) => tracing::info!("suggestions: pass skipped: {why}"),
            Ok(()) => {}
        }
        shared
            .db
            .meta_set(META_NEXT, &crate::rfc3339::millis(now + every(&cfg)))?;
        Ok(())
    }));
    let err = match run {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "the suggestions tick panicked".to_string(),
    };
    tracing::warn!("suggestions: {err}");
    let _ = shared.db.meta_set(
        LAST_ERROR_KEY,
        &format!(
            "{} {}",
            crate::db::now_rfc3339(),
            crate::items::clean(&err, 300)
        ),
    );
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

fn status_text(shared: &Shared, cfg: &Config) -> String {
    let s = &cfg.telegram.suggestions;
    let now = jiff::Timestamp::now();
    let place = match target(shared, cfg) {
        Some(Target::Telegram(c)) => format!("Telegram chat {c}"),
        Some(Target::Slack { channel, thread }) => match thread {
            Some(_) => format!("a Slack thread in {channel}"),
            None => format!("Slack {channel}"),
        },
        None => "nowhere (no allowed chat)".into(),
    };
    let next = meta(shared, META_NEXT)
        .and_then(|t| crate::rfc3339::parse(&t))
        .map(|t| cfg.display_timezone.format_short(t))
        .unwrap_or_else(|| "one interval after it is on".into());
    format!(
        "suggestions: {}\nevery {} · next {next}\nfocus: {}\nto: {place}\nbudget: {} of {} turns today\n{}/suggestions on · /suggestions off · /suggestions now",
        if active(shared, cfg) { "on" } else { "off" },
        crate::duration::format_duration(s.every),
        if s.focus.is_empty() { "the whole host" } else { &s.focus },
        turns_today(shared, now),
        s.max_turns_per_day,
        if cfg.telegram.assistant.enabled {
            ""
        } else {
            "the assistant is off ([telegram.assistant]): no pass runs\n"
        },
    )
}

/// `/suggestions [status|on|off|now]`.
pub(super) fn handle(shared: &Shared, chat: i64, args: &[&str]) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    if !cfg.telegram.suggestions.enabled {
        return reply(
            chat,
            "suggestions are off; set [telegram.suggestions] enabled = true",
        );
    }
    match args {
        [] | ["status"] => reply(chat, status_text(shared, &cfg)),
        ["on"] | ["off"] | ["now"] => {
            if let Some(why) = super::commands::owner_refusal(&cfg, chat) {
                return reply(
                    chat,
                    why.replace("start tasks from chat", "change suggestions"),
                );
            }
            match args[0] {
                "on" => {
                    let _ = shared.db.meta_set(META_ON, "on");
                    let _ = shared
                        .db
                        .meta_set(META_TARGET, &Target::here(chat).encode());
                    reply(chat, status_text(shared, &cfg))
                }
                "off" => {
                    let _ = shared.db.meta_set(META_ON, "off");
                    reply(chat, status_text(shared, &cfg))
                }
                _ => match run_pass(shared, &cfg, jiff::Timestamp::now()) {
                    Ok(Ok(())) => reply(chat, "Looking around; the suggestions come in a moment."),
                    Ok(Err(why)) => reply(chat, format!("no pass now: {why}")),
                    Err(e) => reply(chat, format!("suggestions: {e:#}")),
                },
            }
        }
        _ => reply(chat, "usage: /suggestions [on|off|now|status]"),
    }
}

/// `atr doctor` detail while on: the budget used today and the next pass;
/// a warning when the assistant is off or the tick failed in the last 24 h.
pub fn doctor_detail(cfg: &Config) -> Option<std::result::Result<String, String>> {
    if !cfg.telegram.suggestions.enabled {
        return None;
    }
    if !cfg.telegram.assistant.enabled {
        return Some(Err(
            "[telegram.suggestions] is on but [telegram.assistant] is off: no pass runs".into(),
        ));
    }
    if !cfg.state_db.exists() {
        return Some(Ok("suggestions: none yet".into()));
    }
    let db = match crate::db::Db::open(&cfg.state_db) {
        Ok(d) => d,
        Err(e) => return Some(Err(format!("suggestions cannot be read: {e:#}"))),
    };
    let now = jiff::Timestamp::now();
    let get = |k: &str| db.meta_get(k).ok().flatten().filter(|s| !s.is_empty());
    let used: u32 = get(&turns_key(now))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let line = format!(
        "suggestions: {used} of {} turns today",
        cfg.telegram.suggestions.max_turns_per_day
    );
    Some(
        match get(LAST_ERROR_KEY).and_then(|l| crate::items::recent_error(&l, now)) {
            Some(e) => Err(format!("{line}; last error (last 24 hours): {e}")),
            None => Ok(line),
        },
    )
}

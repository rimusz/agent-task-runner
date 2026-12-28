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
use crate::db::Db;
use crate::util::ResultLogExt;

/// Message source of a suggestions turn (its reply drives no command).
pub const SOURCE: &str = "suggestions";
const META_ON: &str = "suggestions.on";
const META_TARGET: &str = "suggestions.target";
const META_NEXT: &str = "suggestions.next_at";
/// Meta key of the last error, for `atr doctor`.
pub const LAST_ERROR_KEY: &str = "suggestions.last_error";

fn meta(db: &Db, key: &str) -> Option<String> {
    db.meta_get(key).ok().flatten().filter(|s| !s.is_empty())
}

fn turns_key(now: jiff::Timestamp) -> String {
    format!("suggestions.turns.{}", now.strftime("%Y-%m-%d"))
}

fn turns_today(db: &Db, now: jiff::Timestamp) -> u32 {
    meta(db, &turns_key(now))
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// On in the config and not paused with `/suggestions off`.
fn active(db: &Db, cfg: &Config) -> bool {
    cfg.telegram.suggestions.enabled && meta(db, META_ON).as_deref() != Some("off")
}

/// Where suggestions go: where `/suggestions on` was typed, else the first
/// owner's Telegram chat, else the first allowed chat.
pub(super) fn target(db: &Db, cfg: &Config) -> Option<Target> {
    if let Some(t) = meta(db, META_TARGET).and_then(|s| Target::decode(&s)) {
        return Some(t);
    }
    if let Some(o) = cfg.telegram.agent.owners.iter().find(|o| o.telegram != 0) {
        return Some(Target::Telegram(o.telegram));
    }
    allowed_chats(&cfg.telegram)
        .first()
        .map(|c| Target::Telegram(*c))
}

/// A run that answered a suggestions pass and nothing else: its reply
/// drives no command and no `/diag` follow-up (read-only, and no turn
/// beyond the budget). A run that also holds the owner's own message keeps
/// the normal command path, so a pass waiting in the queue never mutes it.
pub fn run_only_suggestions(db: &Db, run_id: i64) -> bool {
    only_suggestions(&db.messages_for_run(run_id).unwrap_or_default())
}

/// [`run_only_suggestions`] for messages already read.
pub fn only_suggestions(msgs: &[crate::db::Message]) -> bool {
    !msgs.is_empty() && msgs.iter().all(|m| m.source == SOURCE)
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
    // #673: the chat's roster bot workspace, and the row keeps that bot.
    let bot_cfg = cfg.for_key(&key);
    let fresh = super::assistant::ensure_assistant_repo(&bot_cfg)?;
    let ready = super::assistant::reconcile_bot(&shared.db, &bot_cfg, &key)?;
    let repo = super::assistant::submit_repo(&shared.db, &key, ready, &fresh);
    let source_kind = match target {
        Target::Telegram(_) => "telegram",
        Target::Slack { .. } => "slack",
    };
    shared.submit_with(
        &key,
        &body(cfg),
        SOURCE,
        Some(&repo),
        None,
        false,
        true,
        crate::app::SubmitOpts {
            source_kind: Some(source_kind.into()),
            ..Default::default()
        },
    )?;
    if ready {
        shared.db.set_task_bot(&key, &bot_cfg.telegram.active_bot)?;
    }
    Ok(())
}

/// Why a pass did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    AssistantOff,
    /// This process runs no tasks (the hub service): no chat turn here.
    NoTaskRunner,
    NoChat,
    /// The chat has a turn queued or running: try again next tick.
    Busy,
    /// Another tick (or process) took this pass.
    Taken,
    Budget {
        used: u32,
        max: u32,
    },
    /// #675: the chat's roster bot used its own daily budget (its refusal
    /// line). Waits a full interval, like [`Skip::Budget`].
    BotBudget(String),
}

impl Skip {
    fn words(&self) -> String {
        match self {
            Skip::AssistantOff => "the assistant is off ([telegram.assistant])".into(),
            Skip::NoTaskRunner => "this process runs no tasks (the hub service)".into(),
            Skip::NoChat => "no chat to send to".into(),
            Skip::Busy => "that chat has a turn queued or running".into(),
            Skip::Taken => "another pass was just started".into(),
            Skip::Budget { used, max } => {
                format!("today's budget is used ({used} of {max} turns)")
            }
            Skip::BotBudget(why) => why.clone(),
        }
    }
}

/// Take one turn from today's budget in one transaction (another process on
/// the same db cannot take the same one). False when it is used up.
pub(super) fn claim_turn(db: &Db, cfg: &Config, now: jiff::Timestamp) -> Result<Result<(), Skip>> {
    let max = cfg.telegram.suggestions.max_turns_per_day;
    let mut used = 0u32;
    let mut won = false;
    db.meta_update(&turns_key(now), |old| {
        used = old.and_then(|s| s.parse().ok()).unwrap_or(0);
        if used < max {
            won = true;
            Some((used + 1).to_string())
        } else {
            None
        }
    })?;
    Ok(if won {
        Ok(())
    } else {
        Err(Skip::Budget { used, max })
    })
}

/// Move the planned pass from `seen` (the time this tick read) to `later`,
/// in one transaction. False when another tick or process moved it first:
/// that one runs the pass, this one does nothing. An empty value counts as
/// no plan, as [`meta`] reads it.
pub(super) fn claim_pass(db: &Db, seen: Option<&str>, later: &str) -> Result<bool> {
    let mut won = false;
    db.meta_update(META_NEXT, |old| {
        (old.filter(|s| !s.is_empty()) == seen).then(|| {
            won = true;
            later.to_string()
        })
    })?;
    Ok(won)
}

/// #675: the pass's chat belongs to a roster bot over its daily budget.
/// Checked after the pass is claimed and before a suggestions turn is
/// taken, so neither budget is spent on a pass that cannot run, and the
/// skip is a log line, not a tick error.
fn bot_budget_skip(shared: &Shared, target: &Target) -> Option<Skip> {
    super::budget::refusal_for_key(
        shared,
        &target.assistant_key_pub(),
        super::budget::Gate::Turn,
    )
    .map(Skip::BotBudget)
}

/// Give a turn back when its pass could not be queued.
fn refund_turn(db: &Db, now: jiff::Timestamp) {
    db.meta_update(&turns_key(now), |old| {
        let used: u32 = old.and_then(|s| s.parse().ok()).unwrap_or(0);
        (used > 0).then(|| (used - 1).to_string())
    })
    .or_log("db.meta_update");
}

/// The checks before a pass: the assistant is on, there is a chat, and it
/// is free.
fn ready(shared: &Shared, cfg: &Config) -> std::result::Result<Target, Skip> {
    if !cfg.telegram.assistant.enabled {
        return Err(Skip::AssistantOff);
    }
    if !crate::hub_chat::assistant::turns_here(&shared.config, &shared.serve) {
        return Err(Skip::NoTaskRunner);
    }
    let target = target(&shared.db, cfg).ok_or(Skip::NoChat)?;
    if !super::watch::can_ask(&shared.db, &shared.run, &target) {
        return Err(Skip::Busy);
    }
    Ok(target)
}

/// `/suggestions now`: one pass from today's budget, and the next planned
/// pass one interval from now (no overdue pass right after it). It moves
/// the planned pass with the same claim as a tick, so a `now` and a due
/// tick (in this process or another one on the same db) queue one pass.
fn pass_now(shared: &Shared, cfg: &Config) -> Result<std::result::Result<(), Skip>> {
    pass_now_from(shared, cfg, meta(&shared.db, META_NEXT))
}

/// [`pass_now`] with the planned time it read (`seen`).
pub(super) fn pass_now_from(
    shared: &Shared,
    cfg: &Config,
    seen: Option<String>,
) -> Result<std::result::Result<(), Skip>> {
    let target = match ready(shared, cfg) {
        Ok(t) => t,
        Err(why) => return Ok(Err(why)),
    };
    let now = jiff::Timestamp::now();
    // The pass first, then the turn, in the same order as a tick: of a
    // `now` and a due tick racing for the day's last turn, exactly one
    // queues.
    let later = crate::rfc3339::millis(now + every(cfg));
    if !claim_pass(&shared.db, seen.as_deref(), &later)? {
        return Ok(Err(Skip::Taken));
    }
    if let Some(why) = bot_budget_skip(shared, &target) {
        unclaim_pass(&shared.db, seen.as_deref(), &later);
        return Ok(Err(why));
    }
    if let Err(why) = claim_turn(&shared.db, cfg, now)? {
        unclaim_pass(&shared.db, seen.as_deref(), &later);
        return Ok(Err(why));
    }
    if let Err(e) = queue(shared, cfg, &target) {
        refund_turn(&shared.db, now);
        unclaim_pass(&shared.db, seen.as_deref(), &later);
        return Err(e);
    }
    Ok(Ok(()))
}

/// Put the planned pass back to `seen` while it is still the `later` this
/// caller set. An empty value is the same as no plan: the next tick plans
/// the first pass again.
pub(super) fn unclaim_pass(db: &Db, seen: Option<&str>, later: &str) {
    db.meta_update(META_NEXT, |old| {
        (old == Some(later)).then(|| seen.unwrap_or_default().to_string())
    })
    .or_log("db.meta_update");
}

fn every(cfg: &Config) -> jiff::SignedDuration {
    jiff::SignedDuration::try_from(cfg.telegram.suggestions.every)
        .unwrap_or(jiff::SignedDuration::from_hours(24))
}

/// One notify tick. Off (or paused), this returns before queuing anything.
/// The first pass is one `every` after it is switched on; a chat that is
/// busy, the assistant switched off or no chat to send to keeps the pass
/// due, so it runs on the first tick that can (turning the assistant back
/// on does not wait a full `every`); a used-up budget waits a full `every`.
/// Errors go to the log and `atr doctor`, never to a task.
pub fn on_tick(shared: &Shared) {
    let cfg = shared.config.snapshot();
    if !cfg.telegram.suggestions.enabled {
        return;
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        // The hub service runs no tasks, so no chat turn: nothing to plan
        // (#549: unless it runs the assistant itself).
        if !active(&shared.db, &cfg)
            || !crate::hub_chat::assistant::turns_here(&shared.config, &shared.serve)
        {
            return Ok(());
        }
        let now = jiff::Timestamp::now();
        let seen = meta(&shared.db, META_NEXT);
        let Some(next) = seen.as_deref().and_then(crate::rfc3339::parse) else {
            // The first pass is one interval away.
            let first = crate::rfc3339::millis(now + every(&cfg));
            shared.db.meta_update(META_NEXT, |old| {
                old.is_none_or(str::is_empty).then(|| first.clone())
            })?;
            return Ok(());
        };
        if now < next {
            return Ok(());
        }
        // Not ready (busy chat, assistant off, no chat): this pass stays
        // due and is tried on the next tick. `atr doctor` warns while the
        // assistant is off.
        let target = match ready(shared, &cfg) {
            Ok(t) => t,
            Err(why) => {
                tracing::debug!("suggestions: pass waits: {}", why.words());
                return Ok(());
            }
        };
        // Move the next time from the one this tick read, in one
        // transaction: only one tick (one process) takes this pass.
        let later = crate::rfc3339::millis(now + every(&cfg));
        if !claim_pass(&shared.db, seen.as_deref(), &later)? {
            return Ok(());
        }
        if let Some(why) = bot_budget_skip(shared, &target) {
            tracing::info!("suggestions: pass skipped: {}", why.words());
            return Ok(());
        }
        match claim_turn(&shared.db, &cfg, now)? {
            Ok(()) => {
                if let Err(e) = queue(shared, &cfg, &target) {
                    refund_turn(&shared.db, now);
                    return Err(e);
                }
            }
            Err(why) => tracing::info!("suggestions: pass skipped: {}", why.words()),
        }
        Ok(())
    }));
    let err = match run {
        Ok(Ok(())) => return,
        Ok(Err(e)) => format!("{e:#}"),
        Err(_) => "the suggestions tick panicked".to_string(),
    };
    tracing::warn!("suggestions: {err}");
    shared
        .db
        .meta_set(
            LAST_ERROR_KEY,
            &format!(
                "{} {}",
                crate::db::now_rfc3339(),
                crate::items::clean(&err, 300)
            ),
        )
        .or_log("db.meta_set");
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

fn status_text(db: &Db, cfg: &Config) -> String {
    let s = &cfg.telegram.suggestions;
    let now = jiff::Timestamp::now();
    let place = match target(db, cfg) {
        Some(Target::Telegram(c)) => format!("Telegram chat {c}"),
        Some(Target::Slack { channel, thread }) => match thread {
            Some(_) => format!("a Slack thread in {channel}"),
            None => format!("Slack {channel}"),
        },
        None => "nowhere (no allowed chat)".into(),
    };
    let next = meta(db, META_NEXT)
        .and_then(|t| crate::rfc3339::parse(&t))
        .map(|t| cfg.display_timezone.format_short(t))
        .unwrap_or_else(|| "one interval after it is on".into());
    format!(
        "suggestions: {}\nevery {} · next {next}\nfocus: {}\nto: {place}\nbudget: {} of {} turns today\n{}/suggestions on · /suggestions off · /suggestions now",
        if active(db, cfg) { "on" } else { "off" },
        crate::duration::format_duration(s.every),
        if s.focus.is_empty() { "the whole host" } else { &s.focus },
        turns_today(db, now),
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
    let cfg = shared.config.snapshot();
    if !cfg.telegram.suggestions.enabled {
        return reply(
            chat,
            "suggestions are off; set [telegram.suggestions] enabled = true",
        );
    }
    match args {
        [] | ["status"] => reply(chat, status_text(&shared.db, &cfg)),
        ["on"] | ["off"] | ["now"] => {
            if let Some(why) = super::commands::owner_refusal(&cfg, chat) {
                return reply(
                    chat,
                    why.replace("start tasks from chat", "change suggestions"),
                );
            }
            match args[0] {
                "on" => {
                    shared.db.meta_set(META_ON, "on").or_log("db.meta_set");
                    shared
                        .db
                        .meta_set(META_TARGET, &Target::here(chat).encode())
                        .or_log("db.meta_set");
                    reply(chat, status_text(&shared.db, &cfg))
                }
                "off" => {
                    shared.db.meta_set(META_ON, "off").or_log("db.meta_set");
                    reply(chat, status_text(&shared.db, &cfg))
                }
                _ => match pass_now(shared, &cfg) {
                    Ok(Ok(())) => reply(chat, "Looking around; the suggestions come in a moment."),
                    Ok(Err(why)) => reply(chat, format!("no pass now: {}", why.words())),
                    Err(e) => reply(chat, format!("suggestions: {e:#}")),
                },
            }
        }
        _ => reply(chat, "usage: /suggestions [on|off|now|status]"),
    }
}

/// `atr doctor` detail while on: a `/suggestions off` pause and the budget
/// used today; a warning when the assistant is off or the tick failed in the
/// last 24 h.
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
    let paused = if get(META_ON).as_deref() == Some("off") {
        "paused with /suggestions off (/suggestions on resumes); "
    } else {
        ""
    };
    let line = format!(
        "suggestions: {paused}{used} of {} turns today",
        cfg.telegram.suggestions.max_turns_per_day
    );
    Some(
        match get(LAST_ERROR_KEY).and_then(|l| crate::items::recent_error(&l, now)) {
            Some(e) => Err(format!("{line}; last error (last 24 hours): {e}")),
            None => Ok(line),
        },
    )
}

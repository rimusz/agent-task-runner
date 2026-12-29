//! `/remind`, `/automations`, `/automation` (#402, part B) in Telegram and
//! Slack (one command table). With `[telegram.automations]` off every
//! command answers that automations are off and nothing touches the db.
//! With owners listed (`[[telegram.agent.owner]]`) only an owner may use
//! them. They live in this process's state db and are sent by its notify
//! tick, so the bot serves them where it runs (worker or hub service).
//! With a roster (#673) each automation belongs to the bot of the chat it
//! was set in: a chat sees, lists and cancels only its own bot's, and the
//! tick sends each as its bot. A chat of no bot has the default
//! assistant's, which are all of them without a roster.

use super::*;
use crate::app::ConfigHandle;
use crate::automations::{self, Automation, State};
use crate::db::Db;

pub(super) const AUTOMATIONS_OFF: &str =
    "automations are off; set [telegram.automations] enabled = true";
const OWNER_ONLY: &str = "only an owner ([[telegram.agent.owner]]) can use automations";
const LIST_MAX: usize = 30;
const REMIND_USAGE: &str =
    "usage: /remind <when> <text> · when: 17:00, tomorrow 09:00, 2026-12-24 09:00 or in 30m";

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

/// Which automations a command may see and whose new ones are: every one
/// of the chat's bot for a typed command, that bot's from one chat for an
/// `ATR:` line of the assistant (#673).
#[derive(Clone, Copy)]
struct Scope<'a> {
    bot: &'a str,
    origin: Option<&'a str>,
}

impl Scope<'_> {
    fn sees(&self, a: &Automation) -> bool {
        a.bot == self.bot && self.origin.is_none_or(|o| a.origin == o)
    }
}

/// A typed command (`name` from the command table, without the slash).
pub(super) fn handle(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    name: &str,
    rest: &str,
) -> Outgoing {
    let cfg = config.snapshot();
    if !automations::enabled(&cfg) {
        return reply(chat, AUTOMATIONS_OFF);
    }
    if super::commands::owner_refusal(&cfg, chat).is_some() {
        return reply(chat, OWNER_ONLY);
    }
    let origin = super::watch::Target::here(chat).encode();
    let bot = super::items_cmds::bot_here(&cfg, chat);
    let scope = Scope {
        bot: &bot,
        origin: None,
    };
    run(db, &cfg, chat, name, rest, &origin, scope)
}

/// An `ATR:` line of the assistant's reply in chat session `session_key`:
/// only that chat's automations of `ran_as`, the bot the run ran as (#673;
/// the chat may have moved to another bot since), and with owners listed
/// only in an owner's own chat (the rule of the items lines).
pub(super) fn handle_for_session(
    shared: &Shared,
    chat: i64,
    session_key: &str,
    cmd: &str,
    ran_as: &str,
) -> Outgoing {
    let cfg = shared.config.snapshot();
    if !automations::enabled(&cfg) {
        return reply(chat, AUTOMATIONS_OFF);
    }
    if !super::items_cmds::session_is_owners(shared, &cfg, session_key) {
        return reply(chat, OWNER_ONLY);
    }
    let Some(origin) = super::item_origin_of_session(session_key) else {
        return reply(chat, OWNER_ONLY);
    };
    if ran_as != crate::config::DEFAULT_BOT && cfg.bot(ran_as).is_none() {
        return reply(
            chat,
            format!("the assistant {ran_as:?} is no longer configured; nothing was changed"),
        );
    }
    let text = strip_bot_mention(cmd);
    let text = text.trim();
    let (name, rest) = match text.split_once(char::is_whitespace) {
        Some((n, r)) => (n, r.trim()),
        None => (text, ""),
    };
    let name = name.trim_start_matches('/').to_string();
    run(
        &shared.db,
        &cfg,
        chat,
        &name,
        rest,
        &origin,
        Scope {
            bot: ran_as,
            origin: Some(&origin),
        },
    )
}

fn run(
    db: &Db,
    cfg: &Config,
    chat: i64,
    name: &str,
    rest: &str,
    origin: &str,
    scope: Scope<'_>,
) -> Outgoing {
    let out = match name {
        "remind" => remind(db, cfg, chat, rest, origin, scope.bot),
        "when" => when(db, cfg, chat, rest, origin, scope.bot),
        "every" => every(db, cfg, chat, rest, origin, scope.bot),
        "automations" => list(db, cfg, chat, rest, scope),
        "automation" => one(db, cfg, chat, rest, scope),
        _ => Ok(reply(chat, REMIND_USAGE)),
    };
    out.unwrap_or_else(|e| {
        tracing::warn!("automations command /{name} failed: {e:#}");
        reply(chat, format!("automations: {e:#}"))
    })
}

fn remind(
    db: &Db,
    cfg: &Config,
    chat: i64,
    rest: &str,
    origin: &str,
    bot: &str,
) -> Result<Outgoing> {
    let now = jiff::Timestamp::now();
    let (at, spec, text) = match automations::parse_when(rest, &cfg.display_timezone, now) {
        Ok(x) => x,
        Err(e) => return Ok(reply(chat, format!("{e}\n{REMIND_USAGE}"))),
    };
    let id = db.automation_create_for(
        bot,
        automations::Kind::Remind,
        &spec,
        &text,
        origin,
        Some(&crate::rfc3339::millis(at)),
    )?;
    Ok(reply(
        chat,
        format!(
            "⏰ Reminder #{id} at {} (in {}): {}\n/automation {id} cancel to drop it",
            cfg.display_timezone.format_short(at),
            automations::until(now, at),
            automations::clean(&text, automations::TEXT_MAX)
        ),
    ))
}

const EVERY_USAGE: &str = "usage: /every <day 09:00 | weekday 09:00 | monday 10:00 | 2h> <text>";

/// `/every <schedule> <text>`: send the text on a repeating schedule, in
/// the display time zone, until it is cancelled.
fn every(
    db: &Db,
    cfg: &Config,
    chat: i64,
    rest: &str,
    origin: &str,
    bot: &str,
) -> Result<Outgoing> {
    let (schedule, text) = match automations::parse_every(rest) {
        Ok(x) => x,
        Err(e) => return Ok(reply(chat, format!("{e}\n{EVERY_USAGE}"))),
    };
    let now = jiff::Timestamp::now();
    let next = schedule.next_after(&cfg.display_timezone, now)?;
    let id = db.automation_create_for(
        bot,
        automations::Kind::Every,
        &schedule.spec(),
        &text,
        origin,
        Some(&crate::rfc3339::millis(next)),
    )?;
    Ok(reply(
        chat,
        format!(
            "🔁 #{id} {} ({}), first at {}: {}\n/automation {id} cancel to stop it",
            schedule.words(),
            cfg.display_timezone.label,
            cfg.display_timezone.format_short(next),
            automations::clean(&text, automations::TEXT_MAX)
        ),
    ))
}

const WHEN_USAGE: &str =
    "usage: /when task <key> [note] · /when pr <owner/repo#N | <repo>#N | #N | URL> [note]";

/// `/when task <key> [note]` and `/when pr <ref> [note]`: tell this chat
/// once when the task ends or the pull request's checks are green (or it
/// fails, is merged or closed).
fn when(db: &Db, cfg: &Config, chat: i64, rest: &str, origin: &str, bot: &str) -> Result<Outgoing> {
    let mut words = rest.split_whitespace();
    let what = words.next().unwrap_or("").to_ascii_lowercase();
    let target = words.next().unwrap_or("");
    let note = words.collect::<Vec<_>>().join(" ");
    if target.is_empty() {
        return Ok(reply(chat, WHEN_USAGE));
    }
    match what.as_str() {
        "task" => {
            let Some(task) = db.get_task(target)? else {
                return Ok(reply(chat, format!("unknown task {target}")));
            };
            // Shadow runs and chat sessions send no events a wait could hear.
            if task.shadow || is_assistant_key(target) || crate::tui::is_tui_key(target) {
                return Ok(reply(
                    chat,
                    format!("task {target} is a chat or shadow session: no wait for it"),
                ));
            }
            if crate::db::RESTING_STATUSES.contains(&task.status.as_str()) {
                return Ok(reply(
                    chat,
                    format!(
                        "task {target} has already ended ({}); /task {target}",
                        task.status
                    ),
                ));
            }
            let text = if note.is_empty() {
                target
            } else {
                note.as_str()
            };
            let id = db.automation_create_for(
                bot,
                automations::Kind::WhenTask,
                target,
                text,
                origin,
                None,
            )?;
            Ok(reply(
                chat,
                format!("🔔 #{id}: I will tell you here when task {target} ends.\n/automation {id} cancel to drop it"),
            ))
        }
        "pr" => {
            let url = match automations::parse_pr_ref(cfg, target) {
                Ok(u) => u,
                Err(e) => return Ok(reply(chat, format!("{e}\n{WHEN_USAGE}"))),
            };
            let text = if note.is_empty() {
                url.as_str()
            } else {
                note.as_str()
            };
            let id = db.automation_create_for(
                bot,
                automations::Kind::WhenPr,
                &url,
                text,
                origin,
                Some(&crate::db::now_rfc3339()),
            )?;
            Ok(reply(
                chat,
                format!(
                    "🔔 #{id}: I will tell you here when {} is green, or fails, is merged or closed (checked every {}).\n/automation {id} cancel to drop it",
                    automations::pr_short(&url),
                    crate::duration::format_duration(cfg.telegram.automations.pr_check_interval)
                ),
            ))
        }
        _ => Ok(reply(chat, WHEN_USAGE)),
    }
}

fn line(cfg: &Config, a: &Automation) -> String {
    let when = match (
        a.state,
        a.next_at.as_deref().and_then(crate::rfc3339::parse),
    ) {
        (State::Active, Some(t)) => format!("at {}", cfg.display_timezone.format_short(t)),
        (State::Done, _) => match a.fired_at.as_deref().and_then(crate::rfc3339::parse) {
            Some(t) => format!("sent {}", cfg.display_timezone.format_short(t)),
            None => "done".into(),
        },
        (State::Cancelled, _) => "cancelled".into(),
        (State::Active, None) => "active".into(),
    };
    match a.kind {
        automations::Kind::Remind => format!("#{} ⏰ {when} · {}", a.id, a.text),
        automations::Kind::Every => {
            let what = automations::Schedule::from_spec(&a.spec)
                .map(|s| s.words())
                .unwrap_or_else(|| format!("every {}", a.spec));
            let state = match (
                a.state,
                a.next_at.as_deref().and_then(crate::rfc3339::parse),
            ) {
                (State::Active, Some(t)) => {
                    format!("next {}", cfg.display_timezone.format_short(t))
                }
                (State::Active, None) => "active".into(),
                (State::Done, _) => "ended".into(),
                (State::Cancelled, _) => "cancelled".into(),
            };
            format!("#{} 🔁 {what} · {state} · {}", a.id, a.text)
        }
        automations::Kind::WhenTask | automations::Kind::WhenPr => {
            let what = if a.kind == automations::Kind::WhenTask {
                format!("when task {} ends", a.spec)
            } else {
                format!("when {} is green", automations::pr_short(&a.spec))
            };
            let state = match a.state {
                State::Active => "waiting".to_string(),
                State::Done => match a.fired_at.as_deref().and_then(crate::rfc3339::parse) {
                    Some(t) => format!("told {}", cfg.display_timezone.format_short(t)),
                    None => "done".into(),
                },
                State::Cancelled => "cancelled".into(),
            };
            let note = if a.text == a.spec || a.text.is_empty() {
                String::new()
            } else {
                format!(" · {}", a.text)
            };
            format!("#{} 🔔 {what} · {state}{note}", a.id)
        }
    }
}

fn list(db: &Db, cfg: &Config, chat: i64, rest: &str, scope: Scope<'_>) -> Result<Outgoing> {
    let all = match rest {
        "" => false,
        "all" => true,
        _ => return Ok(reply(chat, "usage: /automations [all]")),
    };
    let rows: Vec<Automation> = match scope.origin {
        None => db.automations_list_of(scope.bot, all, LIST_MAX)?,
        Some(o) => db.automations_list_from(scope.bot, o, all, LIST_MAX)?,
    };
    if rows.is_empty() {
        return Ok(reply(
            chat,
            if all {
                "No automations yet. /remind <when> <text> adds a reminder."
            } else {
                "No active automations. /remind <when> <text> adds a reminder."
            },
        ));
    }
    let mut text = String::from("Automations\n");
    for a in &rows {
        text.push_str(&line(cfg, a));
        text.push('\n');
    }
    text.push_str("/automation <n> cancel · /remind <when> <text>");
    if !all {
        text.push_str(" · /automations all");
    }
    Ok(reply(chat, text))
}

fn one(db: &Db, cfg: &Config, chat: i64, rest: &str, scope: Scope<'_>) -> Result<Outgoing> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    let usage = "usage: /automation <n> [cancel]";
    let Some(id) = words
        .first()
        .and_then(|n| n.trim_start_matches('#').parse::<i64>().ok())
    else {
        return Ok(reply(chat, usage));
    };
    let Some(a) = db.automation_get(id)?.filter(|a| scope.sees(a)) else {
        return Ok(reply(chat, format!("no automation #{id}")));
    };
    match words.get(1..) {
        Some([]) | None => Ok(reply(
            chat,
            format!(
                "{}\nasked as: {}\n{}",
                line(cfg, &a),
                if a.spec.is_empty() { "-" } else { &a.spec },
                if a.state == State::Active {
                    format!("/automation {id} cancel")
                } else {
                    String::new()
                }
            )
            .trim_end()
            .to_string(),
        )),
        Some(["cancel"]) => {
            if db.automation_cancel(id)? {
                // A kept end of a wait whose bot was away (#673) goes too.
                if a.kind == automations::Kind::WhenTask {
                    db.meta_delete(&automations::missed_key(id))?;
                }
                Ok(reply(
                    chat,
                    format!("✖ automation #{id} cancelled: {}", a.text),
                ))
            } else {
                Ok(reply(chat, format!("automation #{id} is not active")))
            }
        }
        _ => Ok(reply(chat, usage)),
    }
}

/// `ATR:` lines for automations the assistant may drive while they are on:
/// `/remind`, `/automations` and `/automation`.
pub(super) fn extra_commands(text: &str) -> Vec<String> {
    super::items_cmds::atr_lines(
        text,
        &["/remind", "/every", "/when", "/automations", "/automation"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_assistant_drives_reminder_lines() {
        let reply = "Sure.\nATR: /remind 17:00 call back\nATR: /every day 09:00 standup\nATR: /when pr #3\nATR: /automations\nATR: /pause\n```\nATR: /remind 18:00 x\n```\n";
        assert_eq!(
            extra_commands(reply),
            vec![
                "/remind 17:00 call back",
                "/every day 09:00 standup",
                "/when pr #3",
                "/automations"
            ]
        );
    }
}

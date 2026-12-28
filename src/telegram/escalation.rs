//! Escalation rules at the assistant's command path (#676). A roster bot's
//! proposed `ATR:` command is classed (`config::ActionClass`) and the bot's
//! rule for that class decides:
//!
//! - no rule: today's path, unchanged;
//! - `deny`: nothing runs; a reply says why, so the bot can relay it;
//! - `approve`: today's path, whose Confirm card now names the bot and the
//!   rule (every classed command already asks first);
//! - `allow`: today's path, and its Confirm card is settled at once, as if
//!   the owner had tapped Confirm. Only where an owner's tap would be taken
//!   from this chat; elsewhere the card stays, so a guest never gets more
//!   through a bot than by typing.
//!
//! Typed commands are the speaker's own and are not checked here.

use super::*;
use crate::config::{ActionClass, AssistantBot, Decision};

/// What the rules say about one proposed command.
pub(super) struct Rule {
    pub bot: String,
    pub class: ActionClass,
    pub decision: Decision,
}

/// The rule for `cmd` of the bot that proposed it: `ran_as`, the bot the
/// turn ran as (`runs.bot`), else the bot that owns session `key`. `None`
/// when there is no roster bot, the command has no class, or the bot has
/// no rule for it.
pub(super) fn rule_for(cfg: &Config, key: &str, ran_as: &str, cmd: &str) -> Option<Rule> {
    let bot: &AssistantBot = match ran_as {
        crate::config::DEFAULT_BOT => cfg.bot_for_key(key)?,
        name => cfg.bot(name)?,
    };
    if bot.escalation.is_empty() {
        return None;
    }
    let class = ActionClass::of_command(cmd)?;
    let decision = bot.escalation.decision(class)?;
    Some(Rule {
        bot: bot.name.clone(),
        class,
        decision,
    })
}

/// `allow` where an owner's tap would not be taken from this chat (owners
/// listed, the speaker not one of them) becomes `approve`, decided before
/// anything runs.
pub(super) fn for_this_chat(shared: &Shared, chat: i64, mut rule: Rule) -> Rule {
    if rule.decision == Decision::Allow
        && super::commands::owner_refusal(&shared.config.snapshot(), chat).is_some()
    {
        rule.decision = Decision::Approve;
    }
    rule
}

/// `cmd` as a refusal may show it: `/providers add` can carry a key, so
/// only its name is kept; everything goes through the secret redaction.
fn shown_command(cmd: &str) -> String {
    let words: Vec<&str> = cmd.split_whitespace().collect();
    let shown = match words.as_slice() {
        ["/providers", "add", name, _, ..] => format!("/providers add {name} …"),
        _ => cmd.to_string(),
    };
    crate::github_auth::redact_secrets(&shown)
}

/// The reply to a denied command: names the bot, the action and the rule.
pub(super) fn denied(chat: i64, rule: &Rule, cmd: &str) -> Outgoing {
    let cmd = shown_command(cmd);
    let text = format!(
        "⛔ Not done: {} may not {} (escalation rule {} = deny).\nProposed: {cmd}\nAsk the owner to do it, or to change the rule.",
        rule.bot,
        rule.class.phrase(),
        rule.class.name(),
    );
    Outgoing {
        chat_id: chat,
        text: sanitize(&text, &[]),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

/// Classed commands that apply as soon as they run, with no Confirm card of
/// their own. Under a rule they wait on [`hold`]'s card instead.
pub(super) fn applies_at_once(cmd: &str) -> bool {
    let mut words = cmd.split_whitespace();
    let name = words.next().unwrap_or("");
    let name = name.split('@').next().unwrap_or(name);
    let sub = words.next().unwrap_or("");
    matches!(
        (name, sub),
        ("/steer", _) | ("/config", "pull") | ("/assistant", _)
    )
}

/// A Confirm card that runs `cmd` as proposed when settled.
pub(super) fn hold(chat: i64, rule: &Rule, cmd: &str, ran_as: &str) -> Outgoing {
    super::confirm::confirm(
        chat,
        Action::Proposed {
            cmd: cmd.to_string(),
            ran_as: ran_as.to_string(),
        },
        &format!("{} proposes:\n{}", rule.bot, shown_command(cmd)),
    )
}

/// The pending id of a Confirm card (`y:<id>` button), if `o` is one.
pub(super) fn confirm_id(o: &Outgoing) -> Option<u64> {
    let rows = o.markup.as_ref()?.get("inline_keyboard")?.as_array()?;
    rows.iter()
        .filter_map(|r| r.as_array())
        .flatten()
        .filter_map(|b| b.get("callback_data")?.as_str())
        .find_map(|d| d.strip_prefix("y:")?.parse().ok())
}

/// True when `o` is a worker's Confirm card relayed by the hub (its `y:`
/// button kept as `hw:<id>`). It is labelled, never settled here.
fn worker_confirm(shared: &Shared, o: &Outgoing) -> bool {
    let Some(rows) = o
        .markup
        .as_ref()
        .and_then(|m| m.get("inline_keyboard")?.as_array().cloned())
    else {
        return false;
    };
    rows.iter()
        .filter_map(|r| r.as_array())
        .flatten()
        .filter_map(|b| b.get("callback_data")?.as_str())
        .filter_map(|d| crate::hub_chat::kept_callback(&shared.db, d))
        .any(|(_, d)| d.starts_with("y:"))
}

fn approval_line(rule: &Rule) -> String {
    format!(
        "🔐 {} needs the owner's approval to {} (escalation rule {} = approve).",
        rule.bot,
        rule.class.phrase(),
        rule.class.name(),
    )
}

fn prepend(o: &mut Outgoing, line: &str) {
    o.text = match o.text.strip_prefix(HTML_MARK) {
        Some(html) => format!("{HTML_MARK}{}\n{html}", html_escape(line)),
        None => format!("{line}\n{}", o.text),
    };
}

/// Apply `rule` to the replies today's path built for one command.
pub(super) fn apply(shared: &Shared, chat: i64, rule: &Rule, outs: Vec<Outgoing>) -> Vec<Outgoing> {
    match rule.decision {
        // Handled before the command runs.
        Decision::Deny => outs,
        Decision::Approve => outs
            .into_iter()
            .map(|mut o| {
                if confirm_id(&o).is_some() || worker_confirm(shared, &o) {
                    prepend(&mut o, &approval_line(rule));
                }
                o
            })
            .collect(),
        Decision::Allow => {
            // `for_this_chat` already made this `approve` where only an
            // owner may confirm; kept as a second guard.
            if super::commands::owner_refusal(&shared.config.snapshot(), chat).is_some() {
                return outs;
            }
            outs.into_iter()
                .map(|o| settle_now(shared, chat, rule, o))
                .collect()
        }
    }
}

fn settle_now(shared: &Shared, chat: i64, rule: &Rule, o: Outgoing) -> Outgoing {
    let Some(id) = confirm_id(&o) else {
        return o;
    };
    match super::confirm::take_pending_status(id, chat) {
        super::confirm::TakePending::Valid(p) => {
            let done = format!(
                "Done without asking ({} = allow for {})",
                rule.class.name(),
                rule.bot
            );
            let mut out = super::confirm::settle_pending(shared, chat, p, None, None, &done);
            // A new message, not an edit of a card nobody saw.
            out.edit_message_id = None;
            out.callback_toast = None;
            // Keep a URL button (an opened PR); drop the empty keyboard.
            let has_buttons = out
                .markup
                .as_ref()
                .and_then(|m| m.get("inline_keyboard")?.as_array().map(|r| !r.is_empty()))
                .unwrap_or(false);
            if !has_buttons {
                out.markup = None;
            }
            out
        }
        super::confirm::TakePending::Expired(_) => o,
    }
}

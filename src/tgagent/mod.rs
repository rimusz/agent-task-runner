//! Optional Telegram agent: name, persona, durable memory, plain-language
//! tasks, and a live hub/swarm status block.
//!
//! `[telegram.agent] enabled = false` (the default, and the result of deleting
//! the table) leaves every existing path unchanged. Delete this module and
//! the marked hook calls to compile back to today's behaviour.

use crate::util::ResultLogExt;
pub(crate) mod brain;
mod label;
mod memory;
mod status;

use crate::app::{ConfigHandle, Shared};
use crate::config::Config;
use crate::db::Db;
use crate::github_auth::redact_secrets;
use crate::telegram::Outgoing;
use serde_json::Value;

pub use status::{
    clear_worker_cache_for_test, note_worker_poll, set_worker_cache_for_test,
    with_worker_cache_for_test,
};

/// Confirmed by the existing Telegram/Slack Confirm button. No other side effect.
#[derive(Clone, Debug)]
pub enum AgentAction {
    Remember {
        text: String,
    },
    Forget {
        n: usize,
    },
    Label {
        repo: String,
        issue: i64,
        label: String,
    },
    /// A dated line in `<memory dir>/<topic>.md` (Slack asks first, #400).
    Note {
        topic: String,
        text: String,
    },
    /// Replace `SOUL.md` (`replace`) or add one line to it (#400).
    Soul {
        text: String,
        replace: bool,
    },
    /// Append a line to a shared notes file and push it (#381).
    BrainNote {
        file: String,
        text: String,
    },
}

pub fn default_personality(name: &str) -> String {
    format!(
        "{name} is a concise, direct, friendly operator for the owner. \
Answer in plain language. Give times in UTC with Dubai in brackets (UTC+4). \
Say plainly when you are unsure. Never invent status."
    )
}

/// Persona: `persona_file`, else `SOUL.md` in the memory dir (#400), else
/// the inline `personality`, else the default.
fn personality_text(cfg: &Config) -> String {
    let file = &cfg.telegram.agent.persona_file;
    if !file.as_os_str().is_empty() {
        if let Ok(raw) = std::fs::read_to_string(file) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let redacted = redact_secrets(trimmed);
                if redacted == trimmed {
                    return redacted;
                }
            }
        }
    }
    if let Some(soul) = memory::read_soul(cfg) {
        return soul;
    }
    seed_personality(cfg)
}

fn seed_personality(cfg: &Config) -> String {
    let inline = cfg.telegram.agent.personality.trim();
    if !inline.is_empty() {
        return inline.to_string();
    }
    default_personality(&cfg.telegram.agent.name)
}

/// Stable instructions (name + persona + routing). Not placed after
/// `prompt::VARIABLE_MARKER`, so the prompt-cache prefix stays put while
/// the chat log and live status change (stable memory and the shared brain
/// come from [`stable_context`] and move it only when they change).
pub fn stable_instructions(cfg: &Config) -> String {
    let name = &cfg.telegram.agent.name;
    let persona = personality_text(cfg);
    let brain = if cfg.telegram.agent.shared_brain.enabled() {
        "The `## Shared brain` block holds team rulings and notes: follow them. Propose a lasting ruling with \
`ATR: /brain note <file.md> <text>` (the owner confirms; atr pushes it).\n"
    } else {
        ""
    };
    let labels = if cfg.telegram.agent.allow_issue_labels {
        "For a hub GitHub issue emit exactly one `ATR: /label <repo> <issue> <intake label>`.\n"
    } else {
        ""
    };
    let rules = escalation_instructions(cfg);
    format!(
        "\n## {name}\n\
Name: {name}\n\
{persona}\n\n\
You are one assistant in Telegram and Slack: the same persona, memory and shared brain everywhere; each chat or Slack thread has its own session, \
and `## Who you are talking to` says who wrote. Answer status questions only from the live status block or `ATR: /diag` output. \
Say plainly when you are unsure. Never invent queue counts, worker health, or task results.\n\
How you work: answer quick questions yourself; look up live state with `ATR: /diag`; propose every action as one `ATR:` line \
for the owner to confirm; hand real work (a code change, an investigation on a repo, a long check) to atr as a task instead of doing it here.\n\
For work, emit exactly one `ATR: /add <repo|host> --labels <one class: atr:test|atr:code|atr:go> [--provider P] <prompt>`.\n\
{labels}\
{brain}\
Save a durable one-line fact with `ATR: /remember <text>`, details on a topic with `ATR: /note <topic> <text>`, \
and propose a change to how you work with `ATR: /soul add <line>` (owner confirms). No secrets in any of them.\n\
Never ask for or store tokens, keys, passwords, or env values.\n{rules}"
    )
}

/// The roster bot's escalation rules (#676) as one instruction line, so it
/// does not propose what atr will refuse. Empty with no rules: the prompt
/// is unchanged.
fn escalation_instructions(cfg: &Config) -> String {
    let Some(bot) = cfg.bot(&cfg.telegram.active_bot) else {
        return String::new();
    };
    if bot.escalation.is_empty() {
        return String::new();
    }
    let rules = escalation_summary(&bot.escalation);
    format!(
        "Your escalation rules: {rules}. allow = atr applies it without asking; approve = the owner confirms; \
deny = atr refuses it, so do not propose it: tell the person to ask the owner.\n"
    )
}

fn escalation_summary(e: &crate::config::Escalation) -> String {
    e.rules()
        .map(|(c, d)| format!("{} = {}", c.name(), d.name()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Workspace README when the agent is on. The assistant CLI reads this file.
pub fn sync_workspace_readme(dir: &std::path::Path, cfg: &Config) -> anyhow::Result<()> {
    if !cfg.telegram.agent.enabled {
        return Ok(());
    }
    // SOUL.md starts as today's persona; the owner edits it from then on.
    if let Err(e) = memory::ensure_soul(cfg, &seed_personality(cfg)) {
        tracing::warn!("telegram agent SOUL.md: {e:#}");
    }
    let mut text = stable_instructions(cfg);
    if cfg.telegram.agent.memory.enabled {
        text.push_str(
            "\nMemory stays on this host (`MEMORY.md` and `log/`). \
Use `ATR: /remember` for facts. Never store a token, key, password, or env value. \
Do not push the memory git repo.\n",
        );
    }
    text.push_str("Do not edit files here. Do not use the shell.\n");
    let readme = dir.join("README.md");
    crate::util::refuse_symlinks_near(&readme, 0)?;
    // Write only on a real change (#400 prompt caching: no churn per turn).
    if std::fs::read_to_string(&readme).ok().as_deref() != Some(text.as_str()) {
        std::fs::write(readme, text)?;
    }
    Ok(())
}

/// The part of the agent's context that changes only on a real edit:
/// memory facts, topic notes, context files and the shared brain, in a
/// fixed order with no clock (#400 prompt caching). It goes in the stable
/// prefix, so the provider caches it with the session; a change moves the
/// prefix hash once and the next turn starts a fresh session.
pub fn stable_context(cfg: &Config) -> String {
    if !cfg.telegram.agent.enabled {
        return String::new();
    }
    let mut out = String::new();
    for block in [memory::stable_block(cfg), brain::context_block(cfg)] {
        if block.trim().is_empty() {
            continue;
        }
        out.push('\n');
        out.push_str(block.trim_end());
        out.push('\n');
    }
    redact_secrets(&out)
}

/// Meta key that records who wrote the latest message of an assistant chat.
pub fn speaker_key(task_key: &str) -> String {
    format!("assistant.speaker.{task_key}")
}

/// `telegram:<chat>` or `slack:<user>` for [`speaker_key`].
pub fn record_speaker(db: &Db, task_key: &str, speaker: &str) {
    if !speaker.is_empty() {
        db.meta_set(&speaker_key(task_key), speaker)
            .or_log("db.meta_set");
    }
}

/// `## Who you are talking to` (#400): the owner's name from
/// `[[telegram.agent.owner]]` and where they wrote from.
pub fn speaker_block(cfg: &Config, speaker: &str, task_key: &str) -> String {
    let (via, id) = speaker.split_once(':').unwrap_or(("", ""));
    let owner = cfg.telegram.agent.owners.iter().find(|o| match via {
        "telegram" => id.parse::<i64>().is_ok_and(|c| c != 0 && c == o.telegram),
        "slack" => !o.slack.is_empty() && o.slack == id,
        _ => false,
    });
    let place = match via {
        "telegram" => "Telegram".to_string(),
        "slack" => match crate::slack::thread_from_assistant_key(task_key) {
            Some(_) => format!(
                "a Slack thread in channel {}",
                crate::slack::channel_from_assistant_key(task_key).unwrap_or_default()
            ),
            None => "a Slack DM".to_string(),
        },
        _ => return String::new(),
    };
    let app = if via == "slack" { "Slack" } else { "Telegram" };
    // The same rule as the Confirm check (`commands::owner_refusal`): with
    // no owner listed, the allow-list decides and every allowed chat may
    // confirm.
    let who = match owner {
        Some(o) => format!("{} (owner)", o.name),
        None if cfg.telegram.agent.owners.is_empty() => format!(
            "an allowed {app} user ({id}). No [[telegram.agent.owner]] is listed, so the allow-list decides: this chat may confirm every proposed command"
        ),
        None => format!(
            "an allowed {app} user ({id}) not listed as an owner: Confirm on a command that changes something is refused for them"
        ),
    };
    format!("## Who you are talking to\n{who}, on {place}.\n")
}

/// Who wrote, the recent memory log, then live status. All belong after
/// `VARIABLE_MARKER`; stable memory and the shared brain are in
/// [`stable_context`].
/// `cfg` is the turn's prepared config (laid out for the chat's roster bot,
/// #673), so the tail reads the same bot's memory as the stable prefix.
pub fn variable_tail(shared: &Shared, cfg: &Config, task_key: &str) -> String {
    if !cfg.telegram.agent.enabled {
        return String::new();
    }
    let mut out = String::new();
    if let Ok(Some(speaker)) = shared.db.meta_get(&speaker_key(task_key)) {
        out.push_str(&speaker_block(cfg, &speaker, task_key));
    }
    // Facts, topics, context and the shared brain are in the stable prefix
    // ([`stable_context`]); only what changes every turn goes here.
    let log = memory::log_block(cfg);
    if !log.is_empty() {
        out.push_str(&log);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    let live = status::live_block(shared);
    if !live.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&live);
    }
    redact_secrets(&out)
}

pub fn on_assistant_turn(config: &ConfigHandle, db: &Db, key: &str, run_id: i64, outcome: &str) {
    // #673: the turn goes into the memory folder of the bot the run ran as
    // (`runs.bot`), even if the config moved the chat since. A bot gone from
    // the config gets no log line.
    let ran_as = db.run_bot(run_id).ok().flatten().unwrap_or_default();
    let Some(cfg) = config_as(&config.snapshot(), &ran_as) else {
        return;
    };
    if !cfg.telegram.agent.enabled || !cfg.telegram.agent.memory.enabled {
        return;
    }
    let user = db
        .run_prompt(key, run_id)
        .ok()
        .flatten()
        .unwrap_or_default();
    let reply = if outcome == "success" {
        let events = db.events_for_run(run_id).unwrap_or_default();
        crate::handoff::last_assistant_text(&events).unwrap_or_default()
    } else {
        outcome.to_string()
    };
    let provider = db
        .list_runs(Some(key))
        .ok()
        .and_then(|rows| rows.into_iter().rev().find(|r| r.id == run_id))
        .map(|r| r.provider)
        .unwrap_or_else(|| "-".into());
    let mut proposed = crate::telegram::parse_atr_commands(&reply);
    for extra in extra_commands(&reply) {
        if !proposed.iter().any(|c| c == &extra) {
            proposed.push(extra);
        }
    }
    let proposed = if proposed.is_empty() {
        "-".to_string()
    } else {
        proposed.join("; ")
    };
    memory::log_turn(&cfg, &provider, &user, &reply, &proposed, "-").or_log("memory.log_turn");
    memory::settle(&cfg, db).or_log("memory.settle");
}

pub fn on_notify_tick(config: &ConfigHandle, db: &Db) {
    let cfg = config.snapshot();
    if cfg.telegram.agent.enabled && cfg.telegram.agent.memory.enabled {
        memory::settle(&cfg, db).or_log("memory.settle");
        // #673: each roster bot's own memory folder too.
        for bot in &cfg.telegram.bots {
            memory::settle(&cfg.for_bot(Some(bot)), db).or_log("memory.settle");
        }
    }
    brain::maybe_sync(&cfg, false);
}

/// A chat turn starts a fresh CLI session: pull the shared brain in the
/// background (this turn reads the copy already there).
pub fn on_session_start(cfg: &Config) {
    brain::maybe_sync(cfg, true);
}

/// `session` is the chat session key (`tg<chat>` / `sl_<channel>`) the task
/// was queued from: its bot's memory remembers `key` (#673). The new task's
/// own key names no chat, so it cannot pick the bot.
pub fn note_queued(config: &ConfigHandle, session: &str, key: &str) {
    let cfg = config.snapshot().with_bot_for_key(session);
    let _ = memory::note_queued(&cfg, key);
}

/// `ATR:` lines that exist only while the agent is on.
pub fn extra_commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let Some(rest) = line
            .strip_prefix("ATR:")
            .or_else(|| line.strip_prefix("atr:"))
        else {
            continue;
        };
        let cmd = rest.trim();
        let name = cmd.split_whitespace().next().unwrap_or("");
        if matches!(
            name,
            "/remember"
                | "/forget"
                | "/memory"
                | "/label"
                | "/hub"
                | "/swarm"
                | "/whoami"
                | "/note"
                | "/soul"
                | "/brain"
        ) && !out.iter().any(|c| c == cmd)
        {
            out.push(cmd.to_string());
        }
    }
    out
}

fn pages(chat: i64, body: &str) -> Vec<Outgoing> {
    let body = redact_secrets(body);
    let parts = crate::status::split_telegram_text(&body, 3200);
    if parts.is_empty() {
        return vec![Outgoing {
            chat_id: chat,
            text: "(empty)".into(),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        }];
    }
    parts
        .into_iter()
        .map(|text| Outgoing {
            chat_id: chat,
            text,
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        })
        .collect()
}

fn one(chat: i64, text: String) -> Vec<Outgoing> {
    vec![Outgoing {
        chat_id: chat,
        text: redact_secrets(&text),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }]
}

/// `base` laid out for the roster bot named `bot` (#673; `''` = the default
/// assistant, unchanged). `None` when that bot is no longer configured.
fn config_as(base: &Config, bot: &str) -> Option<Config> {
    if bot.is_empty() {
        return Some(base.clone());
    }
    base.bot(bot).map(|b| base.for_bot(Some(b)))
}

/// Typed commands and `ATR:` lines. `None` when the agent is off or the
/// command is not an agent command (caller keeps today's path).
pub fn try_pages(shared: &Shared, chat: i64, raw: &str) -> Option<Vec<Outgoing>> {
    try_pages_as(shared, chat, raw, None)
}

/// [`try_pages`] for `ATR:` lines of a reply (#673): `ran_as` is the bot the
/// run ran as (`runs.bot`), so a memory command in the reply acts on that
/// bot's memory even when the chat moved to another bot meanwhile. `None` =
/// a typed command: the chat's bot as the config says now.
pub fn try_pages_as(
    shared: &Shared,
    chat: i64,
    raw: &str,
    ran_as: Option<&str>,
) -> Option<Vec<Outgoing>> {
    // #673: `/memory`, `/remember`, `/soul`, `/whoami` … act on the chat's bot.
    let base = shared.config.snapshot();
    if !base.telegram.agent.enabled {
        return None;
    }
    let cfg = match ran_as {
        None => base.with_bot_for_key(&crate::telegram::assistant_task_key(chat)),
        Some(bot) => match config_as(&base, bot) {
            Some(cfg) => cfg,
            None if !matches!(
                crate::telegram::strip_bot_mention(raw)
                    .split_whitespace()
                    .next()
                    .unwrap_or(""),
                "/remember" | "/forget" | "/memory" | "/note" | "/soul" | "/whoami"
            ) =>
            {
                return None
            }
            None => {
                return Some(one(
                    chat,
                    format!("the assistant {bot:?} is no longer configured; nothing was changed"),
                ))
            }
        },
    };
    let text = crate::telegram::strip_bot_mention(raw);
    let mut parts = text.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    match cmd {
        "/whoami" => Some(pages(chat, &whoami(&cfg))),
        "/memory" => {
            let mut out = pages(chat, &memory::show(&cfg));
            if let Some(first) = out.first_mut() {
                first.markup = memory::forget_keyboard(memory::fact_count(&cfg));
            }
            Some(out)
        }
        "/remember" => {
            let rest = text
                .split_once(char::is_whitespace)
                .map(|(_, r)| r.trim())
                .unwrap_or("");
            if crate::telegram::is_slack_transport() {
                if !cfg.telegram.agent.memory.enabled {
                    return Some(one(chat, "memory is off".into()));
                }
                match memory::accept_text(rest) {
                    Ok(clean) => Some(vec![crate::telegram::confirm_agent(
                        &cfg.telegram.active_bot,
                        chat,
                        AgentAction::Remember {
                            text: clean.clone(),
                        },
                        &format!("Remember this fact?\n{clean}"),
                    )]),
                    Err(e) => Some(one(chat, e.to_string())),
                }
            } else {
                Some(one(
                    chat,
                    memory::remember(&cfg, rest).unwrap_or_else(|e| e),
                ))
            }
        }
        "/forget" => {
            let n = parts.next().unwrap_or("");
            let Ok(n) = n.parse::<usize>() else {
                return Some(one(chat, "usage: /forget <n>".into()));
            };
            if n == 0 {
                return Some(one(chat, "usage: /forget <n>".into()));
            }
            match memory::preview_fact(&cfg, n) {
                Ok(fact) => Some(vec![crate::telegram::confirm_agent(
                    &cfg.telegram.active_bot,
                    chat,
                    AgentAction::Forget { n },
                    &format!("Forget fact {n}?\n{fact}"),
                )]),
                Err(e) => Some(one(chat, e)),
            }
        }
        "/label" => Some(label_proposal(shared, chat, &cfg, &text)),
        "/note" => {
            let topic = parts.next().unwrap_or("");
            let rest = parts.collect::<Vec<&str>>().join(" ");
            if crate::telegram::is_slack_transport() {
                // Same rule as `/remember` on Slack: nothing is written
                // until the owner confirms (#400 review).
                if !cfg.telegram.agent.memory.enabled {
                    return Some(one(chat, "memory is off".into()));
                }
                if !memory::topic_ok(topic) {
                    return Some(one(
                        chat,
                        "usage: /note <topic> <text> (topic: a-z, 0-9, -)".into(),
                    ));
                }
                return Some(match memory::accept_text(&rest) {
                    Ok(clean) => vec![crate::telegram::confirm_agent(
                        &cfg.telegram.active_bot,
                        chat,
                        AgentAction::Note {
                            topic: topic.to_string(),
                            text: clean.clone(),
                        },
                        &format!("Save this note in {topic}.md?\n{clean}"),
                    )],
                    Err(e) => one(chat, e.to_string()),
                });
            }
            Some(one(
                chat,
                memory::note(&cfg, topic, &rest).unwrap_or_else(|e| e),
            ))
        }
        "/soul" => Some(soul_command(chat, &cfg, parts.collect())),
        "/brain" => Some(brain_command(chat, &cfg, parts.collect())),
        _ => None,
    }
}

/// `/soul` shows the persona; `/soul add <line>` and `/soul set <text>`
/// change `SOUL.md` after Confirm (typed or proposed by the assistant).
fn soul_command(chat: i64, cfg: &Config, args: Vec<&str>) -> Vec<Outgoing> {
    let (sub, rest) = match args.split_first() {
        None => return pages(chat, &personality_text(cfg)),
        Some((s, r)) => (*s, r.join(" ")),
    };
    let replace = match sub {
        "add" => false,
        "set" => true,
        _ => return one(chat, "usage: /soul [add <line> | set <text>]".into()),
    };
    if !cfg.telegram.agent.memory.enabled {
        return one(
            chat,
            "memory is off: SOUL.md lives in the memory dir".into(),
        );
    }
    match memory::accept_text(&rest) {
        Ok(clean) => {
            let question = if replace {
                format!("Replace SOUL.md with this?\n{clean}")
            } else {
                format!("Add this line to SOUL.md?\n{clean}")
            };
            vec![crate::telegram::confirm_agent(
                &cfg.telegram.active_bot,
                chat,
                AgentAction::Soul {
                    text: clean,
                    replace,
                },
                &question,
            )]
        }
        Err(e) => one(chat, e.to_string()),
    }
}

/// `/brain` status, `/brain pull` (background), `/brain note <file.md> <text>`
/// (Confirm, then one commit pushed).
fn brain_command(chat: i64, cfg: &Config, args: Vec<&str>) -> Vec<Outgoing> {
    match args.as_slice() {
        [] => one(chat, brain::status_text(cfg)),
        ["pull"] => {
            if !cfg.telegram.agent.shared_brain.enabled() {
                return one(chat, brain::status_text(cfg));
            }
            let text = if brain::pull_now(cfg) {
                "pulling the shared brain in the background; /brain shows the result"
            } else {
                "a shared brain pull is already running; /brain shows the result"
            };
            one(chat, text.into())
        }
        ["note", file, rest @ ..] => {
            if !cfg.telegram.agent.shared_brain.enabled() {
                return one(chat, brain::status_text(cfg));
            }
            if !brain::note_file_ok(file) {
                return one(chat, "usage: /brain note <file.md> <text>".into());
            }
            match memory::accept_text(&rest.join(" ")) {
                Ok(clean) => vec![crate::telegram::confirm_agent(
                    &cfg.telegram.active_bot,
                    chat,
                    AgentAction::BrainNote {
                        file: file.to_string(),
                        text: clean.clone(),
                    },
                    &format!(
                        "Write to the shared brain and push?\n{file}: {clean}\n({})",
                        brain::display_source(&cfg.telegram.agent.shared_brain.source)
                    ),
                )],
                Err(e) => one(chat, e.to_string()),
            }
        }
        _ => one(chat, "usage: /brain [pull | note <file.md> <text>]".into()),
    }
}

fn whoami(cfg: &Config) -> String {
    let order = cfg.assistant_order();
    let providers = if !order.is_empty() {
        order.join(", ")
    } else {
        cfg.telegram.assistant.provider.trim().to_string()
    };
    let memory = if cfg.telegram.agent.memory.enabled {
        format!(
            "on ({}, {} facts, {} log days)",
            cfg.telegram.agent.memory.dir.display(),
            memory::fact_count(cfg),
            cfg.telegram.agent.memory.log_days
        )
    } else {
        "off".into()
    };
    let rules = match cfg.bot(&cfg.telegram.active_bot) {
        Some(bot) if !bot.escalation.is_empty() => {
            format!("\nescalation: {}", escalation_summary(&bot.escalation))
        }
        _ => String::new(),
    };
    format!(
        "{}\n{}\nchat providers: {providers}\nmemory: {memory}{rules}",
        cfg.telegram.agent.name,
        personality_text(cfg)
    )
}

fn label_proposal(_shared: &Shared, chat: i64, cfg: &Config, text: &str) -> Vec<Outgoing> {
    let rest = text
        .split_once(char::is_whitespace)
        .map(|(_, r)| r.trim())
        .unwrap_or("");
    let mut bits = rest.split_whitespace();
    let repo = bits.next().unwrap_or("");
    let issue = bits.next().unwrap_or("");
    let label = bits.next().unwrap_or("");
    if repo.is_empty() || issue.is_empty() || label.is_empty() {
        return one(chat, "usage: /label <repo> <issue> <label>".into());
    }
    let Ok(issue_n) = issue.parse::<i64>() else {
        return one(chat, "usage: /label <repo> <issue> <label>".into());
    };
    match label::proposal(cfg, repo, issue_n, label) {
        Ok(summary) => vec![crate::telegram::confirm_agent(
            &cfg.telegram.active_bot,
            chat,
            AgentAction::Label {
                repo: repo.to_string(),
                issue: issue_n,
                label: label.to_string(),
            },
            &summary,
        )],
        Err(e) => one(chat, e),
    }
}

/// `/test <repo> #N`: Confirm card for the hub proof intake label, or a
/// plain refusal. Same gates as `/label`.
pub fn proof_label_confirm(
    cfg: &Config,
    chat: i64,
    repo: &str,
    issue: i64,
    label: &str,
) -> Vec<Outgoing> {
    // The chat's roster bot (#673); `cfg` is the base config here.
    let bot = cfg.bot_name_for_key(&crate::telegram::assistant_task_key(chat));
    match label::proposal(cfg, repo, issue, label) {
        Ok(summary) => vec![crate::telegram::confirm_agent(
            &bot,
            chat,
            AgentAction::Label {
                repo: repo.to_string(),
                issue,
                label: label.to_string(),
            },
            &format!("Trigger hub proof?\n{summary}"),
        )],
        Err(e) => one(chat, e),
    }
}

/// `key` is the chat's session key: a memory edit lands in the memory of
/// that chat's roster bot (#673).
pub fn apply_confirmed_result(
    config: &ConfigHandle,
    key: &str,
    action: AgentAction,
) -> std::result::Result<String, String> {
    apply_confirmed_result_on(config, config.snapshot(), key, action)
}

/// [`apply_confirmed_result`] on `snapshot`: the same config the caller
/// checked the chat's bot against, so a reload in between cannot move the
/// edit to another bot's memory.
pub fn apply_confirmed_result_on(
    config: &ConfigHandle,
    snapshot: Config,
    key: &str,
    action: AgentAction,
) -> std::result::Result<String, String> {
    let cfg = snapshot.with_bot_for_key(key);
    let res = match action {
        AgentAction::Remember { text } => memory::remember(&cfg, &text),
        AgentAction::Forget { n } => memory::forget(&cfg, n),
        AgentAction::Label { repo, issue, label } => {
            label::apply(&cfg, &config.path, &repo, issue, &label)
        }
        AgentAction::Note { topic, text } => memory::note(&cfg, &topic, &text),
        AgentAction::Soul { text, replace } => memory::edit_soul(&cfg, &text, replace),
        AgentAction::BrainNote { file, text } => brain::note(&cfg, &file, &text),
    };
    res.map(|s| redact_secrets(&s))
        .map_err(|e| redact_secrets(&e))
}

pub fn apply_confirmed(config: &ConfigHandle, chat: i64, action: AgentAction) -> Outgoing {
    let key = crate::telegram::assistant_task_key(chat);
    let text = match apply_confirmed_result(config, &key, action) {
        Ok(s) | Err(s) => s,
    };
    Outgoing {
        chat_id: chat,
        text,
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

/// Human `/hosts` card (Telegram HTML body, no mark). Works with the agent off.
pub fn hosts_html(shared: &Shared) -> String {
    status::hosts_html(shared)
}

pub fn help_extra() -> &'static str {
    "\n\nAgent\n\
• /whoami — name, chat providers, memory\n\
• /memory · /remember <text> · /forget <n> (Confirm)\n\
• /note <topic> <text> — details in memory/<topic>.md\n\
• /soul — persona; /soul add <line> · /soul set <text> (Confirm)\n\
• /brain — shared brain; /brain pull · /brain note <file.md> <text> (Confirm, pushes)\n\
• /hosts (/hub, /swarm) — workers and queue, no LLM turn\n\
• /label <repo> <issue> <label> — hub intake label (Confirm)"
}

fn memory_place(cfg: &Config) -> String {
    if cfg.telegram.agent.memory.enabled {
        cfg.telegram.agent.memory.dir.display().to_string()
    } else {
        "off".into()
    }
}

/// `on (<name>, memory <dir>, N facts, M log days)`.
pub fn status_detail(cfg: &Config) -> String {
    let facts = if cfg.telegram.agent.memory.enabled {
        memory::fact_count(cfg)
    } else {
        0
    };
    let days = if cfg.telegram.agent.memory.enabled {
        cfg.telegram.agent.memory.log_days
    } else {
        0
    };
    format!(
        "on ({}, memory {}, {facts} facts, {days} log days)",
        cfg.telegram.agent.name,
        memory_place(cfg)
    )
}

pub fn status_line(cfg: &Config) -> Option<String> {
    if !cfg.telegram.agent.enabled {
        return None;
    }
    Some(format!("telegram agent: {}", status_detail(cfg)))
}

pub fn dashboard_field(cfg: &Config) -> Option<Value> {
    if !cfg.telegram.agent.enabled {
        return None;
    }
    let facts = if cfg.telegram.agent.memory.enabled {
        memory::fact_count(cfg)
    } else {
        0
    };
    let days = if cfg.telegram.agent.memory.enabled {
        cfg.telegram.agent.memory.log_days
    } else {
        0
    };
    Some(serde_json::json!({
        "name": cfg.telegram.agent.name,
        "memory": cfg.telegram.agent.memory.enabled,
        "facts": facts,
        "log_days": days,
    }))
}

pub fn doctor_check(cfg: &Config) -> Option<crate::doctor::Check> {
    if !cfg.telegram.agent.enabled {
        return None;
    }
    let bad = cfg.telegram.agent.memory.enabled
        && memory::mode_of(&cfg.telegram.agent.memory.dir).is_some_and(|m| m != 0o700);
    Some(crate::doctor::Check {
        name: "telegram agent".into(),
        status: if bad {
            crate::doctor::Status::Warn
        } else {
            crate::doctor::Status::Ok
        },
        detail: status_detail(cfg),
        hint: bad.then(|| "chmod 700 the telegram agent memory dir".into()),
    })
}

#[cfg(test)]
mod tests;

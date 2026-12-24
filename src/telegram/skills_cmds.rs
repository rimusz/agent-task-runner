//! `/skills` and `/skill <name>` (#402, part C): the operator's local
//! skills for the assistant, read-only from chat. With `[telegram.skills]`
//! off they answer that skills are off and the folder is not read. With
//! owners listed only an owner may use them.

use super::*;
use crate::app::ConfigHandle;

pub(super) const SKILLS_OFF: &str = "skills are off; set [telegram.skills] enabled = true";
const OWNER_ONLY: &str = "only an owner ([[telegram.agent.owner]]) can read skills";
/// The longest skill text shown in a chat message.
const SHOW_MAX: usize = 3000;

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

pub(super) fn handle(config: &ConfigHandle, chat: i64, name: &str, rest: &str) -> Outgoing {
    let cfg = config.snapshot();
    if !crate::assistant_skills::enabled(&cfg) {
        return reply(chat, SKILLS_OFF);
    }
    if super::commands::owner_refusal(&cfg, chat).is_some() {
        return reply(chat, OWNER_ONLY);
    }
    let found = crate::assistant_skills::load(&cfg);
    let dir = cfg.telegram.skills.dir.display().to_string();
    match (name, rest.trim()) {
        ("skills", _) => {
            if found.skills.is_empty() {
                return reply(
                    chat,
                    format!("No skills yet. Put markdown how-tos in {dir} (<name>.md or <name>/SKILL.md)."),
                );
            }
            let mut text = format!("Skills ({dir})\n");
            for s in &found.skills {
                text.push_str(&format!("• {} — {}\n", s.name, s.description));
            }
            if !found.skipped.is_empty() {
                text.push_str(&format!("left out: {}\n", found.skipped.join(", ")));
            }
            text.push_str("/skill <name> shows one");
            reply(chat, text)
        }
        ("skill", "") => reply(chat, "usage: /skill <name>"),
        ("skill", want) => match found.skills.iter().find(|s| s.name == want) {
            Some(s) => {
                let mut text: String = s.text.chars().take(SHOW_MAX).collect();
                if s.text.chars().count() > SHOW_MAX {
                    text.push_str("\n… (cut; the assistant reads all of it)");
                }
                reply(chat, format!("{}\n\n{text}", s.name))
            }
            None => reply(chat, format!("no skill {want}; /skills lists them")),
        },
        _ => reply(chat, "usage: /skills · /skill <name>"),
    }
}

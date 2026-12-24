//! `/model` and `/task_model` (#402): which provider and model the chat
//! itself uses, and which the tasks it starts use, chosen from the chat.
//!
//! Both are soft: the named provider is preferred and the model applies
//! while the turn or task runs on it; a limited or cooling provider still
//! falls back down the usual order (a model only for its own provider).
//! `/add --model` stays the strict "only this provider/model" pin.

use super::*;
use crate::app::ConfigHandle;
use crate::db::Db;

/// Meta key of this chat's chat-turn model (provider pin is
/// `telegram.assistant.<scope>`, see `/assistant`).
pub(super) fn chat_model_key(chat: i64) -> String {
    format!(
        "telegram.assistant.model.{}",
        super::assistant::pref_scope(chat)
    )
}

/// Meta key of this chat's default `provider[ model]` for tasks it starts.
pub(super) fn task_model_key(chat: i64) -> String {
    format!("telegram.task_model.{}", super::assistant::pref_scope(chat))
}

fn meta(db: &Db, key: &str) -> Option<String> {
    db.meta_get(key)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The chat-turn model for this chat, if one is set.
pub(super) fn chat_model(db: &Db, chat: i64) -> Option<String> {
    meta(db, &chat_model_key(chat))
}

/// This chat's default `(provider, model)` for tasks it starts.
pub(super) fn task_default(db: &Db, chat: i64) -> Option<(String, Option<String>)> {
    let v = meta(db, &task_model_key(chat))?;
    let mut it = v.split_whitespace();
    let p = it.next()?.to_string();
    Some((p, it.next().map(str::to_string)))
}

fn state_word(db: &Db, p: &crate::config::Provider) -> &'static str {
    let enabled = db
        .enabled_override(&p.name)
        .ok()
        .flatten()
        .unwrap_or(p.enabled);
    if !enabled {
        return "disabled";
    }
    if !p.cli.exists() {
        return "CLI missing";
    }
    let clock = crate::clock::Clock::system();
    if crate::quota::limit_reset_active(db, &p.name, &clock).unwrap_or(false)
        || crate::quota::over_quota(db, p, &clock).unwrap_or(false)
    {
        return "limited";
    }
    match db.provider_blocked(&p.name) {
        Ok((true, _)) => "cooling",
        _ => "ok",
    }
}

/// Every configured provider with its configured model and state.
fn choices(db: &Db, cfg: &Config) -> String {
    cfg.providers
        .iter()
        .map(|p| {
            let model = if p.model.is_empty() {
                "CLI default"
            } else {
                p.model.as_str()
            };
            format!("• {} ({model}) — {}", p.name, state_word(db, p))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Check a choice: the provider exists and is enabled with its CLI, and the
/// model fits its kind. `Ok(note)` carries a warning for a provider that is
/// limited or cooling right now (turns fall back meanwhile).
fn check(
    db: &Db,
    cfg: &Config,
    provider: &str,
    model: Option<&str>,
) -> std::result::Result<Option<String>, String> {
    if let Err(e) = crate::task::validate_overrides(cfg, Some(provider), model, &[] as &[&str]) {
        let why = match (cfg.provider(provider), model) {
            (Some(p), Some(m)) => crate::tui::unusable_model_reason(&p.kind, m)
                .map(|r| format!("\n{r}"))
                .unwrap_or_default(),
            _ => String::new(),
        };
        return Err(format!("{e:#}{why}\nchoices:\n{}", choices(db, cfg)));
    }
    let p = cfg.provider(provider).expect("validated");
    match state_word(db, p) {
        "ok" => Ok(None),
        s @ ("disabled" | "CLI missing") => Err(format!(
            "{provider} is {s}; pick an enabled provider:\n{}",
            choices(db, cfg)
        )),
        s => Ok(Some(format!(
            "{provider} is {s} right now: until it is back, turns fall back to the next provider ({}).",
            cfg.assistant_order()
                .into_iter()
                .filter(|n| n != provider)
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Store chat settings; a failed write is said, not hidden.
fn save(db: &Db, pairs: &[(&str, &str)]) -> Result<(), String> {
    for (k, v) in pairs {
        db.meta_set(k, v)
            .map_err(|e| format!("could not save the setting: {e:#}"))?;
    }
    Ok(())
}

fn reply(chat: i64, text: String) -> Outgoing {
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

/// Both settings for this chat, in words.
pub(super) fn settings_text(config: &ConfigHandle, db: &Db, chat: i64) -> String {
    let cfg = config.snapshot();
    let chat_line = match super::assistant::chat_assistant_provider(db, chat) {
        Some(p) => format!(
            "{p}{}",
            chat_model(db, chat)
                .map(|m| format!(" / {m}"))
                .unwrap_or_default()
        ),
        None => format!("default ({})", cfg.telegram.assistant.display()),
    };
    let task_line = match task_default(db, chat) {
        Some((p, m)) => format!("{p}{}", m.map(|m| format!(" / {m}")).unwrap_or_default()),
        None => "default (class lists and [[provider]] order)".to_string(),
    };
    format!("chat: {chat_line}\ntasks: {task_line}")
}

/// `/model`, `/model <provider> [model]`, `/model reset`.
pub(super) fn handle_model(config: &ConfigHandle, db: &Db, chat: i64, args: &[&str]) -> Outgoing {
    let cfg = config.snapshot();
    // Changing it is owner-only, like `/assistant` (#402); showing it is not.
    if !args.is_empty() && super::commands::owner_refusal(&cfg, chat).is_some() {
        return reply(
            chat,
            "only an owner ([[telegram.agent.owner]]) can change this chat's provider or model"
                .into(),
        );
    }
    match args {
        [] => reply(
            chat,
            format!(
                "{}\nchoices:\n{}\n/model <provider> [model] · /model reset  (new tasks: /task_model)",
                settings_text(config, db, chat),
                choices(db, &cfg)
            ),
        ),
        ["reset"] | ["auto"] => {
            if let Err(e) = save(
                db,
                &[
                    (&super::assistant::assistant_pref_key(chat), ""),
                    (&chat_model_key(chat), ""),
                ]) {
                return reply(chat, e);
            }
            reply(
                chat,
                format!(
                    "chat model reset; next turn uses the default ({}).\n{}",
                    cfg.telegram.assistant.display(),
                    settings_text(config, db, chat)
                ),
            )
        }
        [provider, rest @ ..] if rest.len() <= 1 => {
            let model = rest.first().copied();
            match check(db, &cfg, provider, model) {
                Err(e) => reply(chat, e),
                Ok(note) => {
                    if let Err(e) = save(
                        db,
                        &[
                            (&super::assistant::assistant_pref_key(chat), provider),
                            (&chat_model_key(chat), model.unwrap_or("")),
                        ]) {
                        return reply(chat, e);
                    }
                    let mut text = format!(
                        "chat now uses {provider}{} from the next turn (switching between two named models starts a fresh session).\n{}",
                        model.map(|m| format!(" / {m}")).unwrap_or_default(),
                        settings_text(config, db, chat)
                    );
                    if let Some(n) = note {
                        text.push('\n');
                        text.push_str(&n);
                    }
                    reply(chat, text)
                }
            }
        }
        _ => reply(chat, "usage: /model [<provider> [model] | reset]".into()),
    }
}

/// `/task_model`, `/task_model <provider> [model]`, `/task_model reset`.
pub(super) fn handle_task_model(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    args: &[&str],
) -> Outgoing {
    let cfg = config.snapshot();
    // Changing it is owner-only, like `/assistant` (#402); showing it is not.
    if !args.is_empty() && super::commands::owner_refusal(&cfg, chat).is_some() {
        return reply(
            chat,
            "only an owner ([[telegram.agent.owner]]) can change the provider or model for tasks"
                .into(),
        );
    }
    match args {
        [] => reply(
            chat,
            format!(
                "{}\nchoices:\n{}\n/task_model <provider> [model] · /task_model reset  (this chat: /model)",
                settings_text(config, db, chat),
                choices(db, &cfg)
            ),
        ),
        ["reset"] | ["auto"] => {
            if let Err(e) = save(db, &[(&task_model_key(chat), "")]) {
                return reply(chat, e);
            }
            reply(
                chat,
                format!(
                    "task model reset; new tasks use the class lists and [[provider]] order.\n{}",
                    settings_text(config, db, chat)
                ),
            )
        }
        [provider, rest @ ..] if rest.len() <= 1 => {
            let model = rest.first().copied();
            match check(db, &cfg, provider, model) {
                Err(e) => reply(chat, e),
                Ok(note) => {
                    let value = match model {
                        Some(m) => format!("{provider} {m}"),
                        None => provider.to_string(),
                    };
                    if let Err(e) = save(db, &[(&task_model_key(chat), &value)]) {
                        return reply(chat, e);
                    }
                    let mut text = format!(
                        "tasks started from this chat now prefer {provider}{} (class lists, limits and fallback still apply; `/add --model` pins one provider).\n{}",
                        model.map(|m| format!(" / {m}")).unwrap_or_default(),
                        settings_text(config, db, chat)
                    );
                    if let Some(n) = note {
                        text.push('\n');
                        text.push_str(&n);
                    }
                    reply(chat, text)
                }
            }
        }
        _ => reply(
            chat,
            "usage: /task_model [<provider> [model] | reset]".into(),
        ),
    }
}

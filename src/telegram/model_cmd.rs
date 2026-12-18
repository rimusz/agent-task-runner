//! `/model` and `/task_model` (#402): which provider and model the chat
//! itself uses, and which the tasks it starts use, chosen from the chat.
//!
//! Both are soft: the named provider is preferred and the model applies
//! while the turn or task runs on it; a limited or cooling provider still
//! falls back down the usual order (a model only for its own provider).
//! `/add --model` stays the strict "only this provider/model" pin.

use super::*;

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

fn meta(shared: &Shared, key: &str) -> Option<String> {
    shared
        .db
        .meta_get(key)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// The chat-turn model for this chat, if one is set.
pub(super) fn chat_model(shared: &Shared, chat: i64) -> Option<String> {
    meta(shared, &chat_model_key(chat))
}

/// This chat's default `(provider, model)` for tasks it starts.
pub(super) fn task_default(shared: &Shared, chat: i64) -> Option<(String, Option<String>)> {
    let v = meta(shared, &task_model_key(chat))?;
    let mut it = v.split_whitespace();
    let p = it.next()?.to_string();
    Some((p, it.next().map(str::to_string)))
}

fn state_word(shared: &Shared, p: &crate::config::Provider) -> &'static str {
    let enabled = shared
        .db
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
    if crate::quota::limit_reset_active(&shared.db, &p.name, &clock).unwrap_or(false)
        || crate::quota::over_quota(&shared.db, p, &clock).unwrap_or(false)
    {
        return "limited";
    }
    match shared.db.provider_blocked(&p.name) {
        Ok((true, _)) => "cooling",
        _ => "ok",
    }
}

/// Every configured provider with its configured model and state.
fn choices(shared: &Shared, cfg: &Config) -> String {
    cfg.providers
        .iter()
        .map(|p| {
            let model = if p.model.is_empty() {
                "CLI default"
            } else {
                p.model.as_str()
            };
            format!("• {} ({model}) — {}", p.name, state_word(shared, p))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Check a choice: the provider exists and is enabled with its CLI, and the
/// model fits its kind. `Ok(note)` carries a warning for a provider that is
/// limited or cooling right now (turns fall back meanwhile).
fn check(
    shared: &Shared,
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
        return Err(format!("{e:#}{why}\nchoices:\n{}", choices(shared, cfg)));
    }
    let p = cfg.provider(provider).expect("validated");
    match state_word(shared, p) {
        "ok" => Ok(None),
        s @ ("disabled" | "CLI missing") => Err(format!(
            "{provider} is {s}; pick an enabled provider:\n{}",
            choices(shared, cfg)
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
fn save(shared: &Shared, pairs: &[(&str, &str)]) -> Result<(), String> {
    for (k, v) in pairs {
        shared
            .db
            .meta_set(k, v)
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
pub(super) fn settings_text(shared: &Shared, chat: i64) -> String {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let chat_line = match super::assistant::chat_assistant_provider(shared, chat) {
        Some(p) => format!(
            "{p}{}",
            chat_model(shared, chat)
                .map(|m| format!(" / {m}"))
                .unwrap_or_default()
        ),
        None => format!("default ({})", cfg.telegram.assistant.display()),
    };
    let task_line = match task_default(shared, chat) {
        Some((p, m)) => format!("{p}{}", m.map(|m| format!(" / {m}")).unwrap_or_default()),
        None => "default (class lists and [[provider]] order)".to_string(),
    };
    format!("chat: {chat_line}\ntasks: {task_line}")
}

/// `/model`, `/model <provider> [model]`, `/model reset`.
pub(super) fn handle_model(shared: &Shared, chat: i64, args: &[&str]) -> Outgoing {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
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
                settings_text(shared, chat),
                choices(shared, &cfg)
            ),
        ),
        ["reset"] | ["auto"] => {
            if let Err(e) = save(
                shared,
                &[
                    (&super::assistant::assistant_pref_key(chat), ""),
                    (&chat_model_key(chat), ""),
                ],
            ) {
                return reply(chat, e);
            }
            reply(
                chat,
                format!(
                    "chat model reset; next turn uses the default ({}).\n{}",
                    cfg.telegram.assistant.display(),
                    settings_text(shared, chat)
                ),
            )
        }
        [provider, rest @ ..] if rest.len() <= 1 => {
            let model = rest.first().copied();
            match check(shared, &cfg, provider, model) {
                Err(e) => reply(chat, e),
                Ok(note) => {
                    if let Err(e) = save(
                        shared,
                        &[
                            (&super::assistant::assistant_pref_key(chat), provider),
                            (&chat_model_key(chat), model.unwrap_or("")),
                        ],
                    ) {
                        return reply(chat, e);
                    }
                    let mut text = format!(
                        "chat now uses {provider}{} from the next turn (switching between two named models starts a fresh session).\n{}",
                        model.map(|m| format!(" / {m}")).unwrap_or_default(),
                        settings_text(shared, chat)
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
pub(super) fn handle_task_model(shared: &Shared, chat: i64, args: &[&str]) -> Outgoing {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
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
                settings_text(shared, chat),
                choices(shared, &cfg)
            ),
        ),
        ["reset"] | ["auto"] => {
            if let Err(e) = save(shared, &[(&task_model_key(chat), "")]) {
                return reply(chat, e);
            }
            reply(
                chat,
                format!(
                    "task model reset; new tasks use the class lists and [[provider]] order.\n{}",
                    settings_text(shared, chat)
                ),
            )
        }
        [provider, rest @ ..] if rest.len() <= 1 => {
            let model = rest.first().copied();
            match check(shared, &cfg, provider, model) {
                Err(e) => reply(chat, e),
                Ok(note) => {
                    let value = match model {
                        Some(m) => format!("{provider} {m}"),
                        None => provider.to_string(),
                    };
                    if let Err(e) = save(shared, &[(&task_model_key(chat), &value)]) {
                        return reply(chat, e);
                    }
                    let mut text = format!(
                        "tasks started from this chat now prefer {provider}{} (class lists, limits and fallback still apply; `/add --model` pins one provider).\n{}",
                        model.map(|m| format!(" / {m}")).unwrap_or_default(),
                        settings_text(shared, chat)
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

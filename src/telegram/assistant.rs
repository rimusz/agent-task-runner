use super::*;

pub fn assistant_task_key(chat: i64) -> String {
    format!("{ASSISTANT_PREFIX}{chat}")
}

pub fn is_assistant_key(key: &str) -> bool {
    chat_from_assistant_key(key).is_some()
}

pub fn chat_from_assistant_key(key: &str) -> Option<i64> {
    key.strip_prefix(ASSISTANT_PREFIX)?.parse().ok()
}

/// Stable assistant prefix: today's suffix, plus the agent persona only when
/// `[telegram.agent] enabled`. With the agent off this is exactly
/// [`assistant_stable_suffix`].
pub fn extend_assistant_prefix(cfg: &crate::config::Config, prefix: &mut String) {
    prefix.push_str(&assistant_stable_suffix());
    if cfg.telegram.agent.enabled {
        prefix.push_str(&crate::tgagent::stable_instructions(cfg));
    }
}

/// Stable prompt suffix: skill + no-shell contract. Same bytes every assistant turn.
pub fn assistant_stable_suffix() -> String {
    format!(
        "\n## Telegram assistant\n\
You are answering in Telegram about atr.\n\
Never use the shell, edit files, or run git/gh. Do not write config.toml or shadow.env.\n\
Propose changes only as `ATR: /command …` lines (same commands as the Telegram bot / CLI).\n\
atr will show Confirm before applying anything (config as old → new; /add as workspace / provider / model / agent / prompt).\n\n\
## atr skill\n\n{}\n",
        crate::skill::SKILL_MD
    )
}

pub fn apply_assistant_timeout(
    provider: &crate::config::Provider,
    timeout: Duration,
) -> crate::config::Provider {
    let mut p = provider.clone();
    p.run_timeout = timeout;
    p
}

pub fn ensure_host_dir(cfg: &Config) -> Result<PathBuf> {
    let path = crate::config::expand_path(&cfg.telegram.host_dir);
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

pub(super) fn assistant_pref_key(chat: i64) -> String {
    format!("telegram.assistant.{chat}")
}

pub(super) fn chat_assistant_provider(shared: &Shared, chat: i64) -> Option<String> {
    shared
        .db
        .meta_get(&assistant_pref_key(chat))
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) fn parse_at_provider(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix('@')?;
    let (name, tail) = rest
        .split_once(char::is_whitespace)
        .map(|(n, t)| (n, t.trim()))
        .unwrap_or((rest, ""));
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some((name, tail))
}

pub(super) fn handle_at_provider(shared: &Shared, chat: i64, name: &str, rest: &str) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    if cfg.provider(name).is_none() {
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        return Outgoing {
            chat_id: chat,
            text: format!("unknown provider {name}; configured: {}", names.join(", ")),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    if rest.is_empty() {
        return Outgoing {
            chat_id: chat,
            text: format!("usage: @{name} <message>"),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    if !cfg.telegram.assistant.enabled {
        return assistant_off_outgoing(chat);
    }
    handle_assistant(shared, chat, rest, Some(name))
}

pub(super) fn assistant_running(shared: &Shared, chat: i64) -> bool {
    let key = assistant_task_key(chat);
    shared.inflight.lock().unwrap().contains_key(&key)
        || shared
            .db
            .get_task(&key)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "running" || t.status == "queued")
}

pub(super) fn clear_assistant_session(shared: &Shared, chat: i64) -> String {
    let key = assistant_task_key(chat);
    let cfg = shared.config.read().unwrap().clone();
    let kept =
        chat_assistant_provider(shared, chat).unwrap_or_else(|| cfg.telegram.assistant.display());
    if assistant_running(shared, chat) {
        let _ = shared.cancel(&key, true);
    }
    if let Err(e) = crate::tui::session::reset_session(shared, &key) {
        return format!("could not reset chat: {e:#}");
    }
    format!("✨ Fresh chat started.\nPrevious session cleared (memory & provider {kept} kept).")
}

pub(super) fn handle_new(shared: &Shared, chat: i64) -> Outgoing {
    if assistant_running(shared, chat) {
        return confirm(
            chat,
            Action::FreshChat,
            "Stop the current turn and start a fresh chat?",
        );
    }
    Outgoing {
        chat_id: chat,
        text: clear_assistant_session(shared, chat),
        markup: None,
        edit_message_id: None,
        task_key: None,
        callback_toast: None,
    }
}

fn assistant_keyboard(cfg: &Config) -> Value {
    let mut row = Vec::new();
    for p in &cfg.providers {
        let data = format!("as:{}", p.name);
        if data.len() <= 64 {
            row.push(json!({"text": p.name, "callback_data": data}));
        }
    }
    json!({
        "inline_keyboard": [
            row,
            [
                {"text": "↻ Auto (config order)", "callback_data": "as:auto"},
                {"text": "✨ New chat", "callback_data": "as:new"},
            ]
        ]
    })
}

pub(super) fn set_assistant_pin(shared: &Shared, chat: i64, name: Option<&str>) -> Outgoing {
    let key = assistant_pref_key(chat);
    let result = match name {
        Some(name) => shared
            .db
            .meta_set(&key, name)
            .map(|()| format!("assistant provider → {name} (this chat)")),
        None => shared
            .db
            .meta_set(&key, "")
            .map(|()| "assistant provider → auto (config order)".to_string()),
    };
    Outgoing {
        chat_id: chat,
        text: result.unwrap_or_else(|e| format!("{e:#}")),
        markup: None,
        edit_message_id: None,
        task_key: None,
        callback_toast: Some("Updated".into()),
    }
}

pub(super) fn handle_assistant_callback(shared: &Shared, chat: i64, data: &str) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    match data {
        "as:auto" => set_assistant_pin(shared, chat, None),
        "as:new" => handle_new(shared, chat),
        other => {
            let name = other.strip_prefix("as:").unwrap_or("");
            if cfg.provider(name).is_none() {
                let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
                return Outgoing {
                    chat_id: chat,
                    text: format!("unknown provider {name}; configured: {}", names.join(", ")),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: Some("Unknown provider".into()),
                };
            }
            set_assistant_pin(shared, chat, Some(name))
        }
    }
}

pub(super) fn handle_assistant_cmd<'a>(
    shared: &Shared,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    match parts.next() {
        None => {
            let pin = chat_assistant_provider(shared, chat);
            let order = cfg.telegram.assistant.display();
            let active = pin.unwrap_or_else(|| format!("auto ({order})"));
            Outgoing {
                chat_id: chat,
                text: format!(
                    "🤖 Chat Assistant\n\nActive: {active}\nOrder: {order} (config default)"
                ),
                markup: Some(assistant_keyboard(&cfg)),
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
        Some("auto") => {
            let mut out = set_assistant_pin(shared, chat, None);
            out.callback_toast = None;
            out
        }
        Some(name) => {
            if cfg.provider(name).is_none() {
                let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
                return Outgoing {
                    chat_id: chat,
                    text: format!("unknown provider {name}; configured: {}", names.join(", ")),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            if let Err(e) = shared.db.meta_set(&assistant_pref_key(chat), name) {
                return Outgoing {
                    chat_id: chat,
                    text: format!("{e:#}"),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            Outgoing {
                chat_id: chat,
                text: format!("assistant provider → {name} (this chat)"),
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
    }
}

pub(crate) fn task_msg_meta(chat: i64, message_id: i64) -> String {
    format!("tg_msg_task:{chat}:{message_id}")
}

pub(crate) fn remember_task_message(shared: &Shared, chat: i64, message_id: i64, key: &str) {
    if !key.is_empty() {
        let _ = shared.db.meta_set(&task_msg_meta(chat, message_id), key);
    }
}

pub(crate) fn task_for_reply(shared: &Shared, chat: i64, message_id: i64) -> Option<String> {
    shared
        .db
        .meta_get(&task_msg_meta(chat, message_id))
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
}

pub(super) fn steer_task(shared: &Shared, chat: i64, key: &str, text: &str) -> Outgoing {
    let text = text.trim();
    if key.is_empty() || text.is_empty() {
        return Outgoing {
            chat_id: chat,
            text: "usage: /steer <key> <message>".into(),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    if shared.db.get_task(key).ok().flatten().is_none() {
        return Outgoing {
            chat_id: chat,
            text: format!("unknown task {key}"),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    let running = shared.inflight.lock().unwrap().contains_key(key)
        || shared
            .db
            .get_task(key)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "running");
    match shared.submit(key, text, "telegram", None, None, false, true) {
        Ok(_) => {
            let data = format!("ir:{key}");
            let markup = (running && data.len() <= 64).then(|| {
                json!({
                    "inline_keyboard": [[
                        {"text": "⚡ Interrupt now", "callback_data": data}
                    ]]
                })
            });
            Outgoing {
                chat_id: chat,
                text: format!("↩️ Follow-up queued on {key}"),
                markup,
                edit_message_id: None,
                task_key: Some(key.to_string()),
                callback_toast: None,
            }
        }
        Err(e) => fail(chat, e),
    }
}

pub(super) fn interrupt_task(shared: &Shared, chat: i64, key: &str) -> Outgoing {
    match shared.interrupt_live(key) {
        Ok(crate::app::InterruptOutcome::Interrupted) => Outgoing {
            chat_id: chat,
            text: format!("interrupted {key}; the follow-up resumes that session"),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: Some("Interrupted".into()),
        },
        Ok(_) => Outgoing {
            chat_id: chat,
            text: format!("{key} is not in a resumable live turn; the follow-up stays queued"),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: Some("Not interrupted".into()),
        },
        Err(e) => fail(chat, e),
    }
}

pub fn ensure_assistant_repo(cfg: &Config) -> Result<PathBuf> {
    let path = cfg.worktree_root.join("_src").join("assistant");
    if !path.join(".git").exists() {
        crate::worktree::init_sample_repo(&path)?;
        std::fs::write(
            path.join("README.md"),
            "atr Telegram assistant workspace. Do not edit files here.\n",
        )?;
    }
    // telegram agent: persona README only while the agent is on.
    if cfg.telegram.agent.enabled {
        crate::tgagent::sync_workspace_readme(&path, cfg)?;
    }
    Ok(path)
}

pub(super) fn handle_assistant(
    shared: &Shared,
    chat: i64,
    text: &str,
    provider_override: Option<&str>,
) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    let ast = &cfg.telegram.assistant;
    if !ast.enabled {
        return help_outgoing(shared, chat);
    }
    let key = assistant_task_key(chat);
    if ast.providers.is_empty()
        && !ast.provider.trim().is_empty()
        && cfg.provider(ast.provider.trim()).is_none()
    {
        return fail(
            chat,
            anyhow::anyhow!(
                "telegram.assistant.provider {:?} is not in config",
                ast.provider.trim()
            ),
        );
    }
    let repo = match ensure_assistant_repo(&cfg) {
        Ok(p) => p,
        Err(e) => return fail(chat, e),
    };
    let pin = provider_override
        .map(str::to_string)
        .or_else(|| chat_assistant_provider(shared, chat))
        .or_else(|| crate::scheduler::assistant_provider_now(shared))
        .unwrap_or_default();
    let existing_sid = if pin.is_empty() {
        None
    } else {
        shared.db.task_session(&key, &pin).ok().flatten()
    };
    let hint = provider_override
        .map(str::to_string)
        .or_else(|| chat_assistant_provider(shared, chat));
    match shared.submit_with(
        &key,
        text,
        "telegram",
        Some(&repo.display().to_string()),
        None,
        false,
        true,
        crate::app::SubmitOpts {
            provider_hint: hint,
            ..Default::default()
        },
    ) {
        Ok(outcome) => {
            if !pin.is_empty() {
                let _ = shared
                    .db
                    .set_provider_session(&key, Some(&pin), existing_sid.as_deref());
            }
            let name = configured_agent_name(shared);
            Outgoing {
                chat_id: chat,
                text: match outcome {
                    SubmitOutcome::Accepted => interim_working_text(Some(&name)),
                    SubmitOutcome::Queued => INTERIM_QUEUED_TEXT.to_string(),
                },
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
        Err(e) => fail(chat, e),
    }
}

pub fn parse_atr_commands(text: &str) -> Vec<String> {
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
        if !is_driveable_command(cmd) {
            continue;
        }
        if !out.iter().any(|c| c == cmd) {
            out.push(cmd.to_string());
        }
    }
    out
}

pub(super) fn is_driveable_command(cmd: &str) -> bool {
    let name = cmd.split_whitespace().next().unwrap_or("");
    matches!(
        name,
        "/status"
            | "/tasks"
            | "/task"
            | "/add"
            | "/assistant"
            | "/new"
            | "/steer"
            | "/usage"
            | "/ui"
            | "/shadow"
            | "/providers"
            | "/config"
            | "/repos"
            | "/cancel"
            | "/retry"
            | "/pause"
            | "/resume"
            | "/enable"
            | "/disable"
            | "/help"
    )
}

pub(super) fn strip_atr_lines(text: &str) -> String {
    text.lines()
        .filter(|l| {
            let t = l.trim();
            !t.starts_with("ATR:") && !t.starts_with("atr:")
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Build the outgoing assistant reply (text + Confirm buttons). Public for tests.
pub fn assistant_reply(shared: &Shared, key: &str, run_id: i64, outcome: &str) -> Vec<Outgoing> {
    let Some(chat) = chat_from_assistant_key(key) else {
        return Vec::new();
    };
    if outcome != "success" {
        let text = if outcome == "stalled" || outcome == "run_timeout" {
            "assistant timed out. Try again or /status.".into()
        } else {
            format!("assistant run {outcome}. Try again or /status.")
        };
        return vec![Outgoing {
            chat_id: chat,
            text: sanitize(&text, &[]),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        }];
    }
    let events = shared.db.events_for_run(run_id).unwrap_or_default();
    let raw = crate::handoff::last_assistant_text(&events)
        .or_else(|| {
            shared
                .db
                .list_runs(Some(key))
                .ok()
                .and_then(|runs| runs.into_iter().rev().find(|r| r.id == run_id))
                .and_then(|r| r.outcome.clone())
        })
        .unwrap_or_else(|| "(no assistant text)".into());
    let mut cmds = parse_atr_commands(&raw);
    // telegram agent: /remember and /label are driveable only while the agent is on.
    if shared.config.read().unwrap().telegram.agent.enabled {
        for extra in crate::tgagent::extra_commands(&raw) {
            if !cmds.iter().any(|c| c == &extra) {
                cmds.push(extra);
            }
        }
    }
    let mut visible = strip_atr_lines(&raw);
    if visible.is_empty() {
        visible = if cmds.is_empty() {
            "(no assistant text)".into()
        } else {
            "Proposed command — Confirm to apply.".into()
        };
    }
    let mut outs = vec![Outgoing {
        chat_id: chat,
        text: sanitize_full(&visible, &[]),
        markup: None,
        edit_message_id: None,
        task_key: None,
        callback_toast: None,
    }];
    for cmd in cmds {
        if let Some(pages) = crate::tgagent::try_pages(shared, chat, &cmd) {
            outs.extend(pages);
        } else if cmd == "/add" || cmd.starts_with("/add ") {
            outs.push(propose_add(shared, chat, &cmd));
        } else {
            outs.push(handle_command(shared, chat, &cmd));
        }
    }
    outs
}

pub fn deliver_assistant_result(shared: &Shared, key: &str, run_id: i64, outcome: &str) {
    let cfg = shared.config.read().unwrap().telegram.clone();
    let footer = if let Some(chat) = chat_from_assistant_key(key) {
        let provider = inflight_provider(shared, key);
        finish_interim(
            shared,
            &cfg,
            chat,
            provider.as_deref(),
            outcome == "success",
        )
        .map(|(provider, secs)| assistant_footer_html(&provider, secs))
    } else {
        None
    };
    for (i, o) in assistant_reply(shared, key, run_id, outcome)
        .into_iter()
        .enumerate()
    {
        if i == 0 && outcome == "success" {
            send_one_markdown_footer(&cfg, o.chat_id, &o.text, o.markup, footer.as_deref());
        } else {
            send_one(&cfg, o.chat_id, &o.text, o.markup);
        }
    }
    // telegram agent: turn log + terminal task lines (no-op when the agent is off).
    crate::tgagent::on_assistant_turn(shared, key, run_id, outcome);
}

pub async fn assistant_snapshot(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap().clone();
    let status = format_status(shared, &[]);
    let listen = crate::doctor::ListenCheck::held_if(shared.http_bound.load(Ordering::Relaxed));
    let doctor = crate::doctor::run_with_listen(&cfg, &shared.config_path, true, None, listen)
        .await
        .format();
    let config = redacted_config_view(&cfg, &shared.config_path);
    let mut out = String::new();
    out.push_str("## atr snapshot (read-only, secrets redacted)\n\n### status\n");
    out.push_str(&status);
    out.push_str("\n### doctor\n");
    out.push_str(&doctor);
    out.push_str("\n### config\n");
    out.push_str(&config);
    let secrets = snapshot_secrets(&cfg.telegram);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    sanitize(&out, &refs)
}

pub(super) fn snapshot_secrets(cfg: &TelegramConfig) -> Vec<String> {
    let mut s = Vec::new();
    if let Some(t) = bot_token(cfg) {
        s.push(t);
    }
    for name in [
        &cfg.bot_token_env,
        "ATR_TELEGRAM_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "ATR_SHADOW_GH_TOKEN",
        "ATR_GH_TOKEN",
        "MOONSHOT_API_KEY",
        "DASHSCOPE_API_KEY",
        "MIMO_API_KEY",
    ] {
        if !name.is_empty() {
            if let Ok(v) = std::env::var(name) {
                if !v.trim().is_empty() {
                    s.push(v);
                }
            }
        }
    }
    s
}

pub(super) fn redacted_config_view(cfg: &Config, path: &Path) -> String {
    let mut out = format!(
        "file = {}\nlisten = {}\nrepo_path = {}\ndisplay_timezone = {}\n",
        path.display(),
        cfg.listen,
        cfg.repo_path.display(),
        cfg.display_timezone.label
    );
    out.push_str(&format!(
        "telegram.enabled = {}\ntelegram.assistant.enabled = {}\ntelegram.assistant.provider = {}\ntelegram.assistant.timeout = {:?}\n",
        cfg.telegram.enabled,
        cfg.telegram.assistant.enabled,
        if cfg.telegram.assistant.providers.is_empty() && cfg.telegram.assistant.provider.is_empty() {
            "(first in order)".to_string()
        } else {
            cfg.telegram.assistant.display()
        },
        cfg.telegram.assistant.timeout
    ));
    for (i, p) in cfg.providers.iter().enumerate() {
        out.push_str(&format!(
            "#{} name={} kind={} enabled={} model={} preset={}\n",
            i + 1,
            p.name,
            p.kind,
            p.enabled,
            if p.model.is_empty() {
                "(kind default)"
            } else {
                p.model.as_str()
            },
            if p.preset.is_empty() {
                "-"
            } else {
                p.preset.as_str()
            }
        ));
    }
    out
}

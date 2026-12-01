use super::*;

/// Handle one Telegram update. Public for tests.
pub fn handle_update(shared: &Shared, update: &Value) -> Result<Vec<Outgoing>> {
    let cfg = shared.config.read().unwrap().telegram.clone();
    if !update_allowed(&cfg, update) {
        return Ok(Vec::new());
    }
    if let Some(cb) = update.get("callback_query") {
        let chat = cb
            .pointer("/message/chat/id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let data = cb.get("data").and_then(|v| v.as_str()).unwrap_or("");
        let message_id = cb.pointer("/message/message_id").and_then(|v| v.as_i64());
        if data.starts_with("st:") || data.starts_with("ts:") || data.starts_with("ti:") {
            return Ok(nav_outgoing(shared, chat, data, message_id));
        }
        if data.starts_with("as:") {
            return Ok(vec![handle_assistant_callback(shared, chat, data)]);
        }
        if let Some(n) = data.strip_prefix("fg:") {
            return Ok(vec![forget_button(shared, chat, n)]);
        }
        if let Some(key) = data.strip_prefix("ir:") {
            return Ok(vec![interrupt_task(shared, chat, key)]);
        }
        return Ok(vec![handle_callback(shared, chat, data, message_id)]);
    }
    let msg = match update.get("message") {
        Some(m) => m,
        None => return Ok(Vec::new()),
    };
    let chat = msg
        .pointer("/chat/id")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let text = msg
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(mid) = msg
        .pointer("/reply_to_message/message_id")
        .and_then(|v| v.as_i64())
    {
        if !text.starts_with('/') {
            if let Some(key) = task_for_reply(shared, chat, mid) {
                return Ok(vec![steer_task(shared, chat, &key, text)]);
            }
        }
    }
    if text.starts_with('/') {
        // telegram agent: extra typed commands exist only while the agent is on.
        if let Some(pages) = crate::tgagent::try_pages(shared, chat, text) {
            return Ok(pages);
        }
        let cmd = strip_bot_mention(text);
        if cmd == "/status" || cmd.starts_with("/status ") {
            Ok(status_messages(shared, chat, &cmd))
        } else {
            Ok(vec![handle_command(shared, chat, text)])
        }
    } else if let Some((name, rest)) = parse_at_provider(text) {
        let known = shared.config.read().unwrap().provider(name).is_some();
        if known {
            Ok(vec![handle_at_provider(shared, chat, name, rest)])
        } else if cfg.assistant.enabled {
            Ok(vec![handle_assistant(shared, chat, text, None)])
        } else {
            Ok(vec![assistant_off_outgoing(chat)])
        }
    } else if cfg.assistant.enabled {
        Ok(vec![handle_assistant(shared, chat, text, None)])
    } else {
        Ok(vec![assistant_off_outgoing(chat)])
    }
}

/// Strip `@botname` only from the leading `/cmd@botname` token, leaving
/// arguments containing `@` (emails, handles) intact.
pub(crate) fn strip_bot_mention(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(first_ws) = trimmed.find(char::is_whitespace) else {
        return trimmed
            .split_once('@')
            .map(|(cmd, _)| cmd.to_string())
            .unwrap_or_else(|| trimmed.to_string());
    };
    let (tok, rest) = trimmed.split_at(first_ws);
    let head = tok.split_once('@').map(|(cmd, _)| cmd).unwrap_or(tok);
    format!("{head}{rest}")
}

fn forget_button(shared: &Shared, chat: i64, n: &str) -> Outgoing {
    let Ok(n) = n.parse::<usize>() else {
        return super::confirm::usage(chat, "/forget <n>");
    };
    let cfg = shared.config.read().unwrap().clone();
    if !cfg.telegram.agent.enabled || !cfg.telegram.agent.memory.enabled {
        return super::confirm::usage(chat, "memory is off");
    }
    match crate::tgagent::preview_fact(&cfg, n) {
        Ok(fact) => confirm(
            chat,
            Action::Agent(crate::tgagent::AgentAction::Forget { n }),
            &format!("Forget fact {n}?\n{fact}"),
        ),
        Err(e) => Outgoing {
            chat_id: chat,
            text: e,
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
    }
}

pub(super) fn handle_command(shared: &Shared, chat: i64, raw: &str) -> Outgoing {
    let text = strip_bot_mention(raw);
    let mut parts = text.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    match cmd {
        "/help" | "/start" => help_outgoing(shared, chat),
        "/ui" => {
            let cfg = shared.config.read().unwrap().clone();
            Outgoing {
                chat_id: chat,
                text: ui_reply(&cfg.dashboard.public_url, &cfg.listen),
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
        "/status" => {
            let rest: Vec<&str> = parts.collect();
            status_outgoing(shared, chat, &parse_status_args(&rest), None)
                .into_iter()
                .next()
                .unwrap_or(Outgoing {
                    chat_id: chat,
                    text: "status unavailable".into(),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                })
        }
        "/tasks" => {
            let repo = parts.next();
            tasks_command_outgoing(shared, chat, repo)
        }
        "/repos" => Outgoing {
            chat_id: chat,
            text: format_repos(shared),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
        "/doctor" => Outgoing {
            chat_id: chat,
            text: run_doctor_text(shared),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
        "/tokens" => Outgoing {
            chat_id: chat,
            text: tokens_text(shared),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
        "/task" => {
            let key = parts.next().unwrap_or("");
            let known = shared.db.get_task(key).ok().flatten().is_some();
            Outgoing {
                chat_id: chat,
                text: format_task(shared, key),
                markup: None,
                edit_message_id: None,
                task_key: known.then(|| key.to_string()),
                callback_toast: None,
            }
        }
        "/new" => handle_new(shared, chat),
        "/steer" => {
            let key = parts.next().unwrap_or("").to_string();
            let msg = parts.collect::<Vec<_>>().join(" ");
            steer_task(shared, chat, &key, &msg)
        }
        "/add" => propose_add(shared, chat, &text),
        "/assistant" => handle_assistant_cmd(shared, chat, &mut parts),
        "/usage" => {
            let a = parts.next();
            let b = parts.next();
            let (spec, repo) = match (a, b) {
                (None, _) => ("7d", None),
                (Some(x), None) => {
                    if crate::usage::parse_period(x).is_ok() {
                        (x, None)
                    } else {
                        ("7d", Some(x))
                    }
                }
                (Some(x), Some(y)) => (x, Some(y)),
            };
            Outgoing {
                chat_id: chat,
                text: format_usage(shared, spec, repo),
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
        "/shadow" => Outgoing {
            chat_id: chat,
            text: format_shadow(shared),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
        "/providers" => handle_providers(shared, chat, &mut parts),
        "/config" => handle_config(shared, chat, &mut parts),
        "/cancel" => {
            let key = parts.next().unwrap_or("").to_string();
            let force = matches!(parts.next(), Some("force") | Some("--force"));
            if key.is_empty() {
                return Outgoing {
                    chat_id: chat,
                    text: "usage: /cancel <key> [force]".into(),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            confirm(
                chat,
                Action::Cancel {
                    key: key.clone(),
                    force,
                },
                &format!("Cancel {key}{}?", if force { " (force)" } else { "" }),
            )
        }
        "/retry" => {
            let key = parts.next().unwrap_or("").to_string();
            if key.is_empty() {
                return Outgoing {
                    chat_id: chat,
                    text: "usage: /retry <key>".into(),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            confirm(
                chat,
                Action::Retry { key: key.clone() },
                &format!("Retry {key}?"),
            )
        }
        "/pause" => confirm(
            chat,
            Action::Pause,
            "Pause intake (GitHub/shadow/inbox pollers)?",
        ),
        "/resume" => confirm(chat, Action::Resume, "Resume intake?"),
        "/enable" => {
            let name = parts.next().unwrap_or("").to_string();
            if name.is_empty() {
                return Outgoing {
                    chat_id: chat,
                    text: "usage: /enable <provider>".into(),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            confirm(
                chat,
                Action::Enable(name.clone()),
                &format!("Enable {name}?"),
            )
        }
        "/disable" => {
            let name = parts.next().unwrap_or("").to_string();
            if name.is_empty() {
                return Outgoing {
                    chat_id: chat,
                    text: "usage: /disable <provider>".into(),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            confirm(
                chat,
                Action::Disable(name.clone()),
                &format!("Disable {name}?"),
            )
        }
        _ => help_outgoing(shared, chat),
    }
}

pub(super) fn add_usage() -> String {
    "usage: /add [repo|host] [--provider P] [--model M] [--agent A] [--labels a,b] [--check-only] <prompt>\n\
     repo = enabled [[repo]] name (git worktree)\n\
     host = ops dir (telegram.host_dir, default ~/atr-ops)\n\
     omit workspace = answer-only"
        .into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AddWorkspace {
    None,
    Host,
    Repo(String),
}

/// iOS Smart Punctuation turns `--` into an em dash (U+2014) or en dash
/// (U+2013). Also accept `—-` / `–-`. Prompt tokens after flags are left alone.
pub(super) fn normalize_leading_flag_dashes(tok: &str) -> Cow<'_, str> {
    const EM: char = '\u{2014}';
    const EN: char = '\u{2013}';
    let rest = tok.strip_prefix(EM).or_else(|| tok.strip_prefix(EN));
    let Some(rest) = rest else {
        return Cow::Borrowed(tok);
    };
    let rest = rest.strip_prefix('-').unwrap_or(rest);
    Cow::Owned(format!("--{rest}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AddSpec {
    pub(super) workspace: AddWorkspace,
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) check_only: bool,
    /// Empty when `--labels` is absent. Additive: today's `/add` lines stay the same.
    pub(super) labels: String,
    pub(super) prompt: String,
}

pub(super) fn parse_add_command(cfg: &Config, raw: &str) -> std::result::Result<AddSpec, String> {
    let rest = raw
        .split_once(char::is_whitespace)
        .map(|(_, r)| r.trim())
        .unwrap_or("");
    if rest.is_empty() {
        return Err(add_usage());
    }
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let mut workspace = AddWorkspace::None;
    let mut provider = None;
    let mut model = None;
    let mut agent = None;
    let mut check_only = false;
    let mut labels = String::new();
    let mut i = 0;
    let mut saw_workspace = false;
    while i < tokens.len() {
        let raw_tok = tokens[i];
        let tok = normalize_leading_flag_dashes(raw_tok);
        if let Some(flag) = tok.strip_prefix("--") {
            if flag.is_empty() || tok.as_ref() == "--" {
                return Err(format!("unknown flag {raw_tok}"));
            }
            let value = tokens
                .get(i + 1)
                .copied()
                .filter(|v| !normalize_leading_flag_dashes(v).starts_with("--"));
            match flag {
                "provider" => {
                    let Some(v) = value else {
                        return Err("usage: --provider <name>".into());
                    };
                    provider = Some(v.to_string());
                    i += 2;
                }
                "model" => {
                    let Some(v) = value else {
                        return Err("usage: --model <id>".into());
                    };
                    model = Some(v.to_string());
                    i += 2;
                }
                "agent" => {
                    let Some(v) = value else {
                        return Err("usage: --agent <name>".into());
                    };
                    agent = Some(v.to_string());
                    i += 2;
                }
                "check-only" | "check_only" => {
                    check_only = true;
                    i += 1;
                }
                "labels" => {
                    let Some(v) = value else {
                        return Err("usage: --labels a,b".into());
                    };
                    labels = v.to_string();
                    i += 2;
                }
                _ => return Err(format!("unknown flag --{flag}")),
            }
            continue;
        }
        if tok.starts_with('-') {
            return Err(format!("unknown flag {raw_tok}"));
        }
        if !saw_workspace {
            if raw_tok == "host" {
                workspace = AddWorkspace::Host;
                saw_workspace = true;
                i += 1;
                continue;
            }
            if cfg.repo_by_name(raw_tok).is_some() {
                workspace = AddWorkspace::Repo(raw_tok.to_string());
                saw_workspace = true;
                i += 1;
                continue;
            }
        }
        break;
    }
    let prompt = tokens[i..].join(" ");
    if prompt.is_empty() {
        return Err(add_usage());
    }
    if let Some(name) = provider.as_deref() {
        if cfg.provider(name).is_none() {
            let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
            return Err(format!(
                "unknown provider {name}; configured: {}",
                names.join(", ")
            ));
        }
    }
    if let Err(e) =
        crate::task::validate_overrides(cfg, provider.as_deref(), model.as_deref(), &[] as &[&str])
    {
        return Err(format!("{e:#}"));
    }
    if let Some(a) = agent.as_deref() {
        let Some(pname) = provider.as_deref() else {
            return Err("--agent requires --provider".into());
        };
        let kind = cfg.provider(pname).map(|p| p.kind.as_str()).unwrap_or("");
        if !crate::deny::agent_supported(kind) {
            return Err(crate::deny::agent_unsupported_message(kind, pname));
        }
        if a.starts_with('-') || a.chars().any(char::is_control) {
            return Err(format!("invalid --agent {a}"));
        }
    }
    if let AddWorkspace::Repo(name) = &workspace {
        if let Some(entry) = cfg.repo_by_name(name) {
            if !entry.enabled {
                return Err(format!("repo {name} is disabled"));
            }
        }
    }
    Ok(AddSpec {
        workspace,
        provider,
        model,
        agent,
        check_only,
        labels,
        prompt,
    })
}

pub(super) fn add_summary(cfg: &Config, spec: &AddSpec) -> String {
    let workspace = match &spec.workspace {
        AddWorkspace::None => "answer-only".to_string(),
        AddWorkspace::Host => {
            format!("host ({})", cfg.telegram.host_dir)
        }
        AddWorkspace::Repo(name) => format!("repo {name}"),
    };
    let provider = spec.provider.as_deref().unwrap_or("(default)");
    let model = spec.model.as_deref().unwrap_or("(default)");
    let agent = spec.agent.as_deref().unwrap_or("(none)");
    let check_only = if spec.check_only { "yes" } else { "no" };
    let preview: String = spec.prompt.chars().take(200).collect();
    let mut text = format!(
        "Queue this task?\n\nworkspace: {workspace}\nprovider: {provider}\nmodel: {model}\nagent: {agent}\ncheck-only: {check_only}\nprompt: {preview}"
    );
    // `--labels` absent: the summary bytes stay exactly as before.
    if !spec.labels.is_empty() {
        let class = cfg
            .label_policy(&spec.labels)
            .list_line()
            .unwrap_or_else(|| "(no class list — global order)".into());
        text.push_str(&format!("\nlabels: {}\nclass list: {class}", spec.labels));
    }
    text
}

pub(super) fn class_label_refusal(cfg: &Config, spec: &AddSpec) -> Option<String> {
    if spec.labels.is_empty() {
        return None;
    }
    match cfg.ensure_one_class_label(&spec.labels) {
        Ok(()) => None,
        Err(e) => Some(e.to_string()),
    }
}

pub(super) fn propose_add(shared: &Shared, chat: i64, raw: &str) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    match parse_add_command(&cfg, raw) {
        Ok(spec) => {
            if let Some(err) = class_label_refusal(&cfg, &spec) {
                return Outgoing {
                    chat_id: chat,
                    text: err,
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                };
            }
            confirm(
                chat,
                Action::Add {
                    raw: raw.to_string(),
                },
                &add_summary(&cfg, &spec),
            )
        }
        Err(e) => Outgoing {
            chat_id: chat,
            text: e,
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
    }
}

pub(super) fn handle_add(shared: &Shared, chat: i64, raw: &str) -> Outgoing {
    let cfg = shared.config.read().unwrap().clone();
    if !cfg.intake_allows(crate::task::SourceKind::Telegram) {
        return Outgoing {
            chat_id: chat,
            text: "telegram intake is disabled".into(),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    if shared.intake_paused.load(Ordering::Relaxed) {
        return Outgoing {
            chat_id: chat,
            text: "intake is paused".into(),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    let spec = match parse_add_command(&cfg, raw) {
        Ok(s) => s,
        Err(e) => {
            return Outgoing {
                chat_id: chat,
                text: e,
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
    };
    if let Some(err) = class_label_refusal(&cfg, &spec) {
        return Outgoing {
            chat_id: chat,
            text: err,
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        };
    }
    let prompt = spec.prompt.clone();
    let title: String = prompt
        .lines()
        .next()
        .unwrap_or("task")
        .chars()
        .take(80)
        .collect();
    let prefix = match &spec.workspace {
        AddWorkspace::Host => "host",
        _ => cfg.task_key_prefix.as_str(),
    };
    let key = match crate::task::allocate_key(&shared.db, prefix, &title) {
        Ok(k) => k,
        Err(e) => {
            return Outgoing {
                chat_id: chat,
                text: format!("{e:#}"),
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
    };
    let (workspace_kind, repo_path, allow_empty, kind_label) = match &spec.workspace {
        AddWorkspace::Repo(name) => {
            let entry = cfg.repo_by_name(name).expect("validated");
            (
                "git",
                Some(entry.path.display().to_string()),
                false,
                format!("repo {name}"),
            )
        }
        AddWorkspace::Host => match ensure_host_dir(&cfg) {
            Ok(p) => ("dir", Some(p.display().to_string()), false, "host".into()),
            Err(e) => {
                return Outgoing {
                    chat_id: chat,
                    text: format!("{e:#}"),
                    markup: None,
                    edit_message_id: None,
                    task_key: None,
                    callback_toast: None,
                }
            }
        },
        AddWorkspace::None => ("none", None, true, "answer-only".into()),
    };
    let model = spec.model.clone();
    let provider_hint = spec.provider.clone();
    let agent = spec.agent.clone();
    drop(cfg);
    match shared.submit_with_model(
        &key,
        &prompt,
        "telegram",
        repo_path.as_deref(),
        None,
        false,
        false,
        crate::app::SubmitOpts {
            workspace_kind: Some(workspace_kind.into()),
            output_kind: Some("reply".into()),
            output_spec: Some(chat.to_string()),
            source_kind: Some("telegram".into()),
            title: Some(title),
            allow_empty_repo: allow_empty,
            provider_hint: provider_hint.clone(),
            needs: Vec::new(),
            after: Vec::new(),
            agent,
            check_only: spec.check_only,
            labels: spec.labels.clone(),
            ..Default::default()
        },
        model.as_deref(),
    ) {
        Ok(SubmitOutcome::Accepted) => {
            // telegram agent: remember the key (no-op unless memory is on).
            crate::tgagent::note_queued(shared, &key);
            Outgoing {
                chat_id: chat,
                text: format!("queued {key} ({kind_label})"),
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
        Ok(SubmitOutcome::Queued) => {
            crate::tgagent::note_queued(shared, &key);
            Outgoing {
                chat_id: chat,
                text: format!("queued follow-up on {key} ({kind_label})"),
                markup: None,
                edit_message_id: None,
                task_key: None,
                callback_toast: None,
            }
        }
        Err(e) => Outgoing {
            chat_id: chat,
            text: format!("{e:#}"),
            markup: None,
            edit_message_id: None,
            task_key: None,
            callback_toast: None,
        },
    }
}

pub(super) fn help_outgoing(shared: &Shared, chat: i64) -> Outgoing {
    let mut text = COMMANDS.to_string();
    // telegram agent: extra help lines only while the agent is on.
    if shared.config.read().unwrap().telegram.agent.enabled {
        text.push_str(crate::tgagent::help_extra());
    }
    Outgoing {
        chat_id: chat,
        text,
        markup: None,
        edit_message_id: None,
        task_key: None,
        callback_toast: None,
    }
}

pub(super) fn assistant_off_outgoing(chat: i64) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: ASSISTANT_OFF_TIP.into(),
        markup: None,
        edit_message_id: None,
        task_key: None,
        callback_toast: None,
    }
}

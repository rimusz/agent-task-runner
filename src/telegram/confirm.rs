use super::*;
use crate::util::ResultLogExt;

pub(super) static PENDING: OnceLock<Mutex<HashMap<u64, Pending>>> = OnceLock::new();
pub(super) static NEXT_ID: OnceLock<Mutex<u64>> = OnceLock::new();

pub(super) fn pending() -> &'static Mutex<HashMap<u64, Pending>> {
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn sweep_expired_pending(map: &mut HashMap<u64, Pending>, now: Instant) {
    map.retain(|_, p| p.expires >= now);
}

pub(super) fn insert_pending(chat_id: i64, action: Action) -> u64 {
    let id = next_id();
    let now = Instant::now();
    let mut map = pending().lock().unwrap_or_else(|e| e.into_inner());
    sweep_expired_pending(&mut map, now);
    map.insert(
        id,
        Pending {
            chat_id,
            action,
            expires: now + PENDING_TTL,
        },
    );
    id
}

pub(super) fn take_pending(id: u64, chat_id: i64) -> Option<Pending> {
    let now = Instant::now();
    let mut map = pending().lock().unwrap_or_else(|e| e.into_inner());
    sweep_expired_pending(&mut map, now);
    let p = map.remove(&id)?;
    (p.chat_id == chat_id && p.expires >= now).then_some(p)
}

#[cfg(test)]
pub(crate) fn expire_pending_for_test(id: u64) {
    if let Some(p) = pending()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(&id)
    {
        p.expires = Instant::now() - Duration::from_secs(5);
    }
}

pub(super) fn next_id() -> u64 {
    let cell = NEXT_ID.get_or_init(|| Mutex::new(1));
    let mut n = crate::util::lock_or_recover(cell);
    let id = *n;
    *n += 1;
    id
}

pub(super) fn handle_providers<'a>(
    shared: &Shared,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    let sub = parts.next().unwrap_or("");
    if sub.is_empty() {
        return Outgoing {
            chat_id: chat,
            text: format_providers(shared),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let path = &shared.config_path;
    match sub {
        "add" => {
            let name = parts.next().unwrap_or("").to_string();
            if name.is_empty() {
                return usage(
                    chat,
                    "/providers add <name> [<key>]  or  /providers add <name> [kind] [model] [<key>]  or  /providers add spark|ollama [url] [model]",
                );
            }
            let parsed = parse_provider_add(&name, parts);
            if let Some(bp) = crate::presets::builtin(&name) {
                if let Some(env_name) = bp.env_key {
                    let shadow = crate::telegram_setup::shadow_env_path(path);
                    let have = parsed
                        .key
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .is_some()
                        || std::env::var(env_name)
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .is_some()
                        || crate::telegram_setup::read_shadow_env_var(&shadow, env_name).is_some();
                    if !have {
                        return usage(chat, &format!("/providers add {name} <key>"));
                    }
                }
            }
            match crate::providers_edit::preview_add(
                path,
                &name,
                parsed.kind.as_deref(),
                parsed.model.as_deref(),
            ) {
                Ok(desc) => {
                    let secrets: Vec<&str> = parsed.key.iter().map(|s| s.as_str()).collect();
                    let prompt =
                        sanitize(&format!("Add provider {name}?\n(none) → {desc}"), &secrets);
                    confirm(
                        chat,
                        Action::ProviderAdd {
                            name: name.clone(),
                            kind: parsed.kind,
                            model: parsed.model,
                            key: parsed.key,
                            url: parsed.url,
                        },
                        &prompt,
                    )
                }
                Err(e) => fail(chat, e),
            }
        }
        "enable" | "disable" => {
            let name = parts.next().unwrap_or("").to_string();
            if name.is_empty() {
                return usage(chat, &format!("/providers {sub} <name>"));
            }
            let on = sub == "enable";
            match crate::config_edit::preview_set(
                path,
                &format!("provider.{name}.enabled"),
                if on { "true" } else { "false" },
            ) {
                Ok(c) => confirm(
                    chat,
                    if on {
                        Action::ProviderEnable(name)
                    } else {
                        Action::ProviderDisable(name)
                    },
                    &format!("Set {}?\n{} → {}", c.key, c.old, c.new),
                ),
                Err(e) => fail(chat, e),
            }
        }
        "move" => {
            let name = parts.next().unwrap_or("").to_string();
            let to = parts.next().unwrap_or("");
            if name.is_empty() || to.is_empty() {
                return usage(chat, "/providers move <name> <n>");
            }
            let Ok(to_n) = to.parse::<usize>() else {
                return usage(chat, "/providers move <name> <n>");
            };
            let cfg = crate::util::read_or_recover(&shared.config);
            let old = cfg
                .providers
                .iter()
                .position(|p| p.name == name)
                .map(|i| i + 1);
            drop(cfg);
            let Some(old) = old else {
                return fail(chat, anyhow::anyhow!("unknown provider {name}"));
            };
            confirm(
                chat,
                Action::ProviderMove {
                    name: name.clone(),
                    to: to_n,
                },
                &format!("Move {name}?\n#{old} → #{to_n}"),
            )
        }
        "model" => {
            let name = parts.next().unwrap_or("").to_string();
            let model = parts.next().unwrap_or("").to_string();
            if name.is_empty() || model.is_empty() {
                return usage(chat, "/providers model <name> <model>");
            }
            match crate::config_edit::preview_set(path, &format!("provider.{name}.model"), &model) {
                Ok(c) => confirm(
                    chat,
                    Action::ProviderModel { name, model },
                    &format!("Set {}?\n{} → {}", c.key, c.old, c.new),
                ),
                Err(e) => fail(chat, e),
            }
        }
        _ => usage(chat, "/providers [add|enable|disable|move|model] …"),
    }
}

pub(super) fn handle_config<'a>(
    shared: &Shared,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    let sub = parts.next().unwrap_or("");
    let path = &shared.config_path;
    match sub {
        "get" => {
            let key = parts.next().unwrap_or("");
            if key.is_empty() {
                return usage(chat, "/config get <key>");
            }
            match crate::config_edit::get_value(path, key) {
                Ok(v) => Outgoing {
                    chat_id: chat,
                    text: sanitize(&format!("{key} = {v}"), &[]),
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                },
                Err(e) => fail(chat, e),
            }
        }
        "set" => {
            let key = parts.next().unwrap_or("").to_string();
            let value = parts.collect::<Vec<_>>().join(" ");
            if key.is_empty() {
                return usage(chat, "/config set <key> <value>");
            }
            match crate::config_edit::preview_set(path, &key, &value) {
                Ok(c) => confirm(
                    chat,
                    Action::ConfigSet { key, value },
                    &format!("Set {}?\n{} → {}", c.key, c.old, c.new),
                ),
                Err(e) => fail(chat, e),
            }
        }
        // Bare `/config` on a host that serves or follows the shared config
        // shows it; elsewhere it stays the usage line.
        "" if {
            let sc = &crate::util::read_or_recover(&shared.config).shared_config;
            sc.serve || sc.follows()
        } =>
        {
            super::shared_cmds::show(shared, chat)
        }
        other => super::shared_cmds::handle(shared, chat, other, parts)
            .unwrap_or_else(|| usage(chat, super::shared_cmds::USAGE)),
    }
}

pub(super) fn usage(chat: i64, text: &str) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: format!("usage: {text}"),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

pub(super) fn fail(chat: i64, e: anyhow::Error) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: sanitize(&format!("{e:#}"), &[]),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

pub(crate) fn confirm_agent(
    chat: i64,
    action: crate::tgagent::AgentAction,
    prompt: &str,
) -> Outgoing {
    confirm(chat, Action::Agent(action), prompt)
}

pub(super) fn confirm(chat: i64, action: Action, prompt: &str) -> Outgoing {
    let id = insert_pending(chat, action);
    Outgoing {
        chat_id: chat,
        text: sanitize(prompt, &[]),
        markup: Some(json!({
            "inline_keyboard": [[
                {"text": "Confirm", "callback_data": format!("y:{id}")},
                {"text": "Cancel", "callback_data": format!("n:{id}")},
            ]]
        })),
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

/// Edit the Confirm card in place and clear its buttons. `take_pending` already
/// removed the id, so a second tap cannot run the action again.
/// Switch provider (#402): refuse a running task before anything is
/// written, then set the hint and retry; if the retry is still refused, the
/// previous hint and model are put back, so a failed switch changes nothing.
fn retry_on(shared: &Shared, key: &str, provider: &str) -> String {
    let before = match shared.db.get_task(key) {
        Ok(Some(t)) => t,
        Ok(None) => return format!("retry failed: unknown task {key}"),
        Err(e) => return format!("retry failed: {e:#}"),
    };
    let in_flight = crate::util::lock_or_recover(&shared.inflight).contains_key(key);
    if before.status == "running" || in_flight {
        return format!("retry failed: task {key} is running; cancel it first");
    }
    // A strictly pinned task (a compare arm) runs only on its pinned
    // provider; a new hint would not move it, so say so instead.
    if before.pin_strict {
        let pinned = before.provider.as_deref().unwrap_or("its provider");
        return format!("not switched: {key} is pinned to {pinned}; use Retry, or cancel it");
    }
    if let Err(e) = shared.db.set_provider_hint(key, provider) {
        return format!("retry failed: {e:#}");
    }
    match retry_task(shared, key) {
        Ok(()) => format!("retried {key} on {provider}"),
        Err(e) => {
            shared
                .db
                .set_provider_hint(key, &before.provider_hint)
                .or_log("db.set_provider_hint");
            shared
                .db
                .set_model_override(key, &before.model_override)
                .or_log("db.set_model_override");
            format!("retry failed: {e:#}")
        }
    }
}

fn settled(chat: i64, message_id: Option<i64>, text: String, toast: &str) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text,
        markup: Some(json!({"inline_keyboard": []})),
        edit_message_id: message_id,
        callback_toast: Some(toast.to_string()),
        task_key: None,
        thread_id: None,
    }
}

fn memory_forget_button(shared: &Shared, chat: i64, n: &str, message_id: Option<i64>) -> Outgoing {
    let Ok(n) = n.parse::<usize>() else {
        return Outgoing {
            chat_id: chat,
            text: "usage: /forget <n>".into(),
            markup: None,
            edit_message_id: message_id,
            callback_toast: Some("Invalid".into()),
            task_key: None,
            thread_id: None,
        };
    };
    if n == 0 {
        return Outgoing {
            chat_id: chat,
            text: "usage: /forget <n>".into(),
            markup: None,
            edit_message_id: message_id,
            callback_toast: Some("Invalid".into()),
            task_key: None,
            thread_id: None,
        };
    }
    let pages = crate::tgagent::try_pages(shared, chat, &format!("/forget {n}"));
    let Some(mut page) = pages.and_then(|v| v.into_iter().next()) else {
        return Outgoing {
            chat_id: chat,
            text: "memory is off".into(),
            markup: None,
            edit_message_id: message_id,
            callback_toast: Some("Off".into()),
            task_key: None,
            thread_id: None,
        };
    };
    page.callback_toast = Some("Confirm to forget".into());
    page
}

fn interrupt_task_button(
    shared: &Shared,
    chat: i64,
    key: &str,
    message_id: Option<i64>,
) -> Outgoing {
    let bad = || Outgoing {
        chat_id: chat,
        text: "that button is not for this chat".into(),
        markup: None,
        edit_message_id: message_id,
        callback_toast: Some("Invalid".into()),
        task_key: None,
        thread_id: None,
    };
    if key.is_empty()
        || key.len() > 60
        || key.chars().any(|c| c.is_whitespace() || c == ':')
        || crate::telegram::is_assistant_key(key) && key != assistant_task_key(chat)
    {
        return bad();
    }
    if shared.db.get_task(key).ok().flatten().is_none() {
        return Outgoing {
            chat_id: chat,
            text: format!("unknown task {key}"),
            markup: None,
            edit_message_id: message_id,
            callback_toast: Some("Unknown".into()),
            task_key: None,
            thread_id: None,
        };
    }
    let text = match shared.interrupt_live(key) {
        Ok(crate::app::InterruptOutcome::Interrupted) => format!("interrupted {key}"),
        Ok(crate::app::InterruptOutcome::NotRunning) => format!("{key} is not running"),
        Ok(crate::app::InterruptOutcome::NotResumable) => {
            format!("{key} cannot be interrupted; use /cancel {key} force")
        }
        Err(e) => format!("interrupt failed: {e:#}"),
    };
    Outgoing {
        chat_id: chat,
        text: sanitize(&text, &[]),
        markup: None,
        edit_message_id: message_id,
        callback_toast: Some("Interrupt".into()),
        task_key: None,
        thread_id: None,
    }
}

/// Toast of a refused guest press; Slack sends that reply only to the clicker.
pub const OWNER_ONLY_TOAST: &str = "Owner only";

pub(super) fn handle_callback(
    shared: &Shared,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
) -> Outgoing {
    if data.len() > 64 {
        return Outgoing {
            chat_id: chat,
            text: "that button is not valid".into(),
            markup: None,
            edit_message_id: message_id,
            callback_toast: Some("Invalid".into()),
            task_key: None,
            thread_id: None,
        };
    }
    // #400 review: with owners listed, only an owner may press a button that
    // changes something: Confirm / Cancel, the provider picker and "New
    // chat" (`as:`), interrupt (`ix:`) and cancel-run (`cx:`). A guest's
    // press changes nothing and is answered only to the clicker.
    if ["y:", "n:", "as:", "ix:", "cx:"]
        .iter()
        .any(|p| data.starts_with(p))
    {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        if let Some(why) = super::commands::owner_refusal(&cfg, chat) {
            return Outgoing {
                chat_id: chat,
                text: why,
                markup: None,
                edit_message_id: None,
                callback_toast: Some(OWNER_ONLY_TOAST.into()),
                task_key: None,
                thread_id: None,
            };
        }
    }
    if data.starts_with("as:") {
        return super::assistant::handle_assistant_callback(shared, chat, data, message_id);
    }
    if data.starts_with(super::items_cmds::QUICK_REPLY_PREFIX) {
        return super::items_cmds::quick_reply(shared, chat, data, message_id);
    }
    if let Some(o) = super::task_card::task_callback(shared, chat, data, message_id) {
        return o;
    }
    if let Some(repo) = data.strip_prefix("tp:") {
        return super::commands::test_pick_callback(shared, chat, repo, message_id);
    }
    if let Some(repo) = data.strip_prefix("cd:") {
        return super::commands::code_pick_callback(shared, chat, repo, message_id);
    }
    if let Some(n) = data.strip_prefix("mf:") {
        return memory_forget_button(shared, chat, n, message_id);
    }
    if let Some(key) = data.strip_prefix("ix:") {
        return interrupt_task_button(shared, chat, key, message_id);
    }
    if data == "doctor" {
        return Outgoing {
            chat_id: chat,
            text: run_doctor_text(shared),
            markup: None,
            edit_message_id: None,
            callback_toast: Some("Running doctor".into()),
            task_key: None,
            thread_id: None,
        };
    }
    if let Some(key) = data.strip_prefix("cx:") {
        // Interim "Cancel" button: only the chat's own assistant task.
        if key != assistant_task_key(chat) {
            return Outgoing {
                chat_id: chat,
                text: "that button is not for this chat".into(),
                markup: None,
                edit_message_id: None,
                callback_toast: None,
                task_key: None,
                thread_id: None,
            };
        }
        let text = match shared.cancel(key, false) {
            Ok(()) => format!("cancelled {key}"),
            Err(e) => format!("cancel failed: {e:#}"),
        };
        return Outgoing {
            chat_id: chat,
            text: sanitize(&text, &[]),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let mut parts = data.split(':');
    let yn = parts.next().unwrap_or("");
    let id: u64 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    let Some(p) = take_pending(id, chat) else {
        return settled(
            chat,
            message_id,
            "✖️ Expired — that confirmation expired".into(),
            "Expired",
        );
    };
    if yn != "y" {
        return settled(chat, message_id, "✖️ Cancelled".into(), "Cancelled");
    }
    let redact = match &p.action {
        Action::ProviderAdd { key: Some(k), .. } if !k.is_empty() => vec![k.clone()],
        _ => vec![],
    };
    if let Action::OpenPr { key } = &p.action {
        return open_pr_settled(shared, chat, key, message_id);
    }
    let mut queued = None;
    let text = match p.action {
        Action::OpenPr { .. } => unreachable!("handled above"),
        Action::Cancel { key, force } => match shared.cancel(&key, force) {
            Ok(()) => format!("cancelled {key}"),
            Err(e) => format!("cancel failed: {e:#}"),
        },
        Action::RetryOn { key, provider } => retry_on(shared, &key, &provider),
        Action::Retry { key } => match retry_task(shared, &key) {
            Ok(()) => format!("retried {key}"),
            Err(e) => format!("retry failed: {e:#}"),
        },
        Action::Approve { key } => match approve_task(shared, &key) {
            Ok(()) => format!("approved {key} (test edits kept; queued for re-run)"),
            Err(e) => format!("approve failed: {e:#}"),
        },
        Action::Pause => {
            shared.set_intake_paused(true);
            "intake paused".into()
        }
        Action::Resume => {
            shared.set_intake_paused(false);
            "intake resumed".into()
        }
        Action::Enable(name) => {
            shared
                .db
                .set_enabled_override(&name, true)
                .or_log("db.set_enabled_override");
            format!("enabled {name}")
        }
        Action::Disable(name) => {
            shared
                .db
                .set_enabled_override(&name, false)
                .or_log("db.set_enabled_override");
            format!("disabled {name}")
        }
        Action::ConfigSet { key, value } => apply_edit(shared, || {
            crate::config_edit::apply_set(&shared.config_path, &key, &value)
                .map(|c| format!("set {} {} → {}", c.key, c.old, c.new))
        }),
        Action::ProviderAdd {
            name,
            kind,
            model,
            key,
            url,
        } => apply_edit(shared, || {
            crate::providers_edit::add(
                &shared.config_path,
                &name,
                crate::providers_edit::AddOpts {
                    kind: kind.as_deref(),
                    model: model.as_deref(),
                    cli: None,
                    overrides: &[],
                    key: key.as_deref(),
                    url: url.as_deref(),
                    yes: true,
                },
            )
            .map(|()| format!("added {name}"))
        }),
        Action::ProviderEnable(name) => apply_edit(shared, || {
            crate::providers_edit::set_enabled(&shared.config_path, &name, true)
                .map(|()| format!("enabled {name} in config"))
        }),
        Action::ProviderDisable(name) => apply_edit(shared, || {
            crate::providers_edit::set_enabled(&shared.config_path, &name, false)
                .map(|()| format!("disabled {name} in config"))
        }),
        Action::ProviderMove { name, to } => apply_edit(shared, || {
            crate::providers_edit::move_to(&shared.config_path, &name, to)
                .map(|()| format!("moved {name} to #{to}"))
        }),
        Action::ProviderModel { name, model } => apply_edit(shared, || {
            crate::providers_edit::set_model(&shared.config_path, &name, &model)
                .map(|()| format!("set provider.{name}.model → {model}"))
        }),
        Action::Add { raw } => {
            let out = handle_add(shared, chat, &raw);
            queued = out.task_key;
            out.text
        }
        Action::ResetAssistant => {
            match super::assistant::reset_assistant_session(shared, chat, true) {
                Ok(text) => text,
                Err(e) => format!("reset failed: {e:#}"),
            }
        }
        Action::Hub(action) => super::hub_cmds::apply(shared, action),
        Action::Shared(action) => super::shared_cmds::apply(shared, action),
        Action::Agent(action) => crate::tgagent::apply_confirmed(shared, chat, action).text,
    };
    let secrets: Vec<&str> = redact.iter().map(String::as_str).collect();
    let body = sanitize(&text, &secrets);
    let mut out = settled(
        chat,
        message_id,
        format!("✅ Confirmed — {body}"),
        "Confirmed",
    );
    // A queued task: the hub notes which worker has it.
    out.task_key = queued;
    out
}

/// Run the confirmed `/pr`: edit the card in place; on success it carries a
/// URL button to the PR.
fn open_pr_settled(shared: &Shared, chat: i64, key: &str, message_id: Option<i64>) -> Outgoing {
    let result = match shared.db.get_task(key).ok().flatten() {
        None => Err(anyhow::anyhow!("unknown task {key}")),
        Some(t) => {
            let payload = json!({"text": t.result_text});
            crate::output::open_pr(shared, &t, &payload)
        }
    };
    match result {
        Ok(Some(url)) if url.starts_with("http") => {
            let mut o = settled(
                chat,
                message_id,
                sanitize(&format!("✅ PR opened — {key}\n{url}"), &[]),
                "PR opened",
            );
            o.markup = Some(json!({"inline_keyboard": [[
                {"text": "🔗 Open PR ↗", "url": url}
            ]]}));
            o
        }
        Ok(_) => settled(
            chat,
            message_id,
            format!("✖️ No PR was opened for {key}"),
            "No PR",
        ),
        Err(e) => settled(
            chat,
            message_id,
            sanitize(&format!("✖️ PR failed — {e:#}"), &[]),
            "Failed",
        ),
    }
}

pub(super) struct ParsedProviderAdd {
    kind: Option<String>,
    model: Option<String>,
    key: Option<String>,
    url: Option<String>,
}

pub(super) fn parse_provider_add<'a>(
    name: &str,
    parts: &mut impl Iterator<Item = &'a str>,
) -> ParsedProviderAdd {
    let first = parts.next().map(str::to_string).filter(|s| !s.is_empty());
    let second = parts.next().map(str::to_string).filter(|s| !s.is_empty());
    let third = parts.next().map(str::to_string).filter(|s| !s.is_empty());
    if let Some(bp) = crate::presets::builtin(name) {
        if first.as_deref().is_some_and(crate::config::is_known_kind) {
            return ParsedProviderAdd {
                kind: first,
                model: second,
                key: third,
                url: None,
            };
        }
        if bp.env_key.is_some() {
            if first.as_deref().is_some_and(|s| s.contains('/')) {
                return ParsedProviderAdd {
                    kind: None,
                    model: first,
                    key: second,
                    url: None,
                };
            }
            return ParsedProviderAdd {
                kind: None,
                model: None,
                key: first,
                url: None,
            };
        }
        return ParsedProviderAdd {
            kind: None,
            model: second,
            key: None,
            url: first,
        };
    }
    ParsedProviderAdd {
        kind: first,
        model: second,
        key: third,
        url: None,
    }
}

pub(super) fn apply_edit(shared: &Shared, f: impl FnOnce() -> Result<String>) -> String {
    match f() {
        Ok(msg) => {
            if let Err(e) = shared.reload() {
                format!("{msg} (reload: {e:#})")
            } else {
                msg
            }
        }
        Err(e) => format!("failed: {e:#}"),
    }
}

pub(super) fn retry_task(shared: &Shared, key: &str) -> Result<()> {
    shared.retry(key)
}

pub(super) fn approve_task(shared: &Shared, key: &str) -> Result<()> {
    let Some(t) = shared.db.get_task(key)? else {
        anyhow::bail!("unknown task {key}");
    };
    if t.status == "running" || crate::util::lock_or_recover(&shared.inflight).contains_key(key) {
        anyhow::bail!("task {key} is running");
    }
    if t.status != "needs_attention" {
        anyhow::bail!("task {key} is {}, not needs_attention", t.status);
    }
    shared.db.set_protect_tests_skip(key, true)?;
    shared.db.restart_task_clock(key)?;
    shared.db.clear_retry(key)?;
    let source = if is_slack_transport() {
        "slack"
    } else {
        "telegram"
    };
    shared.db.enqueue_message(
        key,
        "The operator approved your test-file edits (/approve). Keep the test changes, verify all checks pass, and finish the task.",
        source,
    )?;
    shared.db.set_status(key, "queued")?;
    crate::deps::release_dependents(&shared.db, key).or_log("deps.release_dependents");
    shared.kick.notify_waiters();
    Ok(())
}

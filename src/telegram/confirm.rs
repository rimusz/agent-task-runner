use super::*;
use crate::app::{ConfigHandle, RunState};
use crate::db::Db;
use crate::util::ResultLogExt;

pub(super) static PENDING: OnceLock<Mutex<HashMap<u64, Pending>>> = OnceLock::new();
pub(super) static EXPIRED_PROMPTS: OnceLock<Mutex<HashMap<u64, (i64, String)>>> = OnceLock::new();
pub(super) static NEXT_ID: OnceLock<Mutex<u64>> = OnceLock::new();

const MAX_EXPIRED_PROMPTS: usize = 256;

pub(super) fn pending() -> &'static Mutex<HashMap<u64, Pending>> {
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn expired_prompts() -> &'static Mutex<HashMap<u64, (i64, String)>> {
    EXPIRED_PROMPTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_expired_prompt(id: u64, chat_id: i64, prompt: String) {
    if prompt.is_empty() {
        return;
    }
    let mut map = expired_prompts().lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= MAX_EXPIRED_PROMPTS {
        if let Some(&oldest) = map.keys().min() {
            map.remove(&oldest);
        }
    }
    map.insert(id, (chat_id, prompt));
}

fn take_expired_prompt(id: u64, chat_id: i64) -> Option<String> {
    let mut map = expired_prompts().lock().unwrap_or_else(|e| e.into_inner());
    match map.get(&id) {
        Some((cid, _)) if *cid == chat_id => map.remove(&id).map(|(_, p)| p),
        _ => None,
    }
}

pub(super) fn sweep_expired_pending(map: &mut HashMap<u64, Pending>, now: Instant) {
    let mut stale: Vec<(u64, i64, String)> = Vec::new();
    map.retain(|&id, p| {
        if p.expires >= now {
            true
        } else {
            stale.push((id, p.chat_id, p.prompt.clone()));
            false
        }
    });
    for (id, chat_id, prompt) in stale {
        remember_expired_prompt(id, chat_id, prompt);
    }
}

pub(super) fn insert_pending_with_prompt(chat_id: i64, action: Action, prompt: &str) -> u64 {
    let id = next_id();
    let now = Instant::now();
    let prompt = if prompt.trim().is_empty() {
        action.summary()
    } else {
        prompt.to_string()
    };
    let mut map = pending().lock().unwrap_or_else(|e| e.into_inner());
    sweep_expired_pending(&mut map, now);
    map.insert(
        id,
        Pending {
            chat_id,
            action,
            prompt,
            expires: now + PENDING_TTL,
        },
    );
    id
}

#[cfg(test)]
pub(super) fn insert_pending(chat_id: i64, action: Action) -> u64 {
    let summary = action.summary();
    insert_pending_with_prompt(chat_id, action, &summary)
}

pub(super) enum TakePending {
    Valid(Pending),
    Expired(Option<String>),
}

pub(super) fn take_pending_status(id: u64, chat_id: i64) -> TakePending {
    let now = Instant::now();
    let mut map = pending().lock().unwrap_or_else(|e| e.into_inner());
    sweep_expired_pending(&mut map, now);
    // Check chat ownership before removing so another chat guessing an id
    // cannot burn the owner's pending confirmation.
    if map.get(&id).is_some_and(|p| p.chat_id != chat_id) {
        return TakePending::Expired(None);
    }
    if let Some(p) = map.remove(&id) {
        if p.expires >= now {
            return TakePending::Valid(p);
        }
        return TakePending::Expired(Some(p.prompt));
    }
    drop(map);
    TakePending::Expired(take_expired_prompt(id, chat_id))
}

#[cfg(test)]
pub(super) fn take_pending(id: u64, chat_id: i64) -> Option<Pending> {
    match take_pending_status(id, chat_id) {
        TakePending::Valid(p) => Some(p),
        TakePending::Expired(_) => None,
    }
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
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    let sub = parts.next().unwrap_or("");
    if sub.is_empty() {
        return Outgoing {
            chat_id: chat,
            text: format_providers(config, db),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let path = &config.path;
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
            let cfg = config.read();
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
    let path = &shared.config.path;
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
            let sc = &shared.config.read().shared_config;
            sc.serve || sc.follows()
        } =>
        {
            super::shared_cmds::show(&shared.config, &shared.db, chat)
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

/// `bot` is the roster bot (#673) the preview was made for
/// ([`crate::config::DEFAULT_BOT`] for the single assistant).
pub(crate) fn confirm_agent(
    bot: &str,
    chat: i64,
    action: crate::tgagent::AgentAction,
    prompt: &str,
) -> Outgoing {
    confirm(chat, Action::Agent(action, bot.to_string()), prompt)
}

const CONFIRM_BUTTON_LIMIT: usize = 32;

fn clip_button_label(raw: String) -> String {
    if raw.chars().count() <= CONFIRM_BUTTON_LIMIT {
        raw
    } else {
        format!(
            "{}…",
            raw.chars()
                .take(CONFIRM_BUTTON_LIMIT - 1)
                .collect::<String>()
        )
    }
}

impl Action {
    /// Action-specific positive button label (never generic "Confirm").
    pub(super) fn confirm_button_label(&self) -> String {
        use super::hub_cmds::HubAction;
        use super::shared_cmds::SharedAction;
        use crate::tgagent::AgentAction;
        let label = match self {
            Action::Cancel { force: true, .. } => "Force cancel".into(),
            Action::Cancel { force: false, .. } => "Cancel task".into(),
            Action::Retry { .. } => "Retry task".into(),
            Action::RetryOn { provider, .. } => format!("Retry on {provider}"),
            Action::Approve { .. } => "Approve edits".into(),
            Action::Pause => "Pause intake".into(),
            Action::Resume => "Resume intake".into(),
            Action::Enable(name) => format!("Enable {name}"),
            Action::Disable(name) => format!("Disable {name}"),
            Action::ConfigSet { .. } => "Save config".into(),
            Action::ProviderAdd { name, .. } => format!("Add {name}"),
            Action::ProviderEnable(name) => format!("Enable {name}"),
            Action::ProviderDisable(name) => format!("Disable {name}"),
            Action::ProviderMove { name, to } => format!("Move {name} to #{to}"),
            Action::ProviderModel { name, .. } => format!("Set {name} model"),
            Action::Add { .. } => "Queue task".into(),
            Action::OpenPr { .. } => "Open PR".into(),
            Action::ResetAssistant => "Reset chat".into(),
            Action::Hub(HubAction::Add { name, .. }) => format!("Add worker {name}"),
            Action::Hub(HubAction::Drain(n)) => format!("Drain {n}"),
            Action::Hub(HubAction::Undrain(n)) => format!("Undrain {n}"),
            Action::Hub(HubAction::DrainNow {
                name,
                drain: true,
                cancel: true,
            }) => format!("Drain & cancel {name}"),
            Action::Hub(HubAction::DrainNow {
                name,
                drain: true,
                cancel: false,
            }) => format!("Drain {name}"),
            Action::Hub(HubAction::DrainNow {
                name, drain: false, ..
            }) => format!("Undrain {name}"),
            Action::Hub(HubAction::Remove(n)) => format!("Remove {n}"),
            Action::Hub(HubAction::Reassign { .. }) => "Reassign lanes".into(),
            Action::Hub(HubAction::Reset { .. }) => "Reset cycle".into(),
            Action::Shared(SharedAction::ClassSet { name, .. }) => format!("Save {name}"),
            Action::Shared(SharedAction::ClassRemove(name)) => format!("Remove {name}"),
            Action::Shared(SharedAction::RepoAdd { .. }) => "Add repo".into(),
            Action::Shared(SharedAction::RepoRemove(name)) => format!("Remove {name}"),
            Action::Shared(SharedAction::RepoNotify { name, .. }) => format!("Save {name} notify"),
            Action::Agent(AgentAction::Remember { .. }, _) => "Remember fact".into(),
            Action::Agent(AgentAction::Forget { n }, _) => format!("Forget #{n}"),
            Action::Agent(AgentAction::Label { label, .. }, _) => format!("Add {label}"),
            Action::Agent(AgentAction::Note { topic, .. }, _) => format!("Save {topic} note"),
            Action::Agent(AgentAction::Soul { replace: true, .. }, _) => "Replace SOUL".into(),
            Action::Agent(AgentAction::Soul { replace: false, .. }, _) => "Add to SOUL".into(),
            Action::Agent(AgentAction::BrainNote { .. }, _) => "Write & push".into(),
            Action::Proposed { cmd, .. } => {
                format!("Run {}", cmd.split_whitespace().next().unwrap_or("command"))
            }
        };
        clip_button_label(label)
    }

    /// Avoid two buttons both reading "Cancel" when cancelling a task.
    pub(super) fn cancel_button_label(&self) -> &'static str {
        if matches!(self, Action::Cancel { .. }) {
            "Dismiss"
        } else {
            "Cancel"
        }
    }

    /// Fallback one-line summary when a pending entry was created without a prompt.
    pub(super) fn summary(&self) -> String {
        use super::hub_cmds::HubAction;
        use super::shared_cmds::SharedAction;
        use crate::tgagent::AgentAction;
        match self {
            Action::Cancel { key, force: true } => format!("Cancel {key} (force)"),
            Action::Cancel { key, force: false } => format!("Cancel {key}"),
            Action::Retry { key } => format!("Retry {key}"),
            Action::RetryOn { key, provider } => format!("Retry {key} on {provider}"),
            Action::Approve { key } => format!("Approve test edits for {key}"),
            Action::Pause => "Pause intake".into(),
            Action::Resume => "Resume intake".into(),
            Action::Enable(n) => format!("Enable {n}"),
            Action::Disable(n) => format!("Disable {n}"),
            Action::ConfigSet { key, .. } => format!("Set {key}"),
            Action::ProviderAdd { name, .. } => format!("Add provider {name}"),
            Action::ProviderEnable(n) => format!("Enable provider {n}"),
            Action::ProviderDisable(n) => format!("Disable provider {n}"),
            Action::ProviderMove { name, to } => format!("Move {name} to #{to}"),
            Action::ProviderModel { name, model } => format!("Set {name} model to {model}"),
            Action::Add { .. } => "Queue task".into(),
            Action::OpenPr { key } => format!("Open PR for {key}"),
            Action::ResetAssistant => "Reset chat session".into(),
            Action::Hub(HubAction::Add { name, .. }) => format!("Add worker {name}"),
            Action::Hub(HubAction::Drain(n)) => format!("Drain {n}"),
            Action::Hub(HubAction::Undrain(n)) => format!("Undrain {n}"),
            Action::Hub(HubAction::DrainNow {
                name, drain: true, ..
            }) => format!("Drain {name}"),
            Action::Hub(HubAction::DrainNow {
                name, drain: false, ..
            }) => format!("Undrain {name}"),
            Action::Hub(HubAction::Remove(n)) => format!("Remove worker {n}"),
            Action::Hub(HubAction::Reassign { repo, issue }) => format!("Reassign {repo}#{issue}"),
            Action::Hub(HubAction::Reset { repo, issue }) => format!("Reset cycle {repo}#{issue}"),
            Action::Shared(SharedAction::ClassSet { name, .. }) => format!("Update class {name}"),
            Action::Shared(SharedAction::ClassRemove(name)) => format!("Remove class {name}"),
            Action::Shared(SharedAction::RepoAdd { github, .. }) => format!("Add repo {github}"),
            Action::Shared(SharedAction::RepoRemove(n)) => format!("Remove repo {n}"),
            Action::Shared(SharedAction::RepoNotify { name, .. }) => format!("Set {name} notify"),
            Action::Agent(AgentAction::Remember { .. }, _) => "Remember fact".into(),
            Action::Agent(AgentAction::Forget { n }, _) => format!("Forget fact #{n}"),
            Action::Agent(
                AgentAction::Label {
                    repo, issue, label, ..
                },
                _,
            ) => format!("Add {label} to {repo}#{issue}"),
            Action::Agent(AgentAction::Note { topic, .. }, _) => format!("Save note in {topic}.md"),
            Action::Agent(AgentAction::Soul { replace: true, .. }, _) => "Replace SOUL.md".into(),
            Action::Agent(AgentAction::Soul { replace: false, .. }, _) => "Add to SOUL.md".into(),
            Action::Agent(AgentAction::BrainNote { file, .. }, _) => {
                format!("Write to shared brain {file}")
            }
            Action::Proposed { cmd, .. } => cmd.clone(),
        }
    }
}

pub(super) fn confirm(chat: i64, action: Action, prompt: &str) -> Outgoing {
    let confirm_label = action.confirm_button_label();
    let cancel_label = action.cancel_button_label();
    let clean = sanitize(prompt, &[]);
    let id = insert_pending_with_prompt(chat, action, &clean);
    let text = format!("{clean}\n\n{}", pending_expiry_line(false));
    Outgoing {
        chat_id: chat,
        text,
        markup: Some(json!({
            "inline_keyboard": [[
                {"text": confirm_label, "callback_data": format!("y:{id}")},
                {"text": cancel_label, "callback_data": format!("n:{id}")},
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
fn retry_on(shared: &Shared, key: &str, provider: &str) -> std::result::Result<String, String> {
    let before = match shared.db.get_task(key) {
        Ok(Some(t)) => t,
        Ok(None) => return Err(format!("retry failed: unknown task {key}")),
        Err(e) => return Err(format!("retry failed: {e:#}")),
    };
    let in_flight = crate::util::lock_or_recover(&shared.run.inflight).contains_key(key);
    if before.status == "running" || in_flight {
        return Err(format!(
            "retry failed: task {key} is running; cancel it first"
        ));
    }
    // A strictly pinned task (a compare arm) runs only on its pinned
    // provider; a new hint would not move it, so say so instead.
    if before.pin_strict {
        let pinned = before.provider.as_deref().unwrap_or("its provider");
        return Err(format!(
            "not switched: {key} is pinned to {pinned}; use Retry, or cancel it"
        ));
    }
    if let Err(e) = shared.db.set_provider_hint(key, provider) {
        return Err(format!("retry failed: {e:#}"));
    }
    match retry_task(shared, key) {
        Ok(()) => Ok(format!("retried {key} on {provider}")),
        Err(e) => {
            shared
                .db
                .set_provider_hint(key, &before.provider_hint)
                .or_log("db.set_provider_hint");
            shared
                .db
                .set_model_override(key, &before.model_override)
                .or_log("db.set_model_override");
            Err(format!("retry failed: {e:#}"))
        }
    }
}

/// Strip the transient expiry footer (or any prior settlement footer) from a
/// card's text so settling keeps the original context cleanly without stacking
/// lines on repeated taps.
fn strip_card_footer(raw: &str) -> String {
    let mut s = raw.trim_end();
    loop {
        if let Some((head, tail)) = s.rsplit_once("\n\n") {
            let t = tail.trim();
            let plain = t
                .strip_prefix("<i>")
                .and_then(|x| x.strip_suffix("</i>"))
                .or_else(|| t.strip_prefix('_').and_then(|x| x.strip_suffix('_')))
                .unwrap_or(t);
            let is_footer = plain.starts_with("Expires in ")
                || t.starts_with("✅ Confirmed")
                || t.starts_with("✅ PR opened")
                || t.starts_with("✖️ Cancelled")
                || t.starts_with("✖️ Expired")
                || t.starts_with("✖️ Failed")
                || t.starts_with("✖️ PR failed")
                || t.starts_with("✖️ No PR");
            if is_footer {
                s = head.trim_end();
                continue;
            }
        }
        break;
    }
    let t = s.trim();
    if t.starts_with("✖️ Expired") || t.starts_with("✖️ Cancelled") {
        String::new()
    } else {
        s.to_string()
    }
}

/// Telegram's per-message length limit (4096 UTF-16 code units; capping raw
/// UTF-8 bytes at 4096 guarantees both HTML and plain fallback fit).
const MAX_HTML_TEXT: usize = 4096;

/// Truncate plain text to at most `max_bytes` UTF-8 bytes, appending `…` when
/// cut. Never splits a UTF-8 code point.
fn truncate_plain(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let ellipsis = "…";
    if max_bytes <= ellipsis.len() {
        return String::new();
    }
    let mut end = max_bytes - ellipsis.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ellipsis}", &s[..end])
}

/// Read the next atomic token from Telegram HTML: a full tag `<...>`, a full
/// character entity `&...;`, or a single UTF-8 character.
fn next_html_token(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    if bytes[0] == b'<' {
        if let Some(end) = rest.find('>') {
            return &rest[..=end];
        }
    } else if bytes[0] == b'&' {
        if let Some(semi) = rest[1..].find(';') {
            let inner = &rest[1..1 + semi];
            if !inner.is_empty()
                && inner.len() <= 16
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'#')
            {
                return &rest[..=1 + semi];
            }
        }
    }
    let ch = rest.chars().next().unwrap();
    &rest[..ch.len_utf8()]
}

/// Update `open_tags` for one HTML tag token `<...>`.
fn track_html_tag<'a>(token: &'a str, open_tags: &mut Vec<&'a str>) {
    let Some(inner) = token.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
        return;
    };
    let inner = inner.trim();
    if inner.is_empty() || inner.starts_with('!') || inner.ends_with('/') {
        return;
    }
    if let Some(rest) = inner.strip_prefix('/') {
        let name = rest
            .split(|c: char| c.is_ascii_whitespace())
            .next()
            .unwrap_or("");
        if let Some(pos) = open_tags.iter().rposition(|t| *t == name) {
            open_tags.remove(pos);
        }
    } else {
        let name = inner
            .split(|c: char| c.is_ascii_whitespace())
            .next()
            .unwrap_or("");
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            open_tags.push(name);
        }
    }
}

/// Truncate Telegram HTML to at most `max_bytes` UTF-8 bytes without splitting
/// tags, entities, or UTF-8 characters, closing any open tags after `…`.
fn truncate_html(html: &str, max_bytes: usize) -> String {
    if html.len() <= max_bytes {
        return html.to_string();
    }
    let ellipsis = "…";
    if max_bytes <= ellipsis.len() {
        return String::new();
    }
    let mut out = String::new();
    let mut open_tags: Vec<&str> = Vec::new();
    let mut rest = html;
    while !rest.is_empty() {
        let token = next_html_token(rest);
        let mut next_tags = open_tags.clone();
        if token.starts_with('<') && token.ends_with('>') {
            track_html_tag(token, &mut next_tags);
        }
        let closing_len: usize = next_tags.iter().map(|t| t.len() + 3).sum();
        if out.len() + token.len() + ellipsis.len() + closing_len > max_bytes {
            break;
        }
        out.push_str(token);
        open_tags = next_tags;
        rest = &rest[token.len()..];
    }
    out.push_str(ellipsis);
    for tag in open_tags.iter().rev() {
        out.push_str("</");
        out.push_str(tag);
        out.push('>');
    }
    out
}

/// Format a settled card keeping the original prompt/context above the
/// settlement status line. Caps the context so the status line always fits in
/// both plain (`MAX_TEXT`) and HTML (`4096`) paths.
pub(super) fn settled_with_context(
    chat: i64,
    message_id: Option<i64>,
    context: Option<&str>,
    status_line: &str,
    toast: &str,
) -> Outgoing {
    let ctx = context.map(strip_card_footer).unwrap_or_default();
    let sep = "\n\n";
    let text = if let Some(html_ctx) = ctx.strip_prefix(HTML_MARK) {
        let status_html = truncate_html(&html_escape(status_line), MAX_HTML_TEXT);
        let budget = MAX_HTML_TEXT.saturating_sub(sep.len() + status_html.len());
        if html_ctx.is_empty() || budget <= "…".len() {
            format!("{HTML_MARK}{status_html}")
        } else {
            let clipped = truncate_html(html_ctx, budget);
            if html_ctx.len() > budget && clipped == "…" {
                format!("{HTML_MARK}{status_html}")
            } else {
                format!("{HTML_MARK}{clipped}{sep}{status_html}")
            }
        }
    } else {
        let status = truncate_plain(status_line, MAX_TEXT);
        let budget = MAX_TEXT.saturating_sub(sep.len() + status.len());
        if ctx.is_empty() || budget <= "…".len() {
            status
        } else {
            let clipped = truncate_plain(&ctx, budget);
            if ctx.len() > budget && clipped == "…" {
                status
            } else {
                format!("{clipped}{sep}{status}")
            }
        }
    };
    settled(chat, message_id, text, toast)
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

#[cfg(test)]
pub(super) fn handle_callback(
    shared: &Shared,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
) -> Outgoing {
    handle_callback_with_text(shared, chat, data, message_id, None)
}

pub(super) fn handle_callback_with_text(
    shared: &Shared,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
    original_text: Option<&str>,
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
        let cfg = shared.config.snapshot();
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
        return super::items_cmds::quick_reply(&shared.config, &shared.db, chat, data, message_id);
    }
    if let Some(o) =
        super::task_card::task_callback(&shared.config, &shared.db, chat, data, message_id)
    {
        return o;
    }
    if let Some(repo) = data.strip_prefix("tp:") {
        return super::commands::test_pick_callback(&shared.config, chat, repo, message_id);
    }
    if let Some(repo) = data.strip_prefix("cd:") {
        return super::commands::code_pick_callback(&shared.config, chat, repo, message_id);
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
            text: run_doctor_text(&shared.config, &shared.serve),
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
    let p = match take_pending_status(id, chat) {
        TakePending::Valid(p) => p,
        TakePending::Expired(stored_prompt) => {
            let ctx = stored_prompt.as_deref().or(original_text);
            return settled_with_context(
                chat,
                message_id,
                ctx,
                "✖️ Expired — that confirmation expired",
                "Expired",
            );
        }
    };
    if yn != "y" {
        let card_ctx = if p.prompt.trim().is_empty() {
            original_text
        } else {
            Some(p.prompt.as_str())
        };
        return settled_with_context(chat, message_id, card_ctx, "✖️ Cancelled", "Cancelled");
    }
    settle_pending(shared, chat, p, message_id, original_text, "Confirmed")
}

/// Apply a confirmed pending action and build the settled card. `done` is
/// the word on success ("Confirmed" for a tap; the escalation rules use
/// another word when a bot may act without asking, #676).
pub(super) fn settle_pending(
    shared: &Shared,
    chat: i64,
    p: Pending,
    message_id: Option<i64>,
    original_text: Option<&str>,
    done: &str,
) -> Outgoing {
    let card_ctx = if p.prompt.trim().is_empty() {
        original_text
    } else {
        Some(p.prompt.as_str())
    };
    let redact = match &p.action {
        Action::ProviderAdd { key: Some(k), .. } if !k.is_empty() => vec![k.clone()],
        _ => vec![],
    };
    if let Action::OpenPr { key } = &p.action {
        let mut out = open_pr_settled(&shared.config, &shared.db, chat, key, message_id, card_ctx);
        if done != "Confirmed" {
            // #676: say that no one was asked.
            out.text = out
                .text
                .replacen("✅ PR opened", &format!("✅ PR opened ({done})"), 1);
        }
        return out;
    }
    if let Action::Proposed { cmd, ran_as } = &p.action {
        return proposed_settled(shared, chat, cmd, ran_as, message_id, card_ctx, done);
    }
    let mut queued = None;
    let outcome: std::result::Result<String, String> = match p.action {
        Action::OpenPr { .. } => unreachable!("handled above"),
        Action::Cancel { key, force } => match shared.cancel(&key, force) {
            Ok(()) => Ok(format!("cancelled {key}")),
            Err(e) => Err(format!("cancel failed: {e:#}")),
        },
        Action::RetryOn { key, provider } => retry_on(shared, &key, &provider),
        Action::Retry { key } => match retry_task(shared, &key) {
            Ok(()) => Ok(format!("retried {key}")),
            Err(e) => Err(format!("retry failed: {e:#}")),
        },
        Action::Approve { key } => match approve_task(&shared.db, &shared.run, &key) {
            Ok(()) => Ok(format!(
                "approved {key} (test edits kept; queued for re-run)"
            )),
            Err(e) => Err(format!("approve failed: {e:#}")),
        },
        Action::Pause => {
            shared.set_intake_paused(true);
            Ok("intake paused".into())
        }
        Action::Resume => {
            shared.set_intake_paused(false);
            Ok("intake resumed".into())
        }
        Action::Enable(name) => match shared.db.set_enabled_override(&name, true) {
            Ok(()) => Ok(format!("enabled {name}")),
            Err(e) => Err(format!("enable failed: {e:#}")),
        },
        Action::Disable(name) => match shared.db.set_enabled_override(&name, false) {
            Ok(()) => Ok(format!("disabled {name}")),
            Err(e) => Err(format!("disable failed: {e:#}")),
        },
        Action::ConfigSet { key, value } => apply_edit(shared, || {
            crate::config_edit::apply_set(&shared.config.path, &key, &value)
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
                &shared.config.path,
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
            crate::providers_edit::set_enabled(&shared.config.path, &name, true)
                .map(|()| format!("enabled {name} in config"))
        }),
        Action::ProviderDisable(name) => apply_edit(shared, || {
            crate::providers_edit::set_enabled(&shared.config.path, &name, false)
                .map(|()| format!("disabled {name} in config"))
        }),
        Action::ProviderMove { name, to } => apply_edit(shared, || {
            crate::providers_edit::move_to(&shared.config.path, &name, to)
                .map(|()| format!("moved {name} to #{to}"))
        }),
        Action::ProviderModel { name, model } => apply_edit(shared, || {
            crate::providers_edit::set_model(&shared.config.path, &name, &model)
                .map(|()| format!("set provider.{name}.model → {model}"))
        }),
        Action::Add { raw } => {
            let out = handle_add(shared, chat, &raw);
            if let Some(k) = out.task_key {
                queued = Some(k);
                Ok(out.text)
            } else {
                Err(out.text)
            }
        }
        Action::ResetAssistant => {
            match super::assistant::reset_assistant_session(shared, chat, true) {
                Ok(text) => Ok(text),
                Err(e) => Err(format!("reset failed: {e:#}")),
            }
        }
        Action::Hub(action) => super::hub_cmds::apply(shared, action),
        Action::Proposed { .. } => unreachable!("handled above"),
        Action::Shared(action) => super::shared_cmds::apply(shared, action),
        Action::Agent(action, bot) => {
            let key = assistant_task_key(chat);
            // A memory edit lands in one bot's memory: refuse it when the
            // chat moved to another bot since the preview (#673). Labels and
            // the shared brain belong to no bot.
            let memory_edit = matches!(
                action,
                crate::tgagent::AgentAction::Remember { .. }
                    | crate::tgagent::AgentAction::Forget { .. }
                    | crate::tgagent::AgentAction::Note { .. }
                    | crate::tgagent::AgentAction::Soul { .. }
            );
            // One snapshot for the check and the write (a reload in between
            // cannot retarget the edit).
            let snapshot = shared.config.snapshot();
            if !memory_edit || snapshot.bot_name_for_key(&key) == bot {
                crate::tgagent::apply_confirmed_result_on(&shared.config, snapshot, &key, action)
            } else {
                Err(
                    "This chat now talks to another assistant; nothing was changed. Ask again."
                        .into(),
                )
            }
        }
    };
    let secrets: Vec<&str> = redact.iter().map(String::as_str).collect();
    let mut out = match outcome {
        Ok(text) => {
            let body = sanitize(&text, &secrets);
            settled_with_context(
                chat,
                message_id,
                card_ctx,
                &format!("✅ {done} — {body}"),
                done,
            )
        }
        Err(text) => {
            let body = sanitize(&text, &secrets);
            settled_with_context(
                chat,
                message_id,
                card_ctx,
                &format!("✖️ Failed — {body}"),
                "Failed",
            )
        }
    };
    // A queued task: the hub notes which worker has it.
    out.task_key = queued;
    out
}

/// Run a held proposed command (#676) as it would have run with no rule.
/// Its reply is shown as it came (no ✅: the command reports its own
/// failures), and its buttons (an Interrupt, a picker) are kept.
fn proposed_settled(
    shared: &Shared,
    chat: i64,
    cmd: &str,
    ran_as: &str,
    message_id: Option<i64>,
    card_ctx: Option<&str>,
    done: &str,
) -> Outgoing {
    let outs = super::assistant::dispatch_proposed(shared, chat, cmd, ran_as);
    let text = outs
        .iter()
        .map(|o| o.text.trim_start_matches(HTML_MARK).trim().to_string())
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let word = if done == "Confirmed" { "Ran" } else { done };
    let mut out = settled_with_context(
        chat,
        message_id,
        card_ctx,
        &sanitize(&format!("▶️ {word} — {text}"), &[]),
        word,
    );
    if let Some(m) = outs.iter().find_map(|o| o.markup.clone()) {
        out.markup = Some(m);
    }
    out.task_key = outs.iter().find_map(|o| o.task_key.clone());
    out
}

/// Run the confirmed `/pr`: edit the card in place; on success it carries a
/// URL button to the PR.
fn open_pr_settled(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    key: &str,
    message_id: Option<i64>,
    card_ctx: Option<&str>,
) -> Outgoing {
    let result = match db.get_task(key).ok().flatten() {
        None => Err(anyhow::anyhow!("unknown task {key}")),
        Some(t) => {
            let payload = json!({"text": t.result_text});
            crate::output::open_pr(config, db, &t, &payload)
        }
    };
    match result {
        Ok(Some(url)) if url.starts_with("http") => {
            let status = sanitize(&format!("✅ PR opened — {key}\n{url}"), &[]);
            let mut o = settled_with_context(chat, message_id, card_ctx, &status, "PR opened");
            o.markup = Some(json!({"inline_keyboard": [[
                {"text": "🔗 Open PR ↗", "url": url}
            ]]}));
            o
        }
        Ok(_) => settled_with_context(
            chat,
            message_id,
            card_ctx,
            &format!("✖️ No PR was opened for {key}"),
            "No PR",
        ),
        Err(e) => settled_with_context(
            chat,
            message_id,
            card_ctx,
            &sanitize(&format!("✖️ PR failed — {e:#}"), &[]),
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
        if first.as_deref().is_some_and(|k| {
            crate::config::is_known_kind(k) || crate::config::removed_kind_reason(k).is_some()
        }) {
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

pub(super) fn apply_edit(
    shared: &Shared,
    f: impl FnOnce() -> Result<String>,
) -> std::result::Result<String, String> {
    match f() {
        Ok(msg) => {
            if let Err(e) = shared.reload() {
                Err(format!("{msg} (reload: {e:#})"))
            } else {
                Ok(msg)
            }
        }
        Err(e) => Err(format!("failed: {e:#}")),
    }
}

pub(super) fn retry_task(shared: &Shared, key: &str) -> Result<()> {
    shared.retry(key)
}

pub(super) fn approve_task(db: &Db, run_state: &RunState, key: &str) -> Result<()> {
    let Some(t) = db.get_task(key)? else {
        anyhow::bail!("unknown task {key}");
    };
    if t.status == "running" || crate::util::lock_or_recover(&run_state.inflight).contains_key(key)
    {
        anyhow::bail!("task {key} is running");
    }
    if t.status != "needs_attention" {
        anyhow::bail!("task {key} is {}, not needs_attention", t.status);
    }
    db.set_protect_tests_skip(key, true)?;
    db.restart_task_clock(key)?;
    db.clear_retry(key)?;
    let source = if is_slack_transport() {
        "slack"
    } else {
        "telegram"
    };
    db.enqueue_message(
        key,
        "The operator approved your test-file edits (/approve). Keep the test changes, verify all checks pass, and finish the task.",
        source,
    )?;
    db.set_status(key, "queued")?;
    crate::deps::release_dependents(db, key).or_log("deps.release_dependents");
    run_state.kick.notify_waiters();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_provider_add;

    #[test]
    fn parse_provider_add_treats_removed_kind_as_kind_not_key() {
        let mut parts = ["gemini", "some-model", "sk-secret"].into_iter();
        let parsed = parse_provider_add("kimi", &mut parts);
        assert_eq!(parsed.kind.as_deref(), Some("gemini"));
        assert_eq!(parsed.model.as_deref(), Some("some-model"));
        assert_eq!(parsed.key.as_deref(), Some("sk-secret"));
    }
}

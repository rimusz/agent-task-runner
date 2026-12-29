use super::*;
use crate::app::{ConfigHandle, RunState, ServeState};
use crate::db::Db;
use crate::util::ResultLogExt;
use anyhow::bail;

/// Session key for `chat`. Inside a private-chat topic (see [`with_thread`])
/// each topic gets its own session: `tg<chat>_t<thread>`; the main thread
/// stays `tg<chat>`. Inside a Slack DM (see [`with_transport`]) it is
/// `sl_<channel>`.
pub fn assistant_task_key(chat: i64) -> String {
    if let Some(channel) = current_slack_channel() {
        return crate::slack::assistant_task_key(&channel, current_slack_thread().as_deref());
    }
    match current_thread() {
        Some(t) => format!("{ASSISTANT_PREFIX}{chat}_t{t}"),
        None => format!("{ASSISTANT_PREFIX}{chat}"),
    }
}

pub fn is_assistant_key(key: &str) -> bool {
    chat_from_assistant_key(key).is_some()
        || crate::slack::channel_from_assistant_key(key).is_some()
}

pub fn chat_from_assistant_key(key: &str) -> Option<i64> {
    let rest = key.strip_prefix(ASSISTANT_PREFIX)?;
    match rest.split_once("_t") {
        Some((chat, thread)) => {
            thread.parse::<i64>().ok().filter(|t| *t > 0)?;
            chat.parse().ok()
        }
        None => rest.parse().ok(),
    }
}

/// Topic of a `tg<chat>_t<thread>` key; `None` for the main-thread session.
pub fn thread_from_assistant_key(key: &str) -> Option<i64> {
    chat_from_assistant_key(key)?;
    key.rsplit_once("_t")?.1.parse().ok()
}

/// Stable assistant prefix: today's suffix, plus the agent persona only when
/// `[telegram.agent] enabled`. With the agent off this is exactly
/// [`assistant_stable_suffix`].
pub fn extend_assistant_prefix(cfg: &crate::config::Config, prefix: &mut String) {
    prefix.push_str(&assistant_stable_suffix());
    if cfg.telegram.agent.enabled {
        // #400: which optional features are on (config-derived, stable).
        // Agent off: the prefix bytes stay exactly as before.
        prefix.push_str(&super::features::prompt_line(cfg));
        prefix.push_str(&crate::tgagent::stable_instructions(cfg));
        // #400 prompt caching: memory facts and the shared brain are stable
        // context, cached with the session (only the turn log is per turn).
        prefix.push_str(&crate::tgagent::stable_context(cfg));
    }
    // Items (#402): stable, config-derived; off, the prefix is unchanged.
    if cfg.telegram.items.enabled {
        prefix.push_str(crate::items::PROMPT_INSTRUCTIONS);
    }
    // Automations (#402): stable, config-derived; off, the prefix is unchanged.
    if cfg.telegram.automations.enabled {
        prefix.push_str(crate::automations::PROMPT_INSTRUCTIONS);
    }
    // Messages between roster bots (#673): names the other bots; with fewer
    // than two bots, or for the default assistant, the prefix is unchanged.
    prefix.push_str(&crate::bot_mail::prompt_lines(cfg));
    // Local skills (#402): listed only while on; changes when the folder does.
    prefix.push_str(&crate::assistant_skills::prompt_lines(cfg));
}

/// Stable prompt suffix: skill + no-shell contract. Same bytes every assistant turn.
pub fn assistant_stable_suffix() -> String {
    format!(
        "\n## Telegram assistant\n\
You are answering in Telegram about atr.\n\
Never use the shell, edit files, or run git/gh. Do not write config.toml or shadow.env.\n\
Propose changes only as `ATR: /command …` lines (same commands as the Telegram bot / CLI).\n\
The chat shows no Markdown tables or headings: answer with short lists instead, one line per row (`name — value · value`), and keep lists one level deep.\n\
Actions (retry, cancel, pause/resume, enable/disable, config, drain/undrain) are only ever proposed that way; each one needs a Confirm tap in the chat.\n\
To stop a worker taking new hub work propose `ATR: /drain <worker>` (`ATR: /undrain <worker>` lets it take work again, `ATR: /hosts` lists the workers). The hub applies it whichever host runs this chat. A drain has no end time and atr cannot schedule one.\n\
{}\
When the person names a provider or model for a task (\"use claude for this\", \"run it with grok\"), add `--provider <name>` and `--prefer <model>`; \
use `--model <model>` only when they say only that provider/model. With `[telegram] model_commands` on (see the features line), `/model` sets the chat's own provider/model and `/task_model` the default for tasks; when it is off, do not offer them.\n\
For coding requests on a repo propose `ATR: /code <repo> <prompt>`, for test/proof requests `ATR: /test <repo> <prompt>` or `ATR: /test <repo> #<n>`; `ATR: /add` still works.\n\
atr will show Confirm before applying anything (config as old → new; /add as workspace / provider / model / agent / prompt).\n\n\
## atr skill\n\n{}\n",
        super::knowledge::prompt_lines(),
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

/// Per-chat provider pin. A Slack channel thread pins only itself (its
/// session key), not every thread of the channel (#400 review).
pub(super) fn assistant_pref_key(chat: i64) -> String {
    format!("telegram.assistant.{}", pref_scope(chat))
}

/// What a per-chat setting is keyed on: the chat id, or a Slack thread's
/// session key (a thread's choice is that thread's only).
pub(super) fn pref_scope(chat: i64) -> String {
    if current_slack_thread().is_some() {
        return assistant_task_key(chat);
    }
    chat.to_string()
}

pub(super) fn chat_assistant_provider(db: &Db, chat: i64) -> Option<String> {
    db.meta_get(&assistant_pref_key(chat))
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
    let cfg = shared.config.snapshot();
    if cfg.provider(name).is_none() {
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        return Outgoing {
            chat_id: chat,
            text: format!("unknown provider {name}; configured: {}", names.join(", ")),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    if rest.is_empty() {
        return Outgoing {
            chat_id: chat,
            text: format!("usage: @{name} <message>"),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    if !cfg.telegram.assistant.enabled && !(is_slack_transport() && cfg.telegram.agent.enabled) {
        return assistant_off_outgoing(chat);
    }
    handle_assistant(shared, chat, rest, Some(name))
}

fn assistant_running(db: &Db, run_state: &RunState, chat: i64) -> bool {
    let key = assistant_task_key(chat);
    if run_state
        .inflight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&key)
    {
        return true;
    }
    db.get_task(&key)
        .ok()
        .flatten()
        .is_some_and(|t| t.status == "running")
}

fn fresh_chat_text(config: &ConfigHandle, db: &Db, chat: i64) -> String {
    let cfg = config.snapshot();
    let provider = chat_assistant_provider(db, chat)
        .unwrap_or_else(|| format!("config default: {}", cfg.telegram.assistant.display()));
    format!("Fresh chat started.\nPrevious session cleared (memory & provider {provider} kept).")
}

/// Drop the `tg<chat>` task and CLI session. Keeps the per-chat provider pin
/// and durable agent memory.
pub(super) fn reset_assistant_session(shared: &Shared, chat: i64, force: bool) -> Result<String> {
    let key = assistant_task_key(chat);
    if assistant_running(&shared.db, &shared.run, chat) && !force {
        bail!("session {key} is running");
    }
    if shared.db.get_task(&key)?.is_some() {
        if assistant_running(&shared.db, &shared.run, chat) {
            shared.cancel(&key, true)?;
        } else if let Err(e) = shared.cancel(&key, false) {
            let msg = format!("{e:#}");
            if !msg.contains("unknown task") {
                shared.cancel(&key, true)?;
            }
        }
        shared
            .db
            .clear_task_sessions(&key)
            .or_log("db.clear_task_sessions");
        match shared.db.delete_task(&key) {
            Ok(()) => {}
            Err(e) => {
                let msg = format!("{e:#}");
                if !msg.contains("unknown task") {
                    return Err(e);
                }
            }
        }
    }
    Ok(fresh_chat_text(&shared.config, &shared.db, chat))
}

pub(super) fn handle_new(shared: &Shared, chat: i64) -> Outgoing {
    if assistant_running(&shared.db, &shared.run, chat) {
        return confirm(
            chat,
            Action::ResetAssistant,
            "Stop the running chat and start fresh?",
        );
    }
    match reset_assistant_session(shared, chat, false) {
        Ok(text) => Outgoing {
            chat_id: chat,
            text,
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
        Err(e) => fail(chat, e),
    }
}

fn assistant_picker(config: &ConfigHandle, db: &Db, chat: i64) -> Outgoing {
    let cfg = config.snapshot();
    let order = cfg.telegram.assistant.display();
    let pin = chat_assistant_provider(db, chat);
    let active = pin
        .clone()
        .unwrap_or_else(|| format!("(config default: {order})"));
    let mut row = Vec::new();
    for p in &cfg.providers {
        let name = &p.name;
        if name.len() > 32 || !callback_name_ok(name) {
            continue;
        }
        let label = if pin.as_deref() == Some(name) {
            format!("● {name}")
        } else {
            name.clone()
        };
        let data = format!("as:{name}");
        if data.len() > 64 {
            continue;
        }
        row.push(json!({"text": label, "callback_data": data}));
    }
    let mut rows = Vec::new();
    if !row.is_empty() {
        rows.push(Value::Array(row));
    }
    rows.push(json!([
        {"text": "Auto (config order)", "callback_data": "as:auto"},
        {"text": "New chat", "callback_data": "as:new"},
    ]));
    Outgoing {
        chat_id: chat,
        text: format!("assistant provider: {active}\nauto: {order}"),
        markup: Some(json!({"inline_keyboard": rows})),
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

fn callback_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(super) fn set_assistant_pin(config: &ConfigHandle, db: &Db, chat: i64, name: &str) -> Outgoing {
    let cfg = config.snapshot();
    if cfg.provider(name).is_none() {
        let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
        return Outgoing {
            chat_id: chat,
            text: format!("unknown provider {name}; configured: {}", names.join(", ")),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    // #402: a `/model` id belongs to the provider it was chosen for; a
    // different `/assistant` pin drops it.
    if chat_assistant_provider(db, chat).as_deref() != Some(name) {
        db.meta_set(&super::model_cmd::chat_model_key(chat), "")
            .or_log("db.meta_set");
    }
    if let Err(e) = db.meta_set(&assistant_pref_key(chat), name) {
        return Outgoing {
            chat_id: chat,
            text: format!("{e:#}"),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let mut card = assistant_picker(config, db, chat);
    card.text = format!("assistant provider → {name} (this chat)\n{}", card.text);
    card.callback_toast = Some("Updated".into());
    card
}

pub(super) fn clear_assistant_pin(config: &ConfigHandle, db: &Db, chat: i64) -> Outgoing {
    db.meta_set(&super::model_cmd::chat_model_key(chat), "")
        .or_log("db.meta_set");
    if let Err(e) = db.meta_set(&assistant_pref_key(chat), "") {
        return Outgoing {
            chat_id: chat,
            text: format!("{e:#}"),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let mut card = assistant_picker(config, db, chat);
    card.text = format!("assistant provider → auto (config order)\n{}", card.text);
    card.callback_toast = Some("Updated".into());
    card
}

pub(super) fn handle_assistant_callback(
    shared: &Shared,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
) -> Outgoing {
    if data.len() > 64 || !data.starts_with("as:") {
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
    let which = &data[3..];
    let mut out = match which {
        "auto" => clear_assistant_pin(&shared.config, &shared.db, chat),
        "new" => handle_new(shared, chat),
        name if callback_name_ok(name) && shared.config.read().provider(name).is_some() => {
            set_assistant_pin(&shared.config, &shared.db, chat, name)
        }
        _ => Outgoing {
            chat_id: chat,
            text: "unknown provider".into(),
            markup: None,
            edit_message_id: None,
            callback_toast: Some("Unknown".into()),
            task_key: None,
            thread_id: None,
        },
    };
    if out.edit_message_id.is_none() {
        out.edit_message_id = message_id;
    }
    if out.callback_toast.is_none() {
        out.callback_toast = Some("Updated".into());
    }
    out
}

pub(super) fn handle_assistant_cmd<'a>(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    parts: &mut impl Iterator<Item = &'a str>,
) -> Outgoing {
    match parts.next() {
        None => assistant_picker(config, db, chat),
        Some("auto" | "reset") => clear_assistant_pin(config, db, chat),
        Some(name) => set_assistant_pin(config, db, chat, name),
    }
}

/// Make a chat session row match the roster bot `cfg` was laid out for
/// (#673): its workspace, and, when the row belonged to another bot, no
/// session of that bot and the new bot's name. Called before a typed turn is
/// queued and again before any assistant turn runs (so watch and
/// suggestions turns, and turns queued before a config change, follow the
/// config too). A no-op for the default assistant on a row that never had a
/// bot, so with no roster nothing changes.
///
/// `Ok(false)` = not moved: a run of the old bot is still open (its CLI or
/// its post-processing would write that bot's session back when it ends).
/// The caller then leaves the row's workspace, bot and sessions as they are;
/// the prepare of the next turn, after that run, moves it. A claimed turn
/// has `status = running` but no open run yet, so its prepare does move it.
pub fn reconcile_bot(db: &Db, cfg: &Config, key: &str) -> Result<bool> {
    let stored = db.task_bot(key)?.unwrap_or_default();
    let bot = cfg.telegram.active_bot.as_str();
    if stored.is_empty() && bot.is_empty() {
        return Ok(true);
    }
    let Some(task) = db.get_task(key)? else {
        return Ok(true);
    };
    if stored != bot && db.open_run_for_task(key)?.is_some() {
        return Ok(false);
    }
    let want = ensure_assistant_repo(cfg)?.display().to_string();
    if task.repo.as_deref() != Some(want.as_str()) {
        db.set_task_repo(key, &want)?;
    }
    if stored != bot {
        tracing::info!(key, from = %stored, to = bot, "chat moved to another roster bot; starting a fresh session");
        db.clear_task_sessions(key)?;
        db.set_task_bot(key, bot)?;
    }
    Ok(true)
}

/// The workspace a submit into chat session `key` names: `fresh` (the bot's
/// own) when [`reconcile_bot`] moved the row, else the row's own, so a
/// message typed while the old bot's run is open does not move it early.
pub(super) fn submit_repo(db: &Db, key: &str, ready: bool, fresh: &Path) -> String {
    let own = (!ready)
        .then(|| db.get_task(key).ok().flatten().and_then(|t| t.repo))
        .flatten();
    own.unwrap_or_else(|| fresh.display().to_string())
}

pub fn ensure_assistant_repo(cfg: &Config) -> Result<PathBuf> {
    // #673: each roster bot has its own workspace (its persona README).
    let path = match cfg.bot(&cfg.telegram.active_bot) {
        Some(bot) => bot.workspace(&cfg.worktree_root),
        None => cfg.worktree_root.join("_src").join("assistant"),
    };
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
    let key = assistant_task_key(chat);
    // #673: the chat's roster bot (its persona, memory, provider, workspace);
    // the config as it is for a chat that matches no bot.
    let cfg = shared.config.snapshot().with_bot_for_key(&key);
    let ast = &cfg.telegram.assistant;
    if !ast.enabled && !(is_slack_transport() && cfg.telegram.agent.enabled) {
        return help_outgoing(shared, chat);
    }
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
    // #675: a roster bot over its daily budget takes no new turn.
    if let Some(why) = super::budget::refusal_for_key(shared, &key, super::budget::Gate::Turn) {
        return Outgoing {
            chat_id: chat,
            text: why,
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let repo = match ensure_assistant_repo(&cfg) {
        Ok(p) => p,
        Err(e) => return fail(chat, e),
    };
    let pin = provider_override
        .map(str::to_string)
        .or_else(|| chat_assistant_provider(&shared.db, chat))
        .or_else(|| crate::scheduler::assistant_provider_now(shared, &key))
        .unwrap_or_default();
    // #673: a session another bot started (the chat moved to another bot in
    // the config) is never resumed by this one.
    let bot = cfg.telegram.active_bot.as_str();
    let ready = match reconcile_bot(&shared.db, &cfg, &key) {
        Ok(ready) => ready,
        Err(e) => return fail(chat, e),
    };
    let existing_sid = if pin.is_empty() {
        None
    } else {
        shared.db.task_session(&key, &pin).ok().flatten()
    };
    let hint = provider_override
        .map(str::to_string)
        .or_else(|| chat_assistant_provider(&shared.db, chat));
    let source = if is_slack_transport() {
        "slack"
    } else {
        "telegram"
    };
    // #402 `/model`: the chat's model applies while the turn runs on the
    // chat's provider (soft; a one-off @provider clears it). Stored with
    // the task before it is queued.
    let soft_model = if provider_override.is_none() && cfg.telegram.model_commands {
        super::model_cmd::chat_model(&shared.db, chat)
    } else {
        None
    };
    match shared.submit_with(
        &key,
        text,
        source,
        Some(&submit_repo(&shared.db, &key, ready, &repo)),
        None,
        false,
        true,
        crate::app::SubmitOpts {
            clear_provider_hint: hint.is_none(),
            provider_hint: hint,
            soft_model: Some(soft_model.unwrap_or_default()),
            ..Default::default()
        },
    ) {
        Ok(outcome) => {
            // #400: who wrote, for `## Who you are talking to`.
            let speaker = match current_slack_user() {
                Some(u) => format!("slack:{u}"),
                None if is_slack_transport() => String::new(),
                None => format!("telegram:{chat}"),
            };
            crate::tgagent::record_speaker(&shared.db, &key, &speaker);
            // Moved later (after the open run) when not `ready`.
            if ready {
                shared.db.set_task_bot(&key, bot).or_log("db.set_task_bot");
            }
            if ready && !pin.is_empty() {
                shared
                    .db
                    .set_provider_session(&key, Some(&pin), existing_sid.as_deref())
                    .or_log("db.set_provider_session");
            }
            let name = agent_name_of(&cfg);
            Outgoing {
                chat_id: chat,
                text: match outcome {
                    SubmitOutcome::Accepted => interim_working_text(Some(&name)),
                    SubmitOutcome::Queued => INTERIM_QUEUED_TEXT.to_string(),
                },
                markup: None,
                edit_message_id: None,
                callback_toast: None,
                task_key: None,
                thread_id: None,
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
            | "/diff"
            | "/add"
            | "/code"
            | "/test"
            | "/pr"
            | "/assistant"
            | "/new"
            | "/steer"
            | "/usage"
            | "/dashboard"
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
            | "/diag"
            | "/drain"
            | "/undrain"
            | "/hosts"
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
    let thread = thread_from_assistant_key(key);
    let mut outs = with_thread(thread, || {
        assistant_reply_inner(shared, key, run_id, outcome)
    });
    for o in &mut outs {
        o.thread_id = o.thread_id.or(thread);
    }
    outs
}

/// Build the outgoing assistant reply for a Slack DM turn (prose + Confirm cards).
pub(crate) fn assistant_reply_for_slack(
    shared: &Shared,
    channel: &str,
    key: &str,
    run_id: i64,
    outcome: &str,
) -> Vec<Outgoing> {
    with_transport(
        Transport::Slack {
            channel: channel.to_string(),
            thread: crate::slack::thread_from_assistant_key(key),
            user: String::new(),
        },
        || assistant_reply_inner(shared, key, run_id, outcome),
    )
}

/// The incident's own fact lines (from the body atr wrote, not the task
/// output): `What: …` and `Likely cause …`, the first of each.
fn watch_facts(body: &str) -> String {
    let what = body.lines().find(|l| l.starts_with("What: "));
    let cause = body.lines().find(|l| l.starts_with("Likely cause"));
    [what, cause]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}

fn assistant_reply_inner(shared: &Shared, key: &str, run_id: i64, outcome: &str) -> Vec<Outgoing> {
    let Some(chat) = chat_from_assistant_key(key).or_else(|| {
        crate::slack::channel_from_assistant_key(key).map(|ch| crate::slack::slack_chat_id(&ch))
    }) else {
        return Vec::new();
    };
    // #402 watch: a turn that diagnosed one incident, and nothing else,
    // carries its buttons. In a turn that also holds a user message (or
    // more incidents), each incident gets its own plain card with buttons.
    let run_msgs = shared.db.messages_for_run(run_id).unwrap_or_default();
    let watch_msgs: Vec<_> = run_msgs
        .iter()
        .filter(|m| m.source == super::watch::WATCH_SOURCE)
        .cloned()
        .collect();
    let only_watch = watch_msgs.len() == 1 && run_msgs.len() == 1;
    let watch = only_watch.then(|| watch_msgs[0].clone());
    let watch_task = watch
        .as_ref()
        .and_then(|m| super::watch::incident_task(&m.body));
    let extra_cards: Vec<Outgoing> = if only_watch {
        Vec::new()
    } else {
        watch_msgs
            .iter()
            .filter_map(|m| {
                let task = super::watch::incident_task(&m.body)?;
                Some(Outgoing {
                    chat_id: chat,
                    text: sanitize(&format!("⚠️ {}", watch_facts(&m.body)), &[]),
                    markup: super::watch::incident_markup(&shared.db, &task, true),
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                })
            })
            .collect()
    };
    if outcome != "success" {
        if let (Some(m), Some(task)) = (&watch, &watch_task) {
            // The assistant could not answer: the facts and the buttons still go out.
            return vec![Outgoing {
                chat_id: chat,
                text: sanitize(&format!("⚠️ {}", watch_facts(&m.body)), &[]),
                markup: super::watch::incident_markup(&shared.db, task, true),
                edit_message_id: None,
                callback_toast: None,
                task_key: None,
                thread_id: None,
            }];
        }
        let text = super::turn::not_answered_text(outcome);
        let mut outs = vec![Outgoing {
            chat_id: chat,
            text: sanitize(&text, &[]),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        }];
        outs.extend(extra_cards);
        return outs;
    }
    let events = shared.db.events_for_run(run_id).unwrap_or_default();
    // #673: the bot this run ran as; its reply's memory and items commands
    // act on it.
    let ran_as = shared.db.run_bot(run_id).ok().flatten().unwrap_or_default();
    // Never the run's outcome word: that once put a bare "success" in the
    // chat (#400). The scheduler already turns a run with no answer text
    // into `empty_reply`, so this is only a guard.
    let raw = crate::handoff::last_assistant_text(&events)
        .unwrap_or_else(|| super::turn::not_answered_text(super::turn::EMPTY_REPLY_OUTCOME));
    let mut cmds = parse_atr_commands(&raw);
    // telegram agent: /remember and /label are driveable only while the agent is on.
    if shared.config.read().telegram.agent.enabled {
        for extra in crate::tgagent::extra_commands(&raw) {
            if !cmds.iter().any(|c| c == &extra) {
                cmds.push(extra);
            }
        }
    }
    // Items (#402): /items, /item and /needs_you are driveable only while
    // on, and run as the session's speaker (`items_cmds::handle_for_session`).
    let mut item_cmds = if shared.config.read().telegram.items.enabled {
        super::items_cmds::extra_commands(&raw)
    } else {
        Vec::new()
    };
    // Automations (#402): /remind, /automations, /automation, only while on.
    let mut automation_cmds = if shared.config.read().telegram.automations.enabled {
        super::automations_cmds::extra_commands(&raw)
    } else {
        Vec::new()
    };
    // Messages to other roster bots (#673), only with two or more bots.
    let mut mail_cmds = if shared.config.read().bot_messages_on() {
        super::bot_mail_cmds::extra_commands(&raw)
    } else {
        Vec::new()
    };
    // A turn that holds an incident reads untrusted task output: it drives
    // no command at all (`ATR:` lines and agent extras alike, after both are
    // merged), also when a user message shares the turn.
    // #402 suggestions: a suggestions pass is read-only; its reply drives
    // nothing either.
    let suggestion_turn = super::suggestions::only_suggestions(&run_msgs);
    if !watch_msgs.is_empty() || suggestion_turn {
        cmds.clear();
        item_cmds.clear();
        automation_cmds.clear();
        mail_cmds.clear();
    }
    // `/diag` requests run after delivery (`diag::after_turn`), never as chat commands.
    let diags = super::diag::requested(&cmds);
    cmds.retain(|c| !diags.contains(c));
    // #526: no tables, headings or nested lists in a chat: flatten them
    // once here, so Telegram, the hub and Slack all get the same lines.
    let mut visible = super::flatten_for_chat(&strip_atr_lines(&raw));
    if visible.is_empty() {
        visible = if !diags.is_empty() && cmds.is_empty() {
            let what: Vec<String> = diags
                .iter()
                .map(|d| match super::diag::parse(d) {
                    Ok(c) => c.display(),
                    Err(_) => d.clone(),
                })
                .collect();
            format!("Checking: {}…", what.join(", "))
        } else if !mail_cmds.is_empty()
            && cmds.is_empty()
            && item_cmds.is_empty()
            && automation_cmds.is_empty()
        {
            "Message to another assistant:".into()
        } else if cmds.is_empty() && item_cmds.is_empty() && automation_cmds.is_empty() {
            "(no assistant text)".into()
        } else if cmds.is_empty() && automation_cmds.is_empty() {
            "Items:".into()
        } else if cmds.is_empty() && item_cmds.is_empty() {
            "Reminders:".into()
        } else if cmds.is_empty() {
            "Done:".into()
        } else {
            "Proposed command — Confirm to apply.".into()
        };
    }
    let mut outs = vec![Outgoing {
        chat_id: chat,
        text: sanitize_full(&visible, &[]),
        markup: watch_task
            .as_deref()
            .and_then(|t| super::watch::incident_markup(&shared.db, t, true)),
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }];
    outs.extend(extra_cards);
    // #549: an assistant in the hub service: a task command or listing it
    // proposes goes to the workers, as when it is typed to the hub's bot.
    let hub = crate::hub_chat::routes_here(&shared.config, &shared.serve);
    for cmd in cmds {
        // #676: one spelling (`/drain@bot` → `/drain`) for the rule check
        // and every dispatch arm, so a card path never misses a command the
        // executor still runs.
        let cmd = super::commands::strip_bot_mention(&cmd);
        // The roster bot's escalation rule for this command, if any.
        let rule = {
            let cfg = shared.config.read();
            super::escalation::rule_for(&cfg, key, &ran_as, &cmd)
        }
        .map(|r| super::escalation::for_this_chat(shared, chat, r));
        if let Some(r) = rule
            .as_ref()
            .filter(|r| r.decision == crate::config::Decision::Deny)
        {
            outs.push(super::escalation::denied(chat, r, &cmd));
            continue;
        }
        let these = match &rule {
            // A command that would apply at once waits on a card of its own.
            Some(r) if super::escalation::applies_at_once(&cmd) => {
                vec![super::escalation::hold(chat, r, &cmd, &ran_as)]
            }
            _ => dispatch_proposed_in(shared, chat, &cmd, &ran_as, hub),
        };
        match &rule {
            Some(r) => outs.extend(super::escalation::apply(shared, chat, r, these)),
            None => outs.extend(these),
        }
    }
    for cmd in item_cmds {
        outs.push(super::items_cmds::handle_for_session(
            shared, chat, key, &cmd, &ran_as,
        ));
    }
    for cmd in automation_cmds {
        outs.push(super::automations_cmds::handle_for_session(
            shared, chat, key, &cmd, &ran_as,
        ));
    }
    outs.extend(super::bot_mail_cmds::handle_turn(
        shared, chat, key, run_id, &mail_cmds, &ran_as,
    ));
    outs
}

/// Run one command the assistant proposed, as today: routed to a worker on a
/// hub, an agent command, or the usual chat command (most ask first).
pub(super) fn dispatch_proposed(
    shared: &Shared,
    chat: i64,
    cmd: &str,
    ran_as: &str,
) -> Vec<Outgoing> {
    let hub = crate::hub_chat::routes_here(&shared.config, &shared.serve);
    dispatch_proposed_in(shared, chat, cmd, ran_as, hub)
}

fn dispatch_proposed_in(
    shared: &Shared,
    chat: i64,
    cmd: &str,
    ran_as: &str,
    hub: bool,
) -> Vec<Outgoing> {
    if let Some(routed) = hub
        .then(|| super::commands::route_to_worker(shared, chat, cmd, None))
        .flatten()
    {
        routed
    } else if let Some(pages) = crate::tgagent::try_pages_as(shared, chat, cmd, Some(ran_as)) {
        pages
    } else if cmd == "/add" || cmd.starts_with("/add ") {
        vec![propose_add(&shared.config, &shared.db, chat, cmd)]
    } else if let Some(card) = super::hub_cmds::propose_drain(chat, cmd) {
        // #549: a typed `/drain` applies at once; proposed, it asks first.
        vec![card]
    } else {
        vec![handle_command(shared, chat, cmd)]
    }
}

pub fn deliver_assistant_result(shared: &Shared, key: &str, run_id: i64, outcome: &str) {
    if let Some(channel) = crate::slack::channel_from_assistant_key(key) {
        crate::slack::deliver_assistant_result(shared, &channel, key, run_id, outcome);
        return;
    }
    with_thread(thread_from_assistant_key(key), || {
        deliver_assistant_result_inner(shared, key, run_id, outcome)
    });
}

/// Parts of one answer sent through the hub's bot at most; the rest is cut
/// with a note (a report carries no file).
const HUB_MAX_PARTS: usize = 6;
/// Markdown bytes of one part (its HTML stays under the hub's 3500 bytes).
const HUB_PART_BYTES: usize = 2800;

/// The note on the last part of an answer cut at [`HUB_MAX_PARTS`].
const HUB_CUT_NOTE: &str = "\n\n(cut: the answer was longer than a chat message can carry)";

/// The parts of answer `body` (Markdown) for the hub's bot, as Telegram
/// HTML: the last ends with `footer`, at most [`HUB_MAX_PARTS`]. Each part
/// is sized on its HTML (#541): with [`HTML_MARK`] it fits in one report
/// row ([`crate::hub_report::MAX_REPLY_BYTES`]), so it is never cut inside
/// a tag. Markup can make HTML much longer than its Markdown (escapes,
/// links), so a part whose HTML is too long is split again.
pub(crate) fn hub_html_parts(body: &str, footer: &str) -> Vec<String> {
    let room = crate::hub_report::MAX_REPLY_BYTES
        .saturating_sub(HTML_MARK.len() + footer.len() + 1 + HUB_CUT_NOTE.len());
    fn fit(md: &str, budget: usize, room: usize, out: &mut Vec<String>) {
        let html = markdown_to_telegram_html(md);
        // At 64 bytes of Markdown (the smallest split, long lines cut too)
        // the HTML always fits.
        if html.len() <= room || budget <= 64 {
            out.push(html);
            return;
        }
        let parts = crate::telegram_health::split_markdown(md, budget / 2);
        if parts.len() < 2 {
            out.push(html);
            return;
        }
        for p in parts {
            fit(&p, budget / 2, room, out);
        }
    }
    let mut out = Vec::new();
    for part in crate::telegram_health::split_markdown(body, HUB_PART_BYTES) {
        fit(&part, HUB_PART_BYTES, room, &mut out);
    }
    if out.len() > HUB_MAX_PARTS {
        out.truncate(HUB_MAX_PARTS);
        if let Some(last) = out.last_mut() {
            last.push_str(HUB_CUT_NOTE);
        }
    }
    match out.last_mut() {
        Some(last) => last.push_str(&format!("\n{footer}")),
        None => out.push(footer.to_string()),
    }
    out
}

/// The footer of an answer sent through the hub's bot (#447 part 3): the
/// provider, how long the run took, and the worker that ran it.
fn hub_footer_html(db: &Db, cfg: &Config, run_id: i64) -> String {
    let run = db.run_by_id(run_id).ok().flatten();
    let provider = run
        .as_ref()
        .map(|r| r.provider.clone())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "assistant".into());
    let secs = run.as_ref().and_then(|r| {
        let start = crate::rfc3339::parse(&r.started)?;
        let end = r
            .ended
            .as_deref()
            .and_then(crate::rfc3339::parse)
            .unwrap_or_else(Timestamp::now);
        Some(end.duration_since(start).as_secs().max(0))
    });
    let worker = cfg.hub_report.worker.trim();
    let mut s = html_escape(&provider);
    if let Some(n) = secs {
        s.push_str(&format!(" · {n}s"));
    }
    if !worker.is_empty() {
        s.push_str(&format!(" · on worker {}", html_escape(worker)));
    }
    format!("<i>{s}</i>")
}

/// #447 part 3: the chat's bot runs in the hub service, so this worker's
/// answer rides on its reports to the hub (Markdown as Telegram HTML, long
/// answers in parts, the buttons kept by the hub for this worker). False:
/// the hub does not send this worker's replies; send them the usual way.
fn deliver_through_hub(shared: &Shared, key: &str, run_id: i64, outcome: &str) -> bool {
    let Some(chat) = chat_from_assistant_key(key) else {
        return false;
    };
    let full = shared.config.snapshot();
    // A private-chat topic's session answers in that topic.
    let to = tg_target(chat, thread_from_assistant_key(key));
    if !crate::hub_report::hub_sends_replies(&full, &shared.db, &to) {
        return false;
    }
    // #540: every row of this answer is held before the report loop wakes.
    let batch = shared.fleet.hub_link.hold_batch(&format!("{key}:{run_id}"));
    let put = |k: &str, text: &str, markup: Option<&Value>| {
        if !crate::hub_report::leave_chat_to_hub(shared, &full, k, &to, text, markup) {
            send_one(&full.telegram, chat, text, markup.cloned());
        }
    };
    for (i, o) in assistant_reply(shared, key, run_id, outcome)
        .into_iter()
        .enumerate()
    {
        if i == 0 && outcome == "success" {
            // This host's own tokens are redacted before the text is held.
            let secrets = snapshot_secrets(&full);
            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            let body = sanitize_full(&o.text, &refs);
            let footer = hub_footer_html(&shared.db, &full, run_id);
            let parts = hub_html_parts(&body, &footer);
            let n = parts.len();
            for (j, html) in parts.into_iter().enumerate() {
                let last = j + 1 == n;
                let markup = if last { o.markup.as_ref() } else { None };
                put(key, &format!("{HTML_MARK}{html}"), markup);
            }
        } else {
            put(key, &o.text, o.markup.as_ref());
        }
    }
    // The answer is held: it goes now, before any `/diag` run below.
    drop(batch);
    crate::tgagent::on_assistant_turn(&shared.config, &shared.db, key, run_id, outcome);
    // `/diag` (#400): a line for the chat; a queued follow-up answers later.
    let (line, _queued) = run_diag_followup(shared, key, run_id, outcome);
    if let Some(line) = line {
        put("", &sanitize(&line, &[]), None);
    }
    true
}

fn deliver_assistant_result_inner(shared: &Shared, key: &str, run_id: i64, outcome: &str) {
    if deliver_through_hub(shared, key, run_id, outcome) {
        return;
    }
    let cfg = shared.config.read().telegram.clone();
    // The scheduler drops the in-flight entry before delivering, so the
    // run row names the provider (the footer said "assistant", #400).
    let provider = inflight_provider(&shared.run, key).or_else(|| {
        shared
            .db
            .run_by_id(run_id)
            .ok()
            .flatten()
            .map(|r| r.provider)
            .filter(|p| !p.is_empty())
    });
    // The footer times the "thinking" message, which stays up until the
    // answer is out (#543): the chat is never left with neither.
    let up =
        chat_from_assistant_key(key).and_then(|chat| super::client::interim_get(&shared.db, chat));
    let footer = up.as_ref().map(|(_, t, _)| {
        let secs = (Timestamp::now().as_second() - t).max(0) as u64;
        assistant_footer_html(provider.as_deref().unwrap_or("assistant"), secs)
    });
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
    if let Some(chat) = chat_from_assistant_key(key) {
        let now = super::client::interim_get(&shared.db, chat).map(|(id, _, _)| id);
        match up.map(|(id, _, _)| id) {
            // A message that came while the answer went out put up its own
            // "thinking" message: only the one this answer ends goes.
            Some(id) if now != Some(id) => {
                if let Some(token) = token_for_chat(&cfg, chat) {
                    super::client::delete_message(&cfg, &token, chat, id);
                }
            }
            // None was up for this answer: one up now is the next turn's.
            None if now.is_some() => {}
            _ => {
                finish_interim(
                    &shared.db,
                    &cfg,
                    chat,
                    provider.as_deref(),
                    outcome == "success",
                );
            }
        }
    }
    // telegram agent: turn log + terminal task lines (no-op when the agent is off).
    crate::tgagent::on_assistant_turn(&shared.config, &shared.db, key, run_id, outcome);
    if let Some(chat) = chat_from_assistant_key(key) {
        let (line, queued) = run_diag_followup(shared, key, run_id, outcome);
        if let Some(line) = line {
            send_one(&cfg, chat, &sanitize(&line, &[]), None);
        }
        if queued {
            // Same "thinking" bubble as a typed message; the follow-up turn
            // removes it when it answers.
            send_outgoing(
                &shared.config,
                &shared.db,
                &cfg,
                Outgoing {
                    chat_id: chat,
                    text: interim_working_text(Some(&agent_name_for_key(
                        &shared.config,
                        &assistant_task_key(chat),
                    ))),
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: thread_from_assistant_key(key),
                },
            );
        }
    }
}

/// After an answered turn: run its `ATR: /diag …` requests (#400). Returns a
/// line for the chat (refused, or the round limit) and whether a follow-up
/// turn with the output was queued.
pub fn run_diag_followup(
    shared: &Shared,
    key: &str,
    run_id: i64,
    outcome: &str,
) -> (Option<String>, bool) {
    if outcome != "success"
        || super::watch::run_has_watch(&shared.db, run_id)
        || super::suggestions::run_only_suggestions(&shared.db, run_id)
    {
        return (None, false);
    }
    let events = shared.db.events_for_run(run_id).unwrap_or_default();
    let Some(answer) = crate::handoff::last_assistant_text(&events) else {
        return (None, false);
    };
    match super::diag::after_turn(shared, key, run_id, &answer) {
        super::diag::Followup::None => (None, false),
        super::diag::Followup::Queued(_) => (None, true),
        super::diag::Followup::Limit => (
            Some(format!(
                "Stopped after {} rounds of checks for this question. Ask again to look further.",
                super::diag::MAX_DIAG_ROUNDS
            )),
            false,
        ),
        super::diag::Followup::Refused(why) => {
            (Some(format!("Not run: {}", why.join("; "))), false)
        }
    }
}

/// The turn was queued again (next provider, fresh session, or a wait for a
/// provider): one short line, and the "thinking" message stays up (#400).
pub fn assistant_retrying(shared: &Shared, key: &str, provider: &str, outcome: &str) {
    let text = super::turn::retrying_text(provider, outcome);
    if let Some(channel) = crate::slack::channel_from_assistant_key(key) {
        tracing::info!(task = %key, %channel, "{text}");
        let cfg = shared.config.snapshot();
        let spec = crate::slack::output_spec(
            &channel,
            crate::slack::thread_from_assistant_key(key).as_deref(),
        );
        // #447 part 3: through the hub's bot when it sends this worker's chat.
        if !crate::hub_report::leave_chat_to_hub(
            shared,
            &cfg,
            "",
            &format!("sl:{spec}"),
            &text,
            None,
        ) {
            crate::slack::deliver_task_reply(&cfg, &spec, &text);
        }
        return;
    }
    let Some(chat) = chat_from_assistant_key(key) else {
        return;
    };
    let full = shared.config.snapshot();
    let line = sanitize(&text, &[]);
    let to = tg_target(chat, thread_from_assistant_key(key));
    if crate::hub_report::leave_chat_to_hub(shared, &full, "", &to, &line, None) {
        return;
    }
    with_thread(thread_from_assistant_key(key), || {
        send_one(&full.telegram, chat, &line, None);
    });
}

/// How long a doctor report is used as is in the chat's snapshot (#540).
const DOCTOR_FRESH: Duration = Duration::from_secs(5 * 60);
/// How long a turn waits for the first doctor report when there is none.
const DOCTOR_FIRST_WAIT: Duration = Duration::from_secs(2);

/// The last doctor report for one config, and when it was made.
struct DoctorReport {
    at: Instant,
    checked: Timestamp,
    text: String,
}

/// Doctor reports by config path (one process can run several in tests).
fn doctor_reports() -> &'static Mutex<HashMap<PathBuf, DoctorReport>> {
    static R: OnceLock<Mutex<HashMap<PathBuf, DoctorReport>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Configs with a doctor run under way for the snapshot.
fn doctor_running() -> &'static Mutex<std::collections::HashSet<PathBuf>> {
    static R: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Keep a doctor report for the chat's snapshot. Self-heal's periodic
/// check feeds it too, so a chat after a quiet hour rarely waits.
pub fn note_doctor_report(config_path: &Path, text: String) {
    crate::util::lock_or_recover(doctor_reports()).insert(
        config_path.to_path_buf(),
        DoctorReport {
            at: Instant::now(),
            checked: Timestamp::now(),
            text,
        },
    );
}

/// Tests: a doctor run for this config takes this much longer, as a real one
/// that reads GitHub and the workers does.
#[cfg(test)]
pub(crate) fn set_doctor_test_delay(config_path: &Path, delay: Duration) {
    doctor_test_delays()
        .lock()
        .unwrap()
        .insert(config_path.to_path_buf(), delay);
}

#[cfg(test)]
fn doctor_test_delays() -> &'static Mutex<HashMap<PathBuf, Duration>> {
    static D: OnceLock<Mutex<HashMap<PathBuf, Duration>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The delay the last background doctor run of each config waited first.
#[cfg(test)]
fn doctor_delays_asked() -> &'static Mutex<HashMap<PathBuf, Duration>> {
    static D: OnceLock<Mutex<HashMap<PathBuf, Duration>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The delay the last background doctor run for `config_path` waited.
#[cfg(test)]
pub(crate) fn doctor_delay_asked(config_path: &Path) -> Option<Duration> {
    doctor_delays_asked()
        .lock()
        .unwrap()
        .get(config_path)
        .copied()
}

/// Make the cached doctor report of `config_path` `secs` older.
#[cfg(test)]
pub(crate) fn age_doctor_report(config_path: &Path, secs: u64) {
    if let Some(r) = crate::util::lock_or_recover(doctor_reports()).get_mut(config_path) {
        r.at = r.at.checked_sub(Duration::from_secs(secs)).unwrap_or(r.at);
    }
}

#[cfg(test)]
fn doctor_test_delay(config_path: &Path) -> Option<Duration> {
    doctor_test_delays()
        .lock()
        .unwrap()
        .get(config_path)
        .copied()
}

/// Takes a config off [`doctor_running`] when its run ends, also when the
/// task is dropped with its runtime.
struct RunningGuard(PathBuf);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        crate::util::lock_or_recover(doctor_running()).remove(&self.0);
    }
}

/// How long a background doctor run for a stale report waits first, so it
/// does not start beside the turn's own CLI (#543).
const DOCTOR_STALE_DELAY: Duration = Duration::from_secs(5);

/// Start a doctor run in the background (after `delay`) unless one is
/// under way. The handle when this call started it.
fn refresh_doctor(
    config: &ConfigHandle,
    serve: &ServeState,
    delay: Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    let path = config.path.clone();
    if !crate::util::lock_or_recover(doctor_running()).insert(path.clone()) {
        return None;
    }
    let guard = RunningGuard(path.clone());
    #[cfg(test)]
    doctor_delays_asked()
        .lock()
        .unwrap()
        .insert(path.clone(), delay);
    let cfg = config.snapshot();
    let listen = crate::doctor::ListenCheck::held_if(serve.http_bound.load(Ordering::Relaxed));
    Some(tokio::spawn(async move {
        let _guard = guard;
        tokio::time::sleep(delay).await;
        let started = Instant::now();
        #[cfg(test)]
        if let Some(d) = doctor_test_delay(&path) {
            tokio::time::sleep(d).await;
        }
        let text = crate::doctor::run_with_listen(&cfg, &path, true, None, listen)
            .await
            .format();
        tracing::info!(
            ms = started.elapsed().as_millis() as u64,
            "assistant snapshot: doctor report refreshed"
        );
        note_doctor_report(&path, text);
    }))
}

/// The doctor part of the chat's snapshot: a note on its age (often empty),
/// the report, and where it came from (`cached`, `stale`, `fresh`,
/// `pending`) for the turn's timing line.
///
/// The full doctor reads GitHub, lists labels per repo, pings Tincan and
/// reads every worker: tens of seconds that every chat turn used to wait
/// before its CLI started (#540). A turn now takes the last report; one
/// older than [`DOCTOR_FRESH`] is used with its age while a new one runs in
/// the background. With no report at all the turn waits at most
/// [`DOCTOR_FIRST_WAIT`].
async fn snapshot_doctor(
    config: &ConfigHandle,
    serve: &ServeState,
) -> (String, String, &'static str) {
    let path = config.path.clone();
    let cached = || {
        crate::util::lock_or_recover(doctor_reports())
            .get(&path)
            .map(|r| (r.at.elapsed(), r.checked, r.text.clone()))
    };
    match cached() {
        Some((age, _, text)) if age < DOCTOR_FRESH => (String::new(), text, "cached"),
        Some((age, checked, text)) => {
            refresh_doctor(config, serve, DOCTOR_STALE_DELAY);
            (
                format!(
                    "(checked {} ago, at {}; a new check is running. Propose `ATR: /diag doctor` when the answer depends on it.)\n",
                    crate::cache_miss::format_duration_short(age),
                    checked.strftime("%H:%M UTC")
                ),
                text,
                "stale",
            )
        }
        None => {
            if let Some(h) = refresh_doctor(config, serve, Duration::ZERO) {
                let _ = tokio::time::timeout(DOCTOR_FIRST_WAIT, h).await;
            }
            match cached() {
                Some((_, _, text)) => (String::new(), text, "fresh"),
                None => (
                    "not checked yet: doctor is running in the background. Propose `ATR: /diag doctor` when the answer depends on it.\n".to_string(),
                    String::new(),
                    "pending",
                ),
            }
        }
    }
}

pub async fn assistant_snapshot(shared: &Shared) -> String {
    assistant_snapshot_timed(shared, None).await.0
}

/// `meta` key: hash of the doctor and config parts last sent to chat `key`
/// in a turn its CLI took.
fn snapshot_hash_key(key: &str) -> String {
    format!("assistant.snapshot_hash.{key}")
}

/// `meta` key: that hash for the turn being prepared, until its CLI takes
/// the prompt ([`commit_snapshot_hash`]).
fn snapshot_pending_key(key: &str) -> String {
    format!("assistant.snapshot_hash_pending.{key}")
}

/// #540: the CLI of chat `key` took this turn's prompt and returned
/// `session`: the doctor and config it was sent count as sent to that
/// session (#543: not to the chat, which can have one per provider). A turn
/// whose CLI did not start leaves the last hash, so the next one gets them
/// all.
pub fn commit_snapshot_hash(db: &Db, key: &str, session: &str) {
    let pending = snapshot_pending_key(key);
    if let Some(hash) = db.meta_get(&pending).ok().flatten() {
        db.meta_set(&snapshot_hash_key(key), &format!("{session}|{hash}"))
            .or_log("db.meta_set");
        db.meta_delete(&pending).or_log("db.meta_delete");
    }
}

/// [`assistant_snapshot`], and where its doctor part came from. `turn`:
/// the chat's task key, and the CLI session the turn resumes (`None`: a
/// fresh one). A resumed session whose doctor report and config are what
/// that session was last sent gets one line for them instead of the whole
/// text again (#540); a fresh or other session always gets all of it.
pub async fn assistant_snapshot_timed(
    shared: &Shared,
    turn: Option<(&str, Option<&str>)>,
) -> (String, &'static str) {
    let cfg = shared.config.snapshot();
    let status = format_status(shared, &[]);
    let (note, doctor, doctor_source) = snapshot_doctor(&shared.config, &shared.serve).await;
    let config = redacted_config_view(&cfg, &shared.config.path);
    let hash = crate::util::sha256_hex(format!("{doctor}\n{config}").as_bytes());
    let same = turn.is_some_and(|(key, resumed)| {
        let last = shared.db.meta_get(&snapshot_hash_key(key)).ok().flatten();
        shared
            .db
            .meta_set(&snapshot_pending_key(key), &hash)
            .or_log("db.meta_set");
        resumed.is_some_and(|sid| {
            !doctor.is_empty() && last.as_deref() == Some(format!("{sid}|{hash}").as_str())
        })
    });
    let mut out = String::new();
    out.push_str("## atr snapshot (read-only, secrets redacted)\n\n### status\n");
    out.push_str(&status);
    if same {
        out.push_str(
            "\n### doctor and config\nUnchanged since the last snapshot in this conversation.\n",
        );
    } else {
        out.push_str("\n### doctor\n");
        out.push_str(&note);
        out.push_str(&doctor);
        out.push_str("\n### config\n");
        out.push_str(&config);
    }
    let secrets = snapshot_secrets(&cfg);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    (sanitize(&out, &refs), doctor_source)
}

pub(super) fn snapshot_secrets(cfg: &Config) -> Vec<String> {
    let mut s = Vec::new();
    if let Some(t) = bot_token(&cfg.telegram) {
        s.push(t);
    }
    // #673: each roster bot's own Telegram token.
    s.extend(cfg.telegram.bots.iter().filter_map(|b| b.own_token()));
    if let Some(t) = crate::slack::bot_token(&cfg.slack) {
        s.push(t);
    }
    if let Some(t) = crate::slack::app_token(&cfg.slack) {
        s.push(t);
    }
    for name in [
        cfg.telegram.bot_token_env.as_str(),
        cfg.slack.bot_token_env.as_str(),
        cfg.slack.app_token_env.as_str(),
        "ATR_TELEGRAM_TOKEN",
        "ATR_SLACK_BOT_TOKEN",
        "ATR_SLACK_APP_TOKEN",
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
        "telegram.enabled = {}\nslack.enabled = {}\ntelegram.assistant.enabled = {}\ntelegram.assistant.provider = {}\ntelegram.assistant.timeout = {:?}\n",
        cfg.telegram.enabled,
        cfg.slack.enabled,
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

use super::confirm::insert_pending_with_prompt;
use super::*;
use crate::app::{ConfigHandle, RunState, ServeState};
use crate::db::Db;
use crate::util::ResultLogExt;

/// Handle one Telegram update. Public for tests.
pub fn handle_update(shared: &Shared, update: &Value) -> Result<Vec<Outgoing>> {
    let thread = update_thread_id(update);
    let mut outs = with_thread(thread, || handle_update_inner(shared, update))?;
    for o in &mut outs {
        o.thread_id = o.thread_id.or(thread);
    }
    Ok(outs)
}

/// Private-chat forum topic of an update (`message_thread_id`), if any. Only
/// called after `update_allowed`, which keeps groups and channels out.
pub(super) fn update_thread_id(update: &Value) -> Option<i64> {
    update
        .pointer("/callback_query/message/message_thread_id")
        .or_else(|| update.pointer("/message/message_thread_id"))
        .and_then(|v| v.as_i64())
        .filter(|t| *t > 0)
}

/// With `[slack] word_commands`, a command word in a DM or mention runs that
/// command, like the slash form: "dashboard" is `/dashboard`. Only `drain`
/// and `undrain` take arguments this way ("drain macbook --cancel"); any
/// other word followed by more text stays chat. The command word matches in
/// any case ("Drain" is `/drain`); arguments keep theirs.
///
/// With `[telegram.items]` on, the items words work too: `items`, `items
/// all`, and `item`, `done` or `needs-you` followed by an item number
/// (`done 3`, `item #3 note …`). "done" alone, or followed by anything that
/// is not a number, stays chat; with items off the items words are chat as
/// before.
///
/// With `[telegram.automations]` on: `remind` followed by a time
/// (`remind me at 17:00 to …`, `remind in 30m …`), `automations`,
/// `automations all` and `automation <n> [cancel]`.
pub(super) fn slack_word_command(
    words_on: bool,
    items_on: bool,
    automations_on: bool,
    text: &str,
) -> Option<String> {
    if !words_on || text.starts_with('/') {
        return None;
    }
    let (first, rest) = match text.find(char::is_whitespace) {
        Some(i) => (&text[..i], &text[i..]),
        None => (text, ""),
    };
    let cmd = super::command_table::lookup(first)?;
    if cmd.group == super::command_table::Group::Automations {
        if !automations_on {
            return None;
        }
        let words: Vec<&str> = rest.split_whitespace().collect();
        let ok = match cmd.name {
            "remind" => crate::automations::looks_like_when(rest),
            "every" => crate::automations::looks_like_schedule(rest),
            // `when task <key>` (a key has a dash) or `when pr <ref>` (a
            // `#N` or a GitHub URL); "when task runner restarts" stays chat.
            "when" => match words.as_slice() {
                [kind, key, ..] if kind.eq_ignore_ascii_case("task") => {
                    key.contains('-')
                        && key
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                }
                [kind, r, ..] if kind.eq_ignore_ascii_case("pr") => {
                    r.contains('#') || r.starts_with("https://github.com/")
                }
                _ => false,
            },
            "automations" => matches!(words.as_slice(), [] | ["all"]),
            _ => matches!(words.as_slice(), [n] | [n, "cancel"]
                if n.trim_start_matches('#').parse::<u64>().is_ok()),
        };
        return ok.then(|| format!("/{}{}", cmd.name, rest));
    }
    if cmd.group == super::command_table::Group::Items {
        if !items_on {
            return None;
        }
        let arg = rest.split_whitespace().next();
        let ok = match cmd.name {
            "items" => matches!(arg, None | Some("all")) && rest.split_whitespace().count() <= 1,
            _ => arg.is_some_and(|a| {
                a.trim_start_matches('#').parse::<u64>().is_ok()
                    || (cmd.name == "item" && a == "new")
            }),
        };
        return ok.then(|| format!("/{}{}", cmd.name, rest));
    }
    if !rest.trim().is_empty() && !matches!(cmd.name, "drain" | "undrain") {
        return None;
    }
    Some(format!("/{}{}", first.to_ascii_lowercase(), rest))
}

/// Telegram: a message that is exactly `drain <worker>`, `drain <worker>
/// --cancel` or `undrain <worker>` (command word in any case) is that slash
/// command, so the assistant does not answer it with a guess. Only when this
/// process runs the hub or reports to one. Slack has `[slack] word_commands`.
pub(super) fn plain_drain(config: &ConfigHandle, serve: &ServeState, text: &str) -> Option<String> {
    if is_slack_transport() {
        return None;
    }
    let cmd = plain_drain_text(text)?;
    (crate::hub_command::hub_here(config, serve)
        || crate::hub_command::forward_target(config, serve).is_some())
    .then_some(cmd)
}

pub(super) fn plain_drain_text(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let (cmd, name, rest) = match words.as_slice() {
        [c, n] => (*c, *n, ""),
        [c, n, "--cancel"] => (*c, *n, " --cancel"),
        _ => return None,
    };
    let cmd = cmd.to_ascii_lowercase();
    let ok = match cmd.as_str() {
        "drain" => true,
        "undrain" => rest.is_empty(),
        _ => false,
    };
    (ok && crate::config::valid_repo_name(name)).then(|| format!("/{cmd} {name}{rest}"))
}

/// Handle one Slack DM message through the shared Telegram/agent core.
pub(crate) fn handle_slack_message(
    shared: &Shared,
    channel: &str,
    thread: Option<&str>,
    user: &str,
    text: &str,
) -> Result<Vec<Outgoing>> {
    let chat = crate::slack::slack_chat_id(channel);
    let text = text.trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    // A command word in a DM or mention ("dashboard", "drain macbook") runs
    // that command, like `/dashboard` (one command table).
    let (words_on, items_on, automations_on) = {
        let cfg = shared.config.read();
        (
            cfg.slack.word_commands,
            cfg.telegram.items.enabled,
            cfg.telegram.automations.enabled,
        )
    };
    let word_cmd = slack_word_command(words_on, items_on, automations_on, text);
    let text = word_cmd.as_deref().unwrap_or(text);
    Ok(with_transport(
        Transport::Slack {
            channel: channel.to_string(),
            thread: thread.map(str::to_string),
            user: user.to_string(),
        },
        || dispatch_message(shared, chat, text, None),
    ))
}

/// Handle one Slack Block Kit button click through the shared Confirm/callback core.
#[cfg(test)]
pub(crate) fn handle_slack_callback(
    shared: &Shared,
    channel: &str,
    thread: Option<&str>,
    user: &str,
    data: &str,
    has_message: bool,
) -> Result<Vec<Outgoing>> {
    handle_slack_callback_with_text(shared, channel, thread, user, data, has_message, None)
}

pub(crate) fn handle_slack_callback_with_text(
    shared: &Shared,
    channel: &str,
    thread: Option<&str>,
    user: &str,
    data: &str,
    has_message: bool,
    original_text: Option<&str>,
) -> Result<Vec<Outgoing>> {
    let chat = crate::slack::slack_chat_id(channel);
    Ok(with_transport(
        Transport::Slack {
            channel: channel.to_string(),
            thread: thread.map(str::to_string),
            user: user.to_string(),
        },
        || dispatch_callback(shared, chat, data, has_message.then_some(1), original_text),
    ))
}

fn dispatch_callback(
    shared: &Shared,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
    original_text: Option<&str>,
) -> Vec<Outgoing> {
    // #447: a button a worker made, sent by the hub's bot: back to that worker.
    if data.starts_with(crate::hub_chat::CB_PREFIX)
        && crate::hub_chat::routes_here(&shared.config, &shared.serve)
    {
        // The hub's owner list holds for the worker's buttons too: a guest's
        // press of one that changes something is not sent.
        let changes = crate::hub_chat::kept_callback(&shared.db, data).is_some_and(|(_, d)| {
            ["y:", "n:", "as:", "ix:", "cx:"]
                .iter()
                .any(|p| d.starts_with(p))
        });
        let cfg = shared.config.snapshot();
        if let Some(why) = owner_refusal(&cfg, chat).filter(|_| changes) {
            return vec![Outgoing {
                callback_toast: Some(super::OWNER_ONLY_TOAST.into()),
                ..plain_outgoing(chat, &why)
            }];
        }
        return crate::hub_chat::forward_callback(
            &shared.config,
            &shared.db,
            chat,
            data,
            message_id,
            original_text,
        );
    }
    if ["st:", "ts:", "ti:", "us:", "ho:", "hp:"]
        .iter()
        .any(|p| data.starts_with(p))
    {
        return nav_outgoing(shared, chat, data, message_id);
    }
    vec![handle_callback_with_text(
        shared,
        chat,
        data,
        message_id,
        original_text,
    )]
}

fn dispatch_message(
    shared: &Shared,
    chat: i64,
    text: &str,
    reply_to_message_id: Option<i64>,
) -> Vec<Outgoing> {
    let cfg = shared.config.read().telegram.clone();
    let assistant_on = cfg.assistant.enabled || (is_slack_transport() && cfg.agent.enabled);
    // #447: a bot in the hub service hands task commands, and replies to a
    // worker's task message, to the worker that runs them.
    let mut turn_here = false;
    if crate::hub_chat::routes_here(&shared.config, &shared.serve) {
        if let Some(outs) = route_to_worker(shared, chat, text, reply_to_message_id) {
            return outs;
        }
        // #447 part 3: chat with the assistant and its commands go to the
        // worker that runs the assistant, unless the hub runs it (#549).
        if goes_to_assistant(&shared.config, &shared.serve, text) {
            if !crate::hub_chat::assistant::answers_here(&shared.config, &shared.serve, text) {
                return crate::hub_chat::assistant::route(shared, chat, text);
            }
            turn_here = true;
        }
    }
    if !turn_here
        && !shared.role().runs_tasks()
        && needs_task_runner(
            text,
            plain_drain(&shared.config, &shared.serve, text).is_some(),
        )
    {
        return vec![plain_outgoing(chat, HUB_RUNS_NO_TASKS)];
    }
    if let Some(mid) = reply_to_message_id {
        if !text.starts_with('/') {
            if let Some(key) = lookup_task_message(&shared.db, chat, mid) {
                return vec![queue_task_followup(shared, chat, &key, text)];
            }
        }
    }
    if text.starts_with('/') {
        // telegram agent: extra typed commands exist only while the agent is on.
        if let Some(pages) = crate::tgagent::try_pages(shared, chat, text) {
            return pages;
        }
        let cmd = strip_bot_mention(text);
        if cmd == "/status" || cmd.starts_with("/status ") {
            status_messages(shared, chat, &cmd)
        } else {
            vec![handle_command(shared, chat, text)]
        }
    } else if let Some(cmd) = plain_drain(&shared.config, &shared.serve, text) {
        vec![handle_command(shared, chat, &cmd)]
    } else {
        vec![chat_message(shared, chat, text, assistant_on)]
    }
}

/// Plain text for the assistant: one `@provider` turn, or a turn on the
/// chat's own provider; the "off" tip when the assistant is off.
fn chat_message(shared: &Shared, chat: i64, text: &str, assistant_on: bool) -> Outgoing {
    if let Some((name, rest)) = parse_at_provider(text) {
        if shared.config.read().provider(name).is_some() {
            return handle_at_provider(shared, chat, name, rest);
        }
    }
    if assistant_on {
        handle_assistant(shared, chat, text, None)
    } else {
        assistant_off_outgoing(chat)
    }
}

/// Hub side (#447 part 3): `text` is for the assistant: plain text that is
/// not a `drain <worker>` command (chat, `@provider …`), or one of the
/// assistant's commands ([`crate::hub_chat::assistant_word`]).
pub(super) fn goes_to_assistant(config: &ConfigHandle, serve: &ServeState, text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    if text.starts_with('/') {
        let cmd = strip_bot_mention(text);
        return crate::hub_chat::assistant_word(cmd.split_whitespace().next().unwrap_or(""));
    }
    plain_drain(config, serve, text).is_none()
}

/// Hub side (#447): a task command or a reply to a worker's task message,
/// handed to that worker. `None`: this process answers it itself.
pub(super) fn route_to_worker(
    shared: &Shared,
    chat: i64,
    text: &str,
    reply_to_message_id: Option<i64>,
) -> Option<Vec<Outgoing>> {
    // The hub's owner list ([[telegram.agent.owner]]) is checked here: the
    // worker may not have one.
    let refusal = || owner_refusal(&shared.config.snapshot(), chat);
    if let Some(mid) = reply_to_message_id {
        if !text.starts_with('/') {
            if let Some((worker, key)) = remote_task_message(&shared.db, chat, mid) {
                if let Some(why) = refusal() {
                    return Some(vec![plain_outgoing(
                        chat,
                        &why.replace("start tasks", "steer tasks"),
                    )]);
                }
                return Some(crate::hub_chat::forward_reply(
                    &shared.config,
                    &shared.db,
                    chat,
                    &worker,
                    &key,
                    text,
                ));
            }
        }
    }
    if text.starts_with('/') {
        let cmd = strip_bot_mention(text);
        let word = cmd.split_whitespace().next().unwrap_or("");
        let changes = !matches!(word, "/task" | "/diff");
        if crate::hub_chat::route_of(word).is_some() && changes {
            if let Some(why) = refusal() {
                return Some(vec![plain_outgoing(chat, &why)]);
            }
        }
        // `/test <repo> #N` for a repo the hub knows: the hub puts the proof
        // intake label on itself (a Confirm card here), nothing goes to a
        // worker.
        if word == "/test" {
            let rest = cmd
                .split_once(char::is_whitespace)
                .map_or("", |(_, r)| r.trim());
            if let Some(line) = crate::hub_chat::test_on_hub(&shared.config, rest) {
                return Some(vec![handle_command(shared, chat, &format!("/test {line}"))]);
            }
        }
        // #494: the listings go to every worker, a provider switch to one.
        let rest = cmd
            .split_once(char::is_whitespace)
            .map_or("", |(_, r)| r.trim());
        if crate::hub_chat::fanout::reach_of(word, rest)
            == Some(crate::hub_chat::fanout::Reach::One)
        {
            if let Some(why) = refusal() {
                return Some(vec![plain_outgoing(
                    chat,
                    &why.replace("start tasks", "change a worker's providers"),
                )]);
            }
        }
        if let Some(outs) = crate::hub_chat::fanout::route(shared, chat, word, rest, &cmd, || {
            handle_command(shared, chat, &cmd)
        }) {
            return Some(outs);
        }
        return crate::hub_chat::route_command(shared, chat, &cmd);
    }
    None
}

/// The worker and task key of a message the hub's bot sent for a worker's
/// task (bound as `<worker>/<key>`).
pub(super) fn remote_task_message(db: &Db, chat: i64, message_id: i64) -> Option<(String, String)> {
    if message_id <= 0 {
        return None;
    }
    let raw = db
        .meta_get(&task_msg_meta(chat, message_id))
        .ok()
        .flatten()?;
    let (w, k) = raw.trim().split_once('/')?;
    (!w.is_empty() && !k.is_empty()).then(|| (w.to_string(), k.to_string()))
}

/// Worker side (#447): run a command the hub's bot handed over, as this
/// worker's own bot would, and return what that bot would have sent.
pub(crate) fn run_forwarded(
    shared: &Shared,
    req: &crate::hub_chat::Request,
) -> std::result::Result<(Vec<Outgoing>, Vec<crate::hub_chat::Doc>), (u16, String)> {
    use crate::hub_chat::Kind;
    let transport = match &req.slack {
        Some(s) => {
            // The hub checked its own allow-list; one set here holds too.
            let allowed = shared.config.read().slack.allowed_user_ids.clone();
            if !allowed.is_empty() && !allowed.iter().any(|u| u == &s.user) {
                return Err((
                    403,
                    "that Slack user is not in [slack] allowed_user_ids on this worker".into(),
                ));
            }
            Transport::Slack {
                channel: s.channel.clone(),
                thread: s.thread.clone(),
                user: s.user.clone(),
            }
        }
        None => {
            let cfg = shared.config.read().telegram.clone();
            if !served_chats(&cfg).contains(&req.chat) {
                return Err((
                    403,
                    format!(
                        "chat {} is not in [telegram] allowed_chat_ids on this worker (it needs them to answer that chat)",
                        req.chat
                    ),
                ));
            }
            Transport::Telegram
        }
    };
    // A file (a long diff or log) goes back to the hub, never out with a
    // token this worker may not have. A Telegram topic keeps its own
    // assistant session (#447 part 3).
    let thread = req.thread.filter(|t| *t > 0 && req.slack.is_none());
    Ok(super::task_card::capturing_docs(|| {
        with_thread(thread, || {
            with_transport(transport, || match req.kind {
                Kind::Message => vec![handle_command(
                    shared,
                    req.chat,
                    &strip_bot_mention(&req.text),
                )],
                Kind::Callback => dispatch_callback(
                    shared,
                    req.chat,
                    &req.text,
                    req.message_id,
                    req.message_text.as_deref(),
                ),
                Kind::Reply => vec![queue_task_followup(shared, req.chat, &req.key, &req.text)],
                // #525: `hub_chat::receive` answers a move itself.
                Kind::Move => Vec::new(),
                // #447 part 3: chat with the assistant, as this worker's bot
                // would take it. Its answer rides on this worker's reports.
                Kind::Chat => {
                    // Only the assistant's paths: a slash command the route
                    // checked, else a turn (never a plain `drain <worker>`).
                    let text = req.text.trim();
                    let mut outs = if text.starts_with('/') {
                        dispatch_message(shared, req.chat, text, None)
                    } else {
                        let cfg = shared.config.read().telegram.clone();
                        let on =
                            cfg.assistant.enabled || (is_slack_transport() && cfg.agent.enabled);
                        vec![chat_message(shared, req.chat, text, on)]
                    };
                    if req.slack.is_none() {
                        // The "thinking" message's Cancel acts on this worker's
                        // turn: the hub keeps the button for it.
                        for o in &mut outs {
                            if o.text.starts_with(super::INTERIM_PREFIX)
                                && o.markup.is_none()
                                && o.edit_message_id.is_none()
                            {
                                o.markup = Some(super::cancel_markup(&super::assistant_task_key(
                                    req.chat,
                                )));
                            }
                        }
                    }
                    outs
                }
            })
        })
    }))
}

/// What a bot in the hub service (role `hub`, #447) answers to a message
/// that needs a task runner and is not handed to a worker: that process runs
/// no tasks, so a queued task or a chat turn would wait there for ever.
pub(super) const HUB_RUNS_NO_TASKS: &str =
    "This bot runs in the hub service, which runs no tasks. \
Hub commands work here: /hosts, /drain, /undrain, /hub cycles, /hub reset, /dashboard. \
Task commands (/add, /code, /test, /task, /retry, /cancel, /approve, …), replies to task messages, \
/watch, /new and chat with the assistant go to a worker once [hub] enabled is on here.";

/// The answer to `/workers`, which was removed: `/hosts` shows the workers.
pub(super) const WORKERS_GONE: &str = "/workers was removed: use /hosts for the workers.";

/// True when `text` needs this process to run tasks: a Work command, a Chat
/// command other than /help, /watch, a reply or `@provider` message, or chat with
/// the assistant. Hub commands, watch commands and the agent's own commands
/// do not; nor does plain text that runs a command (`plain_cmd`: a
/// `drain <worker>` that [`plain_drain`] takes).
pub(super) fn needs_task_runner(text: &str, plain_cmd: bool) -> bool {
    let text = text.trim();
    if text.starts_with('/') {
        let cmd = strip_bot_mention(text);
        let mut words = cmd.split_whitespace();
        let word = words.next().unwrap_or("");
        let arg = words.next().unwrap_or("");
        return super::command_table::lookup(word).is_some_and(|c| match c.group {
            super::command_table::Group::Work => true,
            super::command_table::Group::Chat => c.name != "help",
            // A suggestions pass is a chat turn: none on a hub.
            super::command_table::Group::Suggestions => arg == "now",
            // Supervises the tasks of this process: none on a hub.
            _ => c.name == "watch",
        });
    }
    !plain_cmd
}

fn plain_outgoing(chat: i64, text: &str) -> Outgoing {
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

fn handle_update_inner(shared: &Shared, update: &Value) -> Result<Vec<Outgoing>> {
    let cfg = shared.config.read().telegram.clone();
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
        let original_text = cb.pointer("/message/text").and_then(|v| v.as_str());
        return Ok(dispatch_callback(
            shared,
            chat,
            data,
            message_id,
            original_text,
        ));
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
    let reply_mid = msg
        .pointer("/reply_to_message/message_id")
        .and_then(|v| v.as_i64());
    Ok(dispatch_message(shared, chat, text, reply_mid))
}

pub(super) fn task_msg_meta(chat: i64, message_id: i64) -> String {
    format!("tg_msg_task:{chat}:{message_id}")
}

pub(super) fn bind_task_message(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    message_id: i64,
    key: &str,
) {
    // Room for a `<worker>/<key>` binding on a hub.
    if message_id <= 0 || key.is_empty() || key.len() > 320 || key.chars().any(|c| c.is_control()) {
        return;
    }
    if !served_chats(&config.read().telegram).contains(&chat) {
        return;
    }
    db.meta_set(&task_msg_meta(chat, message_id), key)
        .or_log("db.meta_set");
}

pub(super) fn lookup_task_message(db: &Db, chat: i64, message_id: i64) -> Option<String> {
    if message_id <= 0 {
        return None;
    }
    let key = db
        .meta_get(&task_msg_meta(chat, message_id))
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    db.get_task(&key).ok().flatten().map(|t| t.key)
}

fn task_is_running(db: &Db, run_state: &RunState, key: &str) -> bool {
    if run_state
        .inflight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(key)
    {
        return true;
    }
    db.get_task(key)
        .ok()
        .flatten()
        .is_some_and(|t| t.status == "running")
}

pub(super) fn queue_task_followup(shared: &Shared, chat: i64, key: &str, text: &str) -> Outgoing {
    let Some(task) = shared.db.get_task(key).ok().flatten() else {
        return Outgoing {
            chat_id: chat,
            text: format!("unknown task {key}"),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    };
    if crate::telegram::is_assistant_key(key) && key != assistant_task_key(chat) {
        return Outgoing {
            chat_id: chat,
            text: "that task is not for this chat".into(),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    let repo = task.repo.clone();
    let was_running = task_is_running(&shared.db, &shared.run, key);
    let source = if is_slack_transport() {
        "slack"
    } else {
        "telegram"
    };
    match shared.submit(
        key,
        text,
        source,
        repo.as_deref(),
        task.issue,
        task.shadow,
        true,
    ) {
        Ok(_) => {
            let data = format!("ix:{key}");
            let markup = if was_running && data.len() <= 64 && !key.contains(':') {
                Some(json!({
                    "inline_keyboard": [[{
                        "text": "Interrupt now",
                        "callback_data": data,
                    }]]
                }))
            } else {
                None
            };
            Outgoing {
                chat_id: chat,
                text: format!("Follow-up queued on {key}"),
                markup,
                edit_message_id: None,
                callback_toast: None,
                task_key: Some(key.to_string()),
                thread_id: None,
            }
        }
        Err(e) => fail(chat, e),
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

/// Typed `/diag` reply: one HTML message under [`super::MAX_TEXT`]. The output
/// is escaped first and then cut, so `&lt;` and friends never push it over
/// Telegram's limit or split an entity; `logs` keeps its newest lines.
pub(super) fn diag_html(cmd: &str, out: &str, tail: bool) -> String {
    const CUT: &str = "…(cut to fit one message)";
    let head = format!("<b>$ {}</b>\n<pre>", html_escape(cmd));
    let budget = super::MAX_TEXT.saturating_sub(head.chars().count() + "</pre>".len());
    let pieces: Vec<String> = out.chars().map(|c| html_escape(&c.to_string())).collect();
    let total: usize = pieces.iter().map(|p| p.chars().count()).sum();
    let body = if total <= budget {
        pieces.concat()
    } else {
        let room = budget.saturating_sub(CUT.chars().count() + 1);
        let mut used = 0;
        let fit = |p: &&String| {
            used += p.chars().count();
            used <= room
        };
        if tail {
            let mut kept: Vec<&String> = pieces.iter().rev().take_while(fit).collect();
            kept.reverse();
            format!(
                "{CUT}\n{}",
                kept.into_iter().map(String::as_str).collect::<String>()
            )
        } else {
            let kept: String = pieces.iter().take_while(fit).map(String::as_str).collect();
            format!("{kept}\n{CUT}")
        }
    };
    format!("{HTML_MARK}{head}{body}</pre>")
}

pub(super) fn handle_command(shared: &Shared, chat: i64, raw: &str) -> Outgoing {
    let text = strip_bot_mention(raw);
    let mut parts = text.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    match cmd {
        "/help" | "/start" => help_outgoing(shared, chat),
        "/model" | "/chat_model" | "/task_model"
            if !shared.config.read()
                .telegram
                .model_commands =>
        {
            model_commands_off_outgoing(chat)
        }
        "/model" | "/chat_model" => {
            super::model_cmd::handle_model(&shared.config, &shared.db, chat, &parts.collect::<Vec<_>>())
        }
        "/watch" => super::watch::handle_watch(&shared.config, &shared.db, chat, &parts.collect::<Vec<_>>()),
        "/task_model" => {
            super::model_cmd::handle_task_model(&shared.config, &shared.db, chat, &parts.collect::<Vec<_>>())
        }
        "/diag" => {
            let rest = parts.collect::<Vec<_>>().join(" ");
            let text = match super::diag::parse(&rest) {
                Ok(cmd) => {
                    let cfg = shared.config.snapshot();
                    let secrets = super::assistant::snapshot_secrets(&cfg);
                    let out = super::diag::run(&cmd, &shared.config.path, &secrets);
                    let tail = cmd.argv.first().map(String::as_str) == Some("logs");
                    diag_html(&cmd.display(), &out, tail)
                }
                Err(why) => why,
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
        "/dashboard" | "/ui" => {
            let src = dashboard_link_source(shared);
            let (url, local) = src.shareable();
            Outgoing {
                chat_id: chat,
                text: ui_reply(&url, local, src.hub_config.is_some()),
                markup: ui_markup(&url, local),
                edit_message_id: None,
                callback_toast: None,
                task_key: None,
                thread_id: None,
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
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                })
        }
        "/tasks" => {
            let repo = parts.next();
            tasks_command_outgoing(&shared.config, &shared.db, chat, repo)
        }
        "/repos" => Outgoing {
            chat_id: chat,
            text: format_repos(&shared.config),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
        "/doctor" => Outgoing {
            chat_id: chat,
            text: run_doctor_text(&shared.config, &shared.serve),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
        "/tokens" => Outgoing {
            chat_id: chat,
            text: tokens_text(&shared.config),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
        "/task" => {
            let key = parts.next().unwrap_or("");
            if key.is_empty() {
                return Outgoing {
                    chat_id: chat,
                    text: "usage: /task <key>".into(),
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                };
            }
            let visible = !is_assistant_key(key) || key == assistant_task_key(chat);
            match super::task_card::task_card(&shared.config, &shared.db, key).filter(|_| visible) {
                Some((text, markup)) => Outgoing {
                    chat_id: chat,
                    text,
                    markup,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: Some(key.to_string()),
                    thread_id: None,
                },
                None => Outgoing {
                    chat_id: chat,
                    text: format!("unknown task {key}"),
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                },
            }
        }
        "/diff" => super::task_card::handle_diff(&shared.config, &shared.db, chat, parts.next().unwrap_or("")),
        "/new" | "/assistant" if owner_refusal(&shared.config.snapshot(), chat).is_some() => Outgoing {
            chat_id: chat,
            text: "only an owner ([[telegram.agent.owner]]) can reset this chat or change its provider".into(),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
        "/new" => handle_new(shared, chat),
        "/steer" => {
            if let Some(why) = owner_refusal(&shared.config.snapshot(), chat) {
                return Outgoing {
                    chat_id: chat,
                    text: why.replace("start tasks", "steer tasks"),
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                };
            }
            let key = parts.next().unwrap_or("").to_string();
            let msg = parts.collect::<Vec<_>>().join(" ");
            if key.is_empty() || msg.trim().is_empty() {
                return Outgoing {
                    chat_id: chat,
                    text: "usage: /steer <key> <message>".into(),
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                };
            }
            queue_task_followup(shared, chat, &key, msg.trim())
        }
        "/add" => propose_add(&shared.config, &shared.db, chat, &text),
        "/code" => propose_code(&shared.config, &shared.db, chat, &text),
        "/test" => propose_test(&shared.config, &shared.db, chat, &text),
        "/pr" => propose_pr(&shared.config, &shared.db, chat, parts.next().unwrap_or("")),
        "/assistant" => handle_assistant_cmd(&shared.config, &shared.db, chat, &mut parts),
        "/usage" => {
            let args: Vec<&str> = parts.collect();
            let (spec, repo) = usage_args(&args);
            usage_outgoing(&shared.config, &shared.db, chat, &spec, repo, None)
        }
        "/shadow" => Outgoing {
            chat_id: chat,
            text: format_shadow(&shared.config, &shared.db),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
        "/providers" => handle_providers(&shared.config, &shared.db, chat, &mut parts),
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
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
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
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                };
            }
            confirm(
                chat,
                Action::Retry { key: key.clone() },
                &format!("Retry {key}?"),
            )
        }
        "/approve" => propose_approve(&shared.db, chat, parts.next().unwrap_or("")),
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
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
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
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                };
            }
            confirm(
                chat,
                Action::Disable(name.clone()),
                &format!("Disable {name}?"),
            )
        }
        // `/workers` is gone: `/hosts` shows the same workers.
        "/workers" => plain_outgoing(chat, WORKERS_GONE),
        "/drain" => super::hub_cmds::drain_word(shared, chat, true, &mut parts),
        "/undrain" => super::hub_cmds::drain_word(shared, chat, false, &mut parts),
        "/worker" => super::hub_cmds::handle_worker(&shared.config, chat, &mut parts),
        "/hub" if parts.clone().next().is_some() => {
            super::hub_cmds::handle_hub(shared, chat, &mut parts)
        }
        "/hosts" | "/hub" | "/swarm" => hosts_outgoing(shared, chat, None),
        "/suggestions" => super::suggestions::handle(shared, chat, &parts.collect::<Vec<_>>()),
        "/skills" | "/skill" => {
            let name = cmd.trim_start_matches('/');
            let rest = text
                .trim()
                .split_once(char::is_whitespace)
                .map(|(_, r)| r.trim())
                .unwrap_or("");
            super::skills_cmds::handle(&shared.config, chat, name, rest)
        }
        "/remind" | "/every" | "/when" | "/automations" | "/automation" => {
            let name = cmd.trim_start_matches('/');
            let rest = text
                .trim()
                .split_once(char::is_whitespace)
                .map(|(_, r)| r.trim())
                .unwrap_or("");
            super::automations_cmds::handle(&shared.config, &shared.db, chat, name, rest)
        }
        "/items" | "/item" | "/done" | "/needs_you" | "/needs-you" => {
            let name = cmd.trim_start_matches('/').replace('-', "_");
            super::items_cmds::handle(&shared.config, &shared.db, chat, &name, &parts.collect::<Vec<_>>())
        }
        other => unknown_command_outgoing(&shared.config, chat, other),
    }
}

fn model_commands_off_outgoing(chat: i64) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: "model choice from the chat is off; set [telegram] model_commands = true".into(),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

fn unknown_command_outgoing(config: &ConfigHandle, chat: i64, other: &str) -> Outgoing {
    let name: String = other.chars().take(32).collect();
    let shown = super::command_table::Shown::of(&config.read().telegram);
    let msg = match super::command_table::suggest(other, shown) {
        Some(best) => format!("Unknown command {name} — did you mean /{best}? (or /help)"),
        None => format!("Unknown command {name} — try /help"),
    };
    plain(chat, msg)
}

pub(super) fn hosts_outgoing(shared: &Shared, chat: i64, edit: Option<i64>) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: format!(
            "{HTML_MARK}{}",
            sanitize_full(&super::hub_cmds::hosts_html(shared), &[])
        ),
        markup: Some(json!({"inline_keyboard": [[
            {"text": "↻ Refresh", "callback_data": "ho:refresh"},
            {"text": "📊 Status", "callback_data": "st:24h"},
            {"text": "🩺 Doctor", "callback_data": "doctor"},
        ]]})),
        edit_message_id: edit,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

/// `/usage [window | from to | from..to] [repo]`: the window is one of the
/// shared choices (#403, default 24 hours), or two dates for a custom range.
pub(super) fn usage_args<'a>(args: &[&'a str]) -> (String, Option<&'a str>) {
    let is_day = |s: &str| crate::usage::parse_ymd(s).is_ok();
    match args {
        [] => (crate::period::DEFAULT.token().to_string(), None),
        [a, b, rest @ ..] if is_day(a) && is_day(b) => (format!("{a}..{b}"), rest.first().copied()),
        [a, rest @ ..] if crate::usage::parse_period(a).is_ok() => {
            (a.to_string(), rest.first().copied())
        }
        [a, ..] => (crate::period::DEFAULT.token().to_string(), Some(*a)),
    }
}

pub(super) fn usage_outgoing(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    spec: &str,
    repo: Option<&str>,
    edit: Option<i64>,
) -> Outgoing {
    let (text, markup) = format_usage_card(config, db, spec, repo);
    Outgoing {
        chat_id: chat,
        text,
        markup,
        edit_message_id: edit,
        callback_toast: None,
        task_key: None,
        thread_id: None,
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
pub(crate) fn normalize_leading_flag_dashes(tok: &str) -> Cow<'_, str> {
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
    /// `--prefer <model>`: a soft model for the named provider (#402).
    pub(super) prefer: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) check_only: bool,
    /// `--pr`: open a pull request when the task finishes (repo workspace only).
    pub(super) pr: bool,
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
    let mut prefer: Option<String> = None;
    let mut agent = None;
    let mut check_only = false;
    let mut pr = false;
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
                "prefer" => {
                    let Some(v) = value else {
                        return Err("usage: --prefer <model>".into());
                    };
                    prefer = Some(v.to_string());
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
                "pr" => {
                    pr = true;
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
    if pr && !matches!(workspace, AddWorkspace::Repo(_)) {
        return Err("--pr needs a repo workspace: /code <repo> --pr <prompt>".into());
    }
    if pr && check_only {
        return Err("--pr and --check-only cannot be combined".into());
    }
    if let Some(m) = prefer.as_deref() {
        let Some(pname) = provider.as_deref() else {
            return Err("--prefer requires --provider".into());
        };
        if model.is_some() {
            return Err("use --prefer (soft) or --model (only this provider), not both".into());
        }
        if let Err(e) = crate::task::validate_overrides(cfg, Some(pname), Some(m), &[] as &[&str]) {
            return Err(format!("{e:#}"));
        }
    }
    Ok(AddSpec {
        workspace,
        provider,
        model,
        prefer,
        agent,
        check_only,
        pr,
        labels,
        prompt,
    })
}

/// Provider and soft model a `/add` line is queued with (#402): its own
/// `--provider` / `--prefer`, else (no provider or model on the line) this
/// chat's `/task_model` default. A `--model` stays the strict pin.
pub(super) fn add_choice(
    db: &Db,
    cfg: &Config,
    chat: i64,
    spec: &AddSpec,
) -> (Option<String>, Option<String>) {
    if spec.provider.is_none() && spec.model.is_none() && cfg.telegram.model_commands {
        if let Some((p, m)) = super::model_cmd::task_default(db, chat) {
            return (Some(p), m);
        }
    }
    (spec.provider.clone(), spec.prefer.clone())
}

/// Confirm-card `(provider, model)` lines for a `/add`, `/code` or `/test`
/// spec: what the task is queued with, a soft model marked as preferred.
pub(super) fn choice_lines(
    db: &Db,
    cfg: &Config,
    chat: i64,
    spec: &AddSpec,
) -> (Option<String>, Option<String>) {
    let (provider, soft) = add_choice(db, cfg, chat, spec);
    let model = match (spec.model.as_deref(), soft) {
        (Some(m), _) => Some(m.to_string()),
        (None, Some(m)) => Some(format!("{m} (preferred; falls back)")),
        (None, None) => None,
    };
    (provider, model)
}

pub(super) fn add_summary(
    cfg: &Config,
    spec: &AddSpec,
    choice: (Option<String>, Option<String>),
) -> String {
    let workspace = match &spec.workspace {
        AddWorkspace::None => "answer-only".to_string(),
        AddWorkspace::Host => {
            format!("host ({})", cfg.telegram.host_dir)
        }
        AddWorkspace::Repo(name) => format!("repo {name}"),
    };
    let preview: String = spec.prompt.chars().take(200).collect();
    let mut text = format!("Queue this task?\n\nworkspace: {workspace}");
    // Only non-default overrides are listed.
    if let Some(p) = choice.0.as_deref() {
        text.push_str(&format!("\nprovider: {p}"));
    }
    if let Some(m) = choice.1.as_deref() {
        text.push_str(&format!("\nmodel: {m}"));
    }
    if let Some(a) = spec.agent.as_deref() {
        text.push_str(&format!("\nagent: {a}"));
    }
    if spec.check_only {
        text.push_str("\ncheck-only: yes");
    }
    if spec.pr {
        text.push_str("\ndelivery: open a PR when done");
    }
    text.push_str(&format!("\nprompt: {preview}"));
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

pub(super) fn propose_add(config: &ConfigHandle, db: &Db, chat: i64, raw: &str) -> Outgoing {
    let cfg = config.snapshot();
    match parse_add_command(&cfg, raw) {
        Ok(spec) => {
            if let Some(err) = class_label_refusal(&cfg, &spec) {
                return Outgoing {
                    chat_id: chat,
                    text: err,
                    markup: None,
                    edit_message_id: None,
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                };
            }
            confirm(
                chat,
                Action::Add {
                    raw: raw.to_string(),
                },
                &add_summary(&cfg, &spec, choice_lines(db, &cfg, chat, &spec)),
            )
        }
        Err(e) => Outgoing {
            chat_id: chat,
            text: e,
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
    }
}

/// #400: with `[[telegram.agent.owner]]` set (and the agent on), only a
/// listed owner may start a task from chat; everyone else on the allow-list
/// can still ask questions.
pub(super) fn owner_refusal(cfg: &Config, chat: i64) -> Option<String> {
    let owners = &cfg.telegram.agent.owners;
    if !cfg.telegram.agent.enabled || owners.is_empty() {
        return None;
    }
    let ok = match current_slack_user() {
        Some(u) => owners.iter().any(|o| o.slack == u),
        None if is_slack_transport() => false,
        None => owners.iter().any(|o| o.telegram != 0 && o.telegram == chat),
    };
    (!ok).then(|| "only an owner ([[telegram.agent.owner]]) can start tasks from chat".into())
}

pub(super) fn handle_add(shared: &Shared, chat: i64, raw: &str) -> Outgoing {
    let cfg = shared.config.snapshot();
    let slack_channel = current_slack_channel();
    let source_kind = if slack_channel.is_some() {
        crate::task::SourceKind::Slack
    } else {
        crate::task::SourceKind::Telegram
    };
    if !cfg.intake_allows(source_kind) {
        return Outgoing {
            chat_id: chat,
            text: format!("{} intake is disabled", source_kind.as_str()),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        };
    }
    if let Some(why) = owner_refusal(&cfg, chat) {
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
    // #675: a roster bot over its daily budget starts no new task.
    if let Some(why) =
        super::budget::refusal_for_key(shared, &assistant_task_key(chat), super::budget::Gate::Task)
    {
        return plain_outgoing(chat, &why);
    }
    if shared.intake.paused.load(Ordering::Relaxed) {
        return Outgoing {
            chat_id: chat,
            text: "intake is paused".into(),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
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
                callback_toast: None,
                task_key: None,
                thread_id: None,
            }
        }
    };
    if let Some(err) = class_label_refusal(&cfg, &spec) {
        return Outgoing {
            chat_id: chat,
            text: err,
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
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
                callback_toast: None,
                task_key: None,
                thread_id: None,
            }
        }
    };
    let mut claim_guard = crate::db::KeyClaimGuard::new(&shared.db, key.clone());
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
                    callback_toast: None,
                    task_key: None,
                    thread_id: None,
                }
            }
        },
        AddWorkspace::None => ("none", None, true, "answer-only".into()),
    };
    let model = spec.model.clone();
    let (provider_hint, soft_model) = add_choice(&shared.db, &cfg, chat, &spec);
    let on = match (&provider_hint, model.as_ref().or(soft_model.as_ref())) {
        (Some(p), Some(m)) => format!(" on {p}/{m}"),
        (Some(p), None) => format!(" on {p}"),
        _ => String::new(),
    };
    let agent = spec.agent.clone();
    let report_back = cfg.telegram.report_back;
    drop(cfg);
    // A task started from a Slack thread reports back into that thread (#400).
    let output_spec = match slack_channel {
        Some(ch) => crate::slack::output_spec(&ch, current_slack_thread().as_deref()),
        None => chat.to_string(),
    };
    let source_name = source_kind.as_str();
    // Items (#402): one item per task started from chat (off: nothing),
    // made and linked before the task is queued, so its first event finds it.
    let item_id =
        super::items_cmds::item_for_new_task(&shared.config, &shared.db, chat, &key, &title);
    let item = item_id
        .map(|id| format!(" · item #{id}"))
        .unwrap_or_default();
    let submitted = shared.submit_with_model(
        &key,
        &prompt,
        source_name,
        repo_path.as_deref(),
        None,
        false,
        false,
        crate::app::SubmitOpts {
            workspace_kind: Some(workspace_kind.into()),
            output_kind: Some(if spec.pr { "pr" } else { "reply" }.into()),
            output_spec: Some(output_spec),
            source_kind: Some(source_name.into()),
            title: Some(title.clone()),
            allow_empty_repo: allow_empty,
            provider_hint: provider_hint.clone(),
            needs: Vec::new(),
            after: Vec::new(),
            agent,
            check_only: spec.check_only,
            labels: spec.labels.clone(),
            soft_model: Some(soft_model.clone().unwrap_or_default()),
            ..Default::default()
        },
        model.as_deref(),
    );
    if submitted.is_ok() {
        claim_guard.keep();
        // #675: the task counts for the roster bot of the chat that started it.
        let bot = shared
            .config
            .read()
            .bot_name_for_key(&assistant_task_key(chat));
        if !bot.is_empty() {
            shared.db.set_task_bot(&key, &bot).or_log("db.set_task_bot");
            super::budget::check_alerts(&shared.config.snapshot(), &shared.db, &bot);
        }
    } else {
        // Not queued: its item is cancelled, never left open.
        super::items_cmds::cancel_unqueued_item(&shared.db, item_id, &key);
    }
    match submitted {
        Ok(SubmitOutcome::Accepted) => {
            // telegram agent: remember the key (no-op unless memory is on).
            crate::tgagent::note_queued(&shared.config, &assistant_task_key(chat), &key);
            Outgoing {
                chat_id: chat,
                text: if report_back {
                    format!(
                        "queued {key} ({kind_label}){on}{item}; I will report back here when it finishes, fails or needs attention"
                    )
                } else {
                    format!("queued {key} ({kind_label}){on}{item}")
                },
                markup: None,
                edit_message_id: None,
                callback_toast: None,
                // The hub notes `<worker>/<key>` from this, and binds the
                // message for a reply.
                task_key: Some(key.clone()),
                thread_id: None,
            }
        }
        Ok(SubmitOutcome::Queued) => {
            crate::tgagent::note_queued(&shared.config, &assistant_task_key(chat), &key);
            Outgoing {
                chat_id: chat,
                text: format!("queued follow-up on {key} ({kind_label}){on}{item}"),
                markup: None,
                edit_message_id: None,
                callback_toast: None,
                // The hub notes `<worker>/<key>` from this, and binds the
                // message for a reply.
                task_key: Some(key.clone()),
                thread_id: None,
            }
        }
        Err(e) => Outgoing {
            chat_id: chat,
            text: format!("{e:#}"),
            markup: None,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        },
    }
}

const HELP_CARD: &str = "\
🤖 <b>atr Telegram</b>

💬 <b>Chat</b>
• Send any text to talk to Atr (or @claude &lt;msg&gt;)
• /new — fresh chat · /model (/chat_model) — this chat's provider &amp; model · /task_model — default for new tasks · /assistant — chat provider only

💻 <b>Code &amp; Test</b>
• /code [repo] &lt;prompt&gt; — code in a worktree (diff → PR)
• /test [repo] &lt;#pr|prompt&gt; — run or trigger a proof
• /task &lt;id&gt; · /diff &lt;id&gt; · /pr &lt;id&gt;
• Reply to any task card to steer or follow up

📊 <b>Ops</b>
• /status — last 24 hours · /tasks — task list · /dashboard — dashboard link
• /usage [24h|7d|30d|from to] — quotas &amp; spend · /hosts — hub &amp; workers
• /drain &lt;worker&gt; [--cancel] · /undrain &lt;worker&gt; · /worker add|drain|undrain|remove · /hub cycles|reassign|reset
• /config shared — shared class lists &amp; repos · /config class|repo … to edit (hub)
• /doctor — health checks · /diag &lt;command&gt; — read-only atr output";

fn help_keyboard(public_url: &str, admin: bool) -> Value {
    let first = if admin {
        json!({"text": "◀ Back", "callback_data": "hp:main"})
    } else {
        json!({"text": "⚙️ Admin Commands", "callback_data": "hp:admin"})
    };
    let mut rows = vec![json!([first, {"text": "📊 Status", "callback_data": "st:24h"}])];
    let url = public_url.trim();
    if url.starts_with("https://") {
        rows.push(json!([{"text": "🔗 Dashboard ↗", "url": url}]));
    }
    json!({"inline_keyboard": rows})
}

/// `/help` card (`admin = false`) or the full admin reference (`hp:admin`).
pub(super) fn help_card(shared: &Shared, chat: i64, admin: bool, edit: Option<i64>) -> Outgoing {
    let cfg = shared.config.snapshot();
    let mut body = if admin {
        // Generated from the command table (agent commands included when on).
        html_escape(&commands_text(super::command_table::Shown::of(
            &cfg.telegram,
        )))
    } else {
        HELP_CARD.to_string()
    };
    // telegram agent: extra help lines on the short card while the agent is on.
    if cfg.telegram.agent.enabled && !admin {
        body.push_str(&html_escape(crate::tgagent::help_extra()));
    }
    // Items (#402): one line on the short card while they are on.
    if cfg.telegram.items.enabled && !admin {
        body.push_str(&html_escape(
            "\n📋 Items: /items · /item <n> · /done <n> · /needs_you <n>\n",
        ));
    }
    // Automations (#402): one line on the short card while they are on.
    if cfg.telegram.automations.enabled && !admin {
        body.push_str(&html_escape(
            "\n⏰ Reminders: /remind <when> <text> · /every <schedule> <text> · /when task|pr … · /automations\n",
        ));
    }
    Outgoing {
        chat_id: chat,
        text: format!("{HTML_MARK}{body}"),
        markup: Some(help_keyboard(
            &dashboard_link_source(shared).public_url,
            admin,
        )),
        edit_message_id: edit,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

pub(super) fn help_outgoing(shared: &Shared, chat: i64) -> Outgoing {
    help_card(shared, chat, false, None)
}

/// `hp:main` / `hp:admin` taps edit the help card in place.
pub(super) fn help_callback(
    shared: &Shared,
    chat: i64,
    data: &str,
    edit: Option<i64>,
) -> Option<Outgoing> {
    match data {
        "hp:main" => Some(help_card(shared, chat, false, edit)),
        "hp:admin" => Some(help_card(shared, chat, true, edit)),
        _ => None,
    }
}

pub(super) fn assistant_off_outgoing(chat: i64) -> Outgoing {
    Outgoing {
        chat_id: chat,
        text: ASSISTANT_OFF_TIP.into(),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

pub(super) fn code_usage() -> String {
    "usage: /code <repo> [--pr] [--provider P] [--model M] <prompt>\n\
     bare /code lists repos to pick from"
        .into()
}

fn plain(chat: i64, text: String) -> Outgoing {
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

/// Inline repo picker: one `cd:<repo>` button per enabled repo.
pub(super) fn code_picker(cfg: &Config, chat: i64, note: Option<&str>) -> Outgoing {
    let names: Vec<String> = cfg
        .effective_repos()
        .into_iter()
        .filter(|r| r.enabled && format!("cd:{}", r.name).len() <= 64)
        .map(|r| r.name)
        .collect();
    if names.is_empty() {
        return plain(chat, "no enabled repos; add one with atr repos add".into());
    }
    let rows: Vec<Vec<Value>> = names
        .chunks(2)
        .map(|c| {
            c.iter()
                .map(|n| json!({"text": n, "callback_data": format!("cd:{n}")}))
                .collect()
        })
        .collect();
    let mut text = format!("{HTML_MARK}💻 <b>Start a coding task</b>\nPick a repo, or send <code>/code &lt;repo&gt; &lt;prompt&gt;</code>");
    if let Some(n) = note {
        text.push_str(&format!("\n{}", html_escape(n)));
    }
    Outgoing {
        markup: Some(json!({"inline_keyboard": rows})),
        ..plain(chat, text)
    }
}

/// `cd:<repo>` tap: say how to continue. Repo must be configured and enabled.
pub(super) fn code_pick_callback(
    config: &ConfigHandle,
    chat: i64,
    repo: &str,
    message_id: Option<i64>,
) -> Outgoing {
    let cfg = config.snapshot();
    let ok = cfg.repo_by_name(repo).is_some_and(|r| r.enabled);
    let (text, toast) = if ok {
        (
            format!(
                "{HTML_MARK}💻 <b>{r}</b>\nNow send:\n<code>/code {r} &lt;prompt&gt;</code>",
                r = html_escape(repo)
            ),
            "Picked",
        )
    } else {
        ("that repo is not available".to_string(), "Invalid")
    };
    Outgoing {
        markup: Some(json!({"inline_keyboard": []})),
        edit_message_id: message_id,
        callback_toast: Some(toast.into()),
        ..plain(chat, text)
    }
}

pub(super) fn propose_code(config: &ConfigHandle, db: &Db, chat: i64, raw: &str) -> Outgoing {
    let cfg = config.snapshot();
    let rest = raw
        .split_once(char::is_whitespace)
        .map(|(_, r)| r.trim())
        .unwrap_or("");
    if rest.is_empty() {
        return code_picker(&cfg, chat, None);
    }
    // Default class label for coding work, when configured and valid.
    let class = cfg.hub.coding_class_label.trim().to_string();
    let inject = !class.is_empty() && cfg.ensure_one_class_label(&class).is_ok();
    let injected_raw = format!("/add --labels {class} {rest}");
    let plain_raw = format!("/add {rest}");
    let first = if inject {
        parse_add_command(&cfg, &injected_raw)
    } else {
        parse_add_command(&cfg, &plain_raw)
    };
    // An explicit --labels in `rest` conflicts with the injected one: fall back.
    let (spec, add_raw) = match first {
        Ok(s) => (s, if inject { injected_raw } else { plain_raw }),
        Err(_) if inject => match parse_add_command(&cfg, &plain_raw) {
            Ok(s) => (s, plain_raw),
            Err(e) if e.starts_with("usage: /add") => return plain(chat, code_usage()),
            Err(e) => return plain(chat, e),
        },
        Err(e) if e.starts_with("usage: /add") => return plain(chat, code_usage()),
        Err(e) => return plain(chat, e),
    };
    let AddWorkspace::Repo(repo) = spec.workspace.clone() else {
        return code_picker(&cfg, chat, Some("Name a repo first."));
    };
    if let Some(err) = class_label_refusal(&cfg, &spec) {
        return plain(chat, err);
    }
    let github = cfg
        .repo_by_name(&repo)
        .map(|r| r.github)
        .filter(|g| !g.is_empty());
    let mut text = format!(
        "{HTML_MARK}💻 <b>Queue coding task?</b>\n\nRepo: <b>{}</b>",
        html_escape(&repo)
    );
    if let Some(g) = github {
        text.push_str(&format!(" ({})", html_escape(&g)));
    }
    if !spec.labels.is_empty() {
        let list = cfg
            .label_policy(&spec.labels)
            .list_line()
            .unwrap_or_else(|| "global order".into());
        text.push_str(&format!("\nClass: {}", html_escape(&list)));
    }
    let (provider, model) = choice_lines(db, &cfg, chat, &spec);
    if let Some(p) = provider.as_deref() {
        text.push_str(&format!("\nProvider: {}", html_escape(p)));
    }
    if let Some(m) = model.as_deref() {
        text.push_str(&format!("\nModel: {}", html_escape(m)));
    }
    text.push_str(if spec.pr {
        "\nDelivery: PR when done"
    } else {
        "\nDelivery: result here, then /pr to open a PR"
    });
    let preview: String = spec.prompt.chars().take(200).collect();
    text.push_str(&format!(
        "\nTask: {}",
        html_escape(&sanitize(&preview, &[]))
    ));
    let id = insert_pending_with_prompt(
        chat,
        Action::Add {
            raw: add_raw.clone(),
        },
        &text,
    );
    let mut row = vec![json!({"text": "✅ Queue task", "callback_data": format!("y:{id}")})];
    if !spec.pr && !spec.check_only {
        let pr_raw = add_raw.replacen("/add ", "/add --pr ", 1);
        let pid = insert_pending_with_prompt(chat, Action::Add { raw: pr_raw }, &text);
        row.push(json!({"text": "🚀 Queue + Auto-PR", "callback_data": format!("y:{pid}")}));
    }
    text.push_str(&format!("\n\n{}", pending_expiry_line(true)));
    let cancel = json!({"text": "✖️ Cancel", "callback_data": format!("n:{id}")});
    Outgoing {
        markup: Some(json!({"inline_keyboard": [row, [cancel]]})),
        ..plain(chat, text)
    }
}

/// `/approve <key>`: Confirm-gated approval to keep test-file edits on a
/// `needs_attention` task and re-run with `protect_tests` skipped.
pub(super) fn propose_approve(db: &Db, chat: i64, key: &str) -> Outgoing {
    if key.is_empty() {
        return plain(chat, "usage: /approve <key>".into());
    }
    let Some(t) = db.get_task(key).ok().flatten() else {
        return plain(chat, format!("unknown task {key}"));
    };
    if is_assistant_key(key) && key != assistant_task_key(chat) {
        return plain(chat, format!("unknown task {key}"));
    }
    if t.status != "needs_attention" {
        return plain(
            chat,
            format!("task {key} is {}, not needs_attention", t.status),
        );
    }
    let test_files: Vec<String> = db
        .list_runs(Some(key))
        .ok()
        .and_then(|rs| rs.into_iter().last())
        .and_then(|r| db.verify_checks_for_run(r.id).ok())
        .into_iter()
        .flatten()
        .filter(|c| c.command == "(protect_tests)" || c.output.contains("reason=tests_modified"))
        .flat_map(|c| crate::verify::parse_protect_tests_files(&c.output))
        .map(|(path, stats)| match stats {
            Some((a, d)) => format!("{path} +{a}/-{d}"),
            None => path,
        })
        .collect();
    let mut prompt = format!(
        "Approve test-file edits for {key}? This keeps the agent's test changes, skips protect_tests for {key}, queues a short note, and runs it again (1 more agent run)."
    );
    if !test_files.is_empty() {
        prompt.push_str("\n\nTests changed:\n");
        for line in test_files.iter().take(10) {
            prompt.push_str(&format!("• {line}\n"));
        }
        if test_files.len() > 10 {
            prompt.push_str(&format!("… +{} more\n", test_files.len() - 10));
        }
    }
    confirm(
        chat,
        Action::Approve {
            key: key.to_string(),
        },
        prompt.trim_end(),
    )
}

/// `/pr <key>`: Confirm-gated PR for a finished git task.
pub(super) fn propose_pr(config: &ConfigHandle, db: &Db, chat: i64, key: &str) -> Outgoing {
    if key.is_empty() {
        return plain(chat, "usage: /pr <key>".into());
    }
    let cfg = config.snapshot();
    let Some(t) = db.get_task(key).ok().flatten() else {
        return plain(chat, format!("unknown task {key}"));
    };
    if is_assistant_key(key) && key != assistant_task_key(chat) {
        return plain(chat, format!("unknown task {key}"));
    }
    if t.shadow || t.workspace_kind != "git" {
        return plain(
            chat,
            format!(
                "{key} has no git worktree (answer-only, host and shadow tasks cannot open a PR)"
            ),
        );
    }
    let pr = t.result_pr_url.trim();
    if pr.starts_with("http") {
        return plain(chat, format!("{key} already has a PR: {pr}"));
    }
    if matches!(t.status.as_str(), "running" | "queued" | "held") {
        return plain(
            chat,
            format!("{key} is still {}; wait for it to finish", t.status),
        );
    }
    let Some(wt) = t
        .worktree
        .as_deref()
        .map(std::path::Path::new)
        .filter(|p| p.is_dir())
    else {
        return plain(
            chat,
            format!("{key}: the worktree is gone; nothing to push"),
        );
    };
    let base = crate::output::base_branch(&cfg, &t);
    match crate::util::blocking_here(|| crate::output::worktree_unchanged(wt, &base)) {
        Ok(true) => {
            return plain(
                chat,
                format!("{key} has no changes past {base}; no PR to open"),
            );
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(task = %key, "open_pr check failed: {e:#}");
            return plain(
                chat,
                format!("{key}: could not read the worktree to check changes past {base}"),
            );
        }
    }
    let (files, add, del, _) = super::task_card::diffstat(&t.result_diff);
    let changes = if files > 0 {
        format!("{files} files (+{add} −{del})")
    } else {
        "changes in the worktree".into()
    };
    let github = cfg.repo_for_task(&t).map(|r| r.github).unwrap_or_default();
    confirm(
        chat,
        Action::OpenPr {
            key: key.to_string(),
        },
        &format!("Open a PR for {key}?\nrepo: {github} (base {base})\nchanges: {changes}"),
    )
}

pub(super) fn test_usage() -> String {
    "usage: /test <repo> #<issue|pr> — trigger the hub proof\n\
     or: /test <repo> [--provider P] [--model M] <prompt> — local check-only run\n\
     bare /test lists repos to pick from"
        .into()
}

/// Inline repo picker for `/test`: one `tp:<repo>` button per enabled repo.
pub(super) fn test_picker(cfg: &Config, chat: i64, note: Option<&str>) -> Outgoing {
    let names: Vec<String> = cfg
        .effective_repos()
        .into_iter()
        .filter(|r| r.enabled && format!("tp:{}", r.name).len() <= 64)
        .map(|r| r.name)
        .collect();
    if names.is_empty() {
        return plain(chat, "no enabled repos; add one with atr repos add".into());
    }
    let rows: Vec<Vec<Value>> = names
        .chunks(2)
        .map(|c| {
            c.iter()
                .map(|n| json!({"text": n, "callback_data": format!("tp:{n}")}))
                .collect()
        })
        .collect();
    let mut text = format!(
        "{HTML_MARK}🧪 <b>Run or trigger a proof</b>\nPick a repo, or send <code>/test &lt;repo&gt; #123</code> / <code>/test &lt;repo&gt; &lt;prompt&gt;</code>"
    );
    if let Some(n) = note {
        text.push_str(&format!("\n{}", html_escape(n)));
    }
    Outgoing {
        markup: Some(json!({"inline_keyboard": rows})),
        ..plain(chat, text)
    }
}

/// `tp:<repo>` tap: say how to continue. Repo must be configured and enabled.
pub(super) fn test_pick_callback(
    config: &ConfigHandle,
    chat: i64,
    repo: &str,
    message_id: Option<i64>,
) -> Outgoing {
    let cfg = config.snapshot();
    let ok = cfg.repo_by_name(repo).is_some_and(|r| r.enabled);
    let (text, toast) = if ok {
        (
            format!(
                "{HTML_MARK}🧪 <b>{r}</b>\nNow send:\n<code>/test {r} #123</code> (hub proof)\n<code>/test {r} &lt;prompt&gt;</code> (check-only run)",
                r = html_escape(repo)
            ),
            "Picked",
        )
    } else {
        ("that repo is not available".to_string(), "Invalid")
    };
    Outgoing {
        markup: Some(json!({"inline_keyboard": []})),
        edit_message_id: message_id,
        callback_toast: Some(toast.into()),
        ..plain(chat, text)
    }
}

/// `#123`, `123`-less forms are not accepted: only `#<n>` or a GitHub
/// `.../pull/<n>` / `.../issues/<n>` URL. Returns (repo slug if a URL, number).
fn issue_ref(tok: &str) -> Option<(Option<String>, i64)> {
    if let Some(n) = tok.strip_prefix('#') {
        return n.parse::<i64>().ok().filter(|n| *n > 0).map(|n| (None, n));
    }
    let rest = tok
        .strip_prefix("https://github.com/")
        .or_else(|| tok.strip_prefix("http://github.com/"))?;
    let mut it = rest.trim_end_matches('/').split('/');
    let (owner, name, kind, num) = (it.next()?, it.next()?, it.next()?, it.next()?);
    if it.next().is_some() || !matches!(kind, "pull" | "issues") {
        return None;
    }
    let n = num.parse::<i64>().ok().filter(|n| *n > 0)?;
    Some((Some(format!("{owner}/{name}")), n))
}

/// Hub intake label that starts a proof: `[hub] proof_class_label` when it is
/// an intake label, else the first `proof_labels`, else the first intake label
/// that is neither a coding nor a research label.
fn proof_intake_label(cfg: &Config) -> Option<String> {
    let hub = &cfg.hub;
    let is_intake = |l: &str| hub.intake_labels.iter().any(|i| i.eq_ignore_ascii_case(l));
    let pc = hub.proof_class_label.trim();
    if !pc.is_empty() && is_intake(pc) {
        return Some(pc.to_string());
    }
    if let Some(l) = hub.proof_labels.iter().find(|l| is_intake(l)) {
        return Some(l.clone());
    }
    hub.intake_labels
        .iter()
        .find(|l| {
            !hub.coding_labels.iter().any(|c| c.eq_ignore_ascii_case(l))
                && !hub
                    .research_labels
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(l))
        })
        .cloned()
}

pub(super) fn propose_test(config: &ConfigHandle, db: &Db, chat: i64, raw: &str) -> Outgoing {
    let cfg = config.snapshot();
    let rest = raw
        .split_once(char::is_whitespace)
        .map(|(_, r)| r.trim())
        .unwrap_or("");
    if rest.is_empty() {
        return test_picker(&cfg, chat, None);
    }
    let mut toks = rest.split_whitespace();
    let first = toks.next().unwrap_or("");
    let after: Vec<&str> = toks.collect();
    // `/test <issue-url>` alone names its repo; otherwise the first token is one.
    let url_only = after.is_empty().then(|| issue_ref(first)).flatten();
    let (repo, args): (String, Vec<&str>) = if let Some((Some(slug), _)) = &url_only {
        match cfg
            .effective_repos()
            .into_iter()
            .find(|r| r.enabled && r.github.eq_ignore_ascii_case(slug))
        {
            Some(r) => (r.name, vec![first]),
            None => return plain(chat, format!("{slug} is not a configured repo")),
        }
    } else {
        match cfg.repo_by_name(first) {
            Some(r) if r.enabled => (first.to_string(), after),
            Some(_) => return plain(chat, format!("repo {first} is disabled")),
            None => return test_picker(&cfg, chat, Some("Name a repo first.")),
        }
    };
    if args.is_empty() {
        return plain(chat, test_usage());
    }
    // `/test <repo> #N`: hub proof via the intake label (Confirm-gated).
    if args.len() == 1 {
        if let Some((slug, n)) = issue_ref(args[0]) {
            if let Some(slug) = slug {
                let ok = cfg
                    .repo_by_name(&repo)
                    .is_some_and(|r| r.github.eq_ignore_ascii_case(&slug));
                if !ok {
                    return plain(chat, format!("{slug} does not match repo {repo}"));
                }
            }
            let hint = "\nFor a local check-only run send /test <repo> <prompt>.";
            if !cfg.hub.enabled || !cfg.telegram.agent.allow_issue_labels {
                let why = if !cfg.hub.enabled {
                    crate::hub_command::not_hub_here(&cfg)
                } else {
                    "issue labels are off (telegram.agent.allow_issue_labels)".into()
                };
                return plain(chat, format!("cannot trigger a hub proof: {why}.{hint}"));
            }
            let Some(label) = proof_intake_label(&cfg) else {
                return plain(
                    chat,
                    format!("cannot trigger a hub proof: no proof intake label in [hub].{hint}"),
                );
            };
            let mut outs = crate::tgagent::proof_label_confirm(&cfg, chat, &repo, n, &label);
            let mut o = outs.remove(0);
            if o.markup.is_none() {
                o.text = format!("cannot trigger a hub proof: {}.{hint}", o.text);
            }
            return o;
        }
    }
    // Local proof: a check-only task, with the proof class label when valid.
    let rest = format!("{repo} {}", args.join(" "));
    let class = {
        let c = cfg.hub.proof_class_label.trim();
        if !c.is_empty() {
            c.to_string()
        } else if cfg.is_class_list_label("atr:test") {
            "atr:test".to_string()
        } else {
            String::new()
        }
    };
    let inject = !class.is_empty() && cfg.ensure_one_class_label(&class).is_ok();
    let injected_raw = format!("/add --check-only --labels {class} {rest}");
    let plain_raw = format!("/add --check-only {rest}");
    let first_try = if inject {
        parse_add_command(&cfg, &injected_raw)
    } else {
        parse_add_command(&cfg, &plain_raw)
    };
    let (spec, add_raw) = match first_try {
        Ok(s) => (s, if inject { injected_raw } else { plain_raw }),
        Err(_) if inject => match parse_add_command(&cfg, &plain_raw) {
            Ok(s) => (s, plain_raw),
            Err(e) if e.starts_with("usage: /add") => return plain(chat, test_usage()),
            Err(e) => return plain(chat, e),
        },
        Err(e) if e.starts_with("usage: /add") => return plain(chat, test_usage()),
        Err(e) => return plain(chat, e),
    };
    if spec.pr {
        return plain(chat, "--pr does not apply to /test".into());
    }
    if let Some(err) = class_label_refusal(&cfg, &spec) {
        return plain(chat, err);
    }
    let github = cfg
        .repo_by_name(&repo)
        .map(|r| r.github)
        .filter(|g| !g.is_empty());
    let mut text = format!(
        "{HTML_MARK}🧪 <b>Queue check-only proof?</b>\n\nRepo: <b>{}</b>",
        html_escape(&repo)
    );
    if let Some(g) = github {
        text.push_str(&format!(" ({})", html_escape(&g)));
    }
    if !spec.labels.is_empty() {
        let list = cfg
            .label_policy(&spec.labels)
            .list_line()
            .unwrap_or_else(|| "global order".into());
        text.push_str(&format!("\nClass: {}", html_escape(&list)));
    }
    let (provider, model) = choice_lines(db, &cfg, chat, &spec);
    if let Some(p) = provider.as_deref() {
        text.push_str(&format!("\nProvider: {}", html_escape(p)));
    }
    if let Some(m) = model.as_deref() {
        text.push_str(&format!("\nModel: {}", html_escape(m)));
    }
    text.push_str("\nDelivery: PASS/FAIL card here (no files kept)");
    let preview: String = spec.prompt.chars().take(200).collect();
    text.push_str(&format!(
        "\nTask: {}",
        html_escape(&sanitize(&preview, &[]))
    ));
    let id = insert_pending_with_prompt(chat, Action::Add { raw: add_raw }, &text);
    text.push_str(&format!("\n\n{}", pending_expiry_line(true)));
    let row = vec![
        json!({"text": "✅ Start proof", "callback_data": format!("y:{id}")}),
        json!({"text": "✖️ Cancel", "callback_data": format!("n:{id}")}),
    ];
    Outgoing {
        markup: Some(json!({"inline_keyboard": [row]})),
        ..plain(chat, text)
    }
}

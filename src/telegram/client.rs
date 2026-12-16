use super::*;

pub(super) fn send_all(shared: &Shared, text: &str, markup: Option<Value>) {
    let cfg = shared.config.read().unwrap().telegram.clone();
    let Some(token) = bot_token(&cfg) else {
        return;
    };
    let chats = allowed_chats(&cfg);
    if chats.is_empty() {
        return;
    }
    let body = sanitize(text, &[&token]);
    for chat in chats {
        let _ = send_message(&cfg, &token, chat, &body, markup.clone());
    }
}

pub(super) fn send_one(cfg: &TelegramConfig, chat_id: i64, text: &str, markup: Option<Value>) {
    let Some(token) = bot_token(cfg) else {
        return;
    };
    let body = sanitize(text, &[&token]);
    let _ = send_message(cfg, &token, chat_id, &body, markup);
}

/// Send assistant Markdown as Telegram HTML; fall back to plain text if Telegram rejects it.
/// Long replies are split at paragraph / code-fence boundaries (each chunk is
/// valid HTML on its own); more than `MAX_CHUNKS` chunks go out as a `.md` file.
pub(super) fn send_one_markdown_footer(
    cfg: &TelegramConfig,
    chat_id: i64,
    text: &str,
    markup: Option<Value>,
    footer_html: Option<&str>,
) {
    let Some(token) = bot_token(cfg) else {
        return;
    };
    let body = sanitize_full(text, &[&token]);
    let chunks = crate::telegram_health::split_markdown(&body, crate::telegram_health::CHUNK_LIMIT);
    if crate::telegram_health::should_send_document(chunks.len()) {
        let first = chunks.first().cloned().unwrap_or_default();
        let caption: String = first.chars().take(200).collect();
        match send_document(
            cfg,
            &token,
            chat_id,
            "reply.md",
            body.as_bytes(),
            &format!("{caption}… (full reply attached)"),
        ) {
            Ok(()) => {
                if let Some(footer) = footer_html {
                    let _ = send_message_mode(cfg, &token, chat_id, footer, None, Some("HTML"));
                }
                return;
            }
            Err(e) => tracing::warn!("telegram sendDocument failed ({e}); sending chunks"),
        }
    }
    let n = chunks.len();
    for (i, chunk) in chunks.into_iter().enumerate() {
        let last = i + 1 == n;
        let m = if last { markup.clone() } else { None };
        let mut html = markdown_to_telegram_html(&chunk);
        if last {
            if let Some(footer) = footer_html {
                html = format!("{html}\n{footer}");
            }
        }
        match send_message_mode(cfg, &token, chat_id, &html, m.clone(), Some("HTML")) {
            Err(e) if e.starts_with("HTTP 400") => {
                tracing::warn!("telegram rejected HTML formatting; resending as plain text");
                let _ = send_message_mode(cfg, &token, chat_id, &chunk, m, None);
            }
            _ => {}
        }
    }
}

pub(super) fn send_document(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    filename: &str,
    content: &[u8],
    caption: &str,
) -> std::result::Result<(), String> {
    let url = format!("{}/bot{}/sendDocument", api_base(cfg), token);
    let (ct, body) = crate::telegram_health::multipart_document_in(
        chat_id,
        current_thread(),
        filename,
        content,
        caption,
    );
    crate::util::ureq_agent(SEND_HTTP_TIMEOUT)
        .post(&url)
        .set("Content-Type", &ct)
        .send_bytes(&body)
        .map(|_| ())
        .map_err(|e| redact(&e.to_string(), token))
}

/// Send `text` to every allowed chat right away (not batched), optionally
/// with an inline "Run doctor" button. Used for GitHub auth/expiry alerts.
pub fn send_alert(cfg: &TelegramConfig, text: &str, doctor_button: bool) -> bool {
    let Some(token) = bot_token(cfg) else {
        return false;
    };
    let chats = allowed_chats(cfg);
    if chats.is_empty() {
        return false;
    }
    let prefix = if cfg.prefix.is_empty() {
        "atr:"
    } else {
        cfg.prefix.as_str()
    };
    let body = sanitize(&format!("{prefix} {text}"), &[&token]);
    let markup = doctor_button.then(doctor_markup);
    for chat in chats {
        let _ = send_message_mode(cfg, &token, chat, &body, markup.clone(), None);
    }
    true
}

/// Synchronously send one alert line to a single Telegram `chat_id` in one
/// HTTP attempt (no in-call retry sleeps, so a hub tick is never stalled).
///
/// Splits retryable failures (DNS, connect, 429, 5xx) from permanent or
/// ambiguous failures (4xx, read/write timeouts after send) so outbox callers
/// never duplicate an alert whose delivery is unknown.
pub fn send_alert_to_chat_once(
    cfg: &TelegramConfig,
    chat_id: i64,
    text: &str,
) -> crate::notify::DeliveryOutcome {
    send_alert_to_chat_once_timeout(cfg, chat_id, text, SEND_HTTP_TIMEOUT)
}

pub(crate) fn send_alert_to_chat_once_timeout(
    cfg: &TelegramConfig,
    chat_id: i64,
    text: &str,
    timeout: Duration,
) -> crate::notify::DeliveryOutcome {
    let Some(token) = bot_token(cfg) else {
        return crate::notify::DeliveryOutcome::PermanentOrAmbiguous(
            "telegram bot token unset".into(),
        );
    };
    let prefix = if cfg.prefix.is_empty() {
        "atr:"
    } else {
        cfg.prefix.as_str()
    };
    let body = sanitize(&format!("{prefix} {text}"), &[&token]);
    let url = format!("{}/bot{}/sendMessage", api_base(cfg), token);
    let payload = json!({
        "chat_id": chat_id,
        "text": body,
        "disable_web_page_preview": true,
    });
    let agent = crate::util::ureq_agent(timeout);
    match classify_send(agent.post(&url).send_json(payload)) {
        SendOutcome::Sent => crate::notify::DeliveryOutcome::Delivered,
        SendOutcome::Retry { msg, after } => crate::notify::DeliveryOutcome::Retryable {
            msg: redact(&msg, &token),
            retry_after_secs: after.map(|d| d.as_secs()),
        },
        SendOutcome::Fatal(msg) => {
            crate::notify::DeliveryOutcome::PermanentOrAmbiguous(redact(&msg, &token))
        }
    }
}

pub fn doctor_markup() -> Value {
    json!({"inline_keyboard": [[{"text": "Run doctor", "callback_data": "doctor"}]]})
}

pub fn cancel_markup(key: &str) -> Value {
    json!({"inline_keyboard": [[{"text": "Cancel", "callback_data": format!("cx:{key}")}]]})
}

thread_local! {
    static OUT_THREAD: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// Topic the current send belongs to (set by [`with_thread`]).
pub(super) fn current_thread() -> Option<i64> {
    OUT_THREAD.with(|t| t.get())
}

/// Run `f` so every `sendMessage` / `sendDocument` inside it targets `thread`.
pub(super) fn with_thread<T>(thread: Option<i64>, f: impl FnOnce() -> T) -> T {
    let prev = OUT_THREAD.with(|t| t.replace(thread));
    let out = f();
    OUT_THREAD.with(|t| t.set(prev));
    out
}

/// Minimum gap between `sendMessageDraft` calls for one draft.
pub(super) const DRAFT_INTERVAL: Duration = Duration::from_secs(1);

/// Set once Telegram answers 400/404 to `sendMessageDraft` (older Bot API or
/// stub); streaming then stays off until restart and callers use the interim
/// message instead.
static DRAFTS_UNSUPPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(super) fn drafts_supported() -> bool {
    !DRAFTS_UNSUPPORTED.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub(super) fn reset_drafts_supported() {
    DRAFTS_UNSUPPORTED.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// True when a draft update may go out now (>= 1s since the last one).
pub(super) fn draft_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= DRAFT_INTERVAL)
}

pub(super) fn draft_payload(
    chat_id: i64,
    draft_id: i64,
    text: &str,
    parse_mode: Option<&str>,
    thread: Option<i64>,
) -> Value {
    let mut p = json!({ "chat_id": chat_id, "draft_id": draft_id, "text": text });
    if let Some(pm) = parse_mode {
        p["parse_mode"] = json!(pm);
    }
    if let Some(t) = thread {
        p["message_thread_id"] = json!(t);
    }
    p
}

/// `sendMessageDraft` (Bot API 9.3+, private chats): streams `text` into an
/// ephemeral draft. `draft_id` must be non-zero and stable for one stream.
/// Throttled to one call per second via `last`. Returns `true` when the draft
/// was sent; `false` means skipped (throttled), unsupported or failed, so the
/// caller keeps using the interim message.
pub(super) fn send_message_draft(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    draft_id: i64,
    text: &str,
    parse_mode: Option<&str>,
    last: &mut Option<Instant>,
) -> bool {
    let now = Instant::now();
    if draft_id == 0 || !drafts_supported() || !draft_due(*last, now) {
        return false;
    }
    *last = Some(now);
    let url = format!("{}/bot{}/sendMessageDraft", api_base(cfg), token);
    let payload = draft_payload(chat_id, draft_id, text, parse_mode, current_thread());
    match crate::util::ureq_agent(Duration::from_secs(10))
        .post(&url)
        .send_json(payload)
    {
        Ok(_) => true,
        Err(ureq::Error::Status(code, _)) => {
            if code == 400 || code == 404 {
                DRAFTS_UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            tracing::debug!("telegram sendMessageDraft HTTP {code}; using interim message");
            false
        }
        Err(e) => {
            tracing::debug!(
                "telegram sendMessageDraft failed: {}",
                redact(&e.to_string(), token)
            );
            false
        }
    }
}

pub(super) fn send_message(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    text: &str,
    markup: Option<Value>,
) -> Result<()> {
    let _ = send_message_mode(cfg, token, chat_id, text, markup, None);
    Ok(())
}

pub(super) fn send_message_mode(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    text: &str,
    markup: Option<Value>,
    parse_mode: Option<&str>,
) -> std::result::Result<Option<i64>, String> {
    let url = format!("{}/bot{}/sendMessage", api_base(cfg), token);
    let mut payload = json!({
        "chat_id": chat_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    if let Some(m) = markup {
        payload["reply_markup"] = m;
    }
    if let Some(pm) = parse_mode {
        payload["parse_mode"] = json!(pm);
    }
    if let Some(t) = current_thread() {
        payload["message_thread_id"] = json!(t);
    }
    let agent = crate::util::ureq_agent(SEND_HTTP_TIMEOUT);
    let mut message_id = None;
    retry_send(
        &SendPolicy::default(),
        token,
        || match agent.post(&url).send_json(payload.clone()) {
            Ok(resp) => {
                message_id = resp
                    .into_json::<Value>()
                    .ok()
                    .and_then(|v| v.pointer("/result/message_id").and_then(|n| n.as_i64()));
                SendOutcome::Sent
            }
            Err(e) => classify_send(Err(e)),
        },
        std::thread::sleep,
    )?;
    Ok(message_id)
}

pub(super) fn chat_action_payload(chat_id: i64, action: &str) -> Option<Value> {
    let action = match action {
        "typing" | "upload_document" => action,
        _ => return None,
    };
    Some(json!({ "chat_id": chat_id, "action": action }))
}

/// `sendChatAction`. `typing` lasts about 5 seconds; callers pulse it.
pub(super) fn send_chat_action(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    action: &str,
) -> bool {
    let Some(payload) = chat_action_payload(chat_id, action) else {
        return false;
    };
    let url = format!("{}/bot{}/sendChatAction", api_base(cfg), token);
    match crate::util::ureq_agent(Duration::from_secs(10))
        .post(&url)
        .send_json(payload)
    {
        Ok(_) => true,
        Err(e) => {
            tracing::debug!(
                "telegram chat action failed: {}",
                redact(&e.to_string(), token)
            );
            false
        }
    }
}

pub(super) fn delete_message(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    message_id: i64,
) -> bool {
    let url = format!("{}/bot{}/deleteMessage", api_base(cfg), token);
    let payload = json!({ "chat_id": chat_id, "message_id": message_id });
    match crate::util::ureq_agent(Duration::from_secs(10))
        .post(&url)
        .send_json(payload)
    {
        Ok(_) => true,
        Err(e) => {
            tracing::debug!("telegram delete failed: {}", redact(&e.to_string(), token));
            false
        }
    }
}

/// Edit a previously sent message's text (single attempt; best effort).
pub(super) fn edit_message(
    cfg: &TelegramConfig,
    token: &str,
    chat_id: i64,
    message_id: i64,
    text: &str,
    markup: Option<Value>,
    parse_mode: Option<&str>,
) -> bool {
    let url = format!("{}/bot{}/editMessageText", api_base(cfg), token);
    let mut payload = json!({
        "chat_id": chat_id,
        "message_id": message_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    if let Some(m) = markup {
        payload["reply_markup"] = m;
    }
    if let Some(pm) = parse_mode {
        payload["parse_mode"] = json!(pm);
    }
    match crate::util::ureq_agent(SEND_HTTP_TIMEOUT)
        .post(&url)
        .send_json(payload)
    {
        Ok(_) => true,
        Err(e) => {
            tracing::warn!("telegram edit failed: {}", redact(&e.to_string(), token));
            false
        }
    }
}

/// Prefix marking the assistant's interim "thinking" message.
pub const INTERIM_PREFIX: &str = "⏳";

/// Shown when `[telegram.agent] name` is empty.
const THINKING_NAME_FALLBACK: &str = "Atr";

/// `meta` key: an answer reached this chat while no "thinking" message was up
/// (unix seconds).
fn answered_meta_key(chat: i64) -> String {
    format!("{}:answered", interim_meta_key(chat))
}

/// `meta` key: the hub handed a turn of this chat to a worker and has not
/// sent its "thinking" message yet (unix seconds).
fn routed_meta_key(chat: i64) -> String {
    format!("{}:routed", interim_meta_key(chat))
}

/// Hub side (#540): a turn of `chat` goes to a worker now. The marker is
/// `<unix secs>:<n>`, its own value per turn.
pub(super) fn note_turn_routed(shared: &Shared, chat: i64) -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = Timestamp::now().as_second();
    let turn = format!("{now}:{n}");
    let _ = shared.db.meta_set(&routed_meta_key(chat), &turn);
    turn
}

/// Drop the routed marker of `chat` while it is still `turn` (`None`: only
/// when there is none to drop). A marker a newer turn stored meanwhile stays.
pub(super) fn clear_turn_routed(shared: &Shared, chat: i64, turn: Option<&str>) {
    let Some(turn) = turn else {
        return;
    };
    let key = routed_meta_key(chat);
    if shared.db.meta_get(&key).ok().flatten().as_deref() == Some(turn) {
        let _ = shared.db.meta_delete(&key);
    }
}

/// The turn of `chat` handed to a worker within [`ANSWER_FIRST_SECS`] whose
/// "thinking" message has not gone out, if any.
pub(super) fn routed_turn(shared: &Shared, chat: i64) -> Option<String> {
    let v = shared.db.meta_get(&routed_meta_key(chat)).ok().flatten()?;
    let at: i64 = v.split(':').next()?.parse().ok()?;
    (Timestamp::now().as_second() - at <= ANSWER_FIRST_SECS).then_some(v)
}

/// How long an answer that came first stops a late "thinking" message.
const ANSWER_FIRST_SECS: i64 = 60;

/// Hub side (#540): the answer of the routed turn `turn` went out before
/// the "thinking" message for it was recorded. That message is not left up.
pub(super) fn note_answer_before_interim(shared: &Shared, chat: i64, turn: &str) {
    let _ = shared.db.meta_set(&answered_meta_key(chat), turn);
}

/// `meta` key: `<message id>:<turn>`, the routed turn the "thinking"
/// message recorded under [`interim_meta_key`] was sent for (#540).
fn interim_turn_key(chat: i64) -> String {
    format!("{}:turn", interim_meta_key(chat))
}

/// Hub side (#540): the "thinking" message of `chat` that is up now, when it
/// was sent for routed turn `turn`.
pub(super) fn interim_of_turn(shared: &Shared, chat: i64, turn: &str) -> Option<i64> {
    let (id, _, _) = interim_get(shared, chat)?;
    let v = shared.db.meta_get(&interim_turn_key(chat)).ok().flatten()?;
    let (tid, t) = v.split_once(':')?;
    (tid.parse::<i64>().ok()? == id && t == turn).then_some(id)
}

/// True (once) when the answer of turn `turn` came first.
pub(super) fn answer_came_first(shared: &Shared, chat: i64, turn: &str) -> bool {
    let key = answered_meta_key(chat);
    let hit = shared.db.meta_get(&key).ok().flatten().as_deref() == Some(turn);
    if hit {
        let _ = shared.db.meta_delete(&key);
    }
    hit
}

pub(super) fn interim_meta_key(chat: i64) -> String {
    match current_thread() {
        Some(t) => format!("telegram_interim:{chat}:t{t}"),
        None => format!("telegram_interim:{chat}"),
    }
}

/// Short label for a provider: `claude (opus)` or just `claude`.
pub fn provider_label(name: &str, model: &str) -> String {
    let m = model.trim();
    if m.is_empty() || m == name {
        name.to_string()
    } else {
        format!("{name} ({m})")
    }
}

/// Interim line while a turn is in flight. `agent_name` is `[telegram.agent] name`.
/// Provider and model stay off this line. Empty name falls back to "Atr".
pub fn interim_working_text(agent_name: Option<&str>) -> String {
    let name = agent_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(THINKING_NAME_FALLBACK);
    format!("{INTERIM_PREFIX} {name} is thinking…")
}

pub fn configured_agent_name(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap();
    let name = cfg.telegram.agent.name.trim();
    if name.is_empty() {
        THINKING_NAME_FALLBACK.to_string()
    } else {
        name.to_string()
    }
}

pub const INTERIM_QUEUED_TEXT: &str = "⏳ queued behind the current reply…";

pub fn interim_done_text(provider: &str, secs: u64, ok: bool) -> String {
    if ok {
        format!("✓ {provider} · {secs}s")
    } else {
        format!("✗ {provider} · {secs}s")
    }
}

/// Italic footer on the reply itself: `<i>grok · 6s</i>`.
pub fn assistant_footer_html(provider: &str, secs: u64) -> String {
    format!("<i>{} · {secs}s</i>", html_escape(provider))
}

pub(super) fn inflight_provider(shared: &Shared, key: &str) -> Option<String> {
    shared
        .inflight
        .lock()
        .unwrap()
        .get(key)
        .map(|f| f.provider.clone())
        .filter(|p| !p.is_empty())
}

/// Send an outgoing message; interim assistant messages are tracked so they
/// can be edited when a provider is chosen and when the reply arrives.
pub(super) fn send_outgoing(shared: &Shared, cfg: &TelegramConfig, o: Outgoing) -> Delivery {
    let thread = o.thread_id;
    with_thread(thread, || send_outgoing_inner(shared, cfg, o))
}

/// What became of one message sent to a chat (#540).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Telegram took it.
    Sent,
    /// It never reached Telegram (DNS, connect, 429 or 5xx after the
    /// in-call retries): sending it again cannot post it twice.
    NotDelivered,
    /// Refused for good, no bot token, or unknown (a read timeout after the
    /// request went out): sending it again could post it twice.
    Unknown,
}

impl Delivery {
    fn of(r: &std::result::Result<Option<i64>, String>) -> Self {
        match r {
            Ok(_) => Delivery::Sent,
            Err(e) if e.starts_with(NOT_DELIVERED) => Delivery::NotDelivered,
            Err(_) => Delivery::Unknown,
        }
    }
}

fn send_outgoing_inner(shared: &Shared, cfg: &TelegramConfig, o: Outgoing) -> Delivery {
    let Some(token) = bot_token(cfg) else {
        return Delivery::Unknown;
    };
    let mut text = o.text;
    let interim = text.starts_with(INTERIM_PREFIX);
    // A plain "… is thinking…" line takes this bot's agent name; a queued
    // line or the hub's state of a turn (#525) is shown as it is.
    if interim && is_working_text(&text) {
        text = interim_working_text(Some(&configured_agent_name(shared)));
    }
    // The turn this "thinking" message is for, when the hub routed one.
    let turn = if interim {
        routed_turn(shared, o.chat_id)
    } else {
        None
    };
    if let Some(mid) = o.edit_message_id {
        let edited = if let Some(html) = text.strip_prefix(HTML_MARK) {
            let body = sanitize_full(html, &[&token]);
            edit_message(
                cfg,
                &token,
                o.chat_id,
                mid,
                &body,
                o.markup.clone(),
                Some("HTML"),
            ) || {
                let plain = body.replace(['<', '>'], " ");
                edit_message(cfg, &token, o.chat_id, mid, &plain, o.markup, None)
            }
        } else {
            let body = sanitize(&text, &[&token]);
            edit_message(cfg, &token, o.chat_id, mid, &body, o.markup, None)
        };
        // A Confirm card edited to "queued <key>": a reply to it is a
        // follow-up on that task, as for a new message.
        if let (true, Some(key)) = (edited, o.task_key.as_deref()) {
            bind_task_message(shared, o.chat_id, mid, key);
        }
        if interim {
            // A "thinking" message is up (edited): no turn waits for one.
            clear_turn_routed(shared, o.chat_id, turn.as_deref());
        }
        return if edited {
            Delivery::Sent
        } else {
            Delivery::Unknown
        };
    }
    if let Some(html) = text.strip_prefix(HTML_MARK) {
        let body = sanitize_full(html, &[&token]);
        let sent = send_message_mode(
            cfg,
            &token,
            o.chat_id,
            &body,
            o.markup.clone(),
            Some("HTML"),
        );
        let mid = match sent {
            Err(e) if e.starts_with("HTTP 400") => {
                let plain = body.replace(['<', '>'], " ");
                send_message_mode(cfg, &token, o.chat_id, &plain, o.markup, None)
            }
            other => other,
        };
        if let (Some(key), Ok(Some(id))) = (o.task_key.as_deref(), &mid) {
            bind_task_message(shared, o.chat_id, *id, key);
        }
        return Delivery::of(&mid);
    }
    if let Some(t) = turn.as_deref() {
        if answer_came_first(shared, o.chat_id, t) {
            // Its answer is already in the chat: no "thinking" under it.
            clear_turn_routed(shared, o.chat_id, turn.as_deref());
            disarm_typing(o.chat_id);
            return Delivery::Sent;
        }
    }
    let body = sanitize(&text, &[&token]);
    let markup = if interim && o.markup.is_none() {
        Some(cancel_markup(&assistant_task_key(o.chat_id)))
    } else {
        o.markup
    };
    if interim {
        arm_typing(o.chat_id);
        let _ = send_chat_action(cfg, &token, o.chat_id, "typing");
        mark_typing_sent(o.chat_id, Instant::now());
    }
    let mid = send_message_mode(cfg, &token, o.chat_id, &body, markup, None);
    if let (Some(key), Ok(Some(id))) = (o.task_key.as_deref(), &mid) {
        bind_task_message(shared, o.chat_id, *id, key);
    }
    if interim {
        if let Ok(Some(id)) = mid {
            let now = Timestamp::now().as_second();
            let _ = shared
                .db
                .meta_set(&interim_meta_key(o.chat_id), &format!("{id}:{now}:{body}"));
            if let Some(t) = turn.as_deref() {
                let _ = shared
                    .db
                    .meta_set(&interim_turn_key(o.chat_id), &format!("{id}:{t}"));
            }
            clear_turn_routed(shared, o.chat_id, turn.as_deref());
            // The answer may have landed while this was being sent: take
            // the message down again.
            if turn
                .as_deref()
                .is_some_and(|t| answer_came_first(shared, o.chat_id, t))
            {
                let _ = shared.db.meta_set(&interim_meta_key(o.chat_id), "");
                disarm_typing(o.chat_id);
                delete_message(cfg, &token, o.chat_id, id);
            }
        } else {
            clear_turn_routed(shared, o.chat_id, turn.as_deref());
        }
    }
    Delivery::of(&mid)
}

/// The plain interim line, `⏳ <name> is thinking…`, with any agent name.
pub fn is_working_text(text: &str) -> bool {
    text.starts_with(INTERIM_PREFIX) && text.trim_end().ends_with(" is thinking…")
}

/// #525, hub side: the "thinking" message this bot has up in `chat` (topic
/// `thread`): its id and text.
pub fn hub_interim(shared: &Shared, chat: i64, thread: Option<i64>) -> Option<(i64, String)> {
    with_thread(thread, || interim_get(shared, chat)).map(|(id, _, text)| (id, text))
}

/// #525, hub side: show `text` on that "thinking" message in place, with
/// `markup` (its Cancel button). False when none is up or the edit failed.
pub fn edit_hub_interim(
    shared: &Shared,
    chat: i64,
    thread: Option<i64>,
    text: &str,
    markup: Option<Value>,
) -> bool {
    with_thread(thread, || {
        let Some((id, t, _)) = interim_get(shared, chat) else {
            return false;
        };
        let cfg = shared.config.read().unwrap().telegram.clone();
        let Some(token) = bot_token(&cfg) else {
            return false;
        };
        let body = sanitize(text, &[&token]);
        if !edit_message(&cfg, &token, chat, id, &body, markup, None) {
            return false;
        }
        let _ = shared
            .db
            .meta_set(&interim_meta_key(chat), &format!("{id}:{t}:{body}"));
        true
    })
}

/// #525, hub side: send a message a worker answered outside a chat update.
pub fn send_from_hub(shared: &Shared, o: Outgoing) {
    let cfg = shared.config.read().unwrap().telegram.clone();
    send_outgoing(shared, &cfg, o);
}

pub(super) fn interim_get(shared: &Shared, chat: i64) -> Option<(i64, i64, String)> {
    let v = shared.db.meta_get(&interim_meta_key(chat)).ok().flatten()?;
    let mut it = v.splitn(3, ':');
    let id = it.next()?.parse().ok()?;
    let t = it.next()?.parse().ok()?;
    Some((id, t, it.next().unwrap_or("").to_string()))
}

/// Called by the scheduler once a provider is picked for an assistant turn.
pub fn assistant_started(shared: &Shared, key: &str, provider: &str) {
    with_thread(thread_from_assistant_key(key), || {
        assistant_started_inner(shared, key, provider)
    });
}

fn assistant_started_inner(shared: &Shared, key: &str, provider: &str) {
    let Some(chat) = chat_from_assistant_key(key) else {
        return;
    };
    let cfg = shared.config.read().unwrap().telegram.clone();
    let Some(token) = bot_token(&cfg) else {
        return;
    };
    let Some((id, t, old)) = interim_get(shared, chat) else {
        return;
    };
    let _ = provider;
    let text = interim_working_text(Some(&configured_agent_name(shared)));
    if old != text
        && edit_message(
            &cfg,
            &token,
            chat,
            id,
            &text,
            Some(cancel_markup(key)),
            None,
        )
    {
        let _ = shared
            .db
            .meta_set(&interim_meta_key(chat), &format!("{id}:{t}:{text}"));
    }
}

/// Remove the thinking bubble. Returns provider label and elapsed seconds so the
/// reply can carry `<i>provider · Ns</i>`. If delete fails, edit the bubble to
/// the short done line so it does not stay on "thinking".
pub(super) fn finish_interim(
    shared: &Shared,
    cfg: &TelegramConfig,
    chat: i64,
    provider: Option<&str>,
    ok: bool,
) -> Option<(String, u64)> {
    let Some((id, t, _)) = interim_get(shared, chat) else {
        disarm_typing(chat);
        return None;
    };
    let _ = shared.db.meta_set(&interim_meta_key(chat), "");
    disarm_typing(chat);
    let secs = (Timestamp::now().as_second() - t).max(0) as u64;
    let provider = provider.unwrap_or("assistant").to_string();
    let Some(token) = bot_token(cfg) else {
        return Some((provider, secs));
    };
    if !delete_message(cfg, &token, chat, id) {
        let text = interim_done_text(&provider, secs, ok);
        edit_message(cfg, &token, chat, id, &text, None, None);
    }
    Some((provider, secs))
}

/// Per-attempt HTTP timeout for sendMessage. Generous because a read timeout is
/// ambiguous (the message may already be posted) and is never retried.
pub(super) const SEND_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Retry policy for Telegram sends: a few attempts, exponential backoff, bounded total time.
#[derive(Debug, Clone)]
pub(crate) struct SendPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Upper bound on time spent sleeping between attempts.
    pub max_total_sleep: Duration,
}

impl Default for SendPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            max_total_sleep: Duration::from_secs(30),
        }
    }
}

/// Start of the error of a send that never reached Telegram after its
/// retries ([`Delivery::NotDelivered`]).
pub(crate) const NOT_DELIVERED: &str = "not delivered: ";

#[derive(Debug)]
pub(crate) enum SendOutcome {
    Sent,
    /// Not delivered: DNS/connect error, 5xx, 429 (optional retry_after).
    Retry {
        msg: String,
        after: Option<Duration>,
    },
    /// Permanent or ambiguous (4xx, read timeout after send): do not retry.
    Fatal(String),
}

pub(crate) fn classify_send(r: std::result::Result<ureq::Response, ureq::Error>) -> SendOutcome {
    match r {
        Ok(_) => SendOutcome::Sent,
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            classify_status(code, &body)
        }
        Err(ureq::Error::Transport(t)) => classify_transport(t.kind(), t.to_string()),
    }
}

/// Retry only when the request clearly never reached Telegram (DNS / connect).
/// I/O errors such as "timed out reading response" may follow a delivered
/// message, so retrying them would double-post.
pub(crate) fn classify_transport(kind: ureq::ErrorKind, msg: String) -> SendOutcome {
    match kind {
        ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
            SendOutcome::Retry { msg, after: None }
        }
        _ => SendOutcome::Fatal(format!("{msg} (delivery unknown; not retried)")),
    }
}

pub(crate) fn classify_status(code: u16, body: &str) -> SendOutcome {
    let msg = format!(
        "HTTP {code}: {}",
        body.chars().take(300).collect::<String>()
    );
    if code == 429 {
        let after = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|v| {
                v.pointer("/parameters/retry_after")
                    .and_then(|n| n.as_u64())
            })
            .map(Duration::from_secs);
        SendOutcome::Retry { msg, after }
    } else if (500..600).contains(&code) {
        SendOutcome::Retry { msg, after: None }
    } else {
        SendOutcome::Fatal(msg)
    }
}

/// Run `attempt` until it succeeds, fails permanently, or the policy is exhausted.
/// Returns the number of attempts on success, or the last error (redacted).
pub(crate) fn retry_send(
    policy: &SendPolicy,
    token: &str,
    mut attempt: impl FnMut() -> SendOutcome,
    mut sleep: impl FnMut(Duration),
) -> std::result::Result<u32, String> {
    let mut slept = Duration::ZERO;
    let mut n = 0u32;
    loop {
        n += 1;
        match attempt() {
            SendOutcome::Sent => {
                if n > 1 {
                    tracing::info!("telegram send succeeded on attempt {n}");
                }
                return Ok(n);
            }
            SendOutcome::Fatal(m) => {
                let m = redact(&m, token);
                tracing::warn!("telegram send failed (not retryable): {m}");
                return Err(m);
            }
            SendOutcome::Retry { msg, after } => {
                let m = redact(&msg, token);
                let backoff = policy
                    .base_delay
                    .saturating_mul(1u32 << (n - 1).min(16))
                    .min(policy.max_delay);
                let delay = after.unwrap_or(backoff);
                if n >= policy.max_attempts || slept + delay > policy.max_total_sleep {
                    tracing::warn!("telegram send failed after {n} attempt(s): {m}");
                    return Err(format!("{NOT_DELIVERED}{m}"));
                }
                tracing::warn!(
                    "telegram send attempt {n}/{} failed: {m}; retrying in {:?}",
                    policy.max_attempts,
                    delay
                );
                sleep(delay);
                slept += delay;
            }
        }
    }
}

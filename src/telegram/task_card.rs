//! Rich task card (`/task`), `/diff`, direct task-reply delivery and the
//! `tk:`/`df:`/`dl:`/`rt:`/`cn:` buttons. Every callback value stays within
//! Telegram's 64-byte limit: long task keys go through a short hashed token.

use super::format::{join_dot, nonempty};
use super::*;
use crate::app::{ConfigHandle, FleetState};
use crate::db::{Db, Task};

/// Inline diffs up to this many bytes (escaped) go in an expandable quote;
/// bigger ones go out as a `.diff` document.
pub(super) const DIFF_INLINE_MAX: usize = 2500;
const RESULT_PREVIEW: usize = 600;
const RESULT_QUOTE_AT: usize = 300;
const CALLBACK_MAX: usize = 64;

fn outgoing(chat: i64, text: String, markup: Option<Value>, edit: Option<i64>) -> Outgoing {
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

fn token_meta(token: &str) -> String {
    format!("tg_cbk:{token}")
}

fn short_token(key: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// `callback_data` for `prefix` + task `key`, always at most 64 bytes. Keys
/// that do not fit are stored in `meta` under a short token (`prefix:#<16 hex>`).
pub(super) fn cb_data(db: &Db, prefix: &str, key: &str) -> Option<String> {
    if key.is_empty() || key.chars().any(|c| c.is_control()) {
        return None;
    }
    let direct = format!("{prefix}:{key}");
    if direct.len() <= CALLBACK_MAX && !key.starts_with('#') {
        return Some(direct);
    }
    let token = short_token(key);
    let data = format!("{prefix}:#{token}");
    if data.len() > CALLBACK_MAX {
        return None;
    }
    db.meta_set(&token_meta(&token), key).ok()?;
    Some(data)
}

/// `data` is one of the task card's own buttons (#447 part 2: `tk`, `df`,
/// `dl`, `rt`, `cn`, `pr`, `sp`) for task `key`, as [`cb_data`] makes it.
pub(crate) fn task_button_ok(data: &str, key: &str) -> bool {
    let Some((prefix, rest)) = data.split_once(':') else {
        return false;
    };
    matches!(prefix, "tk" | "df" | "dl" | "rt" | "cn" | "pr" | "sp")
        && !key.is_empty()
        && (rest == key || rest.strip_prefix('#') == Some(short_token(key).as_str()))
}

/// Inverse of [`cb_data`] for the part after `prefix:`.
pub(super) fn resolve_cb_key(db: &Db, rest: &str) -> Option<String> {
    if let Some(token) = rest.strip_prefix('#') {
        if token.len() != 16 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        return db
            .meta_get(&token_meta(token))
            .ok()
            .flatten()
            .filter(|k| !k.is_empty());
    }
    (!rest.is_empty()).then(|| rest.to_string())
}

/// (files, added, removed, per-file lines) from a unified diff.
pub(super) fn diffstat(diff: &str) -> (usize, usize, usize, Vec<(String, usize, usize)>) {
    let mut files: Vec<(String, usize, usize)> = Vec::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let name = rest.split(" b/").last().unwrap_or(rest).trim().to_string();
            files.push((name, 0, 0));
        } else if let Some(f) = files.last_mut() {
            if line.starts_with('+') && !line.starts_with("+++") {
                f.1 += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                f.2 += 1;
            }
        }
    }
    let add = files.iter().map(|f| f.1).sum();
    let del = files.iter().map(|f| f.2).sum();
    (files.len(), add, del, files)
}

fn secrets_for(config: &ConfigHandle) -> Vec<String> {
    let cfg = config.snapshot();
    crate::dashboard::collect_secrets_with_path(&cfg, Some(&config.path))
}

fn redact_all(config: &ConfigHandle, text: &str) -> String {
    crate::dashboard::redact_secret_values(text, &secrets_for(config))
}

/// `outcome` is the last run's: a resting proof lane without a PASS (#685)
/// gets no ✅.
fn status_icon(t: &Task, outcome: Option<&str>) -> &'static str {
    let not_passed = outcome
        .and_then(crate::lane_verdict::Verdict::from_outcome)
        .is_some();
    match t.status.as_str() {
        "waiting" | "done" if not_passed => "⚠️",
        "running" => "🟡",
        "queued" | "held" => "⏳",
        "failed" | "needs_attention" | "stalled" => "⚠️",
        _ => "✅",
    }
}

fn is_failed_status(s: &str) -> bool {
    matches!(s, "failed" | "needs_attention" | "stalled")
}

fn result_text_of(db: &Db, t: &Task) -> String {
    if t.result_text.trim().is_empty() {
        crate::output::last_text(db, &t.key)
    } else {
        t.result_text.clone()
    }
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!(
            "{}…",
            s.chars().take(n.saturating_sub(1)).collect::<String>()
        )
    }
}

fn is_http_url(u: &str) -> bool {
    (u.starts_with("https://") || u.starts_with("http://")) && !u.contains(['"', '<', '>', ' '])
}

fn button(text: &str, data: Option<String>) -> Option<Value> {
    data.map(|d| json!({"text": text, "callback_data": d}))
}

fn keyboard(rows: Vec<Vec<Option<Value>>>) -> Option<Value> {
    let rows: Vec<Vec<Value>> = rows
        .into_iter()
        .map(|r| r.into_iter().flatten().collect::<Vec<_>>())
        .filter(|r| !r.is_empty())
        .collect();
    (!rows.is_empty()).then(|| json!({"inline_keyboard": rows}))
}

/// The HTML body (with `HTML_MARK`) and contextual buttons for `/task <key>`.
pub(super) fn task_card(
    config: &ConfigHandle,
    db: &Db,
    key: &str,
) -> Option<(String, Option<Value>)> {
    task_card_with(config, db, key, "", false)
}

/// [`task_card`], using `fresh` as the result text when the stored row has none
/// yet (the stored row may predate the capture).
fn task_card_with(
    config: &ConfigHandle,
    db: &Db,
    key: &str,
    fresh: &str,
    delivered: bool,
) -> Option<(String, Option<Value>)> {
    let cfg = config.snapshot();
    let tz = &cfg.display_timezone;
    let t = db.get_task(key).ok().flatten()?;
    let last = db
        .list_runs(Some(key))
        .ok()
        .and_then(|r| r.into_iter().last());
    let status = status::display_status(&t.status).to_string();
    let stored = result_text_of(db, &t);
    let result_raw = redact_all(
        config,
        if stored.trim().is_empty() {
            fresh.trim()
        } else {
            stored.trim()
        },
    );
    let proof = proof_verdict(&cfg, &t, &result_raw, delivered);
    let mut out = match &proof {
        Some(v) => format!(
            "{} <b>Proof {}</b> · <code>{}</code>",
            if v.pass { "🧪" } else { "❌" },
            v.head(),
            html_escape(key)
        ),
        None => format!(
            "{} <code>{}</code> — {}",
            status_icon(&t, last.as_ref().and_then(|r| r.outcome.as_deref())),
            html_escape(key),
            html_escape(&status)
        ),
    };
    if t.check_only {
        out.push_str(" · check-only");
    }
    out.push('\n');
    let repo = cfg.task_repo_name(&t);
    let provider = match (
        t.provider.as_deref().and_then(nonempty),
        nonempty(&t.model_override),
    ) {
        (Some(p), Some(m)) => format!("{p} ({m})"),
        (Some(p), None) => p.to_string(),
        (None, _) => String::new(),
    };
    let bits = join_dot(&[
        nonempty(&repo).unwrap_or(""),
        nonempty(&t.role).unwrap_or(""),
        &provider,
    ]);
    if !bits.is_empty() {
        out.push_str(&format!("{}\n", html_escape(&bits)));
    }
    if let Some(title) = nonempty(&t.title) {
        out.push_str(&format!("{}\n", html_escape(&redact_all(config, title))));
    }
    if let Some(labels) = nonempty(&t.labels) {
        out.push_str(&format!("labels {}\n", html_escape(labels)));
    }
    if let Some(parent) = t.parent_key.as_deref().and_then(nonempty) {
        out.push_str(&format!("parent <code>{}</code>\n", html_escape(parent)));
    }
    if t.shadow {
        out.push_str("shadow\n");
    }
    out.push_str(&format!(
        "updated {}\n",
        html_escape(&tz.format_str(&t.updated))
    ));
    if let Some(r) = &last {
        let ended = tz.format_opt(r.ended.as_deref());
        out.push_str(&format!(
            "Last run {}\n",
            html_escape(&join_dot(&[
                r.outcome.as_deref().and_then(nonempty).unwrap_or("-"),
                &ended,
            ]))
        ));
    }
    if let Ok(kids) = db.children_of(key) {
        if !kids.is_empty() {
            out.push_str("\n<b>Children</b>\n");
            for c in kids {
                out.push_str(&format!(
                    "• <code>{}</code> — {}\n",
                    html_escape(&c.key),
                    html_escape(status::display_status(&c.status))
                ));
            }
        }
    }
    let pr = t.result_pr_url.trim();
    if is_http_url(pr) {
        out.push_str(&format!("PR <a href=\"{pr}\">{}</a>\n", html_escape(pr)));
    }
    let (files, add, del, per_file) = diffstat(&t.result_diff);
    if files > 0 {
        out.push_str(&format!(
            "\n<b>Changes</b> ({files} files, +{add} −{del})\n"
        ));
        let lines: Vec<String> = per_file
            .iter()
            .take(8)
            .map(|(n, a, d)| format!("{n} +{a} −{d}"))
            .collect();
        out.push_str(&format!(
            "<pre>{}</pre>\n",
            html_escape(&redact_all(config, &lines.join("\n")))
        ));
        if files > 8 {
            out.push_str(&format!("… {} more files\n", files - 8));
        }
    }
    let text = result_raw;
    if let Some(v) = &proof {
        out.push_str(&format!("\n<b>Verdict:</b> {}\n", html_escape(&v.verdict)));
        if let Some(sum) = &v.summary {
            out.push_str(&format!("{}\n", html_escape(&truncate_chars(sum, 300))));
        }
    }
    if !text.is_empty() {
        let shown = html_escape(&truncate_chars(&text, RESULT_PREVIEW));
        out.push_str(if proof.is_some() {
            "\n<b>Log</b>\n"
        } else {
            "\n<b>Result</b>\n"
        });
        if proof.is_some() || text.chars().count() > RESULT_QUOTE_AT {
            out.push_str(&format!("<blockquote expandable>{shown}</blockquote>\n"));
        } else {
            out.push_str(&format!("{shown}\n"));
        }
    }
    let markup = if proof.is_some() {
        keyboard(vec![vec![
            button("🔁 Re-run", cb_data(db, "rt", key)),
            button("📎 Full Log", cb_data(db, "dl", key)),
            button("🔍 Task", cb_data(db, "tk", key)),
        ]])
    } else {
        card_markup(db, &t, files > 0, is_http_url(pr).then_some(pr))
    };
    Some((format!("{HTML_MARK}{}", out.trim_end()), markup))
}

/// A finished proof / check-only run, read for the result card.
pub(super) struct ProofVerdict {
    pub pass: bool,
    /// `PASS`, `FAIL`, or the agent's own verdict word (`needs_attention`).
    pub verdict: String,
    /// The verdict line as parsed, for the headline (#685).
    pub parsed: Option<crate::lane_verdict::Verdict>,
    pub summary: Option<String>,
}

impl ProofVerdict {
    /// The card's headline word: `FLAKY` and `NOT PROVEN` by name (#685).
    fn head(&self) -> &'static str {
        use crate::lane_verdict::Verdict;
        match self.parsed {
            _ if self.pass => "PASS",
            Some(v @ (Verdict::Flaky | Verdict::NotProven)) => v.as_str(),
            _ => "FAIL",
        }
    }
}

/// Whether `t` is a proof run (check-only, or carrying the proof class label)
/// that has finished; `None` for everything else (incl. still running).
pub(super) fn proof_verdict(
    cfg: &Config,
    t: &Task,
    result: &str,
    delivered: bool,
) -> Option<ProofVerdict> {
    if !delivered && matches!(t.status.as_str(), "running" | "queued" | "held") {
        return None;
    }
    let class = cfg.hub.proof_class_label.trim();
    let labelled = !class.is_empty()
        && t.labels
            .split(',')
            .any(|l| l.trim().eq_ignore_ascii_case(class));
    if !(t.check_only || labelled) {
        return None;
    }
    let mut word: Option<String> = None;
    let mut summary: Option<String> = None;
    for line in result.lines() {
        let l = line.trim();
        let low = l.to_ascii_lowercase();
        if word.is_none() && low.starts_with("verdict:") {
            word = Some(l[8..].trim().to_string()).filter(|w| !w.is_empty());
        } else if summary.is_none() && low.starts_with("summary:") {
            summary = Some(l[8..].trim().to_string()).filter(|w| !w.is_empty());
        }
    }
    let failed = is_failed_status(&t.status);
    // #685: a verdict line is read by the one parser `/status` and the hub
    // use, so FLAKY and NOT PROVEN are not a pass. A proof lane that wrote
    // none proved nothing; another check-only task needs no verdict.
    use crate::lane_verdict::Verdict;
    let parsed = crate::lane_verdict::parse(result);
    let lane = crate::slots::is_proof_lane(cfg, t);
    if parsed.is_some() || (lane && !failed) {
        let (v, line) = parsed.unwrap_or((Verdict::NotProven, "NOT PROVEN".into()));
        let said = line
            .split_once([':', '='])
            .map_or(line.as_str(), |(_, rest)| rest)
            .trim_matches(['_', ' ']);
        return Some(ProofVerdict {
            pass: v == Verdict::Pass && !failed,
            verdict: truncate_chars(said, 80),
            parsed: Some(v),
            summary,
        });
    }
    let pass = match word.as_deref().map(str::to_ascii_lowercase) {
        Some(w) if w.starts_with("pass") || w.starts_with("ok") => !failed,
        Some(w) if w.starts_with("fail") || w.starts_with("needs") => false,
        _ => !failed,
    };
    let verdict = word.map(|w| truncate_chars(&w, 80)).unwrap_or_else(|| {
        if pass {
            "PASS".into()
        } else {
            "FAIL".into()
        }
    });
    Some(ProofVerdict {
        pass,
        verdict,
        parsed: None,
        summary,
    })
}

fn card_markup(db: &Db, t: &Task, has_diff: bool, pr: Option<&str>) -> Option<Value> {
    let key = t.key.as_str();
    let refresh = button("↻ Refresh", cb_data(db, "tk", key));
    let retry = button("🔁 Retry", cb_data(db, "rt", key));
    let output = button("📋 Full Output", cb_data(db, "dl", key));
    let diff = has_diff
        .then(|| button("📄 View Diff", cb_data(db, "df", key)))
        .flatten();
    let pr_btn = match pr {
        Some(u) => Some(json!({"text": "🔗 Open PR ↗", "url": u})),
        // A finished git task with changes can get a PR in one tap (Confirm-gated).
        None if has_diff && t.workspace_kind == "git" && !t.shadow && !t.check_only => {
            button("🚀 Open PR", cb_data(db, "pr", key))
        }
        None => None,
    };
    match t.status.as_str() {
        "running" | "queued" | "held" => keyboard(vec![vec![
            button("🛑 Cancel", cb_data(db, "cn", key)),
            refresh,
        ]]),
        s if is_failed_status(s) => keyboard(vec![vec![retry, output], vec![diff, refresh]]),
        _ => keyboard(vec![vec![diff, pr_btn], vec![retry, output, refresh]]),
    }
}

/// Whether `chat` may see task `key` (assistant sessions belong to one chat).
fn chat_may_see(chat: i64, key: &str) -> bool {
    !is_assistant_key(key) || key == assistant_task_key(chat)
}

pub(super) enum DiffReply {
    Inline(String),
    Document {
        name: String,
        bytes: Vec<u8>,
        caption: String,
    },
    Message(String),
}

/// Decide how to show a task's diff: expandable quote when small, `.diff`
/// document when large. Everything is redacted first.
pub(super) fn diff_reply(config: &ConfigHandle, db: &Db, chat: i64, key: &str) -> DiffReply {
    if key.is_empty() {
        return DiffReply::Message("usage: /diff <key>".into());
    }
    let Some(t) = db.get_task(key).ok().flatten() else {
        return DiffReply::Message(format!("unknown task {key}"));
    };
    if !chat_may_see(chat, key) {
        return DiffReply::Message("that task is not for this chat".into());
    }
    let diff = if !crate::output::has_stored_diff(&t.result_diff) {
        t.worktree
            .as_deref()
            .map(|p| crate::util::blocking_here(|| crate::output::git_diff(Path::new(p))))
            .unwrap_or_default()
    } else {
        t.result_diff.clone()
    };
    if diff.trim() == crate::output::GIT_DIFF_UNAVAILABLE {
        return DiffReply::Message(format!("{key}: {}", crate::output::GIT_DIFF_UNAVAILABLE));
    }
    let diff = redact_all(config, &diff);
    if diff.trim().is_empty() {
        return DiffReply::Message(format!("no diff for {key}"));
    }
    let (files, add, del, _) = diffstat(&diff);
    let head = format!(
        "📄 Diff · <code>{}</code>\n{files} files changed, +{add} −{del}",
        html_escape(key)
    );
    let escaped = html_escape(&diff);
    if escaped.len() <= DIFF_INLINE_MAX {
        return DiffReply::Inline(format!(
            "{HTML_MARK}{head}\n<blockquote expandable><pre><code class=\"language-diff\">{}</code></pre></blockquote>",
            escaped.trim_end()
        ));
    }
    DiffReply::Document {
        name: format!("{}.diff", sanitize_filename(key)),
        bytes: diff.into_bytes(),
        caption: format!("Diff {key}: {files} files, +{add} −{del}"),
    }
}

fn sanitize_filename(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Run a [`DiffReply`]: a message `Outgoing` for inline/errors, or send the
/// document directly and return a short note.
pub(super) fn diff_outgoing(config: &ConfigHandle, db: &Db, chat: i64, key: &str) -> Outgoing {
    match diff_reply(config, db, chat, key) {
        DiffReply::Inline(html) | DiffReply::Message(html) => outgoing(chat, html, None, None),
        DiffReply::Document {
            name,
            bytes,
            caption,
        } => send_doc_note(config, chat, &name, &bytes, &caption),
    }
}

/// Send a file with this process's bot to an allowed chat (the hub's bot
/// sends a worker's file, #447 part 2). False when it was not sent.
pub(crate) fn send_document_to(
    cfg: &TelegramConfig,
    chat: i64,
    name: &str,
    bytes: &[u8],
    caption: &str,
) -> bool {
    match token_for_chat(cfg, chat) {
        Some(token) if served_chats(cfg).contains(&chat) => {
            super::client::send_document(cfg, &token, chat, name, bytes, caption).is_ok()
        }
        _ => false,
    }
}

thread_local! {
    /// Set while a command the hub's bot handed over runs (#447 part 2):
    /// a file is returned to the hub, which sends it with its own token.
    static FORWARD_DOCS: std::cell::RefCell<Option<Vec<crate::hub_chat::Doc>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` keeping every file it would send for the hub; the files come
/// back with what `f` returned. In the returned messages a file stands as
/// [`crate::hub_chat::DOC_MARK`] followed by its index.
pub(crate) fn capturing_docs<T>(f: impl FnOnce() -> T) -> (T, Vec<crate::hub_chat::Doc>) {
    /// Puts the previous capture back also when `f` panics, so a later
    /// send on this thread is not kept for the hub.
    struct Restore(Option<Option<Vec<crate::hub_chat::Doc>>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(prev) = self.0.take() {
                FORWARD_DOCS.with(|d| d.replace(prev));
            }
        }
    }
    let mut restore = Restore(Some(FORWARD_DOCS.with(|d| d.replace(Some(Vec::new())))));
    let out = f();
    let prev = restore.0.take().unwrap_or_default();
    let docs = FORWARD_DOCS.with(|d| d.replace(prev)).unwrap_or_default();
    (out, docs)
}

fn send_doc_note(
    config: &ConfigHandle,
    chat: i64,
    name: &str,
    bytes: &[u8],
    caption: &str,
) -> Outgoing {
    let kept = FORWARD_DOCS.with(|d| {
        d.borrow_mut().as_mut().map(|docs| {
            docs.push(crate::hub_chat::Doc::new(name, caption, bytes));
            docs.len() - 1
        })
    });
    if let Some(i) = kept {
        return outgoing(
            chat,
            format!("{}{i}", crate::hub_chat::DOC_MARK),
            None,
            None,
        );
    }
    let cfg = config.read().telegram.clone();
    let sent = match token_for_chat(&cfg, chat) {
        Some(token) if served_chats(&cfg).contains(&chat) => {
            super::client::send_document(&cfg, &token, chat, name, bytes, caption).is_ok()
        }
        _ => false,
    };
    let text = if sent {
        format!("📎 {name} attached")
    } else {
        format!("could not attach {name}")
    };
    outgoing(chat, text, None, None)
}

/// `/diff <key>` command.
pub(super) fn handle_diff(config: &ConfigHandle, db: &Db, chat: i64, key: &str) -> Outgoing {
    diff_outgoing(config, db, chat, key)
}

fn full_output(config: &ConfigHandle, db: &Db, chat: i64, key: &str) -> Outgoing {
    let Some(t) = db.get_task(key).ok().flatten() else {
        return outgoing(chat, format!("unknown task {key}"), None, None);
    };
    if !chat_may_see(chat, key) {
        return outgoing(chat, "that task is not for this chat".into(), None, None);
    }
    let text = redact_all(config, result_text_of(db, &t).trim());
    if text.is_empty() {
        return outgoing(chat, format!("no output for {key}"), None, None);
    }
    if text.chars().count() <= 3000 {
        return outgoing(chat, format!("{key}\n\n{text}"), None, None);
    }
    send_doc_note(
        config,
        chat,
        &format!("{}.md", sanitize_filename(key)),
        text.as_bytes(),
        &format!("Output {key}"),
    )
}

/// Callbacks `tk:` `df:` `dl:` `rt:` `cn:`. Returns None for other data.
pub(super) fn task_callback(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
) -> Option<Outgoing> {
    let (prefix, rest) = data.split_once(':')?;
    if !matches!(prefix, "tk" | "df" | "dl" | "rt" | "cn" | "pr" | "sp") {
        return None;
    }
    let invalid = || {
        let mut o = outgoing(chat, "that button is not valid".into(), None, None);
        o.callback_toast = Some("Invalid".into());
        o
    };
    let Some(key) = resolve_cb_key(db, rest) else {
        return Some(invalid());
    };
    if db.get_task(&key).ok().flatten().is_none() {
        let mut o = outgoing(chat, format!("unknown task {key}"), None, None);
        o.callback_toast = Some("Unknown".into());
        return Some(o);
    }
    if !chat_may_see(chat, &key) {
        return Some(invalid());
    }
    Some(match prefix {
        "tk" => match task_card(config, db, &key) {
            Some((text, markup)) => {
                let mut o = outgoing(chat, text, markup, message_id);
                o.task_key = None;
                o.callback_toast = Some("Updated".into());
                o
            }
            None => invalid(),
        },
        "df" => diff_outgoing(config, db, chat, &key),
        "dl" => full_output(config, db, chat, &key),
        "pr" => super::commands::propose_pr(config, db, chat, &key),
        "rt" => confirm(
            chat,
            Action::Retry { key: key.clone() },
            &format!("Retry {key}?"),
        ),
        "sp" => {
            let cfg = config.snapshot();
            match super::watch::next_provider(db, &cfg, &key) {
                Some(p) => confirm(
                    chat,
                    Action::RetryOn {
                        key: key.clone(),
                        provider: p.clone(),
                    },
                    &format!("Retry {key} on {p}?"),
                ),
                None => outgoing(chat, "no other provider is available".into(), None, None),
            }
        }
        _ => confirm(
            chat,
            Action::Cancel {
                key: key.clone(),
                force: false,
            },
            &format!("Cancel {key}?"),
        ),
    })
}

/// The chat a Telegram task reports to: `output_spec` parsed as a chat id and
/// checked against the allow-list.
pub(super) fn reply_chat(cfg: &TelegramConfig, task: &Task) -> Option<i64> {
    let chat: i64 = task.output_spec.trim().parse().ok()?;
    served_chats(cfg).contains(&chat).then_some(chat)
}

/// Completion card for a Telegram-started task: summary, diffstat, PR link and
/// action buttons. Built straight from the task so the caller can send it
/// without going through the `[telegram] events` filter.
pub(super) fn task_reply_outgoing(
    config: &ConfigHandle,
    db: &Db,
    task: &Task,
    text: &str,
) -> Option<Outgoing> {
    let cfg = config.read().telegram.clone();
    let chat = reply_chat(&cfg, task)?;
    let mut t = task.clone();
    if t.result_text.trim().is_empty() {
        t.result_text = text.to_string();
    }
    let (body, markup) = match task_card_with(config, db, &t.key, text, true) {
        Some(bm) => bm,
        None => (
            format!("{HTML_MARK}<code>{}</code> finished", html_escape(&t.key)),
            None,
        ),
    };
    let mut o = outgoing(chat, body, markup, None);
    o.task_key = Some(t.key.clone());
    Some(o)
}

/// Deliver a Telegram task's result straight to its chat. Returns false when
/// the task has no valid allowed chat so the caller can fall back.
pub(crate) fn deliver_task_reply(shared: &Shared, task: &Task, text: &str) -> bool {
    let Some(o) = task_reply_outgoing(&shared.config, &shared.db, task, text) else {
        return false;
    };
    let full = shared.config.snapshot();
    // #447 part 2: the hub's bot sends it when this worker has none.
    if crate::hub_report::leave_reply_to_hub(
        &shared.db,
        &shared.fleet,
        &full,
        task,
        &format!("tg:{}", o.chat_id),
        &o.text,
        o.markup.as_ref(),
    ) {
        return true;
    }
    send_outgoing(&shared.config, &shared.db, &full.telegram, o);
    true
}

/// Send a task's reply to the chat that started it (`to`: `tg:<chat>` or
/// `sl:<channel>[/<thread>]`), as [`deliver_task_reply`] and Slack's task
/// reply do. The hub's bot uses it for a worker's reply (#447 part 2, with
/// `task_ref` = `<worker>/<key>` so a reply to it goes back to that worker),
/// and a worker for a reply the hub did not take. What became of it (a
/// Slack post is queued, so it counts as sent).
pub(crate) fn send_task_reply(
    config: &ConfigHandle,
    db: &Db,
    cfg: &Config,
    to: &str,
    text: &str,
    markup: Option<Value>,
    task_ref: &str,
) -> super::Delivery {
    if let Some((chat, thread)) = super::parse_tg_target(to) {
        let mut o = outgoing(chat, text.to_string(), markup, None);
        o.task_key = Some(task_ref.to_string()).filter(|k| !k.is_empty());
        // #447 part 3: an answer for a private-chat topic goes into it.
        o.thread_id = thread;
        send_outgoing(config, db, &cfg.telegram, o)
    } else if let Some(spec) = to.strip_prefix("sl:") {
        match markup {
            // #447 part 3: an assistant's Confirm or a watch card from a
            // worker: Block Kit buttons the hub keeps for that worker.
            Some(m) => send_slack_with_buttons(cfg, spec, text, m),
            None => crate::slack::deliver_task_reply(cfg, spec, text),
        }
        super::Delivery::Sent
    } else {
        super::Delivery::Refused
    }
}

/// Post `text` with `markup`'s buttons to a Slack DM or thread (`spec`:
/// `<channel>[/<thread>]`) with this process's Slack bot token.
fn send_slack_with_buttons(cfg: &Config, spec: &str, text: &str, markup: Value) {
    let Some(token) = crate::slack::bot_token(&cfg.slack) else {
        return;
    };
    let (channel, thread) = match spec.split_once('/') {
        Some((c, t)) => (c, Some(t.to_string())),
        None => (spec, None),
    };
    let o = outgoing(
        crate::slack::slack_chat_id(channel),
        text.to_string(),
        Some(markup),
        None,
    );
    let secrets = crate::slack::secrets_for(&cfg.slack);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let mut so = crate::slack::format::outgoing_to_slack(&o, channel, None, &refs);
    so.thread_ts = thread;
    crate::slack::client::send_outgoing(&cfg.slack, &token, &so);
}

/// A held task reply sent by this worker after all (#447 part 2): no
/// buttons and no task binding (the hub's bot receives taps and replies).
/// True only when it went out (Slack: queued with a bot token).
pub(crate) fn send_task_reply_here(cfg: &Config, to: &str, text: &str) -> bool {
    if let Some((chat, thread)) = super::parse_tg_target(to) {
        return with_thread(thread, || send_tg_here(cfg, chat, text));
    }
    if let Some(spec) = to.strip_prefix("sl:") {
        if crate::slack::bot_token(&cfg.slack).is_none() {
            return false;
        }
        crate::slack::deliver_task_reply(cfg, spec, text);
        return true;
    }
    false
}

/// [`send_task_reply_here`] for one Telegram chat (in the current topic).
fn send_tg_here(cfg: &Config, chat: i64, text: &str) -> bool {
    let tg = &cfg.telegram;
    let Some(token) = token_for_chat(tg, chat) else {
        return false;
    };
    if !served_chats(tg).contains(&chat) {
        return false;
    }
    let sent = match text.strip_prefix(HTML_MARK) {
        Some(html) => {
            let body = sanitize_full(html, &[&token]);
            match super::client::send_message_mode(tg, &token, chat, &body, None, Some("HTML")) {
                Err(e) if e.starts_with("HTTP 400") => {
                    let plain = body.replace(['<', '>'], " ");
                    super::client::send_message_mode(tg, &token, chat, &plain, None, None)
                }
                other => other,
            }
        }
        None => {
            let body = sanitize(text, &[&token]);
            super::client::send_message_mode(tg, &token, chat, &body, None, None)
        }
    };
    sent.is_ok()
}

/// Slack's task reply, or left to the hub's bot (#447 part 2).
pub(crate) fn deliver_slack_task_reply(
    db: &Db,
    fleet: &FleetState,
    cfg: &Config,
    task: &Task,
    spec: &str,
    body: &str,
) {
    if crate::hub_report::leave_reply_to_hub(
        db,
        fleet,
        cfg,
        task,
        &format!("sl:{spec}"),
        body,
        None,
    ) {
        return;
    }
    crate::slack::deliver_task_reply(cfg, spec, body);
}

/// #400: a task started from a chat (Telegram, or a Slack DM or thread)
/// reports a failure or a needs-attention stop back where it was started.
/// Slack alerts go to the alerts channel, so the starting DM/thread always
/// gets this line; a Telegram chat gets it only when the `[telegram] events`
/// / `alerts` filters kept the normal alert from it (no duplicate).
pub(crate) fn report_back(
    db: &Db,
    fleet: &FleetState,
    cfg: &Config,
    event: crate::notify::Event,
    card: &AlertCard,
    task: &Task,
) {
    report_back_to(db, fleet, cfg, event, card, task, None);
}

/// [`report_back`] when watch spoke for this event instead of atr's alert
/// (#402): the starting chat or thread still gets its line, unless it is
/// the watch chat itself, which already has the watch message.
pub(crate) fn report_back_watched(
    db: &Db,
    fleet: &FleetState,
    cfg: &Config,
    event: crate::notify::Event,
    card: &AlertCard,
    task: &Task,
    watch: Option<&super::watch::Target>,
) {
    report_back_to(db, fleet, cfg, event, card, task, Some(watch));
}

/// `watched`: `None` = atr sent its own alert; `Some(target)` = watch took
/// the alert's place, sending to `target` (if any).
fn report_back_to(
    db: &Db,
    fleet: &FleetState,
    cfg: &Config,
    event: crate::notify::Event,
    card: &AlertCard,
    task: &Task,
    watched: Option<Option<&super::watch::Target>>,
) {
    use super::watch::Target;
    use crate::notify::Event;
    // Opt-in (#400): off, atr alerts exactly as before.
    if !cfg.telegram.report_back {
        return;
    }
    if task.shadow || is_assistant_key(&task.key) || crate::tui::is_tui_key(&task.key) {
        return;
    }
    if !matches!(event, Event::Failed | Event::NeedsAttention) {
        return;
    }
    match task.source_kind.as_str() {
        "slack" => {
            let spec = task.output_spec.trim();
            let is_watch_thread = matches!(
                watched,
                Some(Some(Target::Slack { channel, thread }))
                    if crate::slack::output_spec(channel, thread.as_deref()) == spec
            );
            if !spec.is_empty() && !is_watch_thread {
                let text = crate::slack::format::telegram_html_to_slack_mrkdwn(&card.text);
                deliver_slack_task_reply(db, fleet, cfg, task, spec, &text);
            }
        }
        "telegram" => {
            // With watch on, atr's own Telegram alert was not sent.
            let alerted = watched.is_none()
                && cfg.telegram.enabled
                && crate::notify::allows_event(&cfg.telegram, event)
                && crate::notify::alerts_allow(
                    cfg.telegram.alerts,
                    event,
                    card.is_terminal_failure,
                );
            if alerted {
                return;
            }
            if let Some(chat) = reply_chat(&cfg.telegram, task) {
                if matches!(watched, Some(Some(Target::Telegram(w))) if *w == chat) {
                    return;
                }
                let to = format!("tg:{chat}");
                if !crate::hub_report::leave_reply_to_hub(
                    db, fleet, cfg, task, &to, &card.text, None,
                ) {
                    send_one(&cfg.telegram, chat, &card.text, None);
                }
            }
        }
        _ => {}
    }
}

//! Task commands from a chat bot that runs in the hub service (#447 part 2).
//!
//! The hub service runs no tasks. When its Telegram or Slack bot gets a task
//! command (`/add`, `/code`, `/test`, `/task`, `/diff`, `/steer`, `/cancel`,
//! `/retry`, `/approve`, `/pr`), a reply to a task message, or a tap on a
//! button a worker made, the hub picks the worker and POSTs the command to
//! that worker's `POST /worker/chat` with the key from
//! `[hub] command_token_file` (the worker checks it against its own
//! `[hub_report] command_token_file`: the same key as for chat `/drain`).
//! The worker runs it through its own chat code, as if its bot had received
//! it, and answers with the messages its bot would have sent; the hub's bot
//! sends them. Buttons in those messages are kept on the hub (`hub_cb:` rows
//! in its `meta` table) so a tap goes back to the same worker. Nothing here
//! needs the bot and the task on one machine.
//!
//! Which worker: a repo command goes to a worker whose `/status` lists that
//! repo (lightest first, never a drained or held one); a key command goes to
//! the worker the key came from (`<worker>/<key>`, a card or reply the hub
//! sent for it, or the workers' `/status`). The key is never logged or shown.
//!
//! Part 3: chat with the assistant and its commands go the same way, as kind
//! `chat`, to the worker that runs the assistant ([`assistant`]).

use crate::app::{ConfigHandle, ServeState, Shared};
use crate::db::Db;
use crate::hub_config::WorkerEntry;
use crate::telegram::Outgoing;
use crate::util::ResultLogExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// The worker route the hub POSTs to.
pub const ROUTE: &str = "/worker/chat";
/// Largest request body the worker reads (a prompt fits easily).
pub const MAX_BODY: usize = 16 * 1024;
/// HTTP budget for one command: a Confirm tap may push a branch and open a
/// pull request on the worker.
const TIMEOUT: Duration = Duration::from_secs(60);
/// How old a worker's last `/status` read may be before a command reads it
/// again.
const FRESH_SECS: i64 = 60;
/// Callback data prefix of a button the hub keeps for a worker.
pub const CB_PREFIX: &str = "hw:";
/// `meta` prefix: `hub_cb:<id>` = `{"w": worker, "d": data, "at": time}`.
const META_CB: &str = "hub_cb:";
/// `meta` prefix: `hub_task_worker:<key>` = `<worker>|<time>`.
const META_TASK: &str = "hub_task_worker:";
const KEEP_CB_SECS: i64 = 7 * 86_400;
const KEEP_TASK_SECS: i64 = 30 * 86_400;
/// Longest text a request carries.
const MAX_TEXT: usize = 4096;
/// How [`send`] says a worker did not take the connection (nothing reached
/// it); the assistant then tries another worker.
const UNREACHABLE: &str = "is not reachable at";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A slash command (`text`).
    Message,
    /// A button tap (`text` is the worker's own callback data).
    Callback,
    /// A reply to a task message: `text` goes to task `key`.
    Reply,
    /// #447 part 3: chat with the assistant (plain text, `@provider …`) or
    /// one of its commands ([`assistant_word`]), for the worker that runs
    /// the assistant. An older worker refuses it (400).
    Chat,
    /// #525: the hub moves this chat's assistant turn (`key`) to another
    /// worker: drop it here if it has not started. 409 when it has (or there
    /// is none). An older worker refuses it (400), and the turn stays.
    Move,
}

/// Where a Slack message came from, so the worker answers in Slack's form
/// and a task it queues replies to that DM or thread.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackFrom {
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default)]
    pub user: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub kind: Kind,
    /// The Telegram chat id, or the Slack channel's chat id.
    pub chat: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// The message a button sits on (edited in place).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    /// Original text of the card a button sits on, so a restarted worker keeps
    /// card context when settling an expired confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<SlackFrom>,
    /// #447 part 3: the Telegram private-chat topic (`message_thread_id`)
    /// the message came from, so the worker keeps that topic's own
    /// assistant session (`tg<chat>_t<thread>`) and answers in it. An older
    /// worker ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<i64>,
    /// #538: the id of a chat message the hub may send again after a lost
    /// answer (a follow-up it kept during a move): the worker takes each id
    /// once and answers a repeat with nothing. An older worker ignores it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
}

/// `meta` prefix (worker side): a chat request id ([`Request::id`]) taken,
/// with when; kept a day.
const META_REQ: &str = "hub_chat_req:";
/// #549: `meta` prefix (worker side): the answer the worker gave to a chat
/// request id, sent again for a repeat (the hub's retry after a reset), so
/// a command's reply is not lost. Kept as long as its [`META_REQ`] row.
const META_REPLY: &str = "hub_chat_reply:";
/// Largest answer kept for a repeat; a longer one is repeated as empty.
const MAX_KEPT_REPLY: usize = 64 * 1024;
const KEEP_REQ_SECS: i64 = 86_400;

/// One message of the worker's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Out {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markup: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback_toast: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    /// A file to send instead of `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<Doc>,
}

/// Longest file a worker returns (a diff or a task's full output).
const MAX_DOC_BYTES: usize = 512 * 1024;
/// How a file stands in a message the worker's chat code returned.
pub const DOC_MARK: &str = "\u{2063}atr-doc\u{2063}";

/// A file the worker's bot would have sent (a long `/diff` or Full Log):
/// the hub sends it with its own token (#447 part 2).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doc {
    pub name: String,
    #[serde(default)]
    pub caption: String,
    /// The file's text (diffs and logs are text).
    pub text: String,
}

impl Doc {
    pub fn new(name: &str, caption: &str, bytes: &[u8]) -> Self {
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        if text.len() > MAX_DOC_BYTES {
            text = crate::util::truncate_utf8(&text, MAX_DOC_BYTES).to_string();
            text.push_str("\n\n(cut at 512 KiB)\n");
        }
        Doc {
            name: name.to_string(),
            caption: caption.to_string(),
            text,
        }
    }
}

impl Out {
    pub fn of(o: &Outgoing) -> Self {
        Out {
            text: o.text.clone(),
            markup: o.markup.clone(),
            edit_message_id: o.edit_message_id,
            callback_toast: o.callback_toast.clone(),
            task_key: o.task_key.clone(),
            document: None,
        }
    }
}

/// How a task command finds its worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// `/add`, `/code`, `/test`: by the repo it names.
    Repo,
    /// `/task`, `/diff`, `/steer`, `/cancel`, `/retry`, `/approve`, `/pr`:
    /// by the task key.
    Key,
}

/// The route of a command word (with its slash), or `None` when the hub
/// answers it itself.
pub fn route_of(word: &str) -> Option<Route> {
    match word {
        "/add" | "/code" | "/test" => Some(Route::Repo),
        "/task" | "/diff" | "/steer" | "/cancel" | "/retry" | "/approve" | "/pr" => {
            Some(Route::Key)
        }
        _ => None,
    }
}

/// #447 part 3: a command word (with its slash) that belongs to the
/// assistant, so a bot in the hub service hands it to the worker that runs
/// the assistant: `/new`, `/model`, `/task_model`, `/assistant`, `/watch`,
/// the agent's commands but `/label` (a hub intake label), and the items,
/// automations, skills and suggestions commands. `/help` stays on the hub.
pub fn assistant_word(word: &str) -> bool {
    use crate::telegram::command_table::{lookup, Group};
    lookup(word).is_some_and(|c| match c.group {
        Group::Chat => c.name != "help",
        Group::Watch => c.name == "watch",
        Group::Agent => c.name != "label",
        Group::Items | Group::Automations | Group::Skills | Group::Suggestions => true,
        Group::Work | Group::Control => false,
    })
}

/// This process's bot hands task commands to the workers: it runs the hub
/// and no tasks (the hub service, role `hub`).
pub fn routes_here(config: &ConfigHandle, serve: &ServeState) -> bool {
    !serve.role().runs_tasks() && crate::hub_command::hub_here(config, serve)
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

fn now() -> jiff::Timestamp {
    jiff::Timestamp::now()
}

// ------------------------------------------------------------- the workers

/// A worker as the hub last read it.
#[derive(Debug, Clone)]
pub struct View {
    pub worker: WorkerEntry,
    /// The last good `/status` (kept after a failed read, for its repos).
    pub status: Option<Value>,
    /// Why the last read failed; empty when it answered.
    pub error: String,
    /// Failed reads in a row.
    pub misses: u32,
}

impl View {
    /// Answered, or missed one read since a good one (a slow `/status`
    /// does not make a worker down; sending tells for sure).
    fn up(&self) -> bool {
        self.status.is_some() && (self.error.is_empty() || self.misses <= 1)
    }

    /// The `[[repo]]` names this worker can run a chat task on (enabled,
    /// not shadow, not a shorthand).
    fn repos(&self) -> Vec<(String, String)> {
        let Some(rows) = self
            .status
            .as_ref()
            .and_then(|s| s.get("repos"))
            .and_then(Value::as_array)
        else {
            return Vec::new();
        };
        let s = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        rows.iter()
            .filter(|r| r.get("enabled").and_then(Value::as_bool) != Some(false))
            .filter(|r| s(r, "mode") != "shadow")
            .filter(|r| r.get("shorthand").and_then(Value::as_bool) != Some(true))
            .map(|r| (s(r, "name"), s(r, "github")))
            .filter(|(n, _)| !n.is_empty())
            .collect()
    }

    fn has_repo(&self, want: &str) -> bool {
        self.repo_name(want).is_some()
    }

    /// This worker's `[[repo]]` name for `want`: its name, or its GitHub
    /// `owner/repo` (the worker takes only the name).
    fn repo_name(&self, want: &str) -> Option<String> {
        let want = want.trim();
        let repos = self.repos();
        repos
            .iter()
            .find(|(n, _)| n == want)
            .or_else(|| {
                repos
                    .iter()
                    .find(|(_, g)| !g.is_empty() && g.eq_ignore_ascii_case(want))
            })
            .map(|(n, _)| n.clone())
    }

    /// Running and queued tasks: lighter first.
    fn load(&self) -> usize {
        self.status
            .as_ref()
            .and_then(|s| s.get("tasks"))
            .and_then(Value::as_array)
            .map(|t| {
                t.iter()
                    .filter(|t| {
                        matches!(
                            t.get("status").and_then(Value::as_str),
                            Some("running" | "queued")
                        )
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    fn has_task(&self, key: &str) -> bool {
        self.status
            .as_ref()
            .and_then(|s| s.get("tasks"))
            .and_then(Value::as_array)
            .is_some_and(|t| {
                t.iter()
                    .any(|t| t.get("key").and_then(Value::as_str) == Some(key))
            })
    }
}

/// How long a `/status` read inside a chat turn may take (#541). The hub's
/// placement loop keeps the reads fresh ([`warm_views`]), so a turn seldom
/// reads at all.
pub(crate) const PLACE_TIMEOUT: Duration = Duration::from_secs(3);
/// [`warm_views`] reads a worker again when its last read is this old:
/// well inside [`FRESH_SECS`], so a chat turn finds it fresh.
pub(crate) const WARM_SECS: i64 = 30;

/// #541: read every enabled remote worker whose last read is older than
/// [`WARM_SECS`] (in parallel), so placing a chat turn uses what the hub
/// already read instead of reading inside the turn. Blocking.
pub fn warm_views(shared: &Shared) {
    let cfg = shared.config.snapshot();
    let t = now();
    let seen = shared.fleet.hub_view.snapshot();
    let stale: Vec<&WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .filter(|w| {
            seen.get(&w.name)
                .and_then(|s| s.tried_at)
                .is_none_or(|at| t.duration_since(at).as_secs() >= WARM_SECS)
        })
        .collect();
    std::thread::scope(|s| {
        for w in stale {
            s.spawn(move || {
                let _ = crate::hub::fetch_worker(shared, w, Duration::from_secs(5));
            });
        }
    });
}

/// Every enabled remote worker, read again when its last read is older than
/// [`FRESH_SECS`] (in parallel, [`PLACE_TIMEOUT`] at most). Blocking.
pub fn views(shared: &Shared) -> Vec<View> {
    let cfg = shared.config.snapshot();
    let workers: Vec<WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .cloned()
        .collect();
    let t = now();
    let seen = shared.fleet.hub_view.snapshot();
    let stale: Vec<&WorkerEntry> = workers
        .iter()
        .filter(|w| {
            seen.get(&w.name)
                .and_then(|s| s.tried_at)
                .is_none_or(|at| t.duration_since(at).as_secs() >= FRESH_SECS)
        })
        .collect();
    std::thread::scope(|s| {
        for w in stale {
            s.spawn(move || {
                let _ = crate::hub::fetch_worker(shared, w, PLACE_TIMEOUT);
            });
        }
    });
    let seen = shared.fleet.hub_view.snapshot();
    workers
        .into_iter()
        .map(|w| {
            let snap = seen.get(&w.name);
            View {
                status: snap.and_then(|s| s.status.clone()),
                error: snap.map(|s| s.error.clone()).unwrap_or_default(),
                misses: snap.map_or(0, |s| s.misses),
                worker: w,
            }
        })
        .collect()
}

/// The repo a `/add`, `/code` or `/test` line names: its first word that is
/// not a flag (or a flag's value). A `/test` GitHub issue or pull request
/// URL names its `owner/repo`.
pub fn repo_word(cmd: &str, rest: &str) -> Option<String> {
    repo_token(cmd, rest).map(|(_, w)| w)
}

/// The words of `s` with their byte offsets.
fn words(s: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in s.char_indices() {
        match (c.is_whitespace(), start) {
            (true, Some(b)) => {
                out.push((b, &s[b..i]));
                start = None;
            }
            (false, None) => start = Some(i),
            _ => {}
        }
    }
    if let Some(b) = start {
        out.push((b, &s[b..]));
    }
    out
}

/// [`repo_word`] with the byte range of the word in `rest` (`None` for a
/// URL: the worker reads that itself).
fn repo_token(cmd: &str, rest: &str) -> Option<(Option<(usize, usize)>, String)> {
    let toks = words(rest);
    let mut i = 0;
    while i < toks.len() {
        let (at, raw) = toks[i];
        let t = crate::telegram::normalize_flag_dashes(raw);
        if let Some(flag) = t.strip_prefix("--") {
            i += match flag {
                "provider" | "model" | "prefer" | "agent" | "labels" => 2,
                _ => 1,
            };
            continue;
        }
        if cmd == "/test" {
            if let Some(rest) = t
                .strip_prefix("https://github.com/")
                .or_else(|| t.strip_prefix("http://github.com/"))
            {
                let mut it = rest.split('/');
                if let (Some(o), Some(n)) = (it.next(), it.next()) {
                    return Some((None, format!("{o}/{n}")));
                }
            }
        }
        return Some((Some((at, at + raw.len())), t.to_string()));
    }
    None
}

/// `cmd` with the repo word it names (an `owner/repo`) written as worker
/// `w`'s own `[[repo]]` name, which is all a worker takes.
fn named_for(views: &[View], w: &WorkerEntry, word: &str, rest: &str, cmd: &str) -> String {
    let Some((Some((a, b)), repo)) = repo_token(word, rest) else {
        return cmd.to_string();
    };
    let Some(name) = views
        .iter()
        .find(|v| v.worker.name == w.name)
        .and_then(|v| v.repo_name(&repo))
        .filter(|n| *n != repo)
    else {
        return cmd.to_string();
    };
    format!("{word} {}{name}{}", &rest[..a], &rest[b..])
}

enum Pick {
    Worker(Box<WorkerEntry>),
    Picker(Option<String>),
    Refuse(String),
}

/// The worker for a repo command. `word`: the repo it names, if any.
fn pick_for_repo(views: &[View], cmd: &str, word: Option<&str>, bare: bool) -> Pick {
    let usable: Vec<&View> = views.iter().filter(|v| !v.worker.held()).collect();
    let lightest = |vs: Vec<&View>| -> Option<WorkerEntry> {
        vs.into_iter()
            .enumerate()
            .min_by_key(|(i, v)| (v.load(), *i))
            .map(|(_, v)| v.worker.clone())
    };
    if let Some(w) = word.filter(|w| *w != "host") {
        let with: Vec<&View> = views.iter().filter(|v| v.has_repo(w)).collect();
        if !with.is_empty() {
            let free: Vec<&View> = with.iter().copied().filter(|v| !v.worker.held()).collect();
            if free.is_empty() {
                let names: Vec<&str> = with.iter().map(|v| v.worker.name.as_str()).collect();
                return Pick::Refuse(format!(
                    "repo {w} is only on {} (drained or held), so nothing was queued. /undrain it first.",
                    names.join(", ")
                ));
            }
            let up: Vec<&View> = free.iter().copied().filter(|v| v.up()).collect();
            if up.is_empty() {
                let v = free[0];
                return Pick::Refuse(format!(
                    "worker {} (repo {w}) is not reachable ({}), so nothing was queued.",
                    v.worker.name,
                    clip(&v.error, 200)
                ));
            }
            return lightest(up).map_or(Pick::Refuse("no worker".into()), |w| {
                Pick::Worker(Box::new(w))
            });
        }
        if matches!(cmd, "/code" | "/test") {
            let note = format!("No worker has a repo named {w}.");
            if usable.len() > 1 {
                return Pick::Picker(Some(note));
            }
        }
    } else if bare && matches!(cmd, "/code" | "/test") && usable.len() > 1 {
        return Pick::Picker(None);
    }
    let up: Vec<&View> = usable.iter().copied().filter(|v| v.up()).collect();
    match lightest(up) {
        Some(w) => Pick::Worker(Box::new(w)),
        None if views.is_empty() => {
            Pick::Refuse("the hub has no [[worker]] to run tasks on, so nothing was queued.".into())
        }
        None if usable.is_empty() => Pick::Refuse(
            "every worker is drained or held, so nothing was queued. /undrain one first.".into(),
        ),
        None => Pick::Refuse(format!(
            "no worker is reachable ({}), so nothing was queued.",
            usable
                .iter()
                .map(|v| format!("{}: {}", v.worker.name, clip(&v.error, 120)))
                .collect::<Vec<_>>()
                .join("; ")
        )),
    }
}

fn clip(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    format!("{}…", s.chars().take(n).collect::<String>())
}

/// A repo picker over every worker's repos: each button goes to the worker
/// that has the repo.
fn picker(db: &Db, chat: i64, cmd: &str, views: &[View], note: Option<&str>) -> Outgoing {
    let prefix = if cmd == "/test" { "tp:" } else { "cd:" };
    let mut seen = std::collections::BTreeMap::<String, Vec<String>>::new();
    for v in views.iter().filter(|v| !v.worker.held()) {
        for (n, _) in v.repos() {
            seen.entry(n).or_default().push(v.worker.name.clone());
        }
    }
    let mut buttons = Vec::new();
    for (name, workers) in &seen {
        if format!("{prefix}{name}").len() > 64 {
            continue;
        }
        for w in workers {
            let text = if workers.len() > 1 {
                format!("{name} · {w}")
            } else {
                name.clone()
            };
            let data = keep_callback(db, w, &format!("{prefix}{name}"));
            buttons.push(json!({"text": text, "callback_data": data}));
        }
    }
    if buttons.is_empty() {
        return plain(
            chat,
            "no worker reports an enabled repo (or none is reachable), so nothing was queued."
                .into(),
        );
    }
    let rows: Vec<Value> = buttons.chunks(2).map(|c| json!(c)).collect();
    let mark = crate::telegram::HTML_MARK;
    let what = if cmd == "/test" {
        "🧪 <b>Run or trigger a proof</b>"
    } else {
        "💻 <b>Start a coding task</b>"
    };
    let mut text = format!("{mark}{what}\nPick a repo, or send <code>{cmd} &lt;repo&gt; …</code>");
    if let Some(n) = note {
        text.push_str(&format!("\n{}", html(n)));
    }
    Outgoing {
        markup: Some(json!({"inline_keyboard": rows})),
        ..plain(chat, text)
    }
}

fn html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// ------------------------------------------------------------- task keys

/// Remember that task `key` runs on `worker` (the worker's own answer on
/// `/worker/chat` named it), so `/retry <key>` finds it when no worker's
/// `/status` lists it. Never called for what a report says: `POST
/// /hub/report` takes no key.
pub fn note_task(db: &crate::db::Db, worker: &str, key: &str) {
    let key = key.trim();
    if worker.is_empty() || key.is_empty() || key.len() > 200 || key.contains('|') {
        return;
    }
    db.meta_set(
        &format!("{META_TASK}{key}"),
        &format!("{worker}|{}", crate::db::now_rfc3339()),
    )
    .or_log("db.meta_set");
}

/// The worker that runs `tok` (`<worker>/<key>` or a bare key) and the key
/// as that worker knows it.
pub fn resolve_key(
    shared: &Shared,
    tok: &str,
) -> std::result::Result<(WorkerEntry, String), String> {
    let cfg = shared.config.snapshot();
    let remote: Vec<&WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .collect();
    let by_name = |n: &str| -> Option<WorkerEntry> {
        crate::hub_config::find_worker(&cfg.workers, n)
            .ok()
            .filter(|w| w.enabled && !w.local)
            .cloned()
    };
    if let Some((w, k)) = tok.split_once('/') {
        if let Some(w) = by_name(w) {
            return Ok((w, k.to_string()));
        }
    }
    // What the workers' `/status` shows wins over a note: a worker that
    // lists the key right now has it.
    let found: Vec<WorkerEntry> = views(shared)
        .into_iter()
        .filter(|v| v.has_task(tok))
        .map(|v| v.worker)
        .collect();
    if found.len() == 1 {
        return Ok((found[0].clone(), tok.to_string()));
    }
    // A note comes only from a worker's own answer on `/worker/chat` (the
    // key was checked both ways), never from an unauthenticated report.
    let noted = shared
        .db
        .meta_get(&format!("{META_TASK}{tok}"))
        .ok()
        .flatten()
        .and_then(|v| v.split('|').next().map(str::to_string));
    if let Some(w) = noted
        .as_deref()
        .and_then(by_name)
        .filter(|_| found.is_empty())
    {
        return Ok((w, tok.to_string()));
    }
    if found.is_empty() && remote.len() == 1 {
        return Ok((remote[0].clone(), tok.to_string()));
    }
    let names: Vec<&str> = remote.iter().map(|w| w.name.as_str()).collect();
    if names.is_empty() {
        return Err("the hub has no [[worker]] to send this to.".into());
    }
    Err(format!(
        "which worker has {tok}? Send it as <worker>/{tok} (workers: {}).",
        names.join(", ")
    ))
}

// ------------------------------------------------------------- buttons

/// Keep `data` (a worker's callback data) on the hub and return the short
/// `hw:<id>` that stands for it in the hub's message.
pub fn keep_callback(db: &crate::db::Db, worker: &str, data: &str) -> String {
    let id = &crate::util::sha256_hex(format!("{worker}\n{data}").as_bytes())[..16];
    let row = json!({"w": worker, "d": data, "at": crate::db::now_rfc3339()});
    db.meta_set(&format!("{META_CB}{id}"), &row.to_string())
        .or_log("db.meta_set");
    format!("{CB_PREFIX}{id}")
}

/// The worker and its callback data for a `hw:<id>` tap.
pub fn kept_callback(db: &crate::db::Db, data: &str) -> Option<(String, String)> {
    let id = data.strip_prefix(CB_PREFIX)?;
    let raw = db.meta_get(&format!("{META_CB}{id}")).ok().flatten()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    Some((
        v.get("w")?.as_str()?.to_string(),
        v.get("d")?.as_str()?.to_string(),
    ))
}

/// Every `callback_data` of `markup` kept for `worker`; URL buttons stay.
pub fn keep_markup(db: &crate::db::Db, worker: &str, markup: &Value) -> Value {
    let mut m = markup.clone();
    if let Some(rows) = m.get_mut("inline_keyboard").and_then(Value::as_array_mut) {
        for row in rows {
            let Some(row) = row.as_array_mut() else {
                continue;
            };
            for b in row {
                let data = b
                    .get("callback_data")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(d) = data {
                    b["callback_data"] = json!(keep_callback(db, worker, &d));
                }
            }
        }
    }
    m
}

/// #494: mark every kept button of `markup` (`hw:` ids) as sitting on a
/// message labelled with its worker's name.
pub fn mark_labelled(db: &crate::db::Db, markup: &Value) {
    let rows = markup.get("inline_keyboard").and_then(Value::as_array);
    for b in rows
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
    {
        let Some(id) = b
            .get("callback_data")
            .and_then(Value::as_str)
            .and_then(|d| d.strip_prefix(CB_PREFIX))
        else {
            continue;
        };
        let key = format!("{META_CB}{id}");
        let Some(mut row) = db
            .meta_get(&key)
            .ok()
            .flatten()
            .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        else {
            continue;
        };
        row["l"] = json!(true);
        db.meta_set(&key, &row.to_string()).or_log("db.meta_set");
    }
}

/// A kept button ([`mark_labelled`]) of a labelled message.
pub fn kept_labelled(db: &crate::db::Db, data: &str) -> bool {
    data.strip_prefix(CB_PREFIX)
        .and_then(|id| db.meta_get(&format!("{META_CB}{id}")).ok().flatten())
        .and_then(|r| serde_json::from_str::<Value>(&r).ok())
        .is_some_and(|v| v.get("l").and_then(Value::as_bool) == Some(true))
}

/// Drop kept buttons and task notes past their age. The hub loop calls it.
pub fn prune(db: &crate::db::Db) {
    let t = now();
    let old = |at: &str, keep: i64| {
        crate::rfc3339::parse(at).is_none_or(|x| t.duration_since(x).as_secs() > keep)
    };
    for (id, raw) in db.meta_with_prefix(META_CB).unwrap_or_default() {
        let at = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| v.get("at").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        if old(&at, KEEP_CB_SECS) {
            db.meta_delete(&format!("{META_CB}{id}"))
                .or_log("db.meta_delete");
        }
    }
    for (key, raw) in db.meta_with_prefix(META_TASK).unwrap_or_default() {
        let at = raw.split_once('|').map(|(_, a)| a).unwrap_or("");
        if old(at, KEEP_TASK_SECS) {
            db.meta_delete(&format!("{META_TASK}{key}"))
                .or_log("db.meta_delete");
        }
    }
}

// ------------------------------------------------------------- hub side

/// Hub side: a slash command for a worker. `None`: the hub answers it
/// itself (not a task command, or a `/test <repo> #N` the hub can label).
pub fn route_command(shared: &Shared, chat: i64, cmd: &str) -> Option<Vec<Outgoing>> {
    let (word, rest) = match cmd.split_once(char::is_whitespace) {
        Some((w, r)) => (w, r.trim()),
        None => (cmd.trim(), ""),
    };
    match route_of(word)? {
        Route::Repo => {
            if word == "/test" && test_on_hub(&shared.config, rest).is_some() {
                return None;
            }
            let views = views(shared);
            let repo = repo_word(word, rest);
            match pick_for_repo(&views, word, repo.as_deref(), rest.is_empty()) {
                Pick::Worker(w) => {
                    let text = named_for(&views, &w, word, rest, cmd);
                    Some(forward(
                        &shared.config,
                        &shared.db,
                        &w,
                        request(Kind::Message, chat, &text),
                    ))
                }
                Pick::Picker(note) => Some(vec![picker(
                    &shared.db,
                    chat,
                    word,
                    &views,
                    note.as_deref(),
                )]),
                Pick::Refuse(why) => Some(vec![plain(chat, why)]),
            }
        }
        Route::Key => {
            let mut toks = rest.splitn(2, char::is_whitespace);
            let tok = toks.next().unwrap_or("").trim();
            if tok.is_empty() {
                // `/task` and `/diff`: the hub's own usage line.
                if matches!(word, "/task" | "/diff") {
                    return None;
                }
                let more = if word == "/steer" { " <message>" } else { "" };
                return Some(vec![plain(
                    chat,
                    format!("Usage: {word} <task-key>{more} (or <worker>/<task-key>)"),
                )]);
            }
            let after = toks.next().unwrap_or("").trim();
            match resolve_key(shared, tok) {
                Ok((w, key)) => {
                    let text = if after.is_empty() {
                        format!("{word} {key}")
                    } else {
                        format!("{word} {key} {after}")
                    };
                    Some(forward(
                        &shared.config,
                        &shared.db,
                        &w,
                        request(Kind::Message, chat, &text),
                    ))
                }
                Err(why) => Some(vec![plain(chat, why)]),
            }
        }
    }
}

/// `/test <repo> #N` (or an issue URL) the hub labels itself: it knows that
/// repo. The hub's own `/test` then builds the label Confirm card (or says
/// why it cannot, such as issue labels off). `Some`: the line the hub runs,
/// with a repo named by its `owner/repo` written as the hub's own name.
pub fn test_on_hub(config: &ConfigHandle, rest: &str) -> Option<String> {
    let toks: Vec<&str> = rest.split_whitespace().collect();
    let cfg = config.snapshot();
    let is_ref = |t: &str| t.starts_with('#') || t.contains("github.com/");
    let by_slug = |slug: &str| {
        cfg.effective_repos()
            .into_iter()
            .find(|r| r.enabled && !r.github.is_empty() && r.github.eq_ignore_ascii_case(slug))
            .map(|r| r.name)
    };
    match toks.as_slice() {
        [url] if url.contains("github.com/") => repo_word("/test", url)
            .and_then(|slug| by_slug(&slug))
            .map(|_| rest.to_string()),
        [repo, r] if is_ref(r) => {
            if cfg.repo_by_name(repo).is_some_and(|x| x.enabled) {
                Some(rest.to_string())
            } else {
                by_slug(repo).map(|name| format!("{name} {r}"))
            }
        }
        _ => None,
    }
}

fn request(kind: Kind, chat: i64, text: &str) -> Request {
    let slack = match crate::telegram::current_transport() {
        crate::telegram::Transport::Slack {
            channel,
            thread,
            user,
        } => Some(SlackFrom {
            channel,
            thread,
            user,
        }),
        crate::telegram::Transport::Telegram => None,
    };
    Request {
        kind,
        chat,
        text: text.to_string(),
        key: String::new(),
        message_id: None,
        message_text: None,
        thread: slack
            .is_none()
            .then(crate::telegram::current_topic)
            .flatten(),
        slack,
        id: String::new(),
    }
}

/// Hub side: a reply to a message the hub sent for `worker`'s task `key`.
pub fn forward_reply(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    worker: &str,
    key: &str,
    text: &str,
) -> Vec<Outgoing> {
    let w = {
        let cfg = config.read();
        crate::hub_config::find_worker(&cfg.workers, worker)
            .ok()
            .cloned()
    };
    let Some(w) = w.filter(|w| w.enabled && !w.local) else {
        return vec![plain(
            chat,
            format!("task {key} ran on worker {worker}, which is no longer in the hub's [[worker]] list; nothing was sent."),
        )];
    };
    let mut req = request(Kind::Reply, chat, text);
    req.key = key.to_string();
    forward(config, db, &w, req)
}

/// Hub side: a tap on a button the hub keeps for a worker.
pub fn forward_callback(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    data: &str,
    message_id: Option<i64>,
    original_text: Option<&str>,
) -> Vec<Outgoing> {
    let toast = |text: &str, t: &str| {
        vec![Outgoing {
            edit_message_id: None,
            callback_toast: Some(t.into()),
            ..plain(chat, text.into())
        }]
    };
    let Some((worker, d)) = kept_callback(db, data) else {
        return toast("that button has expired; send the command again", "Expired");
    };
    let w = {
        let cfg = config.read();
        crate::hub_config::find_worker(&cfg.workers, &worker)
            .ok()
            .cloned()
    };
    let Some(w) = w.filter(|w| w.enabled && !w.local) else {
        return toast(
            &format!("that button is for worker {worker}, which is no longer in the hub's [[worker]] list; nothing was sent"),
            "Worker gone",
        );
    };
    // Read before the answer keeps its own buttons (the same ids, unmarked).
    let label = kept_labelled(db, data);
    let mut req = request(Kind::Callback, chat, &d);
    req.message_id = message_id;
    req.message_text = original_text.map(str::to_string);
    let mut outs = forward(config, db, &w, req);
    if label {
        fanout::label_tap(db, &mut outs, &w.name);
    }
    outs
}

/// The worker's base URL from its `status_url` (`…/status` dropped).
pub fn worker_base(status_url: &str) -> String {
    let s = status_url.trim().trim_end_matches('/');
    match s.strip_suffix("/status") {
        Some(b) => b.to_string(),
        None => {
            // scheme://host[:port] only.
            let (scheme, rest) = s.split_once("://").unwrap_or(("http", s));
            let host = rest.split('/').next().unwrap_or("");
            format!("{scheme}://{host}")
        }
    }
}

/// Hub side: one request for worker `w` that no chat message asked for: the
/// hub's watch acting on its own (#513), a command (`/retry <key>`) or a tap
/// on a button of the worker's answer (its Confirm). It goes as from the
/// watch chat `to`, with the same key and checks as a typed one. The
/// worker's answer comes back to the caller and is not shown (the watch
/// card says what was done). `Err`: why it was not sent.
pub fn command(
    config: &ConfigHandle,
    w: &WorkerEntry,
    to: &crate::telegram::watch::Target,
    kind: Kind,
    text: &str,
) -> std::result::Result<Vec<Out>, String> {
    let (chat, slack) = match to {
        crate::telegram::watch::Target::Telegram(c) => (*c, None),
        crate::telegram::watch::Target::Slack { channel, thread } => {
            let cfg = config.read();
            let user = cfg
                .telegram
                .agent
                .owners
                .iter()
                .find(|o| !o.slack.is_empty())
                .map(|o| o.slack.clone())
                .unwrap_or_default();
            (
                crate::slack::slack_chat_id(channel),
                Some(SlackFrom {
                    channel: channel.clone(),
                    thread: thread.clone(),
                    user,
                }),
            )
        }
    };
    let req = Request {
        kind,
        chat,
        text: text.to_string(),
        key: String::new(),
        message_id: None,
        message_text: None,
        slack,
        thread: None,
        id: String::new(),
    };
    send(config, w, &req)
}

/// Hub side: POST `req` to `w` and turn its answer into the hub bot's
/// messages. Every failure says so, and whether anything changed.
pub fn forward(config: &ConfigHandle, db: &Db, w: &WorkerEntry, req: Request) -> Vec<Outgoing> {
    match send(config, w, &req) {
        Ok(outs) => answer(config, db, w, &req, outs),
        Err(why) => failed(&req, why),
    }
}

/// The hub bot's messages for worker `w`'s answer to `req`: its buttons kept
/// for `w`, its task keys noted as `<worker>/<key>`, its files sent.
fn answer(
    config: &ConfigHandle,
    db: &Db,
    w: &WorkerEntry,
    req: &Request,
    outs: Vec<Out>,
) -> Vec<Outgoing> {
    let chat = req.chat;
    outs.into_iter()
        .map(|o| {
            let markup = o.markup.as_ref().map(|m| keep_markup(db, &w.name, m));
            let task_key = o.task_key.as_deref().map(|k| {
                note_task(db, &w.name, k);
                format!("{}/{k}", w.name)
            });
            let text = match &o.document {
                Some(d) => send_doc(config, req, &w.name, d),
                None => o.text,
            };
            Outgoing {
                chat_id: chat,
                text,
                markup,
                edit_message_id: o.edit_message_id,
                callback_toast: o.callback_toast,
                task_key,
                thread_id: None,
            }
        })
        .collect()
}

/// A request that was not done: the reason, and a toast for a button.
fn failed(req: &Request, why: String) -> Vec<Outgoing> {
    let mut o = plain(req.chat, why);
    if req.kind == Kind::Callback {
        o.callback_toast = Some("Not sent".into());
    }
    vec![o]
}

/// Send a worker's file with the hub's own bot (Telegram), or, in Slack, as
/// shortened text; the line to show next to it.
fn send_doc(config: &ConfigHandle, req: &Request, worker: &str, d: &Doc) -> String {
    if req.slack.is_some() {
        let head = clip(&d.text, 2800);
        return format!(
            "{}\n\n{head}\n\n(shortened: {} is {} KiB; the whole file is on worker {worker})",
            d.caption,
            d.name,
            d.text.len().div_ceil(1024)
        );
    }
    let cfg = config.snapshot();
    if crate::telegram::send_document_to(
        &cfg.telegram,
        req.chat,
        &d.name,
        d.text.as_bytes(),
        &d.caption,
    ) {
        format!("📎 {} attached", d.name)
    } else {
        format!("could not attach {}", d.name)
    }
}

fn what(req: &Request) -> &'static str {
    match req.kind {
        Kind::Message
            if req.text.starts_with("/add")
                || req.text.starts_with("/code")
                || req.text.starts_with("/test") =>
        {
            " Nothing was queued."
        }
        Kind::Message => " Nothing was sent.",
        Kind::Reply | Kind::Chat => " Your message was not sent.",
        Kind::Callback => " Nothing changed.",
        Kind::Move => " The turn stays there.",
    }
}

fn send(
    config: &ConfigHandle,
    w: &WorkerEntry,
    req: &Request,
) -> std::result::Result<Vec<Out>, String> {
    let cfg = config.snapshot();
    let name = &w.name;
    let unchanged = what(req);
    let Some(path) = cfg.hub.command_token_file.as_deref() else {
        return Err(format!(
            "task commands from this bot go to the workers with a key. Set [hub] command_token_file on the hub and [hub_report] command_token_file on worker {name} to files with the same key.{unchanged}"
        ));
    };
    let Some(key) = crate::hub_command::read_key(path) else {
        return Err(format!(
            "the hub cannot read the key in [hub] command_token_file (missing or empty file).{unchanged}"
        ));
    };
    let base = worker_base(&w.status_url);
    if !crate::hub_command::safe_url(&base) {
        return Err(format!(
            "the key is only sent over https or to a worker on this host; worker {name}'s status_url is {}.{unchanged}",
            w.status_url
        ));
    }
    let url = format!("{base}{ROUTE}");
    // #549: a chat message carries an id, so a worker that already took it
    // takes the retry below as a repeat (#538) and queues nothing twice.
    let with_id;
    let req = if req.kind == Kind::Chat && req.id.is_empty() {
        with_id = Request {
            id: new_chat_id(),
            ..req.clone()
        };
        &with_id
    } else {
        req
    };
    // #549: a chat turn whose connection was reset (a kept connection the
    // worker closed, a network blip) is tried once more on a new one. A task
    // command or a tap is not: a reset after the worker read it could run
    // it twice.
    let mut tried = false;
    let resp = loop {
        let resp = worker_agent()
            .post(&url)
            .timeout(TIMEOUT)
            .set("Authorization", &format!("Bearer {key}"))
            .send_json(req);
        match &resp {
            Err(ureq::Error::Transport(t))
                if !tried && req.kind == Kind::Chat && connection_reset(t) =>
            {
                tracing::info!(worker = %name, "hub: the connection to the worker was reset; sending once more");
                tried = true;
            }
            _ => break resp,
        }
    };
    let check = " Check /status before trying again.";
    match resp {
        Ok(r) => {
            let body: Value = crate::util::read_json(r).unwrap_or(Value::Null);
            match body.get("outgoing").cloned().map(serde_json::from_value::<Vec<Out>>) {
                Some(Ok(outs)) => Ok(outs),
                _ => Err(format!("worker {name} answered without a result.{check}")),
            }
        }
        Err(ureq::Error::Status(code, r)) => {
            let body: Value = crate::util::read_json(r).unwrap_or(Value::Null);
            let why = body.get("error").and_then(Value::as_str).unwrap_or("");
            Err(match code {
                401 => format!("worker {name} refused the key: its [hub_report] command_token_file must hold the same key as [hub] command_token_file on the hub.{unchanged}"),
                403 => format!("worker {name} refused it: {why}.{unchanged}"),
                404 => format!("worker {name} has no {ROUTE} (an older atr). Upgrade it.{unchanged}"),
                // #447 part 3: a worker older than chat through the hub.
                400 if req.kind == Kind::Chat
                    && (why.contains("unknown variant") || why.contains("not a task command")) =>
                {
                    format!("worker {name} runs an older atr that takes no assistant chat from the hub. Upgrade it.{unchanged}")
                }
                // #494: a worker older than the listings through the hub.
                400 if req.kind == Kind::Message && why.contains("not a task command") => {
                    let word = req.text.split_whitespace().next().unwrap_or("");
                    format!("worker {name} runs an older atr that does not take {word} from the hub. Upgrade it.{unchanged}")
                }
                400 | 409 | 503 => format!("worker {name} refused it ({why}).{unchanged}"),
                _ => format!("worker {name} answered HTTP {code} {why}; it may or may not have done it.{check}"),
            })
        }
        Err(ureq::Error::Transport(t)) => Err(match t.kind() {
            // #494: the TLS handshake failed on the certificate (ureq says
            // ConnectionFailed), so the request and the key never left this
            // host. Before the unreachable arm: the worker is up.
            _ if bad_certificate(&t) => format!(
                "worker {name} at {base} did not show a certificate this hub trusts ({t}).{unchanged}"
            ),
            ureq::ErrorKind::Dns | ureq::ErrorKind::ConnectionFailed => {
                format!("worker {name} {UNREACHABLE} {base} ({t}).{unchanged}")
            }
            _ => format!("no answer from worker {name} at {base} ({t}); it may or may not have done it.{check}"),
        }),
    }
}

/// #549: a new [`Request::id`] for a chat message the hub forwards: unique
/// per hub process and time.
fn new_chat_id() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("chat-{ms}-{}-{n}", std::process::id())
}

/// #549: a transport error from a connection the other side reset or
/// aborted (or a write into one it had closed): worth one more try.
fn connection_reset(t: &ureq::Transport) -> bool {
    use std::error::Error;
    use std::io::ErrorKind;
    let mut src: Option<&(dyn Error + 'static)> = t.source();
    while let Some(e) = src {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe
            ) || reset_einval(io)
            {
                return true;
            }
        }
        src = e.source();
    }
    false
}

/// ureq sets the socket's read timeout before each read of the answer. On
/// macOS and the BSDs `setsockopt` on a socket the peer already reset fails
/// with EINVAL, so a reset there shows up as "Invalid argument" in the status
/// line instead of ECONNRESET.
fn reset_einval(io: &std::io::Error) -> bool {
    cfg!(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    )) && io.raw_os_error() == Some(libc::EINVAL)
}

/// A transport error from a TLS certificate the hub does not accept (an
/// unknown issuer, another name, expired).
fn bad_certificate(t: &ureq::Transport) -> bool {
    use std::error::Error;
    // ureq wraps the rustls error in an `io::Error`, whose `source()` skips
    // it (`rustls::Error` has no source of its own): look at `get_ref()` too.
    let cert = |e: &(dyn Error + 'static)| {
        let r = e.downcast_ref::<rustls::Error>().or_else(|| {
            e.downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        });
        matches!(r, Some(rustls::Error::InvalidCertificate(_)))
    };
    let mut src: Option<&(dyn Error + 'static)> = t.source();
    while let Some(e) = src {
        if cert(e) {
            return true;
        }
        src = e.source();
    }
    false
}

/// The HTTP client of the hub's calls to a worker (`/status` reads and
/// [`ROUTE`]): one per process, so its connections to a worker are reused
/// (#541). It never follows a redirect (#555): a worker answers at its own
/// `status_url`, not somewhere a redirect points. Give each request its own
/// `.timeout(..)`. Unit tests add
/// the root of a local test TLS and resolve `*.test` names to loopback, so a
/// worker behind real `https://` is reached as a remote one would be
/// ([`TEST_TLS`]).
pub(crate) fn worker_agent() -> ureq::Agent {
    #[cfg(test)]
    let tls = TEST_TLS.get().is_some();
    #[cfg(not(test))]
    let tls = false;
    static AGENTS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<bool, ureq::Agent>>,
    > = std::sync::LazyLock::new(Default::default);
    crate::util::lock_or_recover(&AGENTS)
        .entry(tls)
        .or_insert_with(|| {
            let b = ureq::AgentBuilder::new()
                // A per-request `.timeout` bounds the whole call; this only
                // bounds one that forgot it.
                .timeout(TIMEOUT)
                .redirects(0);
            #[cfg(test)]
            let b = test_seam(b);
            b.build()
        })
        .clone()
}

/// Test seam of [`worker_agent`]: the client TLS config that trusts the
/// test root (set once by the https tests; webpki roots stay in it).
#[cfg(test)]
pub(crate) static TEST_TLS: std::sync::OnceLock<std::sync::Arc<rustls::ClientConfig>> =
    std::sync::OnceLock::new();

#[cfg(test)]
fn test_seam(b: ureq::AgentBuilder) -> ureq::AgentBuilder {
    use std::net::ToSocketAddrs;
    let b = b.resolver(
        |netloc: &str| -> std::io::Result<Vec<std::net::SocketAddr>> {
            let (host, port) = netloc.rsplit_once(':').unwrap_or((netloc, "443"));
            if host.ends_with(".test") {
                let port: u16 = port.parse().unwrap_or(443);
                return Ok(vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))]);
            }
            netloc.to_socket_addrs().map(Iterator::collect)
        },
    );
    match TEST_TLS.get() {
        Some(tls) => b.tls_config(tls.clone()),
        None => b,
    }
}

// ------------------------------------------------------------- worker side

/// Worker side reply: HTTP code and JSON body.
#[derive(Debug, Clone)]
pub struct Reply {
    pub code: u16,
    pub body: Value,
}

fn err(code: u16, e: &str) -> Reply {
    Reply {
        code,
        body: json!({"ok": false, "error": e}),
    }
}

/// Worker side: check the key in `authorization` (the raw header), then run
/// the command as this worker's bot would. Blocking.
pub fn receive(shared: &Shared, authorization: Option<&str>, body: &[u8]) -> Reply {
    if !shared.role().runs_tasks() {
        return err(409, "this atr runs no tasks");
    }
    let path = shared.config.read().hub_report.command_token_file.clone();
    let Some(path) = path else {
        return err(
            503,
            "[hub_report] command_token_file is not set on this worker",
        );
    };
    let Some(want) = crate::hub_command::read_key(&path) else {
        return err(
            503,
            "this worker cannot read its [hub_report] command_token_file",
        );
    };
    let Some(got) = authorization.and_then(crate::mcp::bearer_token) else {
        return err(401, "missing key");
    };
    if !crate::mcp::tokens_equal(&got, &want) {
        tracing::warn!("worker chat: refused a request with a wrong key");
        return err(401, "invalid key");
    }
    let req: Request = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return err(400, &format!("bad request: {e}")),
    };
    if req.text.len() > MAX_TEXT || req.key.len() > 200 || req.id.len() > 100 {
        return err(400, "too long");
    }
    if req.kind == Kind::Message {
        let word = req.text.split_whitespace().next().unwrap_or("");
        // #494: the listings and provider switches too.
        if route_of(word).is_none() && !fanout::takes(word) {
            return err(400, "not a task command");
        }
    }
    if req.kind == Kind::Chat {
        let text = req.text.trim();
        let word = crate::telegram::strip_bot_mention(text);
        let word = word.split_whitespace().next().unwrap_or("");
        if text.is_empty() || (text.starts_with('/') && !assistant_word(word)) {
            return err(400, "not an assistant message");
        }
    }
    if req.kind == Kind::Reply
        && (req.key.is_empty() || crate::telegram::is_assistant_key(&req.key))
    {
        return err(400, "not a task key");
    }
    if req.kind == Kind::Move {
        if crate::telegram::chat_from_assistant_key(&req.key) != Some(req.chat) {
            return err(400, "not this chat's assistant key");
        }
        let (mark, again) = match placement::parse_move_ask(&req.text) {
            Some(placement::MoveAsk::Drop { mark, again }) => (mark, again),
            Some(placement::MoveAsk::Undo { mark }) => {
                return match placement::restore_dropped(&shared.db, &shared.run, &req.key, mark) {
                    Ok(n) => {
                        tracing::info!(task = %req.key, restored = n, "worker chat: the hub gave a dropped assistant turn back");
                        Reply {
                            code: 200,
                            body: json!({"ok": true, "outgoing": []}),
                        }
                    }
                    Err(why) => err(409, &why),
                };
            }
            None => return err(400, "not a move"),
        };
        return match placement::release_queued(&shared.db, &shared.run, &req.key, mark, again) {
            Ok(bodies) => {
                tracing::info!(task = %req.key, "worker chat: the hub moved a queued assistant turn to another worker");
                // The turn's messages, for the worker that runs it now.
                let outs: Vec<Out> = bodies
                    .into_iter()
                    .map(|text| Out {
                        text,
                        ..Default::default()
                    })
                    .collect();
                Reply {
                    code: 200,
                    body: json!({"ok": true, "outgoing": outs}),
                }
            }
            Err(why) => err(409, &why),
        };
    }
    tracing::info!(kind = ?req.kind, slack = req.slack.is_some(), "worker chat: command from the hub's chat bot");
    // #538: a chat message with an id is taken once: the hub sends it again
    // when its answer was lost, and a repeat changes nothing.
    let once =
        (req.kind == Kind::Chat && !req.id.is_empty()).then(|| format!("{META_REQ}{}", req.id));
    // #555: one copy of a message id runs at a time. Two copies that arrive
    // together (the hub's retry over a new connection while the first still
    // runs) would both pass the read below and both queue it. A copy that
    // finds the id running waits for the first one and answers with its
    // reply (or its error): the hub keeps whatever the retry returns, so an
    // empty answer here would lose a reply that only rode on the first.
    let running = match once.as_deref().map(RunningId::claim) {
        Some(Claim::Wait(slot)) => {
            tracing::info!(id = %req.id, "worker chat: the hub sent a message again while the first copy still runs; waiting for its answer");
            return slot.wait(TIMEOUT);
        }
        Some(Claim::Run(guard)) => Some(guard),
        None => None,
    };
    #[cfg(test)]
    after_claim(&req.id);
    let reply = run_once(shared, &req, once.as_deref());
    if let Some(guard) = running {
        guard.finish(&reply);
    }
    reply
}

/// [`receive`] past the claim: take `req` once (`once` is its `meta` row),
/// or answer a repeat with the stored reply.
fn run_once(shared: &Shared, req: &Request, once: Option<&str>) -> Reply {
    if let Some(meta) = once {
        let now = now().as_second();
        for (id, at) in shared.db.meta_with_prefix(META_REQ).unwrap_or_default() {
            if at
                .parse::<i64>()
                .map_or(true, |at| now - at > KEEP_REQ_SECS)
            {
                shared
                    .db
                    .meta_delete(&format!("{META_REQ}{id}"))
                    .or_log("db.meta_delete");
                shared
                    .db
                    .meta_delete(&format!("{META_REPLY}{id}"))
                    .or_log("db.meta_delete");
            }
        }
        if shared.db.meta_get(meta).ok().flatten().is_some() {
            tracing::info!(id = %req.id, "worker chat: the hub sent a message again that is here already; nothing changed");
            // #549: the answer it got the first time, so a reply that only
            // rode on that lost response still reaches the chat.
            let body = shared
                .db
                .meta_get(&format!("{META_REPLY}{}", req.id))
                .ok()
                .flatten()
                .and_then(|b| serde_json::from_str::<Value>(&b).ok())
                .unwrap_or_else(|| json!({"ok": true, "outgoing": []}));
            return Reply { code: 200, body };
        }
    }
    let ran = crate::telegram::run_forwarded(shared, req);
    // Recorded once it is taken: a stop in between can at worst take a
    // repeat again, never lose the message.
    if let (Ok(_), Some(meta)) = (&ran, once) {
        shared
            .db
            .meta_set(meta, &now().as_second().to_string())
            .or_log("db.meta_set");
    }
    match ran {
        Ok((outs, docs)) => {
            let outs: Vec<Out> = outs
                .iter()
                .map(|o| {
                    let doc = o
                        .text
                        .strip_prefix(DOC_MARK)
                        .and_then(|i| i.parse::<usize>().ok())
                        .and_then(|i| docs.get(i).cloned());
                    match doc {
                        Some(d) => Out {
                            text: String::new(),
                            document: Some(d),
                            ..Out::of(o)
                        },
                        None => Out::of(o),
                    }
                })
                .collect();
            let body = json!({"ok": true, "outgoing": outs});
            if once.is_some() {
                let text = body.to_string();
                if text.len() <= MAX_KEPT_REPLY {
                    shared
                        .db
                        .meta_set(&format!("{META_REPLY}{}", req.id), &text)
                        .or_log("db.meta_set");
                }
            }
            Reply { code: 200, body }
        }
        Err((code, why)) => err(code, &why),
    }
}

/// A chat message id that runs in this process now (#555): the claim is
/// taken and checked in one step under a lock, and given back on drop. A
/// later copy of the id waits on the [`Slot`] for the first copy's reply.
struct RunningId {
    id: String,
    slot: std::sync::Arc<Slot>,
}

/// The reply of the copy that runs, for the copies that wait for it.
#[derive(Default)]
struct Slot {
    done: std::sync::Mutex<Option<Reply>>,
    ready: std::sync::Condvar,
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
}

enum Claim {
    /// This copy runs the message.
    Run(RunningId),
    /// Another copy runs it now: wait for its reply.
    Wait(std::sync::Arc<Slot>),
}

static RUNNING_IDS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Slot>>>,
> = std::sync::LazyLock::new(Default::default);

impl RunningId {
    fn claim(id: &str) -> Claim {
        let mut ids = crate::util::lock_or_recover(&RUNNING_IDS);
        if let Some(slot) = ids.get(id) {
            return Claim::Wait(slot.clone());
        }
        let slot = std::sync::Arc::new(Slot::default());
        ids.insert(id.to_string(), slot.clone());
        Claim::Run(RunningId {
            id: id.to_string(),
            slot,
        })
    }

    /// Hand `reply` to the copies that wait, and give the id back.
    fn finish(self, reply: &Reply) {
        *crate::util::lock_or_recover(&self.slot.done) = Some(reply.clone());
    }
}

impl Slot {
    /// The first copy's reply once it is done; an error (never an empty
    /// success) when it stops without one or takes longer than `limit`.
    fn wait(&self, limit: Duration) -> Reply {
        #[cfg(test)]
        self.waiting
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let done = crate::util::lock_or_recover(&self.done);
        let (done, _) = self
            .ready
            .wait_timeout_while(done, limit, |d| d.is_none())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match done.as_ref() {
            Some(reply) => reply.clone(),
            None => err(
                503,
                "the first copy of this message still runs; try again later",
            ),
        }
    }
}

/// Tests: run once by the copy of chat id `.0` that took the claim, to hold
/// it while a second copy comes.
#[cfg(test)]
type AfterClaim = (String, Box<dyn FnOnce() + Send>);
#[cfg(test)]
static AFTER_CLAIM: std::sync::Mutex<Option<AfterClaim>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn after_claim(id: &str) {
    let hook = {
        let mut h = crate::util::lock_or_recover(&AFTER_CLAIM);
        match h.as_ref() {
            Some((want, _)) if want == id => h.take(),
            _ => None,
        }
    };
    if let Some((_, f)) = hook {
        f();
    }
}

impl Drop for RunningId {
    fn drop(&mut self) {
        // Out of the set first: a copy that comes after this sees the
        // stored row, not a slot nobody fills.
        crate::util::lock_or_recover(&RUNNING_IDS).remove(&self.id);
        let mut done = crate::util::lock_or_recover(&self.slot.done);
        if done.is_none() {
            *done = Some(err(
                500,
                "the first copy of this message stopped without an answer",
            ));
        }
        drop(done);
        self.slot.ready.notify_all();
    }
}

pub mod assistant;
pub mod fanout;
pub mod placement;

#[cfg(test)]
mod tests;

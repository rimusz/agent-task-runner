//! Where the hub's chat bot runs an assistant turn, and what the "thinking"
//! message says while it waits (#525).
//!
//! With `[hub] assistant_hosts` set, every chat turn is placed again from the
//! load and memory the workers report on `/status` (`host.waiting`,
//! `host.compute`, `host.limits`): the entries are tried in order (`hub`: the
//! worker on the hub's own host; `least_loaded`: the lightest worker, or the
//! one the chat used last while it is not busy, which keeps its warm session;
//! a `[[worker]]` name), and the first one that is not busy takes the turn.
//! When every one is busy, the lightest of them does. Empty: the hub keeps
//! one worker ([`super::assistant::choose`], as before).
//!
//! The hub then tends each Telegram turn it placed ([`tend_turns`]): the
//! "thinking" message says `queued on worker <name>: <why>` or `<agent> is
//! thinking… (worker <name>)`, edited in place, and a turn still queued after
//! `[hub] assistant_move_after` moves to a worker that is not busy: the old
//! worker drops it (`kind: move`, only while it has not started) and the new
//! one gets the same message. The message then says where it moved from and
//! why.

use super::assistant::{on_hub_host, META_PICK};
use super::*;
use crate::app::{ConfigHandle, RunState};
use crate::db::Db;
use crate::util::ResultLogExt;

/// `[hub] assistant_hosts` entry: the worker on the hub's own host.
pub const HUB: &str = "hub";
/// `[hub] assistant_hosts` entry: the lightest worker (the chat's last one
/// while it is not busy).
pub const LEAST_LOADED: &str = "least_loaded";

/// `text` of a `kind: move` asked again after a lost answer (before the
/// drop's mark).
const MOVE_AGAIN: &str = "again";
/// `text` of a `kind: move` that gives a dropped turn back to the worker
/// that dropped it (before the drop's mark, #538).
const MOVE_UNDO: &str = "undo";

/// What a `kind: move` asks the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveAsk {
    /// Drop the turn (`again`: asked again after a lost answer).
    Drop { mark: i64, again: bool },
    /// Take back the messages that drop `mark` took.
    Undo { mark: i64 },
}

/// The [`MoveAsk`] of a `kind: move` text; `None` when it is none.
pub fn parse_move_ask(text: &str) -> Option<MoveAsk> {
    if let Some(rest) = text.trim().strip_prefix(MOVE_UNDO) {
        let mark = rest.trim().parse::<i64>().ok().filter(|m| *m > 0)?;
        return Some(MoveAsk::Undo { mark });
    }
    parse_move(text).map(|(mark, again)| MoveAsk::Drop { mark, again })
}

/// `text` of a `kind: move`: the drop's mark (a positive number the hub
/// picks per drop), after `again ` when asked again after a lost answer.
pub fn move_text(mark: i64, again: bool) -> String {
    if again {
        format!("{MOVE_AGAIN} {mark}")
    } else {
        mark.to_string()
    }
}

/// The mark and `again` of a `kind: move` text ([`move_text`]); no mark
/// is mark 1. `None` when it is neither.
pub fn parse_move(text: &str) -> Option<(i64, bool)> {
    let text = text.trim();
    let (again, rest) = match text.strip_prefix(MOVE_AGAIN) {
        Some(rest) => (true, rest.trim()),
        None => (false, text),
    };
    if rest.is_empty() {
        return Some((1, again));
    }
    rest.parse::<i64>()
        .ok()
        .filter(|m| *m > 0)
        .map(|m| (m, again))
}

/// A new drop's mark: unique per turn and worker over time.
fn new_mark() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(1)
        .max(2)
}
/// `meta` key prefix: the worker a chat (and topic) last ran on, for
/// `least_loaded` to keep while it is not busy.
const META_CHAT_PICK: &str = "hub_assistant_chat_worker:";
/// `meta` key prefix: a turn the hub tends, per chat and topic.
const META_TURN: &str = "hub_assistant_turn:";
/// A turn moves at most this many times.
const MAX_MOVES: u32 = 2;
/// A turn is tended at most this long after its last message, move or
/// running read.
const KEEP_TURN_SECS: i64 = 30 * 60;
/// The "thinking" message may not be up yet this long after the turn was
/// handed over (the bot sends it after the route returns).
const SEND_GRACE_SECS: i64 = 20;
/// A turn whose row is over (not queued or running) while its message is
/// still up is ended this long after.
const IDLE_END_SECS: i64 = 90;
/// A turn whose drop is not settled is asked again for this long after its
/// first message; then the old worker is asked to take its messages back
/// instead (`undo`), so they run there ([`give_back`]).
const KEEP_DROPPING_SECS: i64 = 24 * 3600;
/// ... and that is asked for at most this long, then the turn is let go.
const KEEP_GIVING_BACK_SECS: i64 = 7 * 24 * 3600;
/// How often the hub looks at the turns it tends.
const TEND_EVERY: Duration = Duration::from_secs(5);
/// A turn's worker is read again when its last read is this old.
const READ_EVERY_SECS: i64 = 4;

// ------------------------------------------------------------- the load

/// What a worker's `/status` says about running a chat turn there now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatLoad {
    /// Why a new turn would wait (its host gate) or crawl (CPU load over the
    /// limit) there; `None` = not busy.
    pub busy: Option<String>,
    /// Load per core × 1000; `u64::MAX` when not reported (ranked last).
    pub load_milli: u64,
    /// Available memory in MiB, when reported.
    pub available_mb: Option<u64>,
    /// Running and queued tasks.
    pub tasks: usize,
}

impl ChatLoad {
    /// Lighter first: not busy, lower load per core, more memory, fewer tasks.
    fn rank(&self) -> (bool, u64, std::cmp::Reverse<u64>, usize) {
        (
            self.busy.is_some(),
            self.load_milli,
            std::cmp::Reverse(self.available_mb.unwrap_or(0)),
            self.tasks,
        )
    }
}

/// The load of worker `v` for a chat turn. `max_load`: the hub's
/// `placement_max_load`, for a worker that reports no `[host] max_load`.
pub fn chat_load(v: &View, max_load: f64) -> ChatLoad {
    let st = v.status.as_ref();
    let host = st.and_then(|s| s.get("host"));
    let gate_on = host
        .and_then(|h| h.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let waiting = host
        .and_then(|h| h.get("waiting"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|w| gate_on && !w.is_empty())
        .map(str::to_string);
    let compute = st.and_then(crate::hub::placement::compute_from_status);
    let load_milli = compute.map_or(u64::MAX, |c| c.load_milli / c.cores.max(1) as u64);
    let over_cpu = compute.and_then(|c| {
        let limit = c
            .max_load_milli
            .map(|m| m as f64 / 1000.0)
            .or((max_load > 0.0).then_some(max_load))?;
        let per_core = c.load_milli as f64 / 1000.0 / c.cores.max(1) as f64;
        (per_core > limit).then(|| {
            format!(
                "CPU load {:.2} on {} cores > {:.2} per core",
                c.load_milli as f64 / 1000.0,
                c.cores,
                limit
            )
        })
    });
    ChatLoad {
        busy: waiting.or(over_cpu),
        load_milli,
        available_mb: compute.and_then(|c| c.available_mb),
        tasks: v.load(),
    }
}

// ------------------------------------------------------------- placement

/// Where [`place`] put a turn.
#[derive(Debug, Clone)]
pub struct Placed {
    pub worker: WorkerEntry,
    /// Why it is busy, when every place was.
    pub busy: Option<String>,
    /// The chat's last worker, when the turn left it, and why.
    pub left: Option<(String, String)>,
}

/// Does `[hub] assistant_hosts` entry `entry` name worker `v`?
fn names(entry: &str, v: &View) -> bool {
    match entry {
        HUB => on_hub_host(&v.worker.status_url),
        LEAST_LOADED => true,
        name => v.worker.name.eq_ignore_ascii_case(name),
    }
}

/// The worker for a chat turn by `hosts` (`[hub] assistant_hosts`), from the
/// workers as the hub read them. `last`: the chat's last worker (kept by
/// `least_loaded` while it is not busy); `skip`: workers not to use now.
/// `None` when no worker is up.
pub fn place(
    views: &[View],
    hosts: &[String],
    last: Option<&str>,
    skip: &[String],
    max_load: f64,
) -> Option<Placed> {
    let up: Vec<&View> = views
        .iter()
        .filter(|v| v.up() && !skip.contains(&v.worker.name))
        .collect();
    // A worker that takes new work; a drained or held one only when no
    // other is up.
    let takes: Vec<&View> = up.iter().copied().filter(|v| !v.worker.held()).collect();
    let pool = if takes.is_empty() { up } else { takes };
    if pool.is_empty() {
        return None;
    }
    let loads: Vec<ChatLoad> = pool.iter().map(|v| chat_load(v, max_load)).collect();
    let best = |want: &dyn Fn(&View) -> bool| -> Option<usize> {
        (0..pool.len())
            .filter(|&i| want(pool[i]))
            .min_by_key(|&i| loads[i].rank())
    };
    let kept = last.and_then(|n| pool.iter().position(|v| v.worker.name == n));
    let mut chosen = None;
    for entry in hosts {
        if entry == LEAST_LOADED {
            if let Some(i) = kept.filter(|&i| loads[i].busy.is_none()) {
                chosen = Some(i);
                break;
            }
        }
        if let Some(i) = best(&|v| names(entry, v)).filter(|&i| loads[i].busy.is_none()) {
            chosen = Some(i);
            break;
        }
    }
    // Every listed place is busy: the lightest of them, else of all.
    let i = chosen
        .or_else(|| best(&|v| hosts.iter().any(|e| names(e, v))))
        .or_else(|| best(&|_| true))?;
    let worker = pool[i].worker.clone();
    let left = last.filter(|n| *n != worker.name).and_then(|n| {
        let why = match pool.iter().position(|v| v.worker.name == n) {
            Some(j) => loads[j]
                .busy
                .clone()
                .unwrap_or_else(|| "another place comes first".into()),
            None => match views.iter().find(|v| v.worker.name == n) {
                Some(v) if skip.contains(&v.worker.name) || !v.up() => "not answering".into(),
                Some(_) => "drained or held".into(),
                None => return None,
            },
        };
        Some((n.to_string(), why))
    });
    Some(Placed {
        busy: loads[i].busy.clone(),
        worker,
        left,
    })
}

// ------------------------------------------------------------- the message

/// A turn as the "thinking" message shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState<'a> {
    /// Waiting on that worker; why, when known.
    Queued(Option<&'a str>),
    /// Behind the chat's reply still running there.
    Behind,
    /// Handed over and taken (or its run started).
    Running,
}

/// The "thinking" message for a turn on `worker`: queued (and why) or
/// thinking, and where it moved from (`moved`: worker and why).
pub fn state_text(
    agent: &str,
    worker: &str,
    state: TurnState<'_>,
    moved: Option<(&str, &str)>,
) -> String {
    let p = crate::telegram::INTERIM_PREFIX;
    let head = match state {
        TurnState::Running => format!("{p} {agent} is thinking… (worker {worker})"),
        TurnState::Behind => format!("{p} queued behind the current reply on worker {worker}…"),
        TurnState::Queued(Some(why)) => {
            let why = why.trim();
            let why = why.strip_prefix("waiting: ").unwrap_or(why);
            format!("{p} queued on worker {worker}: {}", clip(why, 160))
        }
        TurnState::Queued(None) => format!("{p} queued on worker {worker}…"),
    };
    match moved {
        Some((from, why)) => format!("{head}\nmoved from worker {from} ({})", clip(why, 160)),
        None => head,
    }
}

// ------------------------------------------------------------- tending

/// A Telegram turn the hub placed and tends until its answer comes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub worker: String,
    pub chat: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<i64>,
    /// The latest message.
    pub text: String,
    /// Every message of the turn, oldest first (a move sends what the
    /// worker hands over, not this).
    #[serde(default)]
    pub texts: Vec<String>,
    /// When the message came (unix seconds).
    pub first: i64,
    /// When `worker` got it (its wait counts from here).
    pub at: i64,
    /// When the hub's bot last got a "thinking" message for it to send.
    #[serde(default)]
    pub posted: i64,
    #[serde(default)]
    pub moves: u32,
    /// The worker it moved from, and why.
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub from_why: String,
    /// What the "thinking" message says now.
    #[serde(default)]
    pub shown: String,
    /// Its Cancel button, kept on the hub for `worker`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markup: Option<Value>,
    /// A move was refused (it started, or an older worker): stay.
    #[serde(default)]
    pub stay: bool,
    /// It waits behind the chat's reply still running there: a `running`
    /// row is that reply, not this turn.
    #[serde(default)]
    pub behind: bool,
    /// When the latest message joined the turn (unix seconds): a run that
    /// started at or after it is this turn's own, not the reply it waited
    /// behind.
    #[serde(default)]
    pub joined: i64,
    /// The hub saw the turn's own run start (a `running` row): a message
    /// that joins it now waits for that run's answer first.
    #[serde(default)]
    pub started: bool,
    /// A drop whose answer was lost: the old worker may have let go of the
    /// turn already, so its "not queued" means the hub's copy moves.
    #[serde(default)]
    pub dropping: bool,
    /// Its "thinking" message has been seen up: once it is gone, so is the
    /// turn.
    #[serde(default)]
    pub seen_up: bool,
    /// When its row was first seen over (not queued or running); 0 = not.
    #[serde(default)]
    pub idle_since: i64,
    /// The mark of the turn's last drop ([`move_text`]); 0: mark 1.
    #[serde(default)]
    pub drop_mark: i64,
    /// Messages that came while a drop of the turn was not settled: kept on
    /// the hub, sent with the turn where it goes (never to the old worker
    /// alone, which may have let the turn go).
    #[serde(default)]
    pub held: Vec<String>,
    /// The [`Request::id`] of each message in `held`, given when it was
    /// kept: the same on every try, one per message (#538).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_ids: Vec<String>,
    /// The answer of the reply it waited behind has not come through the
    /// hub yet: that answer leaves the "thinking" message up. Only that
    /// answer clears it (`behind`, the shown state, follows `/status`).
    #[serde(default)]
    pub prior_answer: bool,
}

impl Turn {
    fn key(&self) -> String {
        crate::telegram::tg_assistant_key(self.chat, self.thread)
    }

    fn meta_key(&self) -> String {
        meta_key(self.chat, self.thread)
    }

    fn moved(&self) -> Option<(&str, &str)> {
        (!self.from.is_empty()).then_some((self.from.as_str(), self.from_why.as_str()))
    }

    /// Keep `text` on the hub with an id of its own.
    fn hold(&mut self, text: &str) {
        self.fix_held_ids();
        self.held.push(text.to_string());
        self.held_ids.push(new_held_id());
    }

    /// Keep `texts` (and nothing else), each with a new id.
    fn set_held(&mut self, texts: Vec<String>) {
        self.held_ids = texts.iter().map(|_| new_held_id()).collect();
        self.held = texts;
    }

    fn clear_held(&mut self) {
        self.held.clear();
        self.held_ids.clear();
    }

    /// One id per kept message (a record from before the ids gets new
    /// ones).
    fn fix_held_ids(&mut self) {
        self.held_ids.truncate(self.held.len());
        while self.held_ids.len() < self.held.len() {
            self.held_ids.push(new_held_id());
        }
    }

    fn save(&self, db: &crate::db::Db) {
        if let Ok(s) = serde_json::to_string(self) {
            db.meta_set(&self.meta_key(), &s).or_log("db.meta_set");
        }
    }
}

fn unix_now() -> i64 {
    now().as_second()
}

fn chat_id(chat: i64, thread: Option<i64>) -> String {
    match thread.filter(|t| *t > 0) {
        Some(t) => format!("{chat}:t{t}"),
        None => chat.to_string(),
    }
}

fn meta_key(chat: i64, thread: Option<i64>) -> String {
    format!("{META_TURN}{}", chat_id(chat, thread))
}

/// The Telegram topic of the chat being handled (`Some(None)`: no topic);
/// `None` on Slack, whose turns the hub does not tend.
pub fn telegram_topic() -> Option<Option<i64>> {
    matches!(
        crate::telegram::current_transport(),
        crate::telegram::Transport::Telegram
    )
    .then(crate::telegram::current_topic)
}

/// The worker `chat` (topic `thread`) last ran on.
pub fn last_for(db: &crate::db::Db, chat: i64, thread: Option<i64>) -> Option<String> {
    db.meta_get(&format!("{META_CHAT_PICK}{}", chat_id(chat, thread)))
        .ok()
        .flatten()
        .filter(|n| !n.is_empty())
}

/// Remember `worker` as the one `chat` (topic `thread`) runs on, and as the
/// hub's last pick.
pub fn keep_for(db: &crate::db::Db, chat: i64, thread: Option<i64>, worker: &str) {
    db.meta_set(
        &format!("{META_CHAT_PICK}{}", chat_id(chat, thread)),
        worker,
    )
    .or_log("db.meta_set");
    db.meta_set(META_PICK, worker).or_log("db.meta_set");
}

/// One lock per chat and topic: a message routed to a worker, and the
/// tending (and moving) of that chat's turn, never overlap. A follow-up
/// sent while a move is under way waits, then goes where the turn went.
pub fn chat_lock(chat: i64, thread: Option<i64>) -> std::sync::Arc<std::sync::Mutex<()>> {
    static LOCKS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>,
    > = std::sync::LazyLock::new(Default::default);
    crate::util::lock_or_recover(&LOCKS)
        .entry(chat_id(chat, thread))
        .or_default()
        .clone()
}

/// The hub tends a turn for chat `id` (`<chat>` or `<chat>:t<topic>`, as
/// the "thinking" message's record names it).
pub fn tends(db: &crate::db::Db, id: &str) -> bool {
    db.meta_get(&format!("{META_TURN}{id}"))
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty())
}

/// The turn the hub tends for `chat` (topic `thread`), if any.
fn tended(db: &crate::db::Db, chat: i64, thread: Option<i64>) -> Option<Turn> {
    db.meta_get(&meta_key(chat, thread))
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// The worker that holds this Telegram chat's turn that has not started
/// (the hub still tends it, its "thinking" message is up): a follow-up goes
/// there too, so the chat stays one session and a move carries both.
/// `skip`: workers that did not take the connection just now.
pub fn holder(config: &ConfigHandle, db: &Db, chat: i64, skip: &[String]) -> Option<WorkerEntry> {
    let thread = telegram_topic()?;
    let turn = tended(db, chat, thread)?;
    if !open(db, &turn) {
        return None;
    }
    if skip.contains(&turn.worker) {
        return None;
    }
    config
        .read()
        .workers
        .iter()
        .find(|w| w.enabled && !w.local && w.name == turn.worker)
        .cloned()
}

/// The turn still waits for its answer: its "thinking" message is up, or
/// was just handed to the bot and is not sent yet (the bot sends it after
/// the route returns; an answer ends the turn's record at once).
fn open(db: &Db, turn: &Turn) -> bool {
    crate::telegram::hub_interim(db, turn.chat, turn.thread).is_some()
        || (!turn.seen_up && unix_now() - turn.posted < SEND_GRACE_SECS)
}

/// Hub side, from [`super::assistant::route`]: worker `w` took the chat's
/// turn; `outs` is its answer for the hub's bot. Shows the turn's state on
/// the "thinking" message (`busy`: why `w` is busy; `left`: the worker the
/// chat left, and why) and keeps the turn to tend. Telegram only.
pub fn took(
    config: &ConfigHandle,
    db: &Db,
    w: &WorkerEntry,
    req: &Request,
    outs: &mut Vec<Outgoing>,
    busy: Option<&str>,
    left: Option<(String, String)>,
) {
    if req.slack.is_some() || req.kind != Kind::Chat {
        return;
    }
    let Some(at) = outs.iter().position(|o| {
        o.text.starts_with(crate::telegram::INTERIM_PREFIX) && o.edit_message_id.is_none()
    }) else {
        return;
    };
    let up = crate::telegram::hub_interim(db, req.chat, req.thread);
    let earlier = tended(db, req.chat, req.thread)
        .filter(|t| t.worker == w.name)
        .filter(|t| open(db, t));
    // A follow-up whose turn's "thinking" message is not sent yet: no second
    // one (the first shows the turn; the tending edits it).
    if let (Some(mut turn), None) = (earlier.clone(), up.as_ref()) {
        let behind = outs[at].text == crate::telegram::INTERIM_QUEUED_TEXT;
        outs.remove(at);
        turn.text = req.text.clone();
        turn.texts.push(req.text.clone());
        turn.behind = turn.behind || behind;
        turn.prior_answer = turn.prior_answer || behind || turn.started;
        turn.joined = unix_now();
        turn.save(db);
        return;
    }
    let o = &mut outs[at];
    let behind = o.text == crate::telegram::INTERIM_QUEUED_TEXT;
    // A follow-up to a turn the hub tends on this worker ([`holder`]) joins
    // it: the wait, the moves and where it came from carry on.
    // A follow-up shows on the turn's one "thinking" message (edited), not
    // a second one the earlier answer would take down.
    if earlier.is_some() {
        o.edit_message_id = up.map(|(id, _)| id);
    }
    let state = if behind {
        TurnState::Behind
    } else if let Some(why) = busy {
        TurnState::Queued(Some(why))
    } else if earlier.is_some() {
        // The earlier message has not started either.
        TurnState::Queued(None)
    } else {
        TurnState::Running
    };
    let t = unix_now();
    let mut turn = earlier.unwrap_or_else(|| {
        let (from, from_why) = left.unwrap_or_default();
        Turn {
            worker: w.name.clone(),
            chat: req.chat,
            thread: req.thread,
            first: t,
            at: t,
            from,
            from_why,
            ..Default::default()
        }
    });
    let agent = crate::telegram::configured_agent_name(config);
    o.text = state_text(&agent, &w.name, state, turn.moved());
    turn.text = req.text.clone();
    turn.texts.push(req.text.clone());
    turn.posted = t;
    turn.shown = o.text.clone();
    turn.markup = o.markup.clone();
    turn.behind = behind;
    // Joining a turn whose run started (its answer not through yet): that
    // answer is the earlier reply's, not this message's.
    turn.prior_answer = turn.prior_answer || behind || turn.started;
    turn.joined = t;
    turn.save(db);
}

/// Hub side, from `hub_report::flush_chat_alerts`: an assistant answer for
/// `chat` (topic `thread`) arrived. False when the hub keeps the "thinking"
/// message: the answer is for the reply a tended follow-up waited behind,
/// and that follow-up's own wait starts now. `kept`: chats this flush
/// already kept it for or ended it in (the parts of one answer): a later
/// part answers false, so it never ends the next turn's message (#540).
pub fn answer_ends_interim(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    thread: Option<i64>,
    kept: &mut std::collections::HashSet<String>,
) -> bool {
    let id = chat_id(chat, thread);
    if kept.contains(&id) {
        return false;
    }
    let lock = chat_lock(chat, thread);
    let _held = crate::util::lock_or_recover(&lock);
    let Some(mut turn) = tended(db, chat, thread) else {
        // Its first row ends it; the answer's later rows here do not (#540).
        kept.insert(id);
        return true;
    };
    if turn.dropping {
        // An answer while a drop is not settled: the drop never landed and
        // the turn ran there. The tending settles it (and sends what the
        // hub kept meanwhile there); the "thinking" message stays till then.
        kept.insert(id);
        return false;
    }
    if !turn.prior_answer {
        // Its answer: the turn is over (a next message starts its own).
        // Messages still kept on the hub keep the record until they reach
        // the worker ([`tend`]); a new message waits behind them.
        if turn.held.is_empty() {
            db.meta_delete(&turn.meta_key()).or_log("db.meta_delete");
        }
        kept.insert(id);
        return true;
    }
    // The answer of the reply it waited behind: it keeps the message, and
    // its own wait starts now (unless the tending saw it start already).
    turn.prior_answer = false;
    // That run is over: a run of this turn from now on is its own.
    turn.started = false;
    if turn.behind {
        turn.behind = false;
        turn.at = unix_now();
        let agent = crate::telegram::configured_agent_name(config);
        let text = state_text(&agent, &turn.worker, TurnState::Queued(None), turn.moved());
        show(config, db, &mut turn, text);
    }
    turn.idle_since = 0;
    turn.save(db);
    kept.insert(id);
    false
}

/// Hub side, from [`super::assistant::route`] under the chat's lock: a drop
/// of this chat's turn whose answer was lost is settled before a new
/// message `text` is sent anywhere, so the message joins the turn where it
/// is now and the old worker cannot start it alone. Still not settled: the
/// hub keeps `text` with the turn (sent with it where it goes) and answers
/// `true`; nothing is sent for it now.
pub fn settle_before_routing(shared: &Shared, chat: i64, thread: Option<i64>, text: &str) -> bool {
    let Some(mut turn) =
        tended(&shared.db, chat, thread).filter(|t| t.dropping || !t.held.is_empty())
    else {
        return false;
    };
    let cfg = shared.config.snapshot();
    let Some(w) = cfg
        .workers
        .iter()
        .find(|w| w.enabled && !w.local && w.name == turn.worker)
        .cloned()
    else {
        return false;
    };
    if turn.dropping {
        let why = format!("queued {}s", unix_now() - turn.at);
        move_turn(shared, &cfg, &w, &mut turn, &why);
    }
    // Messages kept earlier that have not reached the turn's worker yet go
    // first: the new one waits behind them, so the chat keeps its order.
    if !turn.dropping && !turn.held.is_empty() {
        let like = Request {
            kind: Kind::Chat,
            chat,
            text: String::new(),
            key: turn.key(),
            message_id: None,
            message_text: None,
            slack: None,
            thread,
            id: String::new(),
        };
        send_held(&shared.config, &w, &mut turn, &like);
    }
    let kept = turn.dropping || !turn.held.is_empty();
    if kept {
        tracing::info!(worker = %w.name, task = %turn.key(), "hub: the assistant turn is not settled (a drop, or messages kept on the hub); the new message waits with the turn");
        turn.hold(text);
        turn.texts.push(text.to_string());
        turn.text = text.to_string();
    }
    turn.save(&shared.db);
    kept
}

/// The turn's row on its worker's `/status`: its status and why it waits.
fn row_of(status: &Value, key: &str) -> Option<(String, Option<String>)> {
    let s = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).map(str::to_string);
    let found = |r: &&Value| r.get("key").and_then(Value::as_str) == Some(key);
    let state = status
        .get("tasks")
        .and_then(Value::as_array)
        .and_then(|t| t.iter().find(found))
        .and_then(|r| s(r, "status"))?;
    let why = status
        .get("groups")
        .and_then(Value::as_object)
        .and_then(|g| {
            g.values()
                .filter_map(Value::as_array)
                .flatten()
                .find(found)
                .and_then(|r| s(r, "why"))
        })
        .filter(|w| !w.trim().is_empty());
    Some((state, why))
}

/// The worker's `/status` as the hub read it, read again when older than
/// `max_age` seconds. Blocking.
fn fresh_view(shared: &Shared, w: &WorkerEntry, max_age: i64) -> Option<View> {
    fresh_view_within(shared, w, max_age, Duration::from_secs(5))
}

/// [`fresh_view`] with the read's `timeout`.
fn fresh_view_within(
    shared: &Shared,
    w: &WorkerEntry,
    max_age: i64,
    timeout: Duration,
) -> Option<View> {
    let t = now();
    let tried = shared
        .fleet
        .hub_view
        .snapshot()
        .get(&w.name)
        .and_then(|s| s.tried_at);
    if tried.is_none_or(|at| t.duration_since(at).as_secs() >= max_age) {
        let _ = crate::hub::fetch_worker(shared, w, timeout);
    }
    let seen = shared.fleet.hub_view.snapshot();
    let snap = seen.get(&w.name)?;
    Some(View {
        status: snap.status.clone(),
        error: snap.error.clone(),
        misses: snap.misses,
        worker: w.clone(),
    })
}

/// Hub side: look at every turn the hub tends once. Shows its state on its
/// "thinking" message and moves one queued too long. Blocking.
pub fn tend_turns(shared: &Shared) {
    let cfg = shared.config.snapshot();
    let turns = shared.db.meta_with_prefix(META_TURN).unwrap_or_default();
    for (id, raw) in turns {
        let meta = format!("{META_TURN}{id}");
        let Ok(turn) = serde_json::from_str::<Turn>(&raw) else {
            shared.db.meta_delete(&meta).or_log("db.meta_delete");
            continue;
        };
        // #541: its worker's `/status` is read before the chat's lock, so a
        // message to that chat never waits on the read.
        if let Some(w) = cfg
            .workers
            .iter()
            .find(|w| w.enabled && !w.local && w.name == turn.worker)
        {
            fresh_view(shared, w, READ_EVERY_SECS);
        }
        // Under the chat's lock, as it is now (a message may have joined it).
        let lock = chat_lock(turn.chat, turn.thread);
        let _held = crate::util::lock_or_recover(&lock);
        let Some(mut turn) = tended(&shared.db, turn.chat, turn.thread) else {
            continue;
        };
        let keep = !cfg.hub.assistant_hosts.is_empty() && tend(shared, &cfg, &mut turn);
        if !keep {
            if !turn.held.is_empty() {
                // A real give-up: the chat is told, not left waiting.
                tracing::error!(task = %turn.key(), "hub: {} message(s) kept for the assistant turn could not reach worker {}; the chat is told", turn.held.len(), turn.worker);
                crate::telegram::send_from_hub(
                    &shared.config, &shared.db,
                    crate::telegram::Outgoing {
                        chat_id: turn.chat,
                        text: format!(
                            "⚠️ {} message(s) of yours could not reach the assistant on worker {}. Send them again.",
                            turn.held.len(),
                            turn.worker
                        ),
                        markup: None,
                        edit_message_id: None,
                        callback_toast: None,
                        task_key: None,
                        thread_id: turn.thread,
                    });
            }
            shared.db.meta_delete(&meta).or_log("db.meta_delete");
        }
    }
}

/// One turn; false when it needs no more tending.
fn tend(shared: &Shared, cfg: &crate::config::Config, turn: &mut Turn) -> bool {
    let t = unix_now();
    // Messages kept on the hub that have not reached the turn's worker go
    // first, whatever else ends the turn (its answer, its message gone, an
    // idle row): the record stays until they are taken, for a day at most
    // (#538).
    if !turn.dropping && !turn.held.is_empty() {
        let Some(w) = cfg
            .workers
            .iter()
            .find(|w| w.enabled && !w.local && w.name == turn.worker)
            .cloned()
        else {
            return false;
        };
        let like = Request {
            kind: Kind::Chat,
            chat: turn.chat,
            text: String::new(),
            key: turn.key(),
            message_id: None,
            message_text: None,
            slack: None,
            thread: turn.thread,
            id: String::new(),
        };
        send_held(&shared.config, &w, turn, &like);
        turn.save(&shared.db);
        if !turn.held.is_empty() {
            return t - turn.first <= KEEP_DROPPING_SECS;
        }
    }
    if !turn.dropping && t - turn.at.max(turn.posted) > KEEP_TURN_SECS {
        return false;
    }
    // Its answer took the "thinking" message's place: done. Not up yet,
    // just handed over: the bot is about to send it. A drop not settled
    // keeps the message (the turn may still move, with what it holds).
    if !turn.dropping && crate::telegram::hub_interim(&shared.db, turn.chat, turn.thread).is_none()
    {
        return !turn.seen_up && t - turn.posted < SEND_GRACE_SECS;
    }
    turn.seen_up = true;
    let Some(w) = cfg
        .workers
        .iter()
        .find(|w| w.enabled && !w.local && w.name == turn.worker)
        .cloned()
    else {
        return false;
    };
    // A drop whose answer was lost: ask that worker again (it gives the
    // same messages, or says the turn ran there). Whatever its `/status`
    // says: a dispatch tick may show the dropped turn `running` for a
    // moment, which is not its run, and the ask does not need the read, so
    // a slow or failed read never leaves the messages taken (#538).
    if turn.dropping {
        // Not settled in a day: the old worker takes the messages back.
        if t - turn.first > KEEP_DROPPING_SECS {
            return give_back(&shared.config, &shared.db, &w, turn, t);
        }
        let why = format!("queued {}s", t - turn.at);
        move_turn(shared, cfg, &w, turn, &why);
        turn.save(&shared.db);
        return true;
    }
    // Read before the lock ([`tend_turns`]); a read that failed just now
    // keeps the last good one, which says nothing of now: wait for the
    // next one (#538).
    let Some(view) = fresh_view(shared, &w, i64::MAX).filter(|v| v.error.is_empty()) else {
        return true;
    };
    let key = turn.key();
    let row = view.status.as_ref().and_then(|s| row_of(s, &key));
    if row
        .as_ref()
        .is_some_and(|(s, _)| matches!(s.as_str(), "queued" | "running"))
    {
        turn.idle_since = 0;
    }
    let agent = crate::telegram::configured_agent_name(&shared.config);
    match row {
        // The chat's earlier reply still runs: this turn waits behind it.
        Some((status, _)) if status == "running" && turn.behind && !own_run(turn, &view, &key) => {
            let text = state_text(&agent, &turn.worker, TurnState::Behind, turn.moved());
            show(&shared.config, &shared.db, turn, text);
            turn.save(&shared.db);
            true
        }
        // Its run started: nothing to move. Tended on while its message is
        // up, so a follow-up joins it on this worker ([`holder`]); a wait
        // after it (a retry) counts from now.
        Some((status, _)) if status == "running" => {
            let text = state_text(&agent, &turn.worker, TurnState::Running, turn.moved());
            show(&shared.config, &shared.db, turn, text);
            turn.started = true;
            turn.at = t;
            turn.save(&shared.db);
            true
        }
        Some((status, why)) if status == "queued" => {
            // The reply it waited behind is over: its own wait starts now.
            if turn.behind {
                turn.behind = false;
                turn.at = t;
            }
            let busy = chat_load(&view, cfg.hub.placement_max_load).busy;
            let why = why.or(busy);
            let after = cfg.hub.assistant_move_after;
            let due = !after.is_zero() && t - turn.at >= after.as_secs() as i64;
            if due && !turn.stay && turn.moves < MAX_MOVES {
                let reason = format!(
                    "queued {}s: {}",
                    t - turn.at,
                    why.as_deref().unwrap_or("waiting for its turn")
                );
                if move_turn(shared, cfg, &w, turn, &reason) {
                    turn.save(&shared.db);
                    return true;
                }
            }
            let text = state_text(
                &agent,
                &turn.worker,
                TurnState::Queued(why.as_deref()),
                turn.moved(),
            );
            show(&shared.config, &shared.db, turn, text);
            turn.save(&shared.db);
            true
        }
        // Over there and its message still up a minute later (its answer
        // went by while the hub kept the message for a follow-up): done.
        Some(_) if turn.idle_since > 0 && t - turn.idle_since > IDLE_END_SECS => {
            let cfg_tg = cfg.telegram.clone();
            crate::telegram::end_hub_interim(&shared.db, &cfg_tg, turn.chat, turn.thread);
            false
        }
        Some(_) => {
            if turn.idle_since == 0 {
                turn.idle_since = t;
                turn.save(&shared.db);
            }
            true
        }
        // Not listed yet: its answer is on its way.
        _ => true,
    }
}

/// #538: a drop that did not settle in [`KEEP_DROPPING_SECS`] is undone:
/// `w`, the worker it was asked of, takes back whatever the drop's mark
/// took (nothing, when the drop never landed: then the messages are still
/// queued there), and the turn stays there. Idempotent, so it is asked
/// again until it goes through, for [`KEEP_GIVING_BACK_SECS`] at most.
/// False when the turn is let go.
fn give_back(config: &ConfigHandle, db: &Db, w: &WorkerEntry, turn: &mut Turn, t: i64) -> bool {
    let key = turn.key();
    let undo = Request {
        kind: Kind::Move,
        chat: turn.chat,
        text: format!("{MOVE_UNDO} {}", turn.drop_mark.max(1)),
        key: key.clone(),
        message_id: None,
        message_text: None,
        slack: None,
        thread: turn.thread,
        id: String::new(),
    };
    match send(config, w, &undo) {
        Ok(_) => {
            tracing::warn!(worker = %w.name, task = %key, "hub: a drop of the assistant turn did not settle in a day; its messages went back to that worker");
            turn.dropping = false;
            turn.stay = true;
            turn.at = t;
            send_held(config, w, turn, &undo);
            turn.save(db);
            true
        }
        Err(e) if e.contains("not a move") => {
            tracing::error!(worker = %w.name, task = %key, "hub: a drop of the assistant turn did not settle in a day and that worker is too old to take its messages back; they stay taken there (upgrade it)");
            false
        }
        Err(e) if t - turn.first > KEEP_GIVING_BACK_SECS => {
            tracing::error!(worker = %w.name, task = %key, "hub: the messages of an assistant turn whose drop never settled could not be given back in a week; they stay taken on that worker: {e}");
            false
        }
        Err(e) => {
            tracing::debug!(worker = %w.name, task = %key, "hub: giving an unsettled drop back failed; asked again: {e}");
            true
        }
    }
}

/// A `running` row of a turn that waits behind a reply: is it this turn's
/// own run (its `run_started_at` at or after the message joined)?
fn own_run(turn: &mut Turn, view: &View, key: &str) -> bool {
    let started = view
        .status
        .as_ref()
        .and_then(|s| s.get("tasks"))
        .and_then(Value::as_array)
        .and_then(|t| {
            t.iter()
                .find(|r| r.get("key").and_then(Value::as_str) == Some(key))
        })
        .and_then(|r| r.get("run_started_at"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let own = crate::rfc3339::parse(&started).is_some_and(|at| at.as_second() >= turn.joined);
    if own {
        turn.behind = false;
    }
    own
}

/// Edit the "thinking" message to `text` when it says something else.
fn show(config: &ConfigHandle, db: &Db, turn: &mut Turn, text: String) {
    if text == turn.shown {
        return;
    }
    if crate::telegram::edit_hub_interim(
        config,
        db,
        turn.chat,
        turn.thread,
        &text,
        turn.markup.clone(),
    ) {
        turn.shown = text;
    }
}

/// A [`send`] error after which the worker may or may not have done it
/// (no answer, or an unexpected status).
fn ambiguous(e: &str) -> bool {
    e.contains("may or may not")
}

/// A drop refusal after which the turn stays where it is for good: it ran
/// or runs there, or that worker is older than the move.
fn stays(e: &str) -> bool {
    [
        "run has started",
        "already ran",
        "no such turn",
        "unknown variant",
    ]
    .iter()
    .any(|w| e.contains(w))
}

/// After a chat request whose answer was lost: does the worker have the
/// turn? `row`: its row as read again (`None`: the read failed; `Some(None)`:
/// not listed) with its status and `run_started_at`; `sent`: when the hub
/// sent it. Listed `queued` or `running`, or a run started since, is yes;
/// `None` is not known.
fn took_it(row: Option<Option<(&str, &str)>>, sent: i64) -> Option<bool> {
    let row = row?;
    let started_since = |at: &str| crate::rfc3339::parse(at).is_some_and(|t| t.as_second() >= sent);
    Some(matches!(
        row,
        Some((status, started)) if matches!(status, "queued" | "running") || started_since(started)
    ))
}

/// Send the messages the hub kept with `turn` (while a drop of it was not
/// settled) to `w`, where the turn stays, one request each (the worker runs
/// every queued message of a chat as one turn). What did not go through
/// stays kept, tried again on the next pass. Each message carries the id it
/// got when it was kept ([`Request::id`]), the same on every try, so one
/// whose answer was lost is sent again and taken once (#538).
fn send_held(config: &ConfigHandle, w: &WorkerEntry, turn: &mut Turn, like: &Request) {
    turn.fix_held_ids();
    let key = turn.key();
    let mut sent = 0;
    for (text, id) in turn.held.iter().zip(&turn.held_ids) {
        let req = Request {
            kind: Kind::Chat,
            text: text.clone(),
            key: String::new(),
            id: id.clone(),
            ..like.clone()
        };
        if let Err(e) = send(config, w, &req) {
            tracing::warn!(worker = %w.name, task = %key, "hub: sending a kept message failed; tried again on the next pass: {e}");
            break;
        }
        sent += 1;
    }
    turn.held.drain(..sent);
    turn.held_ids.drain(..sent);
}

/// A new [`Request::id`] for a kept message: unique per hub process and
/// time.
fn new_held_id() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("held-{ms}-{n}")
}

/// The turn `key` has a live row (`queued` or `running`) on that worker.
fn live_row(v: &View, key: &str) -> bool {
    v.status
        .as_ref()
        .and_then(|s| row_of(s, key))
        .is_some_and(|(s, _)| matches!(s.as_str(), "queued" | "running"))
}

/// Move a queued turn off `old` to a worker that is not busy, as one
/// message (its messages in order) in one request. False when there is
/// none, or `old` would not let it go, or the new worker did not take it
/// (then it goes back to `old` and stays there).
///
/// A drop is idempotent on the worker ([`release_queued`]): asked again
/// after a lost answer, it gives the same messages, or says the turn ran.
/// So the hub moves only what the old worker handed over, never its own copy.
fn move_turn(
    shared: &Shared,
    cfg: &crate::config::Config,
    old: &WorkerEntry,
    turn: &mut Turn,
    why: &str,
) -> bool {
    let joined = |bodies: &[String]| bodies.join("\n\n");
    let views = views(shared);
    let key = turn.key();
    let mut skip = vec![old.name.clone()];
    if !turn.from.is_empty() {
        skip.push(turn.from.clone());
    }
    // #538: a worker where this chat already has a live turn (a reply
    // running there) is no place to move to; and its live row would say
    // nothing on whether a lost request landed there.
    skip.extend(
        views
            .iter()
            .filter(|v| live_row(v, &key))
            .map(|v| v.worker.name.clone()),
    );
    let target = loop {
        let placed = place(
            &views,
            &cfg.hub.assistant_hosts,
            None,
            &skip,
            cfg.hub.placement_max_load,
        );
        // A drop that may have gone through is settled even with no idle
        // worker: then a busy one, else (no other worker up) the old
        // worker again.
        let cand = match placed {
            Some(p) if p.busy.is_none() || turn.dropping => p.worker,
            _ if turn.dropping => break old.clone(),
            _ => return false,
        };
        // Its row there as read just now, not up to a minute ago. A read
        // that failed changes nothing: tried again on the next pass (a
        // drop not settled stays to be settled, never handed back for it).
        // A live row there: another worker.
        match fresh_view_within(shared, &cand, READ_EVERY_SECS, super::PLACE_TIMEOUT) {
            Some(v) if v.error.is_empty() && !live_row(&v, &key) => break cand,
            Some(v) if v.error.is_empty() => skip.push(cand.name.clone()),
            _ => return false,
        }
    };
    // A retry after a lost answer asks for the messages that drop already
    // took, by its mark ([`release_queued`]); a new drop has a new mark.
    if !turn.dropping {
        turn.drop_mark = new_mark();
    }
    let drop = Request {
        kind: Kind::Move,
        chat: turn.chat,
        text: move_text(turn.drop_mark.max(1), turn.dropping),
        key: key.clone(),
        message_id: None,
        message_text: None,
        slack: None,
        thread: turn.thread,
        id: String::new(),
    };
    // The old worker answers with every message of the turn it dropped,
    // oldest first (one per `outgoing` entry).
    let bodies: Vec<String> = match send(&shared.config, old, &drop) {
        Ok(outs) => outs
            .into_iter()
            .map(|o| o.text)
            .filter(|t| !t.trim().is_empty())
            .collect(),
        // The answer was lost: ask again next time (the same answer, or
        // that the turn ran there).
        Err(e) if ambiguous(&e) => {
            tracing::info!(worker = %old.name, task = %key, "hub: the drop answer was lost ({e}); asking again");
            turn.dropping = true;
            return false;
        }
        // It ran (or runs) there, or an older worker without the move:
        // it stays. Anything else (not reachable, a key problem) is tried
        // again after another `assistant_move_after`.
        Err(e) => {
            tracing::info!(worker = %old.name, task = %key, "hub: the assistant turn stays where it is: {e}");
            turn.at = unix_now();
            if stays(&e) {
                // It ran or runs there: the drop never landed. Messages the
                // hub kept meanwhile go there now, as one.
                turn.stay = true;
                turn.dropping = false;
                send_held(&shared.config, old, turn, &drop);
            }
            // A passing failure: a drop that may have landed stays to be
            // settled; anything else is tried again after another wait.
            return false;
        }
    };
    turn.dropping = false;
    // Messages the hub kept while the drop was not settled go with the turn
    // (kept till they are sent).
    let mut bodies = bodies;
    bodies.extend(turn.held.iter().cloned());
    if bodies.is_empty() {
        turn.stay = true;
        return false;
    }
    let chat = |text: String| Request {
        kind: Kind::Chat,
        text,
        key: String::new(),
        ..drop.clone()
    };
    let hand_back = |turn: &mut Turn, why: &str| {
        tracing::warn!(task = %key, "hub: the assistant turn goes back to {} ({why})", old.name);
        turn.at = unix_now();
        // #538: the old worker takes back the messages the drop took (by
        // its mark), so nothing is sent again: asked again after a lost
        // answer, it finds none to take back.
        let undo = Request {
            text: format!("{MOVE_UNDO} {}", turn.drop_mark.max(1)),
            ..drop.clone()
        };
        match send(&shared.config, old, &undo) {
            Ok(_) => {
                turn.stay = true;
                send_held(&shared.config, old, turn, &drop);
            }
            // An older worker without the undo: its messages go back as a
            // message, as before.
            Err(e) if e.contains("not a move") => {
                let parts = if joined(&bodies).len() <= MAX_TEXT {
                    vec![joined(&bodies)]
                } else {
                    bodies.clone()
                };
                turn.fix_held_ids();
                let kept = (
                    std::mem::take(&mut turn.held),
                    std::mem::take(&mut turn.held_ids),
                );
                turn.stay = true;
                for (i, body) in parts.iter().enumerate() {
                    match send(&shared.config, old, &chat(body.clone())) {
                        Ok(_) => {}
                        // Nothing went: the drop is asked again, and the
                        // messages kept on the hub stay kept to go with it.
                        Err(e) if i == 0 && !ambiguous(&e) => {
                            tracing::warn!(worker = %old.name, task = %key, "hub: handing the assistant turn back failed; tried again: {e}");
                            (turn.held, turn.held_ids) = kept;
                            turn.dropping = true;
                            turn.stay = false;
                            return;
                        }
                        // The parts after it did not go: kept, and sent on
                        // the next pass ([`send_held`]). One with no answer
                        // is not sent again: this older worker cannot tell
                        // a repeat ([`Request::id`]).
                        Err(e) => {
                            let next = if ambiguous(&e) { i + 1 } else { i };
                            tracing::warn!(worker = %old.name, task = %key, "hub: handing the assistant turn back failed at part {}; {} part(s) kept to send again (upgrade worker {}): {e}", i + 1, parts.len() - next, old.name);
                            turn.set_held(parts[next..].to_vec());
                            return;
                        }
                    }
                }
            }
            // Not known to be back there (refused, unreachable, or the
            // answer lost): the drop is asked again. Its mark gives the same
            // messages, or takes them again once the undo landed, or says
            // the turn ran there. The hub keeps what it holds.
            Err(e) => {
                tracing::warn!(worker = %old.name, task = %key, "hub: handing the assistant turn back failed; asked again: {e}");
                turn.dropping = true;
                turn.stay = false;
            }
        }
    };
    if target.name == old.name {
        hand_back(turn, "no other worker is up");
        return false;
    }
    // Longer than one chat request can carry: it stays.
    if joined(&bodies).len() > MAX_TEXT {
        hand_back(turn, "too long to move in one request");
        return false;
    }
    let new = target;
    let req = chat(joined(&bodies));
    let sent = unix_now();
    let took = match send(&shared.config, &new, &req) {
        Ok(outs) => Ok(outs),
        // No answer: read the new worker until it is known whether it took
        // the turn. Unknown at the end: it stays there (a message twice is
        // worse than a wait).
        Err(e) if ambiguous(&e) => {
            let mut known = None;
            for i in 0..3 {
                if i > 0 {
                    std::thread::sleep(Duration::from_secs(2));
                }
                let st = fresh_view(shared, &new, 0)
                    .filter(|v| v.error.is_empty())
                    .and_then(|v| v.status);
                let row = st.as_ref().map(|st| {
                    let status = row_of(st, &key).map(|(s, _)| s);
                    let started = st
                        .get("tasks")
                        .and_then(Value::as_array)
                        .and_then(|t| {
                            t.iter()
                                .find(|r| r.get("key").and_then(Value::as_str) == Some(&key))
                        })
                        .and_then(|r| r.get("run_started_at"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    status.map(|s| (s, started))
                });
                known = took_it(
                    row.as_ref()
                        .map(|r| r.as_ref().map(|(a, b)| (a.as_str(), b.as_str()))),
                    sent,
                );
                if known.is_some() {
                    break;
                }
            }
            match known {
                Some(false) => Err(e),
                Some(true) => Ok(Vec::new()),
                None => {
                    tracing::warn!(to = %new.name, task = %key, "hub: no answer from the new worker and its status cannot be read; the turn is taken as moved");
                    Ok(Vec::new())
                }
            }
        }
        Err(e) => Err(e),
    };
    match took {
        Ok(outs) => {
            let mut markup = None;
            for mut o in answer(&shared.config, &shared.db, &new, &req, outs) {
                if o.text.starts_with(crate::telegram::INTERIM_PREFIX)
                    && o.edit_message_id.is_none()
                {
                    markup = o.markup;
                    continue;
                }
                o.thread_id = turn.thread;
                crate::telegram::send_from_hub(&shared.config, &shared.db, o);
            }
            keep_for(&shared.db, turn.chat, turn.thread, &new.name);
            turn.clear_held();
            tracing::info!(from = %old.name, to = %new.name, task = %key, "hub: moved a queued assistant turn ({why})");
            turn.from = old.name.clone();
            turn.from_why = why.to_string();
            turn.worker = new.name.clone();
            turn.at = unix_now();
            turn.moves += 1;
            turn.texts = vec![req.text.clone()];
            if markup.is_some() {
                turn.markup = markup;
            }
            let agent = crate::telegram::configured_agent_name(&shared.config);
            let text = state_text(&agent, &new.name, TurnState::Running, turn.moved());
            show(&shared.config, &shared.db, turn, text);
            true
        }
        Err(e) => {
            hand_back(turn, &format!("{} did not take it: {e}", new.name));
            false
        }
    }
}

/// Hub service: tend the turns it placed every few seconds.
pub async fn tend_loop(shared: std::sync::Arc<Shared>) {
    loop {
        tokio::time::sleep(TEND_EVERY).await;
        // #549: a hub that runs the assistant itself places no turn.
        let on = routes_here(&shared.config, &shared.serve) && {
            let cfg = shared.config.read();
            !cfg.hub.assistant_hosts.is_empty() && !super::assistant::local_mode(&cfg)
        };
        if !on {
            continue;
        }
        // #541: the workers' `/status` stays fresh for placing a turn, read
        // beside the tending (one read pass at a time).
        static WARMING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARMING.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let s = shared.clone();
            tokio::task::spawn_blocking(move || {
                struct Done;
                impl Drop for Done {
                    fn drop(&mut self) {
                        WARMING.store(false, std::sync::atomic::Ordering::Release);
                    }
                }
                let _done = Done;
                super::warm_views(&s);
            });
        }
        let s = shared.clone();
        let _ = tokio::task::spawn_blocking(move || tend_turns(&s)).await;
    }
}

// ------------------------------------------------------------- worker side

/// Worker side of a move: drop this chat's assistant turn `key` while it
/// has not started (its messages marked taken by `-mark`, the task back to
/// waiting). Its messages, oldest first, for the worker that runs it
/// instead; the reason when it cannot. `again` (a retry after a lost
/// answer): the messages that drop (`mark`) already took come first, then
/// any still queued, so the same turn moves whole; a run that started since
/// took none of them. A turn that ran here says so (never "waiting" alone,
/// which a normal finish also leaves).
pub fn release_queued(
    db: &Db,
    run_state: &RunState,
    key: &str,
    mark: i64,
    again: bool,
) -> std::result::Result<Vec<String>, String> {
    let err = |e: anyhow::Error| format!("{e:#}");
    // Not a run id (they count up from 1), so no `unconsume_run` puts them
    // back.
    let taken = -mark.max(1);
    // Under the in-flight lock: the scheduler registers a run there before
    // it claims the task, so the turn is either started or dropped.
    let inflight = crate::util::lock_or_recover(&run_state.inflight);
    let mut bodies = if again {
        db.marked(key, taken).map_err(err)?
    } else {
        Vec::new()
    };
    if inflight.contains_key(key) || db.open_run_for_task(key).map_err(err)?.is_some() {
        if bodies.is_empty() {
            return Err("its run has started".into());
        }
        // The drop landed before that run: it is the turn's messages still.
        return Ok(bodies);
    }
    let Some(task) = db.get_task(key).map_err(err)? else {
        return Err("no such turn here".into());
    };
    let pending = db.pending_messages(key).map_err(err)?;
    if !pending.is_empty() {
        if task.status != "queued" {
            return Err(format!("it is {}, not queued", task.status));
        }
        let ids: Vec<i64> = pending.iter().map(|m| m.id).collect();
        // Taken by no run here: the turn runs on another worker. A dispatch
        // tick that read the task before this may still claim it
        // (`claim_task` takes `waiting` too); with no message left
        // `scheduler/execute.rs` sets it back to waiting and runs nothing.
        // Keep that exit if either side changes.
        // One transaction (#538): never taken with the task left `queued`.
        db.release_messages(key, &ids, taken).map_err(err)?;
        bodies.extend(pending.into_iter().map(|m| m.body));
    }
    drop(inflight);
    if bodies.is_empty() {
        return Err("it already ran".into());
    }
    Ok(bodies)
}

/// Worker side of a hand-back (#538): the messages drop `mark` took from
/// turn `key` are pending here again and the turn is queued. Asked again
/// (its answer lost), it finds none and says so the same way: the hub can
/// always ask again, and nothing is ever sent twice.
pub fn restore_dropped(
    db: &Db,
    run_state: &RunState,
    key: &str,
    mark: i64,
) -> std::result::Result<usize, String> {
    let _inflight = crate::util::lock_or_recover(&run_state.inflight);
    db.restore_marked(key, -mark.max(1))
        .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests;

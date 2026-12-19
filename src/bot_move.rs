//! Move the chat bot between the two services of a host (#447, part 4).
//!
//! A host with a hub service (`hub.toml`) and a worker service
//! (`config.toml`) runs the Telegram and Slack bot in whichever file has it
//! on. `atr service move-bot hub` moves it to the hub in one step and
//! `atr service move-bot worker` moves it back (the rollback):
//!
//! 1. plan both edits with `toml_edit`: `[telegram]` / `[slack]`
//!    `enabled = false` in the file it leaves, `enabled = true` in the file
//!    it goes to, plus the keys of that table the target file does not have
//!    yet. A target that names another token is refused: that would be
//!    another bot, not a move;
//! 2. save both files in a new folder `move-bot-backup/<UTC time>/` beside
//!    them, with a `pending` marker that names the move;
//! 3. write the file the bot leaves first and wait until no process on this
//!    host holds the token's receiver lock ([`crate::bot_lock`]): a running
//!    service reloads its config within seconds and lets the lock go after
//!    its current long poll;
//! 4. then write the file the bot goes to (and drop the marker), and wait
//!    until a process holds the lock again (the other service took it).
//!
//! A run stopped between 3 and 4 (Ctrl-C, a kill) leaves the bot off in
//! both files; the marker makes the next run, in either direction, turn it
//! on in its target instead of refusing with "no chat bot is on". The
//! marker also holds the time the file the bot leaves was written: once
//! that file was changed by hand, the marker is stale and never turns a
//! bot on again.
//!
//! So the bot is never on in both files, and nothing is restarted: no task
//! is interrupted. [`doctor_line`] is the `atr doctor` side: it flags a
//! token that is on in both files.

use crate::bot_lock::{self, Kind as Bot};
use crate::config::{load_config, parse_config_toml, Config};
use crate::service::{Kind, Pair};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use toml_edit::{value, DocumentMut, Item};

/// Both bots, in the order they are named.
pub const BOTS: [Bot; 2] = [Bot::Telegram, Bot::Slack];

/// How long [`move_bot`] waits for a service to let the bot go, or take it.
/// A service sees a config change within 5 seconds; Telegram's long poll
/// holds the lock up to 25 seconds more.
pub const WAIT: Duration = Duration::from_secs(60);

fn on(cfg: &Config, bot: Bot) -> bool {
    match bot {
        Bot::Telegram => cfg.telegram.enabled,
        Bot::Slack => cfg.slack.enabled,
    }
}

/// Does a process on `cfg` receive for `bot` (and so take its lock)?
fn receives(cfg: &Config, bot: Bot) -> bool {
    match bot {
        Bot::Telegram => {
            cfg.telegram.enabled && !crate::telegram::allowed_chats(&cfg.telegram).is_empty()
        }
        Bot::Slack => cfg.slack.enabled && !cfg.slack.allowed_user_ids.is_empty(),
    }
}

/// What a receiver of `bot` in `cfg` would take: the lock file named after
/// its token, or, when the token cannot be read here, the setting that
/// names it. Two configs with the same answer receive for the same token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenId {
    Lock(PathBuf),
    Unread(String),
}

impl TokenId {
    fn lock(&self) -> Option<&Path> {
        match self {
            TokenId::Lock(p) => Some(p),
            TokenId::Unread(_) => None,
        }
    }
}

/// The token a receiver of `bot` uses: Telegram's bot token, Slack's app
/// token (Socket Mode). From the environment, the `shadow.env` beside the
/// config, or `[telegram] token_file`, like the services read it.
fn token_of(cfg: &Config, config_path: &Path, bot: Bot) -> Option<String> {
    let shadow = crate::telegram_setup::shadow_env_path(config_path);
    match bot {
        Bot::Telegram => crate::telegram::bot_token(&cfg.telegram).or_else(|| {
            crate::telegram_setup::read_shadow_env_var(&shadow, &cfg.telegram.bot_token_env)
        }),
        Bot::Slack => crate::slack::app_token_from(&cfg.slack, Some(config_path)),
    }
}

pub fn token_id(cfg: &Config, config_path: &Path, bot: Bot) -> TokenId {
    let base = match bot {
        Bot::Telegram => crate::telegram::api_base(&cfg.telegram),
        Bot::Slack => crate::slack::api_base(&cfg.slack),
    };
    if let Some(t) = token_of(cfg, config_path, bot) {
        return TokenId::Lock(bot_lock::lock_path(config_path, bot, &base, &t));
    }
    let named = match bot {
        Bot::Telegram if !cfg.telegram.token_file.trim().is_empty() => {
            format!("token_file {}", cfg.telegram.token_file.trim())
        }
        Bot::Telegram => format!("bot_token_env {}", cfg.telegram.bot_token_env.trim()),
        Bot::Slack => format!("app_token_env {}", cfg.slack.app_token_env.trim()),
    };
    TokenId::Unread(format!("{named} at {base}"))
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// The `atr doctor` line about the chat bot of a host with a hub service:
/// `(ok, detail, hint)`, or `None` when the host has no `hub.toml` (one
/// process has one file) or either file does not load (its own checks say
/// why). Not ok when one bot token is on in both files: one service
/// receives, the other only sends, and which one depends on start order.
pub fn doctor_line(pair: &Pair) -> Option<(bool, String, Option<String>)> {
    if !pair.hub_cfg.is_file() || !pair.worker_cfg.is_file() {
        return None;
    }
    let w = load_config(&pair.worker_cfg).ok()?;
    let h = load_config(&pair.hub_cfg).ok()?;
    let (wn, hn) = (file_name(&pair.worker_cfg), file_name(&pair.hub_cfg));
    let mut doubled = Vec::new();
    let mut parts = Vec::new();
    for bot in BOTS {
        let name = bot.as_str();
        match (on(&w, bot), on(&h, bot)) {
            (false, false) => parts.push(format!("{name} off")),
            (true, false) => parts.push(format!("{name} in the worker service ({wn})")),
            (false, true) => parts.push(format!("{name} in the hub service ({hn})")),
            (true, true) => {
                if token_id(&w, &pair.worker_cfg, bot) == token_id(&h, &pair.hub_cfg, bot) {
                    doubled.push(name);
                } else {
                    parts.push(format!("{name} in both services, two different tokens"));
                }
            }
        }
    }
    if doubled.is_empty() {
        return Some((true, parts.join(", "), None));
    }
    Some((
        false,
        format!(
            "{} on in both {wn} and {hn} with one token: only one service receives, and which one depends on which started first",
            doubled.join(" and ")
        ),
        Some(
            "`atr service move-bot hub` keeps it in the hub service and turns it off in the worker's file (`move-bot worker` the other way)"
                .into(),
        ),
    ))
}

/// The `atr doctor` warning about the key a bot in the hub service needs
/// (#447 part 5): `(detail, hint)` when a bot is on in `hub.toml` and the
/// hub cannot hand task commands, chat with the assistant and `/watch` to
/// the worker on this host: no `[hub] command_token_file`, an unreadable
/// key, no `[hub_report] command_token_file` on a worker that reports to the
/// hub, or two different keys. `None` otherwise. A worker on another host
/// is not seen from here; the hub's bot names it in its reply. Never shows
/// a key.
pub fn key_line(pair: &Pair) -> Option<(String, String)> {
    if !pair.hub_cfg.is_file() || !pair.worker_cfg.is_file() {
        return None;
    }
    let w = load_config(&pair.worker_cfg).ok()?;
    let h = load_config(&pair.hub_cfg).ok()?;
    if !BOTS.iter().any(|b| on(&h, *b)) {
        return None;
    }
    let (wn, hn) = (file_name(&pair.worker_cfg), file_name(&pair.hub_cfg));
    let what = "task commands, chat with the assistant and /watch from the hub's bot";
    let unreadable = |file: &str, table: &str, p: &Path| {
        format!(
            "{table} command_token_file in {file} ({}) is missing or empty: {what} are not sent",
            p.display()
        )
    };
    let detail = match h.hub.command_token_file.as_deref() {
        None => format!(
            "the bot runs in the hub service, but {hn} has no [hub] command_token_file: {what} are not sent to any worker"
        ),
        Some(hp) => {
            let Some(hub_key) = crate::hub_command::read_key(hp) else {
                return Some((unreadable(&hn, "[hub]", hp), key_hint()));
            };
            if w.hub_report.hub_url.trim().is_empty() {
                return None;
            }
            match w.hub_report.command_token_file.as_deref() {
                None => format!(
                    "the worker service ({wn}) has no [hub_report] command_token_file: it refuses {what}"
                ),
                Some(wp) => match crate::hub_command::read_key(wp) {
                    None => unreadable(&wn, "[hub_report]", wp),
                    Some(k) if k != hub_key => format!(
                        "[hub] command_token_file in {hn} and [hub_report] command_token_file in {wn} hold different keys: the worker refuses {what}"
                    ),
                    Some(_) => return None,
                },
            }
        }
    };
    Some((detail, key_hint()))
}

fn key_hint() -> String {
    "name one key file (`openssl rand -hex 32`, mode 600) in `[hub] command_token_file` in hub.toml and `[hub_report] command_token_file` in each worker's config.toml, then SIGHUP or restart both; see docs/hub-and-workers.md#task-commands-through-the-hub".into()
}

/// What [`move_bot`] will write. Nothing is changed until it is applied.
#[derive(Debug, Clone)]
pub struct Plan {
    pub to: Kind,
    /// The bots that move (on in the file they leave).
    pub bots: Vec<Bot>,
    /// Of those, the ones that were on in the target file too: the target
    /// service may hold their lock already, so there is nothing to wait for.
    pub already_on: Vec<Bot>,
    pub from_text: String,
    pub to_text: String,
    /// Both files as the plan read them: a write refuses a file that
    /// changed since (#594).
    pub from_raw: String,
    pub to_raw: String,
    /// Plain-word list of every edit, for the operator.
    pub notes: Vec<String>,
    /// The backup folder of an earlier move that stopped before it wrote
    /// its target: this plan finishes it.
    pub resumes: Option<PathBuf>,
}

/// Folder beside the two configs that holds one folder per move.
pub const BACKUP_DIR: &str = "move-bot-backup";
/// In a move's backup folder while the move has written the file the bot
/// leaves and not yet the file it goes to.
const PENDING: &str = "pending";

pub fn backup_root(pair: &Pair) -> PathBuf {
    pair.worker_cfg
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(BACKUP_DIR)
}

/// The newest move that wrote the file the bot leaves and stopped before
/// the other one.
struct Pending {
    dir: PathBuf,
    bots: Vec<Bot>,
    /// The file the bot left is as that move wrote it. False once it was
    /// changed since (a hand restore from the backup, a hand edit): the
    /// files no longer say where that move stopped.
    fresh: bool,
}

/// The modification time of `p`, in nanoseconds, as the marker stores it.
fn mtime(p: &Path) -> Option<u128> {
    fs::metadata(p)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_nanos())
}

/// Write the marker: `<to> <bots>`, and once the file the bot leaves is
/// written, `wrote <its mtime>` on a second line.
fn mark_pending(dir: &Path, to: Kind, what: &str, wrote: Option<&Path>) -> std::io::Result<()> {
    let mut text = format!("{} {what}\n", to.as_str());
    if let Some(t) = wrote.and_then(mtime) {
        text.push_str(&format!("wrote {t}\n"));
    }
    fs::write(dir.join(PENDING), text)
}

fn pending(pair: &Pair) -> Option<Pending> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(backup_root(pair))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(PENDING).is_file())
        .collect();
    dirs.sort();
    let dir = dirs.pop()?;
    let text = fs::read_to_string(dir.join(PENDING)).ok()?;
    let words: Vec<&str> = text.split_whitespace().collect();
    let bots = BOTS
        .into_iter()
        .filter(|b| words.contains(&b.as_str()))
        .collect();
    // A marker without a time (stopped right after the write, or an older
    // atr) is taken as it is.
    let wrote = words
        .iter()
        .position(|w| *w == "wrote")
        .and_then(|i| words.get(i + 1))
        .and_then(|t| t.parse::<u128>().ok());
    let left = match words.first() {
        Some(&"hub") => Some(&pair.worker_cfg),
        Some(&"worker") => Some(&pair.hub_cfg),
        _ => None,
    };
    let fresh = match (wrote, left) {
        (Some(t), Some(p)) => mtime(p) == Some(t),
        _ => true,
    };
    Some(Pending { dir, bots, fresh })
}

fn clear_pending(pair: &Pair) {
    if let Ok(rd) = fs::read_dir(backup_root(pair)) {
        for e in rd.flatten() {
            let _ = fs::remove_file(e.path().join(PENDING));
        }
    }
}

fn other(k: Kind) -> Kind {
    match k {
        Kind::Worker => Kind::Hub,
        Kind::Hub => Kind::Worker,
    }
}

fn path_of(pair: &Pair, k: Kind) -> &Path {
    match k {
        Kind::Worker => &pair.worker_cfg,
        Kind::Hub => &pair.hub_cfg,
    }
}

fn set_enabled(doc: &mut DocumentMut, table: &str, on: bool) {
    let item = doc.entry(table).or_insert(toml_edit::table());
    if let Some(t) = item.as_table_like_mut() {
        t.insert("enabled", value(on));
    }
}

/// Copy the keys of `[table]` in `from` that `to` does not have (sub-tables
/// whole). Returns their names. Keys `to` already has stay as they are.
fn fill_missing(from: &DocumentMut, to: &mut DocumentMut, table: &str) -> Vec<String> {
    let Some(src) = from.get(table).and_then(Item::as_table_like) else {
        return Vec::new();
    };
    let item = to.entry(table).or_insert(toml_edit::table());
    let Some(dst) = item.as_table_like_mut() else {
        return Vec::new();
    };
    let mut added = Vec::new();
    for (k, v) in src.iter() {
        if k == "enabled" || dst.contains_key(k) {
            continue;
        }
        dst.insert(k, v.clone());
        added.push(k.to_string());
    }
    added
}

/// Plan the move of every bot that is on in the file the bot leaves.
pub fn plan(pair: &Pair, to: Kind) -> Result<Plan> {
    if !pair.hub_cfg.is_file() {
        bail!(
            "{} does not exist: this host runs one process, which has one config and one bot. `atr service install --dry-run` shows the move to a hub and a worker.",
            pair.hub_cfg.display()
        );
    }
    let from = other(to);
    let (from_path, to_path) = (path_of(pair, from), path_of(pair, to));
    let read = |p: &Path| fs::read_to_string(p).with_context(|| format!("read {}", p.display()));
    let (from_raw, to_raw) = (read(from_path)?, read(to_path)?);
    let from_cfg = load_config(from_path)?;
    let to_cfg = load_config(to_path)?;
    let mut from_doc: DocumentMut = from_raw
        .parse()
        .with_context(|| format!("parse {}", from_path.display()))?;
    let mut to_doc: DocumentMut = to_raw
        .parse()
        .with_context(|| format!("parse {}", to_path.display()))?;
    let (fname, tname) = (file_name(from_path), file_name(to_path));

    // A bot an earlier, stopped move left off in both files.
    let (resumes, stuck, stale) = match pending(pair) {
        Some(p) if p.fresh => {
            let stuck: Vec<Bot> = p
                .bots
                .into_iter()
                .filter(|b| !on(&from_cfg, *b) && !on(&to_cfg, *b))
                .collect();
            ((!stuck.is_empty()).then_some(p.dir), stuck, None)
        }
        Some(p) => (None, Vec::new(), Some(p.dir)),
        None => (None, Vec::new(), None),
    };
    let bots: Vec<Bot> = BOTS
        .into_iter()
        .filter(|b| on(&from_cfg, *b) || stuck.contains(b))
        .collect();
    if bots.is_empty() {
        let already: Vec<&str> = BOTS
            .into_iter()
            .filter(|b| on(&to_cfg, *b))
            .map(|b| b.as_str())
            .collect();
        if already.is_empty() {
            let stopped = stale.map_or(String::new(), |d| format!(
                ". An earlier move stopped halfway ({}), but the files were changed by hand since, so it is not finished on its own: copy both files back from that folder, or turn the bot on in one of them",
                d.display()
            ));
            bail!(
                "no chat bot is on in {fname} or {tname} ([telegram] / [slack] enabled = false in both); set one up first (`atr telegram setup`){stopped}"
            );
        }
        bail!(
            "{} already runs in the {} service ({tname}) and is off in {fname}; nothing to move",
            already.join(" and "),
            to.as_str()
        );
    }

    let mut notes = Vec::new();
    for bot in &bots {
        let table = bot.as_str();
        set_enabled(&mut from_doc, table, false);
        notes.push(if stuck.contains(bot) {
            format!("{fname}: [{table}] is already off (an earlier move stopped before it turned it on in {tname}; this run finishes it)")
        } else {
            format!("{fname}: [{table}] enabled = false")
        });
        let added = fill_missing(&from_doc, &mut to_doc, table);
        set_enabled(&mut to_doc, table, true);
        notes.push(if on(&to_cfg, *bot) {
            format!("{tname}: [{table}] stays on (it was on in both files)")
        } else if added.is_empty() {
            format!("{tname}: [{table}] enabled = true")
        } else {
            format!(
                "{tname}: [{table}] enabled = true, with {} from {fname}",
                added.join(", ")
            )
        });
    }
    let from_text = from_doc.to_string();
    let to_text = to_doc.to_string();

    // Never write a file atr would not load, or a move that is not one.
    let f = parse_config_toml(&from_text)
        .with_context(|| format!("the {fname} this would write does not load"))?;
    let t = parse_config_toml(&to_text)
        .with_context(|| format!("the {tname} this would write does not load"))?;
    for bot in &bots {
        if on(&f, *bot) || !on(&t, *bot) {
            bail!("could not turn [{}] off in {fname} and on in {tname}; edit them by hand (docs/hub-and-workers.md#the-chat-bot-in-the-hub-service)", bot.as_str());
        }
        // The token is read from the files' own folder: they share it.
        let before = token_id(&from_cfg, from_path, *bot);
        let after = token_id(&t, from_path, *bot);
        if before != after {
            bail!(
                "{tname} names another {} token than {fname} (compare {}); a move would start another bot. Make the token settings of [{}] the same in both files, or remove them from {tname}, then run this again. Nothing was changed.",
                bot.as_str(),
                match bot {
                    Bot::Telegram => "bot_token_env, token_file and api_base",
                    Bot::Slack => "app_token_env and api_base",
                },
                bot.as_str()
            );
        }
        if *bot == Bot::Telegram && crate::telegram::allowed_chats(&t.telegram).is_empty() {
            notes.push(format!(
                "note: [telegram] has no allowed chat in {tname} (allowed_chat_ids, chat_id_file); the bot there answers no chat until one is set"
            ));
        }
    }
    let already_on = bots.iter().copied().filter(|b| on(&to_cfg, *b)).collect();
    Ok(Plan {
        to,
        bots,
        already_on,
        from_text,
        to_text,
        from_raw,
        to_raw,
        notes,
        resumes,
    })
}

/// `atr service move-bot` options.
#[derive(Debug, Clone, Copy)]
pub struct MoveOpts {
    /// Print what would change; change nothing.
    pub dry_run: bool,
    /// How long to wait for a service to let the bot go and to take it.
    pub wait: Duration,
}

impl Default for MoveOpts {
    fn default() -> Self {
        Self {
            dry_run: false,
            wait: WAIT,
        }
    }
}

/// Is the lock held by a process (`Some(true)`), free (`Some(false)`), or
/// not usable (`None`)? A free lock is taken and dropped at once.
fn held(lock: &Path) -> Option<bool> {
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)
        .ok()?;
    match f.try_lock() {
        Ok(()) => Some(false),
        Err(fs::TryLockError::WouldBlock) => Some(true),
        Err(fs::TryLockError::Error(_)) => None,
    }
}

/// Wait until every lock's state is `want` (held or not), at most `max`.
/// Returns the locks that never got there.
fn wait_locks(locks: &[(Bot, PathBuf)], want: bool, max: Duration) -> Vec<Bot> {
    let end = Instant::now() + max;
    loop {
        let late: Vec<Bot> = locks
            .iter()
            .filter(|(_, p)| held(p).is_some_and(|h| h != want))
            .map(|(b, _)| *b)
            .collect();
        if late.is_empty() || Instant::now() >= end {
            return late;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn names(bots: &[Bot]) -> String {
    bots.iter()
        .map(|b| b.as_str())
        .collect::<Vec<_>>()
        .join(" and ")
}

/// Save both files in a new folder under [`backup_root`].
fn backup(pair: &Pair) -> Result<PathBuf> {
    let root = backup_root(pair);
    let stamp = jiff::Timestamp::now()
        .strftime("%Y%m%dT%H%M%SZ")
        .to_string();
    let mut dir = root.join(&stamp);
    let mut n = 2;
    while dir.exists() {
        dir = root.join(format!("{stamp}-{n}"));
        n += 1;
    }
    fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    for p in [&pair.worker_cfg, &pair.hub_cfg] {
        let to = dir.join(file_name(p));
        crate::util::copy_file(p, &to)?;
        if let Ok(meta) = fs::metadata(p) {
            let _ = fs::set_permissions(&to, meta.permissions());
        }
    }
    Ok(dir)
}

/// What [`move_bot`] ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The files moved, but a service did not let go or did not take over
    /// in time (or the handover could not be watched): it printed why.
    pub warned: bool,
}

/// `atr service move-bot <hub|worker>`. Each line goes to `say` as it
/// happens, so the operator sees the plan before the first write.
pub fn move_bot(
    pair: &Pair,
    to: Kind,
    opts: MoveOpts,
    say: &mut dyn FnMut(&str),
) -> Result<Outcome> {
    let plan = plan(pair, to)?;
    let from = other(to);
    let (from_path, to_path) = (path_of(pair, from), path_of(pair, to));
    let (fname, tname) = (file_name(from_path), file_name(to_path));
    let what = names(&plan.bots);
    let back = format!("atr service move-bot {}", from.as_str());
    let head = format!(
        "move {what} from the {} service to the {} service",
        from.as_str(),
        to.as_str()
    );
    if opts.dry_run {
        say(&format!("dry run: would {head}. Nothing was changed."));
        for n in &plan.notes {
            say(&format!("  {n}"));
        }
        say(&format!(
            "{fname} is written first; {tname} only once no process on this host receives for the token any more. No service is restarted."
        ));
        say(&format!(
            "backup: {}/<time>/   undo: {back}",
            backup_root(pair).display()
        ));
        return Ok(Outcome { warned: false });
    }

    let mut warned = false;
    let from_cfg = load_config(from_path)?;
    let watched: Vec<Bot> = plan
        .bots
        .iter()
        .copied()
        .filter(|b| !plan.already_on.contains(b))
        .collect();
    // A lock this shell cannot open is not watched: it would look like
    // "done" at once.
    let locks: Vec<(Bot, PathBuf)> = watched
        .iter()
        .filter_map(|b| {
            token_id(&from_cfg, from_path, *b)
                .lock()
                .filter(|p| held(p).is_some())
                .map(|p| (*b, p.to_path_buf()))
        })
        .collect();
    let unread: Vec<Bot> = watched
        .iter()
        .copied()
        .filter(|b| !locks.iter().any(|(l, _)| l == b))
        .collect();

    // Compare both configs under their locks (in path order to avoid deadlock)
    // and keep the locks held through the backup and the first write so a
    // locked concurrent edit cannot slip in between and leave a stray backup
    // behind (#594). Released before waiting on the bot lock.
    let (first_lock, second_lock) = if from_path <= to_path {
        (from_path, to_path)
    } else {
        (to_path, from_path)
    };
    let dir = crate::config_edit::locked(first_lock, || {
        crate::config_edit::locked(second_lock, || {
            crate::config_edit::check_unchanged(from_path, &plan.from_raw)?;
            crate::config_edit::check_unchanged(to_path, &plan.to_raw)?;

            let dir = backup(pair)?;
            say(&format!("{head}:"));
            for n in &plan.notes {
                say(&format!("  {n}"));
            }
            say(&format!("saved both files in {}", dir.display()));
            // Before the first write: a run stopped from here on is finished by
            // the next one.
            if let Err(e) = mark_pending(&dir, to, &what, None) {
                let _ = fs::remove_dir_all(&dir);
                return Err(e).with_context(|| format!("write {}", dir.join(PENDING).display()));
            }
            if let Err(e) =
                crate::config_edit::replace_if_unchanged(from_path, &plan.from_raw, &plan.from_text)
            {
                let _ = fs::remove_dir_all(&dir);
                return Err(e).with_context(|| {
                    format!("write {}; nothing was changed", from_path.display())
                });
            }
            Ok(dir)
        })
    })?;
    // With the time of that write, so a hand edit later makes it stale.
    if let Err(e) = mark_pending(&dir, to, &what, Some(from_path)) {
        say(&format!(
            "note: could not record the time of that write in {} ({e}); if this run stops before it ends, remove that file after any hand edit",
            dir.join(PENDING).display()
        ));
    }
    say(&format!("wrote {fname}"));

    if !locks.is_empty() {
        say(&format!(
            "waiting up to {}s for the {} service to let the {} token go …",
            opts.wait.as_secs(),
            from.as_str(),
            names(&locks.iter().map(|(b, _)| *b).collect::<Vec<_>>())
        ));
    }
    let still = wait_locks(&locks, false, opts.wait);
    if !still.is_empty() {
        warned = true;
        say(&format!(
            "warning: a process on this host still received for the {} token {}s after {fname} turned it off. It may not have read its config again: `atr service restart --only {}`{}. The {} service takes the bot once it lets go.",
            names(&still),
            opts.wait.as_secs(),
            from.as_str(),
            if from == Kind::Worker { " (when the worker is idle)" } else { "" },
            to.as_str()
        ));
    }
    if let Err(e) = crate::config_edit::replace_if_unchanged(to_path, &plan.to_raw, &plan.to_text) {
        // Put the bot back where it was only while the source file is still
        // exactly what this move wrote (#594): never overwrite an edit made
        // during the wait.
        let saved = dir.join(&fname);
        let undo = crate::config_edit::locked(
            from_path,
            || -> Result<crate::config_edit::ReplaceOutcome> {
                let saved_text = fs::read_to_string(&saved)
                    .with_context(|| format!("read {}", saved.display()))?;
                let outcome = crate::config_edit::replace_if_one_of(
                    from_path,
                    &[plan.from_text.as_str()],
                    &saved_text,
                )?;
                if outcome == crate::config_edit::ReplaceOutcome::Written {
                    if let Ok(meta) = fs::metadata(&saved) {
                        let _ = fs::set_permissions(from_path, meta.permissions());
                    }
                }
                Ok(outcome)
            },
        );
        match undo {
            Ok(crate::config_edit::ReplaceOutcome::Written) => {
                let _ = fs::remove_file(dir.join(PENDING));
                bail!(
                    "writing {} failed: {e:#}. {} was put back from {}.",
                    to_path.display(),
                    from_path.display(),
                    saved.display()
                );
            }
            Ok(crate::config_edit::ReplaceOutcome::Changed) => {
                let _ = fs::remove_file(dir.join(PENDING));
                bail!(
                    "writing {} failed: {e:#}. {} also changed during the wait and was left alone so that edit is not lost; check both {} and {} (saved copies are in {}).",
                    to_path.display(),
                    from_path.display(),
                    from_path.display(),
                    to_path.display(),
                    dir.display()
                );
            }
            Err(e2) => bail!(
                "writing {} failed: {e:#}. Putting {} back also failed ({e2:#}); run `atr service move-bot {}` again to finish, or copy {} back",
                to_path.display(),
                from_path.display(),
                to.as_str(),
                saved.display()
            ),
        }
    }
    clear_pending(pair);
    say(&format!("wrote {tname}"));

    // Only a bot that receives takes the lock: Slack without
    // allowed_user_ids posts alerts and opens no socket. A bot whose old
    // receiver never let go cannot be taken yet.
    let to_cfg = parse_config_toml(&plan.to_text)?;
    let receiving: Vec<(Bot, PathBuf)> = locks
        .iter()
        .filter(|(b, _)| receives(&to_cfg, *b) && !still.contains(b))
        .cloned()
        .collect();
    if !receiving.is_empty() {
        say(&format!(
            "waiting up to {}s for the {} service to take it …",
            opts.wait.as_secs(),
            to.as_str()
        ));
    }
    let late = wait_locks(&receiving, true, opts.wait);
    let took: Vec<Bot> = receiving
        .iter()
        .map(|(b, _)| *b)
        .filter(|b| !late.contains(b))
        .collect();
    if !took.is_empty() {
        say(&format!(
            "the {} service receives for {} now",
            to.as_str(),
            names(&took)
        ));
    }
    if !late.is_empty() {
        warned = true;
        say(&format!(
            "warning: no process took the {} token within {}s. Is the {} service running on {}? `atr service restart --only {}`{}",
            names(&late),
            opts.wait.as_secs(),
            to.as_str(),
            to_path.display(),
            to.as_str(),
            if to == Kind::Worker { " (when idle)" } else { "" }
        ));
    }
    if !unread.is_empty() {
        warned = true;
        say(&format!(
            "warning: the {} token or its lock file is not readable from this shell, so the handover was not watched; check the {} service's log",
            names(&unread),
            to.as_str()
        ));
    }
    say(&format!("backup: {}   undo: {back}", dir.display()));
    // Not a failed move: hub commands and alerts work without the key.
    if to == Kind::Hub {
        if let Some((detail, hint)) = key_line(pair) {
            say(&format!("note: {detail}. To fix: {hint}"));
        }
    }
    Ok(Outcome { warned })
}

#[cfg(test)]
mod tests;

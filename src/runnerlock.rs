//! Release `[host] runner_lock_path` and stop the dev server a task started.
//!
//! atr does not create this mkdir lock (host tooling does). It records the
//! lock's pids and the CLI's descendants while the run is alive, including a
//! `setsid` process that has been reparented to pid 1. Every terminal path
//! reaps that set. A lock directory that is already gone does not drop the
//! recorded pids. A configured lock is stale when its pid is dead, its
//! `owner` task is terminal, or its owner is missing or not a task and the
//! lock is older than [`FOREIGN_OWNER_TTL`]; `/status`, self-heal, and the gc tick
//! then stop those pids and remove the directory.
//!
//! atr writes `owner` itself, as the task key (#431). A host script that
//! writes a fixed name or an old key is corrected when a listed pid is this
//! run's CLI or one of its descendants. A lock whose owner is not a live or
//! queued task, and whose pids are not a live run, stays until
//! [`FOREIGN_OWNER_TTL`] and is then reaped. A listed pid of a live run is
//! never killed (#181). The worker logs a foreign lock once per owner; the
//! hub sends one Telegram message for that `/status` state, to
//! `[notify.tincan] default_agent` when that is set, not to a task owner.

use crate::app::ServeState;
use crate::config::Config;
use crate::db::Db;
use crate::hostcaps::RunnerLock;
use crate::runner::NoAnswer;
use crate::util::ResultLogExt;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_TRACKED: usize = 2000;

static OPS: Mutex<()> = Mutex::new(());

fn lock_ops() -> std::sync::MutexGuard<'static, ()> {
    crate::util::lock_or_recover(&OPS)
}

/// Samples the lock and the CLI tree until the run ends, then releases once.
pub struct RunTrack {
    cfg: Config,
    key: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
    /// False when no runner lock is configured. Sampling is skipped so a run
    /// does not `ps` the whole machine on every tick (macOS e2e timeouts).
    engaged: bool,
}

impl RunTrack {
    pub fn start(cfg: &Config, task_key: &str, pid: Arc<Mutex<Option<u32>>>) -> Self {
        if cfg.host.runner_lock_path.as_os_str().is_empty() {
            return Self {
                cfg: cfg.clone(),
                key: task_key.to_string(),
                stop: Arc::new(AtomicBool::new(true)),
                handle: None,
                engaged: false,
            };
        }
        let stop = Arc::new(AtomicBool::new(false));
        let cfg_thread = cfg.clone();
        let key = task_key.to_string();
        let stop_thread = stop.clone();
        let handle = std::thread::Builder::new()
            .name("atr-runner-lock".into())
            .spawn(move || sample_loop(cfg_thread, key, pid, stop_thread))
            .ok();
        Self {
            cfg: cfg.clone(),
            key: task_key.to_string(),
            stop,
            handle,
            engaged: true,
        }
    }
}

impl Drop for RunTrack {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        } else if self.engaged {
            release_for_task(&self.cfg, &self.key);
        }
    }
}

fn sample_loop(cfg: Config, key: String, pid: Arc<Mutex<Option<u32>>>, stop: Arc<AtomicBool>) {
    let mut seen: BTreeMap<u32, Option<String>> = BTreeMap::new();
    let mut port = None;
    // The runner clears the shared pid when the CLI exits, before this
    // thread is joined, so the last CLI pid is kept here for the final claim.
    let mut cli = RunRoot::default();
    let mut claim_db = None;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now = inflight_pid(&pid);
        cli.update(now);
        let batch = collect(&cfg, &key, now);
        {
            let _g = lock_ops();
            merge_persist(&cfg, &key, &mut seen, &mut port, &batch);
            claim_run(&cfg, &key, &cli, &seen, &mut claim_db);
        }
        for _ in 0..5 {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let now = inflight_pid(&pid);
    cli.update(now);
    let batch = collect(&cfg, &key, now);
    let _g = lock_ops();
    merge_persist(&cfg, &key, &mut seen, &mut port, &batch);
    claim_run(&cfg, &key, &cli, &seen, &mut claim_db);
    release_locked(&cfg, &key);
}

/// The last CLI pid this run had, with its start token.
#[derive(Default)]
struct RunRoot {
    pid: u32,
    ident: Option<String>,
}

impl RunRoot {
    fn update(&mut self, now: u32) {
        if now > 1 && now != self.pid {
            self.pid = now;
            self.ident = pid_identity(now);
        }
    }
}

fn inflight_pid(pid: &Mutex<Option<u32>>) -> u32 {
    pid.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(0)
}

struct Batch {
    pids: Vec<u32>,
    port: Option<u16>,
    owned: bool,
}

fn collect(cfg: &Config, key: &str, root: u32) -> Batch {
    let mut pids = Vec::new();
    if root > 1 {
        // `root` is the run's CLI: its session is the run's too (#659). A
        // pid the lock names (below) is only ever followed by its tree.
        pids.extend(crate::runner::cli_tree_pids(root));
    }
    let mut port = None;
    let mut owned = false;
    let path = &cfg.host.runner_lock_path;
    if !path.as_os_str().is_empty() {
        if let Some(meta) = read_meta(path) {
            if meta.owner == key {
                owned = true;
                let protected = protected_pids();
                for &pid in &meta.pids {
                    if pid <= 1 || protected.contains(&pid) {
                        continue;
                    }
                    pids.push(pid);
                    pids.extend(crate::runner::descendant_pids(pid));
                }
                port = meta.port;
                if let Some(port) = port {
                    pids.extend(listener_pids(port));
                }
            }
        }
    }
    Batch { pids, port, owned }
}

fn merge_persist(
    cfg: &Config,
    key: &str,
    seen: &mut BTreeMap<u32, Option<String>>,
    port: &mut Option<u16>,
    batch: &Batch,
) {
    let protected = protected_pids();
    for pid in &batch.pids {
        note(seen, *pid, &protected);
    }
    if batch.owned {
        if let Some(p) = batch.port {
            *port = Some(p);
        }
    }
    if !seen.is_empty() || port.is_some() {
        write_persist(cfg, key, seen, *port);
    }
}

fn note(seen: &mut BTreeMap<u32, Option<String>>, pid: u32, protected: &HashSet<u32>) {
    if pid <= 1 || protected.contains(&pid) {
        return;
    }
    if seen.len() >= MAX_TRACKED && !seen.contains_key(&pid) {
        return;
    }
    seen.entry(pid).or_insert_with(|| pid_identity(pid));
}

/// Stop attributed dev-server processes and remove the lock dir when this task owns it.
pub fn release_for_task(cfg: &Config, key: &str) {
    let _g = lock_ops();
    release_locked(cfg, key);
}

fn release_locked(cfg: &Config, key: &str) {
    release_locked_with(cfg, key, None);
}

/// `db` set: skip pids that belong to another task's live run (sweep paths).
fn release_locked_with(cfg: &Config, key: &str, db: Option<&Db>) {
    let mut attr = load_attr(cfg, key);
    let path = &cfg.host.runner_lock_path;
    let mut owned = false;
    if !path.as_os_str().is_empty() {
        if let Some(meta) = read_meta(path) {
            if meta.owner == key {
                owned = true;
                let protected = protected_pids();
                for pid in meta.pids {
                    if pid <= 1 || protected.contains(&pid) {
                        continue;
                    }
                    note(&mut attr, pid, &protected);
                    for child in crate::runner::descendant_pids(pid) {
                        note(&mut attr, child, &protected);
                    }
                }
                if let Some(port) = meta.port {
                    for pid in listener_pids(port) {
                        note(&mut attr, pid, &protected);
                    }
                }
            }
        }
    }
    if let Some(db) = db {
        let Ok(live) = live_run_pids(db) else {
            tracing::warn!(owner = %key, "runner lock: live runs could not be listed; reaping later");
            return;
        };
        drop_live(&mut attr, &live, Some(key), key, "abandoned");
    }
    let reason = if db.is_some() {
        "abandoned"
    } else {
        "task-end"
    };
    stop_pids(key, reason, &attr, cfg.kill_grace);
    if owned {
        remove_if_owner(path, key);
    }
    clear_persist(cfg, key);
}

/// `/status` view. A stale lock is logged and removed after the snapshot is taken,
/// so this answer still reports `stale=true` for the directory that was just cleared.
pub fn status_snapshot(db: &Db, cfg: &Config) -> RunnerLock {
    let _g = lock_ops();
    judge(cfg, db).lock
}

/// [`maintain`] for a serve process. A hub-only process (`--role hub`) runs no
/// tasks, so it owns no runner lock and no persisted pids, and it must not
/// judge anyone else's: its state db has none of the worker's tasks, so every
/// reap file of a worker that keeps its state db in the same folder would look
/// abandoned and the worker's live task processes would be stopped (#231).
pub fn maintain_for(db: &Db, serve: &ServeState, cfg: &Config) {
    if serve.role().runs_tasks() {
        maintain(cfg, db);
    }
}

/// [`status_snapshot`] for a serve process: a hub-only process reports no
/// runner lock and never clears one (see [`maintain_for`]).
pub fn status_for(db: &Db, serve: &ServeState, cfg: &Config) -> RunnerLock {
    if serve.role().runs_tasks() {
        status_snapshot(db, cfg)
    } else {
        crate::hostcaps::runner_lock(Path::new(""))
    }
}

/// Reap persisted pids whose task is no longer in flight, then clear a stale lock.
pub fn maintain(cfg: &Config, db: &Db) {
    let _g = lock_ops();
    reap_abandoned_locked(cfg, db);
    sweep_releasing_for(cfg);
    judge(cfg, db);
}

/// Serve shutdown: stop in-flight CLI trees, then the same release as a task end.
pub fn shutdown_serve(shared: &crate::app::Shared) {
    let cfg = shared.config.snapshot();
    let inflight: Vec<(String, u32)> = crate::util::lock_or_recover(&shared.run.inflight)
        .iter()
        .map(|(key, info)| {
            let pid = info
                .kill
                .lock()
                .ok()
                .and_then(|g| *g)
                .filter(|p| *p > 0)
                .unwrap_or(info.pid);
            (key.clone(), pid)
        })
        .collect();
    let self_pid = std::process::id();
    for (key, pid) in &inflight {
        if *pid > 1 && *pid != self_pid {
            crate::runner::terminate_tree_now(*pid);
        }
        release_for_task(&cfg, key);
    }
    maintain_for(&shared.db, &shared.serve, &cfg);
}

fn reap_abandoned_locked(cfg: &Config, db: &Db) {
    let dir = reap_dir(cfg);
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut keys = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "tmp") {
            continue;
        }
        if let Some(key) = read_task_key(&path) {
            keys.push(key);
        }
    }
    for key in keys {
        if task_run_live(db, &key) {
            continue;
        }
        release_locked_with(cfg, &key, Some(db));
    }
}

fn task_run_live(db: &Db, key: &str) -> bool {
    let task = match db.get_task(key) {
        Ok(Some(task)) => task,
        Ok(None) => return false,
        // Not known to be over: nothing is reaped, asked again next time.
        Err(_) => return true,
    };
    // An open run whose process still sits at its PID keeps its pids, even
    // with the task parked in `needs_attention` because that PID cannot be
    // verified (#556).
    match db.open_run_for_task(key) {
        Ok(Some(id)) => match db.list_runs(Some(key)) {
            Ok(rows) if !rows.iter().any(|r| r.id == id && r.pid_state().occupies()) => {}
            _ => return true,
        },
        Ok(None) => {}
        Err(_) => return true,
    }
    if task.status != "running" && task.status != "queued" {
        return false;
    }
    match db.open_run_for_task(key) {
        Ok(Some(id)) => match db.list_runs(Some(key)) {
            Ok(rows) => rows
                .iter()
                .find(|r| r.id == id)
                .is_none_or(|r| r.owner_alive()),
            Err(_) => true,
        },
        Ok(None) => false,
        Err(_) => true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Live,
    Terminal,
    Missing,
    Unknown,
    None,
}

fn fate(db: &Db, owner: Option<&str>) -> Fate {
    let Some(key) = owner.map(str::trim).filter(|s| !s.is_empty()) else {
        return Fate::None;
    };
    match db.get_task(key) {
        Ok(Some(task)) => match task.status.as_str() {
            "running" | "queued" => Fate::Live,
            _ => Fate::Terminal,
        },
        Ok(None) => Fate::Missing,
        Err(_) => Fate::Unknown,
    }
}

/// A lock pid that belongs to a live atr run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveHit {
    pid: u32,
    task: String,
    pids: Vec<u32>,
}

struct Verdict {
    lock: RunnerLock,
    /// Set when the lock looked stale but a listed pid is in a live run.
    blocked: Option<LiveHit>,
    /// The live runs could not be listed: the lock is left as it is, and so
    /// is what was reported about it.
    unread: bool,
}

fn classify(db: &Db, path: &Path) -> RunnerLock {
    adopt_live(db, path);
    assess(db, path).lock
}

/// How long a lock whose owner is not a live task, and whose pids are not a
/// live run, is left in place before it is reaped.
const FOREIGN_OWNER_TTL: Duration = Duration::from_secs(2 * 60 * 60);

fn judge(cfg: &Config, db: &Db) -> Verdict {
    let path = &cfg.host.runner_lock_path;
    adopt_live(db, path);
    let verdict = assess(db, path);
    if verdict.lock.foreign {
        report_foreign(db, &verdict.lock);
    } else if let Some(hit) = &verdict.blocked {
        report_blocked(db, &verdict.lock, hit);
    } else if !verdict.unread
        && db
            .meta_get(BLOCKED_META)
            .ok()
            .flatten()
            .is_some_and(|s| !s.is_empty())
    {
        db.meta_set(BLOCKED_META, "").or_log("db.meta_set");
    }
    if verdict.lock.stale {
        clean_stale_locked(cfg, db);
    }
    verdict
}

/// When this run's CLI (or a process the sampler saw in its tree) is listed
/// in the lock, `owner` becomes the task key. A seen pid must still be the
/// same process; only the CLI pid itself may already be gone (it exited
/// before the final claim). An owner that is a different running or queued task is
/// left alone, as is any owner when the state db cannot say.
fn claim_run(
    cfg: &Config,
    key: &str,
    cli: &RunRoot,
    seen: &BTreeMap<u32, Option<String>>,
    db: &mut Option<Db>,
) {
    if key.is_empty() {
        return;
    }
    let path = &cfg.host.runner_lock_path;
    let Some(meta) = read_meta(path) else {
        return;
    };
    if meta.owner == key {
        return;
    }
    let ours = |pid: &u32| {
        if *pid > 1 && *pid == cli.pid {
            // The CLI itself may have exited by the final claim.
            return !crate::db::pid_alive(i64::from(*pid)) || still_same(*pid, &cli.ident);
        }
        seen.get(pid).is_some_and(|ident| still_same(*pid, ident))
    };
    if !meta.pids.iter().any(ours) {
        return;
    }
    if !meta.owner.trim().is_empty() {
        if db.is_none() {
            match Db::open(&cfg.state_db) {
                Ok(opened) => *db = Some(opened),
                Err(e) => {
                    tracing::debug!(task = %key, "runner lock claim: state db: {e:#}");
                    return;
                }
            }
        }
        let Some(db) = db.as_ref() else {
            return;
        };
        if matches!(fate(db, Some(&meta.owner)), Fate::Live | Fate::Unknown) {
            return;
        }
    }
    if write_owner(path, key) {
        tracing::info!(
            task = %key,
            previous = %meta.owner,
            "runner lock owner set to the task"
        );
    }
}

/// A listed pid of a live run names the owner, unless that would take the
/// lock from a different task that is still running or queued.
fn adopt_live(db: &Db, path: &Path) {
    let Some(meta) = read_meta(path) else {
        return;
    };
    let Ok(Some(hit)) = live_hit(db, path) else {
        return;
    };
    if meta.owner == hit.task {
        return;
    }
    if fate(db, Some(&meta.owner)) == Fate::Live {
        return;
    }
    if write_owner(path, &hit.task) {
        tracing::info!(
            task = %hit.task,
            previous = %meta.owner,
            "runner lock owner set to the live task"
        );
    }
}

fn write_owner(path: &Path, key: &str) -> bool {
    let key = key.trim();
    if key.is_empty() || key.len() > crate::intake::MAX_TASK_KEY {
        return false;
    }
    fs::write(path.join("owner"), format!("{key}\n")).is_ok()
}

fn lock_is_old(path: &Path) -> bool {
    if let Some(text) = read_field(path, "started") {
        if let Some(ts) = crate::rfc3339::parse(&text) {
            let age = jiff::Timestamp::now().duration_since(ts);
            return age >= jiff::SignedDuration::from_secs(FOREIGN_OWNER_TTL.as_secs() as i64);
        }
        if let Ok(secs) = text.parse::<i64>() {
            let Some(ts) = jiff::Timestamp::from_second(secs).ok() else {
                return true;
            };
            let age = jiff::Timestamp::now().duration_since(ts);
            return age >= jiff::SignedDuration::from_secs(FOREIGN_OWNER_TTL.as_secs() as i64);
        }
    }
    fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t.elapsed().unwrap_or(FOREIGN_OWNER_TTL) >= FOREIGN_OWNER_TTL)
        .unwrap_or(true)
}

fn assess(db: &Db, path: &Path) -> Verdict {
    let mut lock = crate::hostcaps::runner_lock(path);
    if !lock.configured || !path.is_dir() {
        return Verdict {
            lock,
            blocked: None,
            unread: false,
        };
    }
    match fate(db, lock.owner.as_deref()) {
        Fate::Terminal => {
            lock.held = false;
            lock.stale = true;
        }
        Fate::Missing | Fate::None => {
            if !lock.held || lock_is_old(path) {
                lock.held = false;
                lock.stale = true;
            } else {
                lock.foreign = true;
            }
        }
        Fate::Live | Fate::Unknown => {}
    }
    let mut blocked = None;
    let mut unread = false;
    if lock.stale {
        match live_hit(db, path) {
            Ok(None) => {}
            // No answer: spared like a hit, and looked at again next time.
            found => {
                lock.held = true;
                lock.stale = false;
                lock.foreign = false;
                unread = found.is_err();
                blocked = found.ok().flatten();
            }
        }
    }
    Verdict {
        lock,
        blocked,
        unread,
    }
}

/// The first lock pid that is a live run's CLI or one of its descendants.
fn live_hit(db: &Db, path: &Path) -> Result<Option<LiveHit>, NoAnswer> {
    let Some(meta) = read_meta(path).filter(|m| !m.pids.is_empty()) else {
        return Ok(None);
    };
    let live = live_run_pids(db)?;
    Ok(meta.pids.iter().find_map(|pid| {
        live.get(pid).map(|task| LiveHit {
            pid: *pid,
            task: task.clone(),
            pids: meta.pids.clone(),
        })
    }))
}

/// Pid -> task key for every open run whose CLI is alive (or alive and not
/// verifiable), plus its descendants. An error when the runs could not be read
/// from the state db, or their processes could not be listed: then nothing may be stopped or cleared on the word of this list (#692).
fn live_run_pids(db: &Db) -> Result<BTreeMap<u32, String>, NoAnswer> {
    let mut out = BTreeMap::new();
    let runs = db.open_runs().map_err(|e| {
        tracing::warn!("runner lock: open runs: {e:#}");
        NoAnswer
    })?;
    for run in runs {
        let Some(pid) = run.pid.and_then(|p| u32::try_from(p).ok()) else {
            continue;
        };
        // `occupies`: also a live PID whose identity cannot be verified
        // (legacy row, failed token read). It is never signalled (#556).
        if pid <= 1 || !run.pid_state().occupies() {
            continue;
        }
        out.entry(pid).or_insert_with(|| run.task_key.clone());
        for child in crate::runner::try_descendant_pids(pid)? {
            out.entry(child).or_insert_with(|| run.task_key.clone());
        }
    }
    Ok(out)
}

/// Remove pids owned by a live run (other than `own`) from a kill set.
fn drop_live(
    attr: &mut BTreeMap<u32, Option<String>>,
    live: &BTreeMap<u32, String>,
    own: Option<&str>,
    owner: &str,
    reason: &str,
) {
    let skipped: Vec<(u32, String)> = attr
        .keys()
        .filter_map(|pid| {
            live.get(pid)
                .filter(|task| own != Some(task.as_str()))
                .map(|task| (*pid, task.clone()))
        })
        .collect();
    for (pid, task) in skipped {
        attr.remove(&pid);
        tracing::warn!(
            owner = %owner,
            reason,
            pid,
            live_task = %task,
            "runner lock reap skipped pid of a live run"
        );
    }
}

const BLOCKED_META: &str = "runner_lock_live_block";

/// One warn per owner. The worker does not send Telegram: the hub does, from
/// `/status` `runner_lock.foreign` (#424, #431).
fn report_foreign(db: &Db, lock: &RunnerLock) {
    let owner = lock.owner.clone().unwrap_or_default();
    let since = lock.since.clone().unwrap_or_default();
    let sig = format!("foreign|{owner}|{since}");
    if db.meta_get(BLOCKED_META).ok().flatten().as_deref() == Some(sig.as_str()) {
        return;
    }
    db.meta_set(BLOCKED_META, &sig).or_log("db.meta_set");
    tracing::warn!(
        owner = %owner,
        since = %since,
        "runner lock held by an owner that is not a live task"
    );
}

/// A stale-looking lock was spared because it lists a live run's pid, and
/// rewriting `owner` did not stick. Logged once per owner and task. No
/// Telegram from the worker.
fn report_blocked(db: &Db, lock: &RunnerLock, hit: &LiveHit) {
    let owner = lock.owner.clone().unwrap_or_default();
    let sig = format!("blocked|{owner}|{}", hit.task);
    if db.meta_get(BLOCKED_META).ok().flatten().as_deref() == Some(sig.as_str()) {
        return;
    }
    db.meta_set(BLOCKED_META, &sig).or_log("db.meta_set");
    tracing::warn!(
        owner = %owner,
        live_pid = hit.pid,
        live_task = %hit.task,
        pids = %join_pids(&hit.pids),
        "runner lock not reaped: a listed pid belongs to a live run"
    );
}

/// `owner|since` when a worker `/status` reports a foreign runner lock.
pub fn foreign_sig(status: &serde_json::Value) -> Option<String> {
    let rl = status.get("runner_lock")?;
    if rl.get("foreign").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let owner = rl.get("owner").and_then(|v| v.as_str()).unwrap_or("");
    let since = rl.get("since").and_then(|v| v.as_str()).unwrap_or("");
    Some(format!("{owner}|{since}"))
}

/// Plain infra text. It does not name a task state, so it is not a task alert.
pub fn foreign_alert(worker: &str, sig: &str) -> String {
    let (owner, since) = sig.split_once('|').unwrap_or((sig, ""));
    format!(
        "runner lock on {worker}: owner '{owner}' since {since} is not a live task. Infra alert, not a task owner."
    )
}

fn join_pids(pids: &[u32]) -> String {
    pids.iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn clean_stale_locked(cfg: &Config, db: &Db) {
    let path = &cfg.host.runner_lock_path;
    let snap = classify(db, path);
    if !snap.stale || path.as_os_str().is_empty() || !path.is_dir() {
        return;
    }
    let owner = snap.owner.clone().unwrap_or_default();
    // `held` here is the raw pid check: a live pid on a lock whose owner is
    // missing or not a task means it was kept out its TTL.
    let pid_alive = crate::hostcaps::runner_lock(path).held;
    let reason = match fate(db, snap.owner.as_deref()) {
        Fate::Terminal => "terminal-owner",
        Fate::Missing | Fate::None if pid_alive => "owner-ttl",
        Fate::Missing => "terminal-owner",
        _ => "dead-pid",
    };
    tracing::info!(
        reason,
        owner = %owner,
        path = %path.display(),
        "runner lock stale"
    );
    if let Some(meta) = read_meta(path) {
        tracing::warn!(
            reason,
            owner = %owner,
            pids = %join_pids(&meta.pids),
            path = %path.display(),
            "runner lock reap"
        );
        let protected = protected_pids();
        let mut attr = BTreeMap::new();
        for pid in meta.pids {
            if pid <= 1 || protected.contains(&pid) {
                continue;
            }
            note(&mut attr, pid, &protected);
            for child in crate::runner::descendant_pids(pid) {
                note(&mut attr, child, &protected);
            }
        }
        if let Some(port) = meta.port {
            for pid in listener_pids(port) {
                note(&mut attr, pid, &protected);
            }
        }
        // Belt and braces: `assess` already spares a lock that lists a live
        // run's pid, but a listener or descendant can still land in a live run.
        let Ok(live) = live_run_pids(db) else {
            tracing::warn!(owner = %owner, "runner lock: live runs could not be listed; reaping later");
            return;
        };
        drop_live(&mut attr, &live, None, &owner, reason);
        stop_pids(&owner, reason, &attr, cfg.kill_grace);
    }
    let again = classify(db, path);
    if again.stale && again.owner.clone().unwrap_or_default() == owner {
        remove_if_owner_raw(path, &owner);
    }
}

fn stop_pids(
    key: &str,
    reason: &str,
    attr: &BTreeMap<u32, Option<String>>,
    grace: Duration,
) -> Vec<u32> {
    let protected = protected_pids();
    let mut kill = Vec::new();
    for (pid, ident) in attr {
        if *pid <= 1 || protected.contains(pid) || !still_same(*pid, ident) {
            continue;
        }
        kill.push(*pid);
        for child in crate::runner::descendant_pids(*pid) {
            if child <= 1 || protected.contains(&child) {
                continue;
            }
            // Listed just now under a verified parent, so a child with no
            // stored token may go too; one with another token may not.
            if matches!(attr.get(&child), Some(id @ Some(_)) if !still_same(child, id)) {
                continue;
            }
            if crate::db::pid_alive(i64::from(child)) {
                kill.push(child);
            }
        }
    }
    kill.sort_unstable();
    kill.dedup();
    if kill.is_empty() {
        return Vec::new();
    }
    // Pin each pid to its start token now, so a pid reused before the KILL
    // is not signalled (#556).
    let kill: Vec<(u32, String)> = kill
        .into_iter()
        .filter_map(|p| crate::owner::process_start_token(i64::from(p)).map(|t| (p, t)))
        .collect();
    let signalled = crate::runner::reap_leftovers_now(&kill, grace);
    // Log only what was actually signalled.
    if !signalled.is_empty() {
        let list = join_pids(&signalled);
        tracing::info!(task = %key, owner = %key, reason, pids = %list, "stopped task dev server");
    }
    signalled
}

/// The live process at `pid` is the one `stored` was read from. With no stored
/// token that cannot be told, and the pid may belong to someone else by now.
fn still_same(pid: u32, stored: &Option<String>) -> bool {
    if pid <= 1 || !crate::db::pid_alive(i64::from(pid)) {
        return false;
    }
    stored
        .as_deref()
        .is_some_and(|expected| pid_identity(pid).as_deref() == Some(expected))
}

struct LockMeta {
    owner: String,
    pids: Vec<u32>,
    port: Option<u16>,
}

fn read_meta(path: &Path) -> Option<LockMeta> {
    if !path.is_dir() {
        return None;
    }
    let owner = read_field(path, "owner").unwrap_or_default();
    let mut pids = Vec::new();
    for name in ["pid", "task_pid", "metro_pids"] {
        if let Some(text) = read_field(path, name) {
            pids.extend(parse_pids(&text));
        }
    }
    pids.sort_unstable();
    pids.dedup();
    let port =
        read_field(path, "metro_port").and_then(|s| s.parse::<u16>().ok().filter(|p| *p > 0));
    Some(LockMeta { owner, pids, port })
}

fn read_field(dir: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(name)).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(crate::intake::MAX_TASK_KEY).collect())
}

fn parse_pids(text: &str) -> Vec<u32> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter_map(|tok| tok.parse::<u32>().ok())
        .filter(|pid| *pid > 1)
        .collect()
}

fn remove_if_owner(path: &Path, key: &str) -> bool {
    let owner = read_meta(path).map(|m| m.owner).unwrap_or_default();
    if owner != key {
        return false;
    }
    remove_if_owner_raw(path, key)
}

fn remove_if_owner_raw(path: &Path, owner: &str) -> bool {
    let Some(meta) = read_meta(path) else {
        return false;
    };
    if meta.owner != owner {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.to_string_lossy();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dest = parent.join(format!("{name}.releasing-{}-{nanos}", std::process::id()));
    if fs::rename(path, &dest).is_err() {
        return false;
    }
    let _ = fs::remove_dir_all(&dest);
    sweep_releasing(parent, &name);
    tracing::info!(path = %path.display(), task = %owner, "released runner lock");
    true
}

fn sweep_releasing_for(cfg: &Config) {
    let path = &cfg.host.runner_lock_path;
    if path.as_os_str().is_empty() {
        return;
    }
    let Some(parent) = path.parent() else {
        return;
    };
    let Some(name) = path.file_name() else {
        return;
    };
    sweep_releasing(parent, &name.to_string_lossy());
}

fn sweep_releasing(parent: &Path, lock_name: &str) {
    let prefix = format!("{lock_name}.releasing-");
    let Ok(rd) = fs::read_dir(parent) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_dir_all(ent.path());
        }
    }
}

fn protected_pids() -> HashSet<u32> {
    let mut set = HashSet::new();
    let mut cur = std::process::id();
    set.insert(cur);
    for _ in 0..32 {
        match parent_pid(cur) {
            Some(pp) if pp > 1 && set.insert(pp) => cur = pp,
            _ => break,
        }
    }
    set
}

fn pid_identity(pid: u32) -> Option<String> {
    crate::owner::process_start_token(i64::from(pid))
}

fn parent_pid(pid: u32) -> Option<u32> {
    if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) {
        // After `comm`: state, ppid, ...
        let after = text.rsplit_once(')')?.1;
        return after.split_whitespace().nth(1)?.parse().ok();
    }
    let mut cmd = std::process::Command::new("ps");
    cmd.args(["-o", "ppid=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null());
    let out = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(5)).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    crate::util::truncate_utf8(&text, 64)
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn reap_dir(cfg: &Config) -> PathBuf {
    cfg.state_db
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("runner-reap")
}

fn reap_path(cfg: &Config, key: &str) -> PathBuf {
    reap_dir(cfg).join(sanitize(key))
}

fn sanitize(key: &str) -> String {
    let s: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "_".into()
    } else {
        s
    }
}

fn write_persist(cfg: &Config, key: &str, seen: &BTreeMap<u32, Option<String>>, port: Option<u16>) {
    let path = reap_path(cfg, key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).or_log("runnerlock.create_persist_dir");
    }
    let mut body = format!("task={key}\n");
    if let Some(port) = port {
        body.push_str(&format!("port={port}\n"));
    }
    for (pid, ident) in seen {
        match ident {
            Some(ident) if !ident.is_empty() => body.push_str(&format!("{pid} {ident}\n")),
            _ => body.push_str(&format!("{pid}\n")),
        }
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, body).is_ok() {
        fs::rename(&tmp, &path).or_log("runnerlock.rename_persist");
    }
}

fn clear_persist(cfg: &Config, key: &str) {
    let path = reap_path(cfg, key);
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(path.with_extension("tmp"));
}

fn load_attr(cfg: &Config, key: &str) -> BTreeMap<u32, Option<String>> {
    let mut map = BTreeMap::new();
    let Ok(text) = fs::read_to_string(reap_path(cfg, key)) else {
        return map;
    };
    for line in text.lines() {
        if line.starts_with("task=") || line.starts_with("port=") || line.is_empty() {
            continue;
        }
        let (pid_s, ident) = match line.split_once(|c: char| c.is_whitespace()) {
            Some((pid_s, rest)) => (pid_s, rest.trim().to_string()),
            None => (line, String::new()),
        };
        let Ok(pid) = pid_s.parse::<u32>() else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        map.insert(pid, if ident.is_empty() { None } else { Some(ident) });
    }
    map
}

fn read_task_key(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("task=") {
            let key = rest.trim();
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    None
}

/// Inodes of TCP listeners on `port` from a `/proc/net/tcp` table.
fn listen_inodes(text: &str, port: u16) -> Vec<u64> {
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 || !cols[3].eq_ignore_ascii_case("0A") {
            continue;
        }
        let Some(hex_port) = cols[1].rsplit_once(':').map(|(_, p)| p) else {
            continue;
        };
        let Ok(found) = u16::from_str_radix(hex_port, 16) else {
            continue;
        };
        if found != port {
            continue;
        }
        if let Ok(inode) = cols[9].parse::<u64>() {
            if inode > 0 {
                out.push(inode);
            }
        }
    }
    out
}

fn listener_pids(port: u16) -> Vec<u32> {
    if Path::new("/proc/net/tcp").is_file() || Path::new("/proc/net/tcp6").is_file() {
        let mut inodes = Vec::new();
        if let Ok(text) = fs::read_to_string("/proc/net/tcp") {
            inodes.extend(listen_inodes(&text, port));
        }
        if let Ok(text) = fs::read_to_string("/proc/net/tcp6") {
            inodes.extend(listen_inodes(&text, port));
        }
        return pids_for_inodes(&inodes);
    }
    lsof_listeners(port)
}

fn pids_for_inodes(inodes: &[u64]) -> Vec<u32> {
    if inodes.is_empty() {
        return Vec::new();
    }
    let want: HashSet<String> = inodes.iter().map(|i| format!("socket:[{i}]")).collect();
    let mut found = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return found;
    };
    for ent in rd.flatten() {
        let Some(pid) = ent.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        let Ok(fds) = fs::read_dir(ent.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            if target.to_str().is_some_and(|s| want.contains(s)) {
                found.push(pid);
                break;
            }
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

fn lsof_listeners(port: u16) -> Vec<u32> {
    let mut cmd = std::process::Command::new("lsof");
    cmd.args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
        .stdin(std::process::Stdio::null());
    let Ok(out) = crate::util::output_with_timeout(&mut cmd, Duration::from_secs(5)) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|s| s.parse::<u32>().ok())
        .filter(|pid| *pid > 1)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{InFlight, Shared};
    use crate::runner::RunResult;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::Mutex as StdMutex;

    /// `(pid, start token)` captured when we first observed that process.
    struct KillOnDrop(StdMutex<Vec<(u32, String)>>);

    impl KillOnDrop {
        fn new() -> Self {
            Self(StdMutex::new(Vec::new()))
        }

        fn track(&self, pid: u32) {
            if pid <= 1 {
                return;
            }
            // Record identity now. Drop runs after the stand-in has exited, and
            // the kernel reuses that pid for another test's child (probe hang
            // shell, a later CLI). SIGKILL on the bare pid number kills that
            // unrelated process: probe then sees "killed by signal", and a
            // heartbeat fixture's CLI dies as "failed" instead of "stalled".
            let Some(token) = crate::owner::process_start_token(i64::from(pid)) else {
                return;
            };
            if token.is_empty() {
                return;
            }
            self.0.lock().unwrap().push((pid, token));
        }
    }

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            for (pid, token) in self.0.get_mut().unwrap().drain(..) {
                if pid <= 1 || !crate::owner::owner_alive(i64::from(pid), &token) {
                    continue;
                }
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                    libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG);
                }
            }
        }
    }

    struct World {
        kills: KillOnDrop,
        cfg: Config,
        shared: Arc<Shared>,
        worktree: PathBuf,
        lock: PathBuf,
        pidfile: PathBuf,
        errfile: PathBuf,
        key: String,
        _dir: tempfile::TempDir,
    }

    impl Drop for World {
        fn drop(&mut self) {
            // Hand the pidfile pid to KillOnDrop, which signals only when the
            // start token still matches. Killing the raw number after the
            // orphan has been reaped hits whatever process reused that pid.
            if let Ok(text) = fs::read_to_string(&self.pidfile) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    self.kills.track(pid);
                }
            }
        }
    }

    struct Limits {
        startup: &'static str,
        heartbeat: &'static str,
        run: &'static str,
    }

    fn world(mode: &str, lock_on: bool, limits: Limits) -> World {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let worktree = root.join("wt");
        let orphan = root.join("orphan-cwd");
        let lock = root.join("runner.lock");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&orphan).unwrap();
        fs::write(root.join("p.md"), "p\n").unwrap();
        let state_db = root.join("state.db");
        let key = "mhost-345-2de198ed-ios".to_string();
        let pidfile = root.join("orphan.pid");
        let errfile = root.join("agent-error.txt");
        let cfg_path = root.join("cfg.toml");
        let reap = state_db
            .parent()
            .unwrap()
            .join("runner-reap")
            .join(sanitize(&key));
        let cli = write_agent(&root, &lock, &reap, &pidfile, &errfile, &orphan, &key, mode);
        let host = if lock_on {
            format!("runner_lock_path = \"{}\"\n", lock.display())
        } else {
            String::new()
        };
        let toml = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
system_prompt_file = "{root}/p.md"
kill_grace = "200ms"
[host]
{host}
[github]
poll_interval = "60s"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
model = "test-model"
max_parallel = 1
heartbeat_timeout = "{heartbeat}"
run_timeout = "{run}"
[provider.health]
startup_timeout = "{startup}"
heartbeat_timeout = "{heartbeat}"
stall_resumes = 0
unhealthy_cooldown = "20s"
"#,
            db = state_db.display(),
            root = root.display(),
            host = host,
            cli = cli.display(),
            heartbeat = limits.heartbeat,
            run = limits.run,
            startup = limits.startup,
        );
        fs::write(&cfg_path, toml).unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        let shared = Shared::from_config(cfg_path, cfg.clone()).unwrap();
        shared
            .db
            .upsert_task(&key, "not-a-configured-repo", None)
            .unwrap();
        World {
            kills: KillOnDrop::new(),
            cfg,
            shared,
            worktree,
            lock,
            pidfile,
            errfile,
            key,
            _dir: dir,
        }
    }

    /// Marker the `wall` agent leaves in the world's temp dir once the
    /// stand-in is recorded and the lock dir is removed.
    const LOCK_GONE: &str = "lock-gone";

    /// These tests fork and call `ps`. Running them together on a loaded
    /// macOS runner made `setsid` return EPERM often enough to fail CI.
    fn heavy_tests() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: StdMutex<()> = StdMutex::new(());
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_agent(
        root: &Path,
        lock: &Path,
        reap: &Path,
        pidfile: &Path,
        errfile: &Path,
        orphan: &Path,
        task: &str,
        mode: &str,
    ) -> PathBuf {
        let py = root.join("agent.py");
        let body = format!(
            r#"
import os, signal, sys, time, shutil, pathlib, traceback
lock = pathlib.Path({lock:?})
reap = pathlib.Path({reap:?})
pidfile = pathlib.Path({pidfile:?})
errfile = pathlib.Path({errfile:?})
lock_gone = pathlib.Path({lock_gone:?})
orphan_dir = pathlib.Path({orphan:?})
task = {task:?}
mode = {mode:?}

# On macOS a pipe that another atr thread is opening for `ps` can leak into
# this process at spawn (no pipe2 there). The stand-in forked below would keep
# it open for its whole life, and atr waits for end-of-file on that pipe: one
# run in a few hundred stood still for the stand-in's 600s (#276). Close what
# was inherited, as a daemon does.
os.closerange(3, 4096)

def fail(msg):
    try:
        errfile.write_text(msg)
    except OSError:
        pass
    sys.stderr.write(msg)
    sys.exit(1)

try:
    # Double-fork so the stand-in is reparented to pid 1 while this CLI is
    # still alive. Ignore SIGHUP when the intermediate session leader exits.
    # Retry setsid: macOS returns EPERM if that pid is already a group id.
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    orphan_dir.mkdir(parents=True, exist_ok=True)
    orphan = ""
    for _ in range(10):
        try:
            pid = os.fork()
        except OSError:
            time.sleep(0.05)
            continue
        if pid == 0:
            try:
                os.setsid()
                if os.fork() > 0:
                    os._exit(0)
                os.chdir(orphan_dir)
                devnull = os.open("/dev/null", os.O_RDWR)
                os.dup2(devnull, 0)
                os.dup2(devnull, 1)
                os.dup2(devnull, 2)
                if devnull > 2:
                    os.close(devnull)
                signal.signal(signal.SIGHUP, signal.SIG_IGN)
                pidfile.write_text(str(os.getpid()) + "\n")
                # Lives until it is reaped, or until the test's temp dir is
                # gone: a run that ended before this pid was recorded in the
                # lock leaves nothing behind.
                end = time.time() + 600
                while time.time() < end and orphan_dir.exists():
                    time.sleep(0.2)
            finally:
                os._exit(0)
        try:
            os.waitpid(pid, 0)
        except OSError:
            pass
        for _ in range(50):
            if pidfile.exists():
                orphan = pidfile.read_text().strip()
                if orphan:
                    break
            time.sleep(0.02)
        if orphan:
            break
    if not orphan:
        fail("no orphan\n")
    lock.mkdir(parents=True, exist_ok=True)
    (lock / "owner").write_text(task + "\n")
    (lock / "pid").write_text(orphan + "\n")
    (lock / "task_pid").write_text(orphan + "\n")
    (lock / "metro_pids").write_text(orphan + "\n")
    (lock / "started").write_text("2026-11-30T11:31:10Z\n")
    def persisted():
        try:
            text = reap.read_text(errors="replace")
        except OSError:
            return False
        for line in text.splitlines():
            tok = line.split()
            if tok and tok[0] == orphan:
                return True
        return False
    if mode == "delete":
        # No limit of its own, as in `wall`: the lock dir must not go before
        # atr has the stand-in on record, however long a loaded host takes.
        # The startup budget of the run ends a wait that never ends.
        while not persisted():
            time.sleep(0.05)
        shutil.rmtree(lock, ignore_errors=True)
    if mode == "wall":
        # No limit of its own: the run cap ends a run that is still waiting
        # here, and the test repeats it with a longer cap.
        while not persisted():
            time.sleep(0.05)
        shutil.rmtree(lock, ignore_errors=True)
        lock_gone.write_text("x\n")
    print("ready", flush=True)
    if mode == "exit0":
        sys.exit(0)
    if mode == "exit1":
        sys.exit(1)
    time.sleep(600)
except SystemExit:
    raise
except Exception:
    fail(traceback.format_exc())
"#,
            lock = lock,
            reap = reap,
            pidfile = pidfile,
            errfile = errfile,
            lock_gone = root.join(LOCK_GONE),
            orphan = orphan,
            task = task,
            mode = mode,
        );
        fs::write(&py, body).unwrap();
        let sh = root.join("agent.sh");
        let quoted = py.display().to_string().replace('\'', "'\\''");
        crate::test_exec::write_exec(&sh, format!("#!/bin/sh\nexec python3 '{quoted}'\n"));
        sh
    }

    /// For an agent that ends by itself (`exit0`, `exit1`) or is ended by
    /// the test: no timer may end its run. On a loaded host python, the
    /// double fork and the first `ready` line need longer than a small
    /// startup budget, and the run then ends `unavailable` (#280).
    fn fast() -> Limits {
        Limits {
            startup: SLOW_START,
            heartbeat: "300s",
            run: "600s",
        }
    }

    /// Startup budget for an agent on a loaded host: far above what its
    /// start needs, so only the timer a test is about can end the run.
    const SLOW_START: &str = "300s";

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    fn run(w: &World) -> RunResult {
        let db = Db::open(&w.cfg.state_db).unwrap();
        let provider = w.cfg.providers[0].clone();
        let run_id = db.start_run(&w.key, &provider.name, "").unwrap();
        let files = w.worktree.join(".atr");
        let kill = Arc::new(StdMutex::new(None));
        block_on(crate::runner::run_cli(
            &db,
            &w.cfg,
            &provider,
            &w.worktree,
            "ping",
            None,
            true,
            run_id,
            0,
            &w.key,
            kill,
            None,
            None,
            None,
            false,
            &files,
            &[],
        ))
        .unwrap()
    }

    fn agent_note(w: &World, res: &RunResult) -> String {
        let err = fs::read_to_string(&w.errfile).unwrap_or_default();
        format!(
            "exit={:?} stderr={} agent={}",
            res.exit_code, res.stderr, err
        )
    }

    fn orphan_pid(w: &World) -> u32 {
        let start = std::time::Instant::now();
        loop {
            if let Ok(text) = fs::read_to_string(&w.pidfile) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    w.kills.track(pid);
                    return pid;
                }
            }
            if start.elapsed() > Duration::from_secs(60) {
                panic!("orphan pid was not written");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_dead(pid: u32) {
        let start = std::time::Instant::now();
        loop {
            // A child we spawned becomes a zombie until we reap it. A
            // reparented stand-in is reaped by init; waitpid then returns ECHILD.
            unsafe {
                libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG);
            }
            if !crate::db::pid_alive(i64::from(pid)) {
                return;
            }
            // The kill was sent before this is called; the limit is for a
            // pid that was never signalled, not for how fast a loaded host
            // lets a killed process go.
            if start.elapsed() > Duration::from_secs(60) {
                panic!("pid {pid} still alive");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// #556 review: `stop_pids` reports (and logs) only the PIDs it really
    /// signalled; a PID that is already gone is not claimed as stopped.
    #[test]
    fn stop_pids_reports_only_signalled_pids() {
        let kills = KillOnDrop::new();
        let mut attr = BTreeMap::new();
        attr.insert(1_999_999_997u32, None);
        assert!(stop_pids("sp-1", "test", &attr, Duration::from_millis(200)).is_empty());

        let pid = spawn_sleeper(&kills);
        let mut attr = BTreeMap::new();
        attr.insert(pid, None);
        assert!(
            stop_pids("sp-1", "test", &attr, Duration::from_millis(200)).is_empty(),
            "a pid without a stored token may be another process by now"
        );
        assert!(crate::db::pid_alive(i64::from(pid)));
        attr.insert(pid, pid_identity(pid));
        attr.insert(1_999_999_997u32, None);
        assert_eq!(
            stop_pids("sp-1", "test", &attr, Duration::from_millis(500)),
            vec![pid]
        );
        wait_dead(pid);
    }

    fn spawn_sleeper(kills: &KillOnDrop) -> u32 {
        let child = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        std::mem::forget(child);
        kills.track(pid);
        pid
    }

    fn write_lock(path: &Path, owner: &str, pid: u32, metro: &[u32]) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("owner"), format!("{owner}\n")).unwrap();
        fs::write(path.join("pid"), format!("{pid}\n")).unwrap();
        fs::write(path.join("task_pid"), format!("{pid}\n")).unwrap();
        fs::write(path.join("started"), "2026-11-30T11:31:10Z\n").unwrap();
        let line = metro
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        fs::write(path.join("metro_pids"), format!("{line}\n")).unwrap();
    }

    fn capture_logs(f: impl FnOnce()) -> String {
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone)]
        struct Buf(Arc<StdMutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = Self;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }
        let buf = Arc::new(StdMutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Buf(buf.clone()))
            .with_max_level(tracing::Level::INFO)
            .with_target(false)
            .compact()
            .finish();
        crate::test_trace::with_default(subscriber, f);
        let bytes = buf.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn heartbeat_reaps_setsid_orphan_after_lock_dir_is_gone() {
        let _heavy = heavy_tests();
        // Only the heartbeat may end this run, and it counts from the
        // agent's first line (`ready`), which comes after the stand-in is on
        // record and the lock dir is gone. The 12s startup budget used to
        // end the run first on a loaded host (`unavailable`), and so could
        // the 20s run cap; the agent also removed the lock dir after 8s
        // whether atr had the stand-in on record or not (#280).
        let w = world(
            "delete",
            true,
            Limits {
                startup: SLOW_START,
                heartbeat: "1s",
                run: "600s",
            },
        );
        let extra = spawn_sleeper(&w.kills);
        let res = run(&w);
        assert_eq!(res.outcome, "stalled", "{}", agent_note(&w, &res));
        let orphan = orphan_pid(&w);
        wait_dead(orphan);
        assert!(!w.lock.exists(), "lock dir must be gone");
        assert!(
            crate::db::pid_alive(i64::from(extra)),
            "unrelated process must stay up"
        );
    }

    #[test]
    fn heartbeat_releases_owned_runner_lock() {
        let _heavy = heavy_tests();
        // As above: only the heartbeat may end this run.
        let w = world(
            "keep",
            true,
            Limits {
                startup: SLOW_START,
                heartbeat: "1s",
                run: "600s",
            },
        );
        let res = run(&w);
        assert_eq!(res.outcome, "stalled", "{}", agent_note(&w, &res));
        let orphan = orphan_pid(&w);
        wait_dead(orphan);
        assert!(!w.lock.exists(), "owned lock dir must be removed");
    }

    #[test]
    fn wall_clock_reaps_orphan_after_lock_dir_is_gone() {
        let _heavy = heavy_tests();
        // The run cap is on a wall clock from spawn, and on a loaded host
        // the agent can need longer than a short cap to start python, fork
        // the stand-in and see it recorded. A run the cap ended before the
        // agent removed the lock dir is not this case: only a run that left
        // the marker is judged, the others are repeated with a longer cap
        // (#276). The startup budget is above every cap, so no other timer
        // ends a run early.
        let caps = ["3s", "6s", "12s", "24s", "48s", "96s"];
        for run_cap in caps {
            let w = world(
                "wall",
                true,
                Limits {
                    startup: "300s",
                    heartbeat: "300ms",
                    run: run_cap,
                },
            );
            // The heartbeat must find the worktree busy in every 300ms
            // window until the cap. The agent used to rewrite a file every
            // 50ms for that, and a loaded host that held it back for one
            // window made the run `stalled`. A file dated in the future is
            // newer than every window, whenever the agent gets to run.
            let busy = fs::File::create(w.worktree.join("activity")).unwrap();
            busy.set_modified(std::time::SystemTime::now() + Duration::from_secs(24 * 3600))
                .unwrap();
            drop(busy);
            let res = run(&w);
            assert_eq!(res.outcome, "run_timeout", "{}", agent_note(&w, &res));
            if !w._dir.path().join(LOCK_GONE).exists() {
                continue;
            }
            let orphan = orphan_pid(&w);
            wait_dead(orphan);
            assert!(!w.lock.exists());
            return;
        }
        panic!("the agent never removed the lock dir before the run cap (caps {caps:?})");
    }

    #[test]
    fn success_and_failure_release_lock_and_orphan() {
        let _heavy = heavy_tests();
        for mode in ["exit0", "exit1"] {
            let w = world(mode, true, fast());
            let res = run(&w);
            let expect = if mode == "exit0" { "success" } else { "failed" };
            assert_eq!(res.outcome, expect, "{mode} {}", agent_note(&w, &res));
            let orphan = orphan_pid(&w);
            wait_dead(orphan);
            assert!(!w.lock.exists(), "{mode} lock");
        }
    }

    #[test]
    fn cancel_releases_lock_and_reaps_setsid_orphan() {
        let _heavy = heavy_tests();
        let w = world("keep", true, fast());
        let extra = spawn_sleeper(&w.kills);
        let db = Db::open(&w.cfg.state_db).unwrap();
        let provider = w.cfg.providers[0].clone();
        let run_id = db.start_run(&w.key, &provider.name, "").unwrap();
        let files = w.worktree.join(".atr");
        let kill = Arc::new(StdMutex::new(None));
        let kill2 = kill.clone();
        let cfg = w.cfg.clone();
        let worktree = w.worktree.clone();
        let key = w.key.clone();
        let handle = std::thread::spawn(move || {
            let db = Db::open(&cfg.state_db).unwrap();
            block_on(crate::runner::run_cli(
                &db,
                &cfg,
                &provider,
                &worktree,
                "ping",
                None,
                true,
                run_id,
                0,
                &key,
                kill2,
                None,
                None,
                None,
                false,
                &files,
                &[],
            ))
        });
        let start = std::time::Instant::now();
        loop {
            let pid_ready = kill.lock().unwrap().is_some();
            // The agent makes the lock dir before it writes the owner and the
            // pids into it, and `started` last. A cancel between the two finds
            // a lock with no stand-in on record and reaps nothing (#486).
            let lock_written =
                fs::read_to_string(w.lock.join("started")).is_ok_and(|s| s.ends_with('\n'));
            if lock_written && pid_ready && w.pidfile.exists() {
                break;
            }
            if start.elapsed() > Duration::from_secs(120) {
                let finished = handle.is_finished();
                let err = fs::read_to_string(&w.errfile).unwrap_or_default();
                panic!(
                    "cancel fixture did not arm (lock={} started={} pidfile={} kill={} thread_finished={finished} agent={err})",
                    w.lock.is_dir(),
                    w.lock.join("started").exists(),
                    w.pidfile.exists(),
                    kill.lock().unwrap().is_some(),
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let orphan = orphan_pid(&w);
        w.shared.run.inflight.lock().unwrap().insert(
            w.key.clone(),
            InFlight {
                provider: "claude".into(),
                pid: 0,
                run_id,
                kill,
                shadow: false,
            },
        );
        w.shared.cancel(&w.key, true).unwrap();
        let res = handle.join().unwrap().unwrap();
        assert!(res.outcome == "failed" || res.outcome == "stalled" || res.outcome == "success");
        wait_dead(orphan);
        assert!(!w.lock.exists());
        assert!(crate::db::pid_alive(i64::from(extra)));
    }

    #[test]
    fn record_task_timeout_reaps_when_lock_dir_is_already_gone() {
        let w = world("exit0", true, fast());
        let pid = spawn_sleeper(&w.kills);
        let ident = pid_identity(pid);
        let mut seen = BTreeMap::new();
        seen.insert(pid, ident);
        write_persist(&w.cfg, &w.key, &seen, None);
        assert!(!w.lock.exists());
        let task = w.shared.db.get_task(&w.key).unwrap().unwrap();
        crate::scheduler::record_task_timeout(&w.shared, &w.cfg, &task);
        wait_dead(pid);
        assert!(!reap_path(&w.cfg, &w.key).exists());
    }

    #[test]
    fn shutdown_serve_releases_owned_lock() {
        let w = world("exit0", true, fast());
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, &w.key, pid, &[pid]);
        w.shared.run.inflight.lock().unwrap().insert(
            w.key.clone(),
            InFlight {
                provider: "claude".into(),
                pid: 0,
                run_id: 0,
                kill: Arc::new(StdMutex::new(None)),
                shadow: false,
            },
        );
        shutdown_serve(&w.shared);
        wait_dead(pid);
        assert!(!w.lock.exists());
    }

    #[test]
    fn dead_pid_lock_is_free_logged_and_removed() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "running").unwrap();
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let dead = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!crate::db::pid_alive(i64::from(dead)));
        write_lock(&w.lock, &w.key, dead, &[]);
        let logs = capture_logs(|| {
            let json = w.shared.status_json();
            assert_eq!(json["runner_lock"]["held"], false);
            assert_eq!(json["runner_lock"]["stale"], true);
        });
        assert!(logs.contains("runner lock stale"), "{logs}");
        assert!(logs.contains("dead-pid"), "{logs}");
        assert!(!w.lock.exists());
    }

    #[test]
    fn terminal_owner_lock_is_free_logged_and_stopped() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "failed").unwrap();
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, &w.key, pid, &[pid]);
        let logs = capture_logs(|| {
            let snap = status_snapshot(&w.shared.db, &w.cfg);
            assert!(!snap.held && snap.stale, "{snap:?}");
            assert_eq!(snap.owner.as_deref(), Some(w.key.as_str()));
        });
        assert!(logs.contains("runner lock stale"), "{logs}");
        assert!(logs.contains("terminal-owner"), "{logs}");
        assert!(logs.contains("stopped task dev server"), "{logs}");
        wait_dead(pid);
        assert!(!w.lock.exists());
    }

    #[test]
    fn missing_owner_task_past_ttl_is_reaped() {
        // `write_lock` stamps `started` well past the TTL; a fresh missing
        // owner waits it out (see `fresh_fixed_owner_is_foreign_and_warned_once`).
        let w = world("exit0", true, fast());
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "gone-task", pid, &[pid]);
        let logs = capture_logs(|| {
            let snap = status_snapshot(&w.shared.db, &w.cfg);
            assert!(!snap.held && snap.stale);
        });
        assert!(logs.contains("owner-ttl"), "{logs}");
        wait_dead(pid);
        assert!(!w.lock.exists());
    }

    #[test]
    fn live_pid_of_running_task_stays_held() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "running").unwrap();
        let _run = w.shared.db.start_run(&w.key, "claude", "").unwrap();
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, &w.key, pid, &[pid]);
        let logs = capture_logs(|| {
            maintain(&w.cfg, &w.shared.db);
            let snap = status_snapshot(&w.shared.db, &w.cfg);
            assert!(snap.held && !snap.stale, "{snap:?}");
            let json = w.shared.status_json();
            assert_eq!(json["runner_lock"]["held"], true);
            assert_eq!(json["runner_lock"]["stale"], false);
        });
        assert!(!logs.contains("runner lock stale"), "{logs}");
        assert!(w.lock.is_dir());
        assert!(crate::db::pid_alive(i64::from(pid)));
    }

    /// #181: a host script took the lock with owner `atr-proof` (not a task)
    /// and wrote the live CLI pid as `task_pid`. The sweep must not reap it.
    #[test]
    fn non_task_owner_with_live_run_pid_is_not_reaped() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "running").unwrap();
        let run_id = w.shared.db.start_run(&w.key, "claude", "").unwrap();
        let cli = spawn_sleeper(&w.kills);
        w.shared.db.set_run_pid(run_id, cli).unwrap();
        let metro = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", cli, &[metro]);
        let logs = capture_logs(|| {
            let snap = status_snapshot(&w.shared.db, &w.cfg);
            assert!(snap.held && !snap.stale, "{snap:?}");
            assert!(!snap.foreign, "{snap:?}");
            assert_eq!(snap.owner.as_deref(), Some(w.key.as_str()));
            maintain(&w.cfg, &w.shared.db);
            maintain(&w.cfg, &w.shared.db);
        });
        assert!(crate::db::pid_alive(i64::from(cli)), "live CLI was killed");
        assert!(crate::db::pid_alive(i64::from(metro)));
        assert!(w.lock.is_dir());
        assert!(!logs.contains("stopped task dev server"), "{logs}");
        assert!(
            !logs.contains("runner lock not reaped"),
            "a matched pid is claimed, not warned on every check: {logs}"
        );
        assert_eq!(
            fs::read_to_string(w.lock.join("owner")).unwrap().trim(),
            w.key
        );
        let sets = logs.matches("runner lock owner set").count();
        assert_eq!(sets, 1, "owner is written once: {logs}");

        // Once the task is terminal the same lock is stale and is reaped.
        w.shared.db.finish_run(run_id, "success", Some(0)).unwrap();
        w.shared.db.set_status(&w.key, "done").unwrap();
        let logs = capture_logs(|| maintain(&w.cfg, &w.shared.db));
        assert!(logs.contains("runner lock reap"), "{logs}");
        assert!(logs.contains("terminal-owner"), "{logs}");
        wait_dead(cli);
        wait_dead(metro);
        assert!(!w.lock.exists());
    }

    /// A fixed owner whose pid is not a live run, with a fresh `started`,
    /// stays until the TTL. The warn is once, not once per check.
    #[test]
    fn fresh_fixed_owner_is_foreign_and_warned_once() {
        let w = world("exit0", true, fast());
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", pid, &[]);
        let now = crate::rfc3339::secs(jiff::Timestamp::now());
        fs::write(w.lock.join("started"), format!("{now}\n")).unwrap();
        let logs = capture_logs(|| {
            let snap = status_snapshot(&w.shared.db, &w.cfg);
            assert!(snap.held && !snap.stale && snap.foreign, "{snap:?}");
            maintain(&w.cfg, &w.shared.db);
            maintain(&w.cfg, &w.shared.db);
        });
        assert!(w.lock.is_dir());
        assert!(crate::db::pid_alive(i64::from(pid)));
        assert_eq!(
            logs.matches("runner lock held by an owner that is not a live task")
                .count(),
            1,
            "{logs}"
        );
        assert!(!logs.contains("needs_attention"), "{logs}");
    }

    /// An old owner that is not a task, and not a live run, is reaped.
    #[test]
    fn stale_fixed_owner_past_ttl_is_reaped() {
        let w = world("exit0", true, fast());
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", pid, &[pid]);
        let logs = capture_logs(|| maintain(&w.cfg, &w.shared.db));
        assert!(logs.contains("runner lock reap"), "{logs}");
        assert!(logs.contains("owner-ttl"), "{logs}");
        wait_dead(pid);
        assert!(!w.lock.exists());
    }

    fn run_root(pid: u32) -> RunRoot {
        let mut root = RunRoot::default();
        root.update(pid);
        root
    }

    fn owner_of(lock: &Path) -> String {
        fs::read_to_string(lock.join("owner"))
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn claim_run_rewrites_a_fixed_owner_when_the_pid_is_the_cli() {
        let w = world("exit0", true, fast());
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", pid, &[]);
        let mut db = None;
        claim_run(&w.cfg, &w.key, &run_root(pid), &BTreeMap::new(), &mut db);
        assert_eq!(owner_of(&w.lock), w.key);
        claim_run(&w.cfg, &w.key, &run_root(pid), &BTreeMap::new(), &mut db);
        assert_eq!(owner_of(&w.lock), w.key);
    }

    /// A task key at the 128 character limit is written and read back whole,
    /// so the task end still finds the lock its own.
    #[test]
    fn claim_run_writes_a_task_key_at_the_length_limit() {
        let w = world("exit0", true, fast());
        let key = "k".repeat(crate::intake::MAX_TASK_KEY);
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", pid, &[]);
        claim_run(&w.cfg, &key, &run_root(pid), &BTreeMap::new(), &mut None);
        assert_eq!(owner_of(&w.lock), key);
        release_for_task(&w.cfg, &key);
        wait_dead(pid);
        assert!(!w.lock.exists());
    }

    /// A pid the sampler saw is this run's only while it is the same
    /// process: a gone pid, or a number reused by another process, is not.
    #[test]
    fn claim_run_ignores_a_seen_pid_that_is_not_the_same_process() {
        let w = world("exit0", true, fast());
        let other = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", other, &[]);
        let mut seen = BTreeMap::new();
        seen.insert(other, Some("not-this-process".to_string()));
        claim_run(&w.cfg, &w.key, &RunRoot::default(), &seen, &mut None);
        assert_eq!(owner_of(&w.lock), "atr-proof");

        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let gone = child.id();
        let ident = pid_identity(gone);
        child.kill().unwrap();
        child.wait().unwrap();
        write_lock(&w.lock, "atr-proof", gone, &[]);
        let mut seen = BTreeMap::new();
        seen.insert(gone, ident);
        claim_run(&w.cfg, &w.key, &RunRoot::default(), &seen, &mut None);
        assert_eq!(owner_of(&w.lock), "atr-proof");
    }

    /// A lock whose owner is a different running or queued task is never
    /// taken over, even when it lists this run's pid; the task end then
    /// leaves that lock and its pids alone.
    #[test]
    fn claim_run_leaves_a_lock_owned_by_another_live_task() {
        let w = world("exit0", true, fast());
        for status in ["running", "queued"] {
            w.shared
                .db
                .upsert_task("other-task", "not-a-configured-repo", None)
                .unwrap();
            w.shared.db.set_status("other-task", status).unwrap();
            let pid = spawn_sleeper(&w.kills);
            write_lock(&w.lock, "other-task", pid, &[pid]);
            let inflight = Arc::new(StdMutex::new(Some(pid)));
            let track = RunTrack::start(&w.cfg, &w.key, inflight.clone());
            std::thread::sleep(Duration::from_millis(300));
            *inflight.lock().unwrap() = None;
            drop(track);
            assert_eq!(owner_of(&w.lock), "other-task", "{status}");
            assert!(w.lock.is_dir(), "{status}");
            assert!(crate::db::pid_alive(i64::from(pid)), "{status}");
            fs::remove_dir_all(&w.lock).unwrap();
        }
    }

    /// A fixed owner listing this run's CLI is rewritten while the run is
    /// live, then released with the task.
    #[test]
    fn run_track_claims_a_fixed_owner_while_the_run_is_live() {
        let w = world("exit0", true, fast());
        let cli = spawn_sleeper(&w.kills);
        write_lock(&w.lock, "atr-proof", cli, &[]);
        let inflight = Arc::new(StdMutex::new(Some(cli)));
        let track = RunTrack::start(&w.cfg, &w.key, inflight.clone());
        let start = std::time::Instant::now();
        while owner_of(&w.lock) != w.key {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "owner never claimed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(w.lock.is_dir());
        *inflight.lock().unwrap() = None;
        drop(track);
        wait_dead(cli);
        assert!(!w.lock.exists());
    }

    /// The runner clears the shared pid (`InflightPidClear`) before the
    /// tracker is dropped. A fixed owner written after the last sample must
    /// still be claimed with the saved CLI pid and released at the task end.
    #[test]
    fn run_track_claims_at_the_end_after_the_inflight_pid_is_cleared() {
        let w = world("exit0", true, fast());
        let cli = spawn_sleeper(&w.kills);
        let inflight = Arc::new(StdMutex::new(Some(cli)));
        let track = RunTrack::start(&w.cfg, &w.key, inflight.clone());
        // Let the sampler see the CLI at least once.
        std::thread::sleep(Duration::from_millis(400));
        *inflight.lock().unwrap() = None;
        write_lock(&w.lock, "atr-proof", cli, &[]);
        drop(track);
        // Released as this task's lock: the listed CLI pid is stopped too.
        wait_dead(cli);
        assert!(!w.lock.exists(), "lock left after the task end");
    }

    #[test]
    fn foreign_sig_is_owner_and_since_only_when_foreign() {
        let on = serde_json::json!({"runner_lock": {"foreign": true, "owner": "atr-proof", "since": "t"}});
        assert_eq!(foreign_sig(&on).as_deref(), Some("atr-proof|t"));
        assert!(foreign_alert("m1", "atr-proof|t").contains("Infra alert"));
        assert!(!foreign_alert("m1", "atr-proof|t").contains("needs_attention"));
        let off = serde_json::json!({"runner_lock": {"foreign": false, "owner": "k"}});
        assert!(foreign_sig(&off).is_none());
    }

    #[test]
    fn stale_sweep_skips_listener_of_a_live_run() {
        let w = world("exit0", true, fast());
        w.shared
            .db
            .upsert_task("other-task", "not-a-configured-repo", None)
            .unwrap();
        let run_id = w.shared.db.start_run("other-task", "claude", "").unwrap();
        let cli = spawn_sleeper(&w.kills);
        w.shared.db.set_run_pid(run_id, cli).unwrap();
        crate::runner::PS_SILENT.set(true);
        let unread = live_run_pids(&w.shared.db);
        crate::runner::PS_SILENT.set(false);
        assert_eq!(unread, Err(NoAnswer), "a run without its tree is no answer");
        let live = live_run_pids(&w.shared.db).unwrap();
        assert_eq!(live.get(&cli).map(String::as_str), Some("other-task"));
        let mut attr = BTreeMap::new();
        attr.insert(cli, pid_identity(cli));
        attr.insert(4_000_000, None);
        drop_live(&mut attr, &live, None, "atr-proof", "terminal-owner");
        assert!(!attr.contains_key(&cli));
        assert!(attr.contains_key(&4_000_000));
        let mut own = BTreeMap::new();
        own.insert(cli, None);
        drop_live(
            &mut own,
            &live,
            Some("other-task"),
            "other-task",
            "task-end",
        );
        assert!(own.contains_key(&cli), "a task may still reap its own pids");
    }

    /// A state db that cannot be read is not "no live runs": the lock, its
    /// pids and the reap file stay for the next sweep.
    #[test]
    fn sweep_reaps_nothing_when_the_runs_cannot_be_read() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "done").unwrap();
        let pid = spawn_sleeper(&w.kills);
        write_lock(&w.lock, &w.key, pid, &[pid]);
        let mut seen = BTreeMap::new();
        seen.insert(pid, pid_identity(pid));
        write_persist(&w.cfg, &w.key, &seen, None);

        for table in ["runs", "tasks"] {
            let rename = |from: &str, to: &str| {
                w.shared
                    .db
                    .execute_batch_for_test(&format!(
                        "PRAGMA legacy_alter_table=ON; ALTER TABLE {from} RENAME TO {to};"
                    ))
                    .unwrap();
            };
            rename(table, "set_aside");
            if table == "runs" {
                assert_eq!(live_run_pids(&w.shared.db), Err(NoAnswer));
            }
            assert!(task_run_live(&w.shared.db, &w.key), "{table}");
            maintain(&w.cfg, &w.shared.db);
            rename("set_aside", table);
            assert!(crate::db::pid_alive(i64::from(pid)), "{table}: signalled");
            assert!(w.lock.is_dir(), "{table}: lock removed");
            assert!(reap_path(&w.cfg, &w.key).exists(), "{table}: reap file");
        }

        maintain(&w.cfg, &w.shared.db);
        wait_dead(pid);
        assert!(!w.lock.exists());
    }

    #[test]
    fn unread_live_runs_keep_what_was_reported_about_the_lock() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "done").unwrap();
        w.shared
            .db
            .upsert_task("other-task", "not-a-configured-repo", None)
            .unwrap();
        let run_id = w.shared.db.start_run("other-task", "claude", "").unwrap();
        let cli = spawn_sleeper(&w.kills);
        w.shared.db.set_run_pid(run_id, cli).unwrap();
        write_lock(&w.lock, &w.key, cli, &[]);
        w.shared
            .db
            .meta_set(BLOCKED_META, "blocked|k|other-task")
            .unwrap();
        let reported = || w.shared.db.meta_get(BLOCKED_META).unwrap();

        crate::runner::PS_SILENT.set(true);
        let verdict = judge(&w.cfg, &w.shared.db);
        crate::runner::PS_SILENT.set(false);
        assert!(verdict.unread && verdict.lock.held && !verdict.lock.stale);
        assert_eq!(reported().as_deref(), Some("blocked|k|other-task"));
        assert!(w.lock.is_dir());

        assert!(!judge(&w.cfg, &w.shared.db).unread);
        assert_eq!(reported().as_deref(), Some(""), "a real answer clears it");
    }

    #[test]
    fn does_not_kill_this_process_when_listed_in_the_lock() {
        let w = world("exit0", true, fast());
        let sleeper = spawn_sleeper(&w.kills);
        let unrelated = spawn_sleeper(&w.kills);
        let self_pid = std::process::id();
        write_lock(&w.lock, &w.key, self_pid, &[self_pid, sleeper]);
        release_for_task(&w.cfg, &w.key);
        assert!(crate::db::pid_alive(i64::from(self_pid)));
        assert!(
            crate::db::pid_alive(i64::from(unrelated)),
            "protected pid must not have its unrelated descendants reaped"
        );
        wait_dead(sleeper);
        assert!(!w.lock.exists());
    }

    #[test]
    fn empty_runner_lock_path_stays_unconfigured() {
        let w = world("exit0", false, fast());
        let snap = status_snapshot(&w.shared.db, &w.cfg);
        assert!(!snap.configured && !snap.held && !snap.stale);
        release_for_task(&w.cfg, &w.key);
        let json = w.shared.status_json();
        assert_eq!(json["runner_lock"]["configured"], false);
        assert_eq!(json["runner_lock"]["held"], false);
    }

    #[test]
    fn maintain_reaps_abandoned_persist_file() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "done").unwrap();
        let pid = spawn_sleeper(&w.kills);
        let mut seen = BTreeMap::new();
        seen.insert(pid, pid_identity(pid));
        write_persist(&w.cfg, &w.key, &seen, None);
        maintain(&w.cfg, &w.shared.db);
        wait_dead(pid);
        assert!(!reap_path(&w.cfg, &w.key).exists());
    }

    /// #556: an open run whose PID is alive but has no start token (legacy
    /// row) is parked by `reconcile`, not finished. The runner lock sweep and
    /// the abandoned-pid sweep must leave its CLI and the lock's dev server
    /// alone, though the task is no longer `running`.
    #[test]
    fn unverified_live_run_pid_in_lock_is_not_signalled() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "running").unwrap();
        let run_id = w.shared.db.start_run(&w.key, "claude", "").unwrap();
        let cli = spawn_sleeper(&w.kills);
        w.shared
            .db
            .set_run_pid_with_token(run_id, cli, None)
            .unwrap();
        w.shared.db.set_run_owner(run_id, None).unwrap();
        w.shared.db.set_task_owner(&w.key, None).unwrap();
        let metro = spawn_sleeper(&w.kills);
        write_lock(&w.lock, &w.key, cli, &[metro]);
        let mut seen = BTreeMap::new();
        seen.insert(cli, pid_identity(cli));
        seen.insert(metro, pid_identity(metro));
        write_persist(&w.cfg, &w.key, &seen, None);

        crate::scheduler::reconcile(&w.shared).unwrap();
        assert_eq!(
            w.shared.db.get_task(&w.key).unwrap().unwrap().status,
            "needs_attention"
        );
        let logs = capture_logs(|| {
            maintain(&w.cfg, &w.shared.db);
            maintain(&w.cfg, &w.shared.db);
            let snap = status_snapshot(&w.shared.db, &w.cfg);
            assert!(!snap.stale, "{snap:?}");
        });
        assert!(crate::db::pid_alive(i64::from(cli)), "CLI was signalled");
        assert!(
            crate::db::pid_alive(i64::from(metro)),
            "dev server was signalled"
        );
        assert!(w.lock.is_dir());
        assert!(reap_path(&w.cfg, &w.key).exists());
        assert!(!logs.contains("stopped task dev server"), "{logs}");
        assert!(!logs.contains("runner lock reap"), "{logs}");
    }

    #[test]
    fn maintain_leaves_a_live_runs_persisted_pid() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "running").unwrap();
        w.shared.db.start_run(&w.key, "claude", "").unwrap();
        let pid = spawn_sleeper(&w.kills);
        let mut seen = BTreeMap::new();
        seen.insert(pid, pid_identity(pid));
        write_persist(&w.cfg, &w.key, &seen, None);
        maintain(&w.cfg, &w.shared.db);
        assert!(crate::db::pid_alive(i64::from(pid)));
        assert!(reap_path(&w.cfg, &w.key).exists());
    }

    /// #231: a hub service beside a worker (state dbs in one folder) sees the
    /// worker's reap files but none of its tasks. It must leave them alone.
    #[test]
    fn hub_role_never_reaps_a_workers_persisted_pids() {
        let w = world("exit0", true, fast());
        w.shared.db.set_status(&w.key, "running").unwrap();
        w.shared.db.start_run(&w.key, "claude", "").unwrap();
        let pid = spawn_sleeper(&w.kills);
        let mut seen = BTreeMap::new();
        seen.insert(pid, pid_identity(pid));
        write_persist(&w.cfg, &w.key, &seen, None);
        write_lock(&w.lock, &w.key, pid, &[pid]);

        // The hub: same config, its own state db in the same folder.
        let hub_toml = fs::read_to_string(&w.shared.config.path)
            .unwrap()
            .replace("state.db", "hub-state.db");
        let hub_path = w.shared.config.path.with_file_name("hub.toml");
        fs::write(&hub_path, hub_toml).unwrap();
        let hub = crate::app::Shared::open(hub_path.clone()).unwrap();
        hub.serve.role.set(crate::app::Role::Hub).unwrap();
        let hub_cfg = hub.config.snapshot();
        assert_eq!(reap_dir(&hub_cfg), reap_dir(&w.cfg));

        maintain_for(&hub.db, &hub.serve, &hub_cfg);
        let snap = status_for(&hub.db, &hub.serve, &hub_cfg);
        assert!(!snap.configured && !snap.stale, "{snap:?}");
        assert_eq!(hub.status_json()["runner_lock"]["configured"], false);
        shutdown_serve(&hub);
        assert!(
            crate::db::pid_alive(i64::from(pid)),
            "hub stopped a worker pid"
        );
        assert!(reap_path(&w.cfg, &w.key).exists());
        assert!(w.lock.exists(), "hub removed the worker's runner lock");

        // The same calls in a process that runs tasks still reap (role both).
        let both = crate::app::Shared::open(hub_path.clone()).unwrap();
        maintain_for(&both.db, &both.serve, &hub_cfg);
        wait_dead(pid);
    }

    #[test]
    fn proc_net_listen_inode_matches_port_only() {
        let text = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:1F9D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12345 1 00000000 100 0 0 10 0
   1: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 99 1 00000000 100 0 0 10 0
   2: 00000000:0050 00000000:0000 01 00000000:00000000 00:00000000 00000000     0        0 50 1 00000000 100 0 0 10 0
";
        assert_eq!(listen_inodes(text, 8093), vec![12345]);
        assert_eq!(listen_inodes(text, 80), vec![99]);
        assert!(listen_inodes(text, 1).is_empty());
    }

    #[test]
    fn self_pid_identity_is_stable() {
        let pid = std::process::id();
        let a = pid_identity(pid).expect("identity");
        let b = pid_identity(pid).expect("identity");
        assert_eq!(a, b);
        assert!(!a.is_empty());
        let protected = protected_pids();
        assert!(protected.contains(&pid));
        if let Some(pp) = parent_pid(pid) {
            if pp > 1 {
                assert!(
                    protected.contains(&pp),
                    "parent {pp} must stay out of the kill set"
                );
            }
        }
    }
}

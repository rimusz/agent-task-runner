use crate::bounded_lines::BoundedLines;
use crate::config::{Config, Provider};
use crate::db::Db;
use crate::providers::{
    cache_hit_ratio, classify_error_value, parse_blob, parse_line, result_needs_attention,
    session_id, CommandSpec, ErrorClass, ParsedEvent, UsageNumbers,
};
use crate::util::ResultLogExt;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::{sleep, Instant};
use tracing::Instrument;

#[derive(Debug, Clone)]
pub struct RunResult {
    pub outcome: String,
    pub exit_code: Option<i32>,
    pub session_id: Option<String>,
    pub usage: UsageNumbers,
    pub usage_raw: Vec<serde_json::Value>,
    pub snippet: String,
    pub classified: Option<ErrorClass>,
    pub stderr: String,
}

/// The context of a CLI that could not be spawned, so a caller can tell it
/// from an error after the CLI started (`err.downcast_ref::<SpawnFailed>()`).
/// Displays as its message.
#[derive(Debug)]
pub struct SpawnFailed(pub String);

impl std::fmt::Display for SpawnFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// True when `err` is a CLI that never spawned.
pub fn is_spawn_failure(err: &anyhow::Error) -> bool {
    err.downcast_ref::<SpawnFailed>().is_some()
}

pub fn kill_group(pid: u32, sig: i32) {
    unsafe {
        libc::kill(-(pid as i32), sig);
    }
}

/// Snapshot of `root` plus every descendant, walking `ps` parent links and
/// session process group. cursor-agent (and similar) put shell tools in
/// their own process groups, so parent-link walking catches those while live,
/// and `pgid == root` catches fast-exiting non-`setsid` children after exit.
///
/// `root` may be any pid (a pid a host's runner lock names): only its tree
/// and its own process group are taken. For a CLI atr started, use
/// [`cli_tree_pids`].
///
/// Empty also when `ps` gave no answer. That is fine for choosing what to
/// stop; to decide what to spare, or whether a run is alive, ask
/// [`try_descendant_pids`].
pub fn descendant_pids(root: u32) -> Vec<u32> {
    listed_or_retry(|| try_descendant_pids(root))
}

/// `ps` failed or ran out of time (#692): nothing is known about the
/// processes, which is not the same as there being none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NoAnswer;

/// What to stop: a listing with no answer gets a second try before it counts
/// as empty, so a slow `ps` does not leave processes behind.
fn listed_or_retry(list: impl Fn() -> Result<Vec<u32>, NoAnswer>) -> Vec<u32> {
    list().or_else(|_| list()).unwrap_or_else(|_| {
        tracing::warn!("ps gave no answer twice; children not seen before are not stopped");
        Vec::new()
    })
}

/// [`descendant_pids`] that tells "none" from "could not look".
pub(crate) fn try_descendant_pids(root: u32) -> Result<Vec<u32>, NoAnswer> {
    descendant_pids_by(root, &|_| None)
}

#[cfg(test)]
thread_local! {
    /// Tests: `ps` gives no answer to this thread.
    pub(crate) static PS_SILENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The CLIs this process started and has not finished with: pid and the
/// start token read right after the spawn (#659). The session rule of
/// [`cli_tree_pids`] is only for a pid in here, and only while the pid is
/// still that CLI's.
static CLI_ROOTS: Mutex<Option<HashMap<u32, String>>> = Mutex::new(None);

/// Note a CLI atr just spawned (with `setsid`), so [`cli_tree_pids`] may
/// follow its session. Call while the child is unwaited: the pid cannot
/// have been reused then. Pair with [`forget_cli_root`], or use
/// [`CliRoot`].
pub(crate) fn note_cli_root(pid: u32) {
    if pid <= 1 {
        return;
    }
    let Some(token) = crate::owner::start_token_any_state(i64::from(pid)) else {
        return;
    };
    crate::util::lock_or_recover(&CLI_ROOTS)
        .get_or_insert_with(HashMap::new)
        .insert(pid, token);
}

/// The start token [`note_cli_root`] took for `pid`, if it is on record.
pub(crate) fn cli_root_token(pid: u32) -> Option<String> {
    crate::util::lock_or_recover(&CLI_ROOTS)
        .as_ref()
        .and_then(|m| m.get(&pid).cloned())
}

/// The run of the CLI `pid` is over and its leftovers are stopped.
pub(crate) fn forget_cli_root(pid: u32) {
    if let Some(m) = crate::util::lock_or_recover(&CLI_ROOTS).as_mut() {
        m.remove(&pid);
    }
}

/// [`note_cli_root`] until dropped.
pub(crate) struct CliRoot(u32);

impl CliRoot {
    pub(crate) fn note(pid: u32) -> Self {
        note_cli_root(pid);
        Self(pid)
    }
}

impl Drop for CliRoot {
    fn drop(&mut self) {
        forget_cli_root(self.0);
    }
}

/// [`descendant_pids`] for a CLI atr started itself, plus what is left of
/// the session that CLI leads (#659): a dev server a tool shell left in the
/// background has no parent link once that shell is gone, and it is in the
/// shell's process group, not the CLI's. atr starts a CLI with `setsid`, so
/// everything it starts stays in its session unless it calls `setsid`
/// itself.
///
/// The session is followed only for a pid on record ([`note_cli_root`]),
/// see [`cli_tree_pids_as`]. For any other pid this is [`descendant_pids`].
pub fn cli_tree_pids(root: u32) -> Vec<u32> {
    cli_tree_pids_as(root, cli_root_token(root).as_deref())
}

/// [`cli_tree_pids`] with the CLI's start token given. A session id is its
/// leader's pid, and a pid is used again once the process is gone and
/// waited for, so "session == root" alone could name the session of a
/// later process (#556). The session is followed only when `root` is still
/// the CLI: the pid holds a process with the token (running, or exited and
/// not waited for yet), or holds none at all (then no later process has
/// taken it). A pid that holds another process, and a pid with no token on
/// record, get the tree and the process group only.
pub(crate) fn cli_tree_pids_as(root: u32, token: Option<&str>) -> Vec<u32> {
    if token.is_some_and(|t| root_is_still(root, t)) {
        listed_or_retry(|| descendant_pids_by(root, &session_of))
    } else {
        descendant_pids(root)
    }
}

/// True when pid `root` is free or still holds the process with `token`.
fn root_is_still(root: u32, token: &str) -> bool {
    let pid = i64::from(root);
    if !crate::db::pid_alive(pid) {
        return true;
    }
    crate::owner::start_token_any_state(pid).as_deref() == Some(token)
}

/// The session id of `pid`, when it can be read.
fn session_of(pid: u32) -> Option<u32> {
    let pid = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0)?;
    let sid = unsafe { libc::getsid(pid) };
    u32::try_from(sid).ok().filter(|s| *s > 0)
}

/// The walk behind [`descendant_pids`] and [`cli_tree_pids`], with the
/// session lookup given.
fn descendant_pids_by(
    root: u32,
    session: &dyn Fn(u32) -> Option<u32>,
) -> Result<Vec<u32>, NoAnswer> {
    #[cfg(test)]
    if PS_SILENT.get() {
        return Err(NoAnswer);
    }
    let output = match crate::util::output_within(
        std::process::Command::new("ps").args(["-axo", "pid=,ppid=,pgid="]),
        crate::util::LOCAL_CMD_TIMEOUT,
    ) {
        Ok(o) if o.status.success() => o.stdout,
        _ => return Err(NoAnswer),
    };
    let text = String::from_utf8_lossy(&output);
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let Some(pid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = it.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let pgid = it.next().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        rows.push((pid, ppid, pgid));
    }
    let mut kids = Vec::new();
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    seen.insert(root);
    loop {
        while let Some(cur) = stack.pop() {
            for &(pid, ppid, pgid) in &rows {
                if (ppid == cur || (cur == root && pgid == root)) && seen.insert(pid) {
                    kids.push(pid);
                    stack.push(pid);
                }
            }
        }
        // Whatever is left of the session `root` leads, and then what those
        // started. Pid 0 and 1 never lead a session atr started, and atr's
        // own session is never one of a CLI it started.
        if root > 1 && session(std::process::id()) != Some(root) {
            for &(pid, _, _) in &rows {
                if !seen.contains(&pid) && session(pid) == Some(root) {
                    seen.insert(pid);
                    kids.push(pid);
                    stack.push(pid);
                }
            }
        }
        if stack.is_empty() {
            break;
        }
    }
    Ok(kids)
}

/// CPU and IO counters for one process, used as a heartbeat liveness probe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProcActivity {
    pub cpu_ticks: u64,
    pub io_bytes: u64,
}

/// Snapshot CPU/IO for `root` and every current descendant. Ends at the first
/// `ps` with no answer: half a sample says as little as none.
pub(crate) fn sample_tree_activity(root: u32) -> Result<HashMap<u32, ProcActivity>, NoAnswer> {
    let mut map = HashMap::new();
    if root == 0 {
        return Ok(map);
    }
    if let Some(s) = sample_pid_activity(root)? {
        map.insert(root, s);
    }
    // Parent links and the CLI's group only, not the rest of its session
    // ([`cli_tree_pids`]): a server the CLI left running is stopped with the
    // run, but its CPU must not make a silent CLI look alive.
    for pid in try_descendant_pids(root)? {
        if let Some(s) = sample_pid_activity(pid)? {
            map.insert(pid, s);
        }
    }
    Ok(map)
}

/// `Ok(None)`: no such process.
fn sample_pid_activity(pid: u32) -> Result<Option<ProcActivity>, NoAnswer> {
    if pid == 0 {
        return Ok(None);
    }
    match sample_proc(pid) {
        Some(s) => Ok(Some(s)),
        None => sample_ps(pid),
    }
}

fn sample_proc(pid: u32) -> Option<ProcActivity> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = text.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace();
    let utime: u64 = fields.nth(11)?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    let mut io_bytes = 0u64;
    if let Ok(io) = std::fs::read_to_string(format!("/proc/{pid}/io")) {
        for line in io.lines() {
            if let Some(v) = line.strip_prefix("read_bytes: ") {
                io_bytes = io_bytes.saturating_add(v.trim().parse().unwrap_or(0));
            } else if let Some(v) = line.strip_prefix("write_bytes: ") {
                io_bytes = io_bytes.saturating_add(v.trim().parse().unwrap_or(0));
            }
        }
    }
    Some(ProcActivity {
        cpu_ticks: utime.saturating_add(stime),
        io_bytes,
    })
}

fn sample_ps(pid: u32) -> Result<Option<ProcActivity>, NoAnswer> {
    let out = crate::util::output_within(
        std::process::Command::new("ps").args(["-o", "time=", "-p", &pid.to_string()]),
        crate::util::LOCAL_CMD_TIMEOUT,
    )
    .map_err(|_| NoAnswer)?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let time = text.lines().next().unwrap_or("").trim();
    Ok(parse_cputime(time).map(|cpu_ticks| ProcActivity {
        cpu_ticks,
        io_bytes: 0,
    }))
}

fn parse_cputime(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (days, rest) = match s.split_once('-') {
        Some((d, r)) => (d.parse::<u64>().ok()?, r),
        None => (0, s),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    let (whole_secs, centis) = match parts.as_slice() {
        [h, m, sec] => {
            let (s, cs) = parse_secs_centis(sec)?;
            (
                h.parse::<u64>().ok()? * 3600 + m.parse::<u64>().ok()? * 60 + s,
                cs,
            )
        }
        [m, sec] => {
            let (s, cs) = parse_secs_centis(sec)?;
            (m.parse::<u64>().ok()? * 60 + s, cs)
        }
        [sec] => parse_secs_centis(sec)?,
        _ => return None,
    };
    Some(
        days.saturating_mul(86400)
            .saturating_add(whole_secs)
            .saturating_mul(100)
            .saturating_add(centis),
    )
}

fn parse_secs_centis(s: &str) -> Option<(u64, u64)> {
    match s.split_once('.') {
        Some((sec, frac)) => {
            let secs = sec.parse::<u64>().ok()?;
            let mut digits = frac.bytes().take(2).collect::<Vec<_>>();
            while digits.len() < 2 {
                digits.push(b'0');
            }
            let cs = std::str::from_utf8(&digits).ok()?.parse::<u64>().ok()?;
            Some((secs, cs))
        }
        None => Some((s.parse::<u64>().ok()?, 0)),
    }
}

/// CPU ticks (~10ms on Linux) a process must burn between samples to count
/// as live. A sleeping hang (the stall fixture) stays under this; a test
/// driver does not. New pids are only a baseline — they must grow next window.
const CPU_LIVE_TICKS: u64 = 5;
const IO_LIVE_BYTES: u64 = 4096;

/// True when a pid seen in both samples burned meaningful CPU or IO.
pub(crate) fn tree_activity_grew(
    prev: &HashMap<u32, ProcActivity>,
    next: &HashMap<u32, ProcActivity>,
) -> bool {
    next.iter().any(|(pid, now)| {
        prev.get(pid).is_some_and(|old| {
            now.cpu_ticks.saturating_sub(old.cpu_ticks) >= CPU_LIVE_TICKS
                || now.io_bytes.saturating_sub(old.io_bytes) >= IO_LIVE_BYTES
        })
    })
}

/// The heartbeat's reading of two samples; `last` becomes the newer one.
/// Without both there is nothing to compare, and a run is never stopped as
/// stalled on that (#692).
fn activity_since(
    last: &mut Option<HashMap<u32, ProcActivity>>,
    now: Option<HashMap<u32, ProcActivity>>,
) -> bool {
    let Some(now) = now else {
        tracing::warn!("ps gave no answer; not judging this heartbeat");
        return true;
    };
    let grew = last.as_ref().is_none_or(|l| tree_activity_grew(l, &now));
    *last = Some(now);
    grew
}

const LIVENESS_MAX_DEPTH: u32 = 8;
const LIVENESS_MAX_ENTRIES: u32 = 4000;

/// Grace period after a Claude Code `ScheduleWakeup` timer should fire,
/// covering API round-trip and first streamed event latency.
pub(crate) const WAKEUP_GRACE: Duration = Duration::from_secs(120);

fn path_touched_since(root: &Path, since: SystemTime, skip_worktree_meta: bool) -> bool {
    fn walk(
        path: &Path,
        since: SystemTime,
        depth: u32,
        left: &mut u32,
        skip_worktree_meta: bool,
    ) -> bool {
        if *left == 0 || depth > LIVENESS_MAX_DEPTH {
            return false;
        }
        let Ok(rd) = std::fs::read_dir(path) else {
            return false;
        };
        for ent in rd.flatten() {
            if *left == 0 {
                return false;
            }
            if skip_worktree_meta && depth == 0 {
                let name = ent.file_name();
                if name == ".git" || name == ".atr" {
                    continue;
                }
            }
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            *left = left.saturating_sub(1);
            if ft.is_file() {
                if let Ok(meta) = ent.metadata() {
                    if meta.modified().is_ok_and(|m| m >= since) {
                        return true;
                    }
                }
            } else if ft.is_dir() && walk(&ent.path(), since, depth + 1, left, skip_worktree_meta) {
                return true;
            }
        }
        false
    }
    let Ok(meta) = std::fs::metadata(root) else {
        return false;
    };
    if meta.is_file() {
        return meta.modified().is_ok_and(|m| m >= since);
    }
    if !meta.is_dir() {
        return false;
    }
    let mut left = LIVENESS_MAX_ENTRIES;
    walk(root, since, 0, &mut left, skip_worktree_meta)
}

/// True when a file in the worktree (not `.git/` or `.atr/`) is newer than `since`.
pub(crate) fn worktree_touched_since(worktree: &Path, since: SystemTime) -> bool {
    path_touched_since(worktree, since, true)
}

/// True when a file under any configured extra liveness path is newer than `since`.
pub(crate) fn paths_touched_since(paths: &[PathBuf], since: SystemTime) -> bool {
    paths.iter().any(|p| path_touched_since(p, since, false))
}

/// Active Claude Code `ScheduleWakeup` wait window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingWakeup {
    pub tool_use_id: Option<String>,
    pub deadline: Instant,
}

impl PendingWakeup {
    pub(crate) fn is_live(&self, now: Instant) -> bool {
        now < self.deadline
    }
}

fn capped_wakeup_deadline(
    now: Instant,
    delay: Duration,
    grace: Duration,
    started: Instant,
    run_cap: Duration,
) -> Instant {
    let cap_at = started.checked_add(run_cap);
    let wake = now.checked_add(delay).and_then(|t| t.checked_add(grace));
    match (wake, cap_at) {
        (Some(w), Some(c)) => w.min(c),
        (None, Some(c)) => c,
        (Some(w), None) => w,
        (None, None) => now,
    }
}

fn parse_wakeup_delay(input: &serde_json::Value) -> Option<Duration> {
    if input.get("stop").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let raw = input
        .get("delaySeconds")
        .or_else(|| input.get("delay_seconds"))
        .or_else(|| input.get("delay"))?;
    if let Some(secs) = raw.as_u64() {
        return (secs > 0).then(|| Duration::from_secs(secs));
    }
    if let Some(secs) = raw.as_f64() {
        if secs.is_finite() && secs > 0.0 {
            return Duration::try_from_secs_f64(secs).ok();
        }
        return None;
    }
    if let Some(s) = raw.as_str() {
        let s = s.trim();
        if let Ok(secs) = s.parse::<u64>() {
            return (secs > 0).then(|| Duration::from_secs(secs));
        }
        if let Ok(d) = crate::duration::parse_duration(s) {
            return (!d.is_zero()).then_some(d);
        }
    }
    None
}

fn apply_tool_use(
    pending: &mut Option<PendingWakeup>,
    item: &serde_json::Value,
    now: Instant,
    started: Instant,
    run_cap: Duration,
    grace: Duration,
) {
    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
    if name == "ScheduleWakeup" {
        if let Some(delay) = item.get("input").and_then(parse_wakeup_delay) {
            let tool_use_id = item
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let deadline = capped_wakeup_deadline(now, delay, grace, started, run_cap);
            *pending = Some(PendingWakeup {
                tool_use_id,
                deadline,
            });
        } else {
            *pending = None;
        }
    } else {
        *pending = None;
    }
}

fn tool_result_failed_pending(pending: &PendingWakeup, item: &serde_json::Value) -> bool {
    if item.get("is_error").and_then(|v| v.as_bool()) != Some(true) {
        return false;
    }
    match pending.tool_use_id.as_deref() {
        Some(id) => item.get("tool_use_id").and_then(|v| v.as_str()) == Some(id),
        None => true,
    }
}

/// Update pending Claude Code `ScheduleWakeup` state from a parsed stream-json event.
pub(crate) fn update_pending_wakeup(
    kind: &str,
    pending: &mut Option<PendingWakeup>,
    value: &serde_json::Value,
    now: Instant,
    started: Instant,
    run_cap: Duration,
    grace: Duration,
) {
    if kind != "claude" {
        return;
    }
    let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ty {
        "assistant" => {
            if let Some(arr) = value.pointer("/message/content").and_then(|v| v.as_array()) {
                for item in arr {
                    if item.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                        apply_tool_use(pending, item, now, started, run_cap, grace);
                    }
                }
            }
        }
        "tool_use" => {
            apply_tool_use(pending, value, now, started, run_cap, grace);
        }
        "user" => {
            let Some(arr) = value.pointer("/message/content").and_then(|v| v.as_array()) else {
                *pending = None;
                return;
            };
            let results: Vec<&serde_json::Value> = arr
                .iter()
                .filter(|item| item.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
                .collect();
            if results.is_empty() {
                *pending = None;
            } else if let Some(p) = pending.as_ref() {
                if results.iter().any(|r| tool_result_failed_pending(p, r)) {
                    *pending = None;
                }
            }
        }
        "tool_result" => {
            if let Some(p) = pending.as_ref() {
                if tool_result_failed_pending(p, value) {
                    *pending = None;
                }
            }
        }
        "result" if value.get("is_error").and_then(|v| v.as_bool()) == Some(true) => {
            *pending = None;
        }
        _ => {}
    }
}

/// After first CLI output, silence is not a stall while the process tree,
/// worktree, configured `liveness_paths`, or a pending Claude `ScheduleWakeup`
/// is still active.
pub(crate) fn silence_is_live(
    saw_output: bool,
    descendant_activity: bool,
    file_activity: bool,
    wakeup_live: bool,
) -> bool {
    saw_output && (descendant_activity || file_activity || wakeup_live)
}

fn apply_kill(root: u32, tree: &[u32], sig: i32) {
    for &pid in tree.iter().rev() {
        unsafe {
            libc::kill(-(pid as i32), sig);
            libc::kill(pid as i32, sig);
        }
    }
    kill_group(root, sig);
    unsafe {
        libc::kill(root as i32, sig);
    }
}

/// Force-cancel: TERM then KILL the snapshotted tree so orphans cannot reparent.
/// For a CLI of a run in flight ([`note_cli_root`]) what is left of its
/// session goes too ([`cli_tree_pids`]); any other pid loses its tree and
/// process group only.
pub fn terminate_tree_now(root: u32) {
    if root == 0 {
        return;
    }
    let tree = cli_tree_pids(root);
    apply_kill(root, &tree, libc::SIGTERM);
    apply_kill(root, &tree, libc::SIGKILL);
}

/// Prompt/system files for a run. Dir workspaces keep these in the state
/// directory so atr does not create `.atr/` inside the user's folder.
pub fn runtime_files_dir(
    state_db: &Path,
    key: &str,
    worktree: &Path,
    dir_workspace: bool,
) -> std::path::PathBuf {
    if dir_workspace {
        let root = state_db.parent().unwrap_or_else(|| Path::new("."));
        root.join("prompts").join(key)
    } else {
        worktree.join(".atr")
    }
}

/// Where an OpenCode run's stable prefix is attached from (#628). OpenCode
/// turns a `--file` attach into message text that includes the absolute path,
/// so the path must not name the pool slot or the task. One folder per
/// provider under the state directory, one file per prefix content
/// (`<sha256>.md`): every slot and task with the same prefix attaches
/// the same path and bytes, and two repos with different prefixes never write
/// the same file.
pub fn shared_prefix_path(state_db: &Path, provider: &str, prefix: &str) -> std::path::PathBuf {
    let root = state_db.parent().unwrap_or_else(|| Path::new("."));
    let name: String = provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let hash = crate::util::sha256_hex(prefix.as_bytes());
    root.join("prefix").join(name).join(format!("{hash}.md"))
}

/// Files in a provider's prefix folder untouched this long are removed.
const SHARED_PREFIX_KEEP: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// Write `prefix` to [`shared_prefix_path`] and drop old prefix files of the
/// same provider. Returns the path to attach.
///
/// Concurrent runs in one `atr serve` (several OpenCode tasks at once) are
/// serialized by one process-wide lock around the write and the sweep, and
/// each write uses its own temp file (pid + counter) that is renamed into
/// place, so a run never reads a torn file and a sweep never unlinks a file
/// another run has just refreshed.
pub fn write_shared_prefix(
    state_db: &Path,
    provider: &str,
    prefix: &str,
) -> std::io::Result<std::path::PathBuf> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = shared_prefix_path(state_db, provider, prefix);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if let Err(e) = std::fs::write(&tmp, prefix).and_then(|_| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p == path || p.extension().is_none_or(|x| x != "md" && x != "tmp") {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > SHARED_PREFIX_KEEP);
            if old {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    Ok(path)
}

/// The stable-prefix file a run attaches (CLI system-prompt slot). OpenCode
/// gets [`write_shared_prefix`] (#628); every other kind gets
/// `<files_dir>/system.md`. Writes the file and returns its path.
pub fn write_attach_prefix(
    state_db: &Path,
    provider: &Provider,
    files_dir: &Path,
    prefix: &str,
) -> std::io::Result<std::path::PathBuf> {
    if provider.kind == "opencode" {
        return write_shared_prefix(state_db, &provider.name, prefix);
    }
    let p = files_dir.join("system.md");
    std::fs::create_dir_all(files_dir)?;
    std::fs::write(&p, prefix)?;
    Ok(p)
}

/// The agent child process: argv, cwd, piped stdio, and the spec's env.
///
/// `current_dir` alone does not update `$PWD`, and OpenCode 2.x takes its
/// project directory from `$PWD`; without the explicit `PWD` it runs (and
/// edits files) in whatever folder atr itself was started from, which can be
/// the main checkout or its parent.
pub(crate) fn agent_command(spec: &crate::providers::CommandSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .env("PWD", &spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    cmd
}

/// The span a [`run_cli`] turn logs in, so its lines name the provider of
/// that turn (#557). With no task run span open (a lessons reflect turn) it
/// has `task` and `provider`. Inside a run (built-in review) the run span
/// already has `task`, but this turn can be another provider than the run's
/// (the review driver), so it names its own `provider`, last on the line.
/// The run's own CLI turn calls [`run_cli_with_options`] and logs in the run
/// span only. ERROR level, like the run span, so a level filter keeps it on.
pub(crate) fn cli_span(task_key: &str, provider: &Provider) -> tracing::Span {
    if tracing::Span::current().is_none() {
        tracing::error_span!("cli", task = %task_key, provider = %provider.name)
    } else {
        tracing::error_span!("cli", provider = %provider.name)
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_cli(
    db: &Db,
    cfg: &Config,
    provider: &Provider,
    worktree: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
    run_id: i64,
    turn_id: i64,
    task_key: &str,
    inflight_pid: Arc<Mutex<Option<u32>>>,
    path_prepend: Option<&Path>,
    fork_from: Option<&str>,
    system_prompt: Option<&Path>,
    dir_workspace: bool,
    files_dir: &Path,
    liveness_paths: &[PathBuf],
) -> Result<RunResult> {
    run_cli_with_options(
        db,
        cfg,
        provider,
        worktree,
        prompt,
        session,
        new_session,
        run_id,
        turn_id,
        task_key,
        inflight_pid,
        path_prepend,
        fork_from,
        system_prompt,
        dir_workspace,
        files_dir,
        liveness_paths,
        WAKEUP_GRACE,
        crate::proof_evidence::DEFAULT_STOP_GRACE,
        crate::proof_evidence::DEFAULT_POLL_INTERVAL,
        None,
        None,
    )
    .instrument(cli_span(task_key, provider))
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_cli_with_wakeup_grace(
    db: &Db,
    cfg: &Config,
    provider: &Provider,
    worktree: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
    run_id: i64,
    turn_id: i64,
    task_key: &str,
    inflight_pid: Arc<Mutex<Option<u32>>>,
    path_prepend: Option<&Path>,
    fork_from: Option<&str>,
    system_prompt: Option<&Path>,
    dir_workspace: bool,
    files_dir: &Path,
    liveness_paths: &[PathBuf],
    wakeup_grace: Duration,
) -> Result<RunResult> {
    run_cli_with_options(
        db,
        cfg,
        provider,
        worktree,
        prompt,
        session,
        new_session,
        run_id,
        turn_id,
        task_key,
        inflight_pid,
        path_prepend,
        fork_from,
        system_prompt,
        dir_workspace,
        files_dir,
        liveness_paths,
        wakeup_grace,
        crate::proof_evidence::DEFAULT_STOP_GRACE,
        crate::proof_evidence::DEFAULT_POLL_INTERVAL,
        None,
        None,
    )
    .instrument(cli_span(task_key, provider))
    .await
}

/// Claude only (#331): `PermissionRequest` / `Notification` hooks that post to
/// this atr's loopback `/hooks`, so a blocked run shows `waiting_for_input`.
/// The settings carry no secret: the script reads the token file named in the
/// run's environment. Off when the CLI is not claude, the user already passes
/// `--settings`, or there is no token to authenticate with.
fn wire_claude_hooks(
    cfg: &Config,
    provider: &Provider,
    spec: &mut crate::providers::CommandSpec,
    task_key: &str,
) {
    if provider.kind != "claude"
        || cfg.dry_run
        || spec.args.iter().any(|a| a == "--settings")
        || !(crate::mcp::read_token(&cfg.mcp).is_some() || cfg.mcp.token_file.exists())
    {
        return;
    }
    let script = match crate::plugin::ensure_plugin(&cfg.state_db, &cfg.plugin.test_command) {
        Ok(dir) => dir.join("hooks").join("claude-hook.sh"),
        Err(e) => {
            tracing::warn!("claude hooks not wired: {e:#}");
            return;
        }
    };
    spec.args.push("--settings".into());
    spec.args.push(crate::live_state::claude_settings(&script));
    spec.env.push((
        "ATR_HOOK_URL".into(),
        crate::live_state::loopback_hook_url(&cfg.listen),
    ));
    spec.env.push(("ATR_TASK_KEY".into(), task_key.into()));
    spec.env.extend(crate::mcp::hook_env(&cfg.mcp));
}

/// A fresh Grok session with `plugin = true` runs through `grok agent stdio`
/// (`crate::grok_stdio`), not the headless CLI. `grok agent` has no
/// `--rules`, so such a turn has no system-prompt slot: the caller sends the
/// whole rendered prompt instead (#625).
pub(crate) fn uses_grok_stdio(
    cfg: &Config,
    provider: &Provider,
    new_session: bool,
    fork_from: Option<&str>,
) -> bool {
    provider.kind == "grok" && provider.plugin && new_session && fork_from.is_none() && !cfg.dry_run
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_cli_with_options(
    db: &Db,
    cfg: &Config,
    provider: &Provider,
    worktree: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
    run_id: i64,
    turn_id: i64,
    task_key: &str,
    inflight_pid: Arc<Mutex<Option<u32>>>,
    path_prepend: Option<&Path>,
    fork_from: Option<&str>,
    system_prompt: Option<&Path>,
    dir_workspace: bool,
    files_dir: &Path,
    liveness_paths: &[PathBuf],
    wakeup_grace: Duration,
    proof_stop_grace: Duration,
    proof_poll_interval: Duration,
    swarm: Option<Arc<crate::swarm::SwarmTracker>>,
    guard: Option<crate::kill_switch::RunGuard>,
) -> Result<RunResult> {
    if uses_grok_stdio(cfg, provider, new_session, fork_from) {
        // Drop reaps setsid leftovers and releases the runner lock, including
        // when this grok stdio run is cancelled or times out.
        let _track = crate::runnerlock::RunTrack::start(cfg, task_key, inflight_pid.clone());
        let dir = crate::plugin::ensure_plugin(&cfg.state_db, &cfg.plugin.test_command)?;
        let hook = format!("http://{}/hooks", cfg.listen.trim());
        tracing::info!(
            slot = task_slot(db, cfg, task_key),
            program = %provider.cli.display(),
            worktree = %worktree.display(),
            "starting CLI (grok stdio session)"
        );
        // The stdio session ends its own CLI only. What that CLI started
        // (a dev server in the worktree) is noted while it runs and stopped
        // here on every ending, the run cap and an error included (#659).
        let watch = TreeWatch::start(inflight_pid.clone());
        let res = crate::grok_stdio::run(
            db,
            provider,
            worktree,
            &dir,
            prompt,
            session,
            run_id,
            task_key,
            &hook,
            &crate::mcp::hook_env(&cfg.mcp),
            &cfg.plugin.test_command,
            inflight_pid,
            provider.run_timeout,
            swarm.as_deref(),
        )
        .await;
        watch.finish(cfg.kill_grace).await;
        return res;
    }

    std::fs::create_dir_all(files_dir)?;
    let prompt_path = files_dir.join("prompt.md");
    std::fs::write(&prompt_path, prompt)?;

    let mut spec = crate::providers::build_command_opts(
        provider,
        worktree,
        &prompt_path,
        prompt,
        session,
        new_session,
        fork_from,
        system_prompt,
    )?;
    if dir_workspace {
        crate::providers::apply_dir_confinement(provider, &mut spec, worktree);
    }
    wire_claude_hooks(cfg, provider, &mut spec, task_key);
    let mut proof_env: Vec<(&'static str, String)> = Vec::new();
    let mut proof_watch = None;
    let mut slot = None;
    if let Ok(Some(task)) = db.get_task(task_key) {
        slot = Some(crate::slots::classify(cfg, &task).as_str());
        if crate::deny::applies(cfg, &task) {
            crate::deny::apply_to_spec(
                &provider.kind,
                &mut spec,
                &crate::deny::effective_rules(&cfg.telegram.deny),
            );
        }
        let credit = crate::proof_credit::used(db, task_key);
        proof_env = crate::proof_scope::env_vars(cfg, &task, credit.as_ref().and_then(|u| u.loops));
        let credit_file = files_dir.join(crate::proof_credit::FILE_NAME);
        let carry_over = task
            .repo
            .as_deref()
            .and_then(|r| cfg.proof_repo_for(r))
            .is_some_and(|r| r.carry_over);
        if carry_over && crate::proof_scope::is_scoped(&task) && credit_file.is_file() {
            proof_env.push((crate::proof_credit::ENV, credit_file.display().to_string()));
        }
        if !cfg.dry_run && crate::slots::is_proof_lane(cfg, &task) {
            proof_watch = Some(crate::proof_evidence::ProofEvidenceWatch::new(
                &task,
                worktree,
                liveness_paths,
                prompt,
            ));
        }
    }
    // Every line of a run names its task (#251): two runs that start in the
    // same second cannot be told apart by time.
    tracing::info!(
        slot,
        program = %spec.program.display(),
        args = ?display_args(&spec),
        worktree = %worktree.display(),
        "starting CLI"
    );

    if cfg.dry_run {
        return Ok(RunResult {
            outcome: "success".into(),
            exit_code: Some(0),
            session_id: session.map(|s| s.to_string()),
            usage: UsageNumbers::default(),
            usage_raw: vec![],
            snippet: "dry-run".into(),
            classified: None,
            stderr: String::new(),
        });
    }

    let mut cmd = agent_command(&spec);
    cmd.env("ATR_PROVIDER", &provider.name);
    // Host tooling (runner-lock scripts) writes this as the lock owner (#181).
    cmd.env("ATR_TASK_KEY", task_key);
    for (name, value) in &proof_env {
        cmd.env(name, value);
    }
    if let Some(extra) = path_prepend {
        apply_shadow_env(&mut cmd, cfg, worktree, extra)?;
    }
    // Busy host: cap cargo build/test parallelism for this agent's builds.
    {
        let heavy = crate::slots::live_heavy(cfg, db);
        let busy = crate::compute::build_env(&cfg.host, &crate::host::sample(), heavy, &spec.env);
        if !busy.is_empty() {
            tracing::info!(env = ?busy, "host busy: capping build parallelism");
        }
        for (k, v) in busy {
            cmd.env(k, v);
        }
    }
    let nice = cfg.host.nice;
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            crate::compute::nice_in_child(nice);
            Ok(())
        });
    }

    struct InflightPidClear(Arc<Mutex<Option<u32>>>);
    impl Drop for InflightPidClear {
        fn drop(&mut self) {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    // Lives until this function returns, so heartbeat kill, run wall-clock,
    // startup timeout, cancel, and a normal exit all reap. `seen_descendants`
    // alone misses a setsid process that was reparented to pid 1 after the
    // lock directory was removed.
    let _track = crate::runnerlock::RunTrack::start(cfg, task_key, inflight_pid.clone());

    let mut child = crate::util::retry_exec_busy(|| cmd.spawn()).with_context(|| {
        SpawnFailed(format!(
            "spawn {} ({})",
            spec.program.display(),
            provider.name
        ))
    })?;
    let pid = child.id().unwrap_or(0);
    // On record until this function returns: the session of this CLI is
    // followed only while the pid is still its own (#659).
    let _cli_root = CliRoot::note(pid);
    // The run's wall-clock starts at spawn, so the cap covers everything
    // after it, the prompt write included.
    let started = Instant::now();
    let mut seen_descendants: HashMap<u32, String> = HashMap::new();
    let mut last_activity: Option<HashMap<u32, ProcActivity>> = None;
    let mut window_start = SystemTime::now();
    let _pid_guard = if pid > 0 {
        db.set_run_pid(run_id, pid)?;
        *inflight_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(pid);
        let guard = InflightPidClear(inflight_pid.clone());
        let mut init_seen = HashMap::new();
        let act = crate::util::spawn_blocking_in_span(move || {
            note_descendants(pid, &mut init_seen);
            let act = sample_tree_activity(pid).ok();
            (init_seen, act)
        })
        .await
        .unwrap_or_default();
        seen_descendants = act.0;
        last_activity = act.1;
        Some(guard)
    } else {
        None
    };

    // Readers first, then the prompt. Writing the prompt before anything
    // drains stdout and stderr deadlocks against a CLI that prints more than
    // a pipe buffer before it reads its stdin: each side blocks on a full
    // pipe, and no timeout below would ever run.
    let stdout = child.stdout.take().context("cli stdout")?;
    let stderr = child.stderr.take().context("cli stderr")?;
    let err_buf = Arc::new(Mutex::new(String::new()));
    let err_clone = err_buf.clone();
    let stderr_handle = tokio::spawn(
        async move {
            let mut lines = BoundedLines::new(BufReader::new(stderr));
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut buf) = err_clone.lock() {
                    push_capped_tail(&mut buf, &line, MAX_STDERR_BYTES);
                }
            }
        }
        .in_current_span(),
    );

    let _stdin_writer = spawn_stdin_writer(spec.stdin_text, child.stdin.take(), run_id);

    let mut lines = BoundedLines::new(BufReader::new(stdout));
    let mut usage = UsageNumbers::default();
    let mut usage_raw = Vec::new();
    let mut session_id_found = session.map(|s| s.to_string());
    let mut snippet = String::new();
    let mut classified = None;
    let mut saw_error_event = false;
    let mut stdout_blob = String::new();

    let heartbeat = if provider.health.heartbeat_timeout > Duration::ZERO {
        provider.health.heartbeat_timeout
    } else {
        provider.heartbeat_timeout
    };
    let startup = if provider.health.startup_timeout > Duration::ZERO {
        provider.health.startup_timeout
    } else {
        heartbeat
    };
    let run_cap = provider.run_timeout;
    let mut saw_output = false;
    let mut next_beat = Instant::now() + startup;
    let mut desc_tick = tokio::time::interval(DESCENDANT_SCAN);
    desc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut desc_scan: Option<tokio::task::JoinHandle<Vec<(u32, String)>>> = None;
    let mut proof_tick =
        tokio::time::interval_at(Instant::now() + proof_poll_interval, proof_poll_interval);
    proof_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut proof_scan: Option<
        tokio::task::JoinHandle<Option<crate::proof_evidence::HardFlowFailure>>,
    > = None;
    let mut proof_stop_detected: Option<(Instant, crate::proof_evidence::HardFlowFailure)> = None;
    let mut pending_wakeup: Option<PendingWakeup> = None;
    let mut budget = BudgetWatch::new(guard, cfg.kill_grace);

    loop {
        if desc_scan.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(h) = desc_scan.take() {
                if let Ok(found) = h.await {
                    for (p, tok) in found {
                        seen_descendants.entry(p).or_insert(tok);
                    }
                }
            }
        }
        if let Some((detected_at, _)) = &proof_stop_detected {
            if detected_at.elapsed() >= proof_stop_grace {
                let (_, hit) = proof_stop_detected.take().expect("checked");
                tracing::warn!(
                    run_id,
                    flow = %hit.flow,
                    path = %hit.path.display(),
                    line = %hit.line,
                    "proof lane hard flow failure; stopping run early"
                );
                if let Some(h) = proof_scan.take() {
                    h.abort();
                }
                if let Some(h) = desc_scan.take() {
                    if let Ok(found) = h.await {
                        for (p, tok) in found {
                            seen_descendants.entry(p).or_insert(tok);
                        }
                    }
                }
                let mut desc = std::mem::take(&mut seen_descendants);
                seen_descendants = crate::util::spawn_blocking_in_span(move || {
                    note_descendants(pid, &mut desc);
                    desc
                })
                .await
                .unwrap_or_default();
                terminate(pid, cfg.kill_grace).await;
                let _ = child.wait().await;
                reap_leftovers_async(&seen_descendants, cfg.kill_grace).await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stderr_handle).await;
                let stderr_text = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
                db.insert_event(
                    run_id,
                    crate::config::PROOF_HARD_FAIL_OUTCOME,
                    &hit.event_json().to_string(),
                )
                .or_log("db.insert_event");
                return Ok(finish(
                    crate::config::PROOF_HARD_FAIL_OUTCOME,
                    None,
                    session_id_found,
                    usage,
                    usage_raw,
                    hit.format_report(),
                    None,
                    stderr_text,
                ));
            }
        }
        if let Some(stop) = budget.due() {
            if let Some(h) = proof_scan.take() {
                h.abort();
            }
            if let Some(h) = desc_scan.take() {
                if let Ok(found) = h.await {
                    for (p, tok) in found {
                        seen_descendants.entry(p).or_insert(tok);
                    }
                }
            }
            let mut desc = std::mem::take(&mut seen_descendants);
            seen_descendants = crate::util::spawn_blocking_in_span(move || {
                note_descendants(pid, &mut desc);
                desc
            })
            .await
            .unwrap_or_default();
            let kill = (pid, &mut child, &seen_descendants, stderr_handle);
            let (line, stderr_text) =
                budget_kill(db, run_id, cfg, provider, kill, &err_buf, stop).await;
            return Ok(finish(
                crate::kill_switch::BUDGET_OUTCOME,
                None,
                session_id_found,
                usage,
                usage_raw,
                line,
                None,
                stderr_text,
            ));
        }
        let now = Instant::now();
        let until_beat = next_beat.saturating_duration_since(now);
        let until_cap = run_cap.saturating_sub(started.elapsed());
        if until_cap.is_zero() {
            tracing::warn!(run_id, "run wall-clock cap exceeded");
            if let Some(h) = proof_scan.take() {
                h.abort();
            }
            if let Some(h) = desc_scan.take() {
                if let Ok(found) = h.await {
                    for (p, tok) in found {
                        seen_descendants.entry(p).or_insert(tok);
                    }
                }
            }
            let mut desc = std::mem::take(&mut seen_descendants);
            seen_descendants = crate::util::spawn_blocking_in_span(move || {
                note_descendants(pid, &mut desc);
                desc
            })
            .await
            .unwrap_or_default();
            terminate(pid, cfg.kill_grace).await;
            let _ = child.wait().await;
            reap_leftovers_async(&seen_descendants, cfg.kill_grace).await;
            let _ = tokio::time::timeout(Duration::from_millis(200), stderr_handle).await;
            let stderr_text = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
            return Ok(finish(
                crate::config::RUN_TIMEOUT_OUTCOME,
                None,
                session_id_found,
                usage,
                usage_raw,
                snippet,
                Some(ErrorClass::Other),
                stderr_text,
            ));
        }
        let mut wait = until_beat.min(until_cap);
        wait = budget.wait(wait);
        if let Some((detected_at, _)) = &proof_stop_detected {
            let until_proof_stop = proof_stop_grace.saturating_sub(detected_at.elapsed());
            wait = wait.min(until_proof_stop);
        }
        tokio::select! {
            _ = desc_tick.tick() => {
                if desc_scan.is_none() && pid > 0 {
                    desc_scan = Some(crate::util::spawn_blocking_in_span(move || {
                        cli_tree_pids(pid)
                            .into_iter()
                            .filter_map(|p| {
                                crate::owner::process_start_token(i64::from(p)).map(|tok| (p, tok))
                            })
                            .collect()
                    }));
                }
            }
            _ = proof_tick.tick(), if proof_watch.is_some() && proof_stop_detected.is_none() => {
                if proof_scan.is_none() {
                    if let Some(watch) = proof_watch.clone() {
                        proof_scan = Some(crate::util::spawn_blocking_in_span(move || watch.poll()));
                    }
                }
            }
            res = async { proof_scan.as_mut().expect("guarded").await }, if proof_scan.is_some() => {
                proof_scan = None;
                if let Ok(Some(hit)) = res {
                    if proof_stop_detected.is_none() {
                        tracing::warn!(
                            run_id,
                            flow = %hit.flow,
                            path = %hit.path.display(),
                            line = %hit.line,
                            grace_secs = proof_stop_grace.as_secs(),
                            "proof evidence recorded hard flow failure; starting stop grace"
                        );
                        proof_stop_detected = Some((Instant::now(), hit));
                    }
                }
            }
            line = lines.next_line() => {
                match line {
                    Ok(Some(line)) => {
                        let line_now = Instant::now();
                        if !saw_output {
                            // #540: how long the CLI took to say anything.
                            tracing::info!(
                                run_id,
                                ms = line_now.saturating_duration_since(started).as_millis() as u64,
                                "first output from the CLI"
                            );
                        }
                        saw_output = true;
                        next_beat = line_now + heartbeat;
                        window_start = SystemTime::now();
                        db.touch_run(run_id).or_log("db.touch_run");
                        if crate::live_state::stream_line_waits(&provider.kind, &line)
                            && crate::live_state::mark_waiting(db, task_key, run_id)
                        {
                            let cfg = cfg.clone();
                            let row = db.get_task(task_key).ok().flatten();
                            let key = task_key.to_string();
                            crate::util::spawn_blocking_in_span(move || {
                                crate::live_state::emit_waiting(&cfg, row.as_ref(), &key);
                            });
                        }
                        push_capped_tail(&mut stdout_blob, &line, MAX_STDOUT_BLOB_BYTES);
                        if let Some(w) = proof_watch.as_mut() {
                            w.observe_text(&line);
                        }
                        crate::reported::store_claude_line(
                            db,
                            provider,
                            &line,
                            &crate::clock::Clock::system(),
                        )
                        .or_log("reported.store_claude_line");
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                            if let Some(sw) = swarm.as_ref() {
                                sw.observe_json(task_key, &provider.kind, &v, worktree);
                            }
                            update_pending_wakeup(
                                &provider.kind,
                                &mut pending_wakeup,
                                &v,
                                line_now,
                                started,
                                run_cap,
                                wakeup_grace,
                            );
                            if crate::handoff::should_store_event(&v) {
                                db.insert_event(
                                    run_id,
                                    &crate::handoff::event_kind(&v),
                                    &line,
                                ).or_log("db.insert_event");
                            }
                            if let Some(id) = session_id(&v) {
                                session_id_found = Some(id.clone());
                                db.set_run_session(run_id, &id).or_log("db.set_run_session");
                                db.set_provider_session(
                                    task_key,
                                    Some(&provider.name),
                                    Some(&id),
                                ).or_log("db.set_provider_session");
                            }
                        }
                        if let Some(ev) = parse_line(&provider.kind, &line) {
                            let usage_event = matches!(ev, ParsedEvent::Usage { .. });
                            apply_event(
                                &provider.kind,
                                ev,
                                &mut usage,
                                &mut usage_raw,
                                &mut session_id_found,
                                &mut snippet,
                                &mut classified,
                                &mut saw_error_event,
                                db,
                                run_id,
                                task_key,
                                &provider.name,
                            )?;
                            if usage_event {
                                budget.observe(db, run_id, &provider.kind, &usage, &usage_raw);
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(run_id, "stdout read: {e}");
                        break;
                    }
                }
            }
            _ = sleep(wait) => {
                let check_now = Instant::now();
                if started.elapsed() >= run_cap
                    || proof_stop_detected
                        .as_ref()
                        .is_some_and(|(at, _)| at.elapsed() >= proof_stop_grace)
                    || check_now < next_beat
                {
                    continue;
                }
                let mut desc = std::mem::take(&mut seen_descendants);
                let wt = worktree.to_path_buf();
                let extra_paths = liveness_paths.to_vec();
                let ws = window_start;
                let (next_desc, now_act, worktree_files, extra_files) =
                    crate::util::spawn_blocking_in_span(move || {
                        note_descendants(pid, &mut desc);
                        let now_act = sample_tree_activity(pid).ok();
                        let worktree_files = worktree_touched_since(&wt, ws);
                        let extra_files = paths_touched_since(&extra_paths, ws);
                        (desc, now_act, worktree_files, extra_files)
                    })
                    .await
                    .unwrap_or_default();
                seen_descendants = next_desc;
                let grew = activity_since(&mut last_activity, now_act);
                // The select wakes on the earlier of heartbeat and run cap.
                // A cap that elapsed during the activity sample must stay
                // `run_timeout`, not a stall.
                if started.elapsed() >= run_cap {
                    continue;
                }
                let files = worktree_files || extra_files;
                let wakeup_deadline = pending_wakeup
                    .as_ref()
                    .filter(|w| w.is_live(check_now))
                    .map(|w| w.deadline);
                let wakeup_live = wakeup_deadline.is_some();
                if !wakeup_live {
                    pending_wakeup = None;
                }
                if silence_is_live(saw_output, grew, files, wakeup_live) {
                    tracing::debug!(
                        run_id,
                        descendant = grew,
                        worktree = worktree_files,
                        liveness_paths = extra_files,
                        schedule_wakeup = wakeup_live,
                        "heartbeat silence; liveness signal active"
                    );
                    db.touch_run(run_id).or_log("db.touch_run");
                    let sample_done = Instant::now();
                    let mut next = sample_done + heartbeat;
                    if !grew && !files {
                        if let Some(dl) = wakeup_deadline {
                            next = next.min(dl);
                        }
                    }
                    next_beat = next;
                    window_start = SystemTime::now();
                    continue;
                }
                let (outcome, class) = if !saw_output {
                    tracing::warn!(
                        run_id,
                        "startup timeout; no first output"
                    );
                    ("unavailable", ErrorClass::Unavailable)
                } else {
                    tracing::warn!(
                        run_id,
                        "heartbeat timeout; killing process group"
                    );
                    ("stalled", ErrorClass::Other)
                };
                terminate(pid, cfg.kill_grace).await;
                let _ = child.wait().await;
                if let Some(h) = proof_scan.take() {
                    h.abort();
                }
                if let Some(h) = desc_scan.take() {
                    if let Ok(found) = h.await {
                        for (p, tok) in found {
                            seen_descendants.entry(p).or_insert(tok);
                        }
                    }
                }
                reap_leftovers_async(&seen_descendants, cfg.kill_grace).await;
                let _ = tokio::time::timeout(Duration::from_millis(200), stderr_handle).await;
                let stderr_text = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Ok(finish(
                    outcome,
                    None,
                    session_id_found,
                    usage,
                    usage_raw,
                    snippet,
                    Some(class),
                    stderr_text,
                ));
            }
        }
    }

    if let Some(h) = proof_scan.take() {
        h.abort();
    }
    if let Some(h) = desc_scan.take() {
        if let Ok(found) = h.await {
            for (p, tok) in found {
                seen_descendants.entry(p).or_insert(tok);
            }
        }
    }
    let mut desc = std::mem::take(&mut seen_descendants);
    seen_descendants = crate::util::spawn_blocking_in_span(move || {
        note_descendants(pid, &mut desc);
        desc
    })
    .await
    .unwrap_or_default();
    // A stop armed before stdout closed still runs out on time (#665).
    let status = match budget.left() {
        Some(left) => tokio::time::timeout(left, child.wait()).await.ok(),
        None => Some(child.wait().await),
    };
    let status = match (status, budget.take()) {
        (Some(status), _) => status?,
        (None, stop) => {
            let stop = stop.context("budget stop")?;
            let kill = (pid, &mut child, &seen_descendants, stderr_handle);
            let (line, stderr_text) =
                budget_kill(db, run_id, cfg, provider, kill, &err_buf, stop).await;
            let out = crate::kill_switch::BUDGET_OUTCOME;
            return Ok(finish(
                out,
                None,
                session_id_found,
                usage,
                usage_raw,
                line,
                None,
                stderr_text,
            ));
        }
    };
    reap_leftovers_async(&seen_descendants, cfg.kill_grace).await;
    let mut stderr_handle = stderr_handle;
    if tokio::time::timeout(Duration::from_millis(200), &mut stderr_handle)
        .await
        .is_err()
        && !status.success()
    {
        // A failed CLI's stderr can be all atr has to go on (a quota line,
        // #361): give a slow reader a little longer. The pipe ends at once
        // unless a leftover child still holds it, so this rarely waits.
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut stderr_handle).await;
    }
    let code = status.code();
    let stderr_text = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if usage.input == 0 && usage.output == 0 && usage.cache_read == 0 {
        for ev in parse_blob(&provider.kind, &stdout_blob) {
            apply_event(
                &provider.kind,
                ev,
                &mut usage,
                &mut usage_raw,
                &mut session_id_found,
                &mut snippet,
                &mut classified,
                &mut saw_error_event,
                db,
                run_id,
                task_key,
                &provider.name,
            )?;
        }
    }
    if db.events_for_run(run_id).unwrap_or_default().is_empty() && !stdout_blob.trim().is_empty() {
        db.insert_event(run_id, "stdout", stdout_blob.trim())
            .or_log("db.insert_event");
    }
    crate::reported::store_claude_transcript(
        db,
        provider,
        &stdout_blob,
        &crate::clock::Clock::system(),
    )
    .or_log("reported.store_claude_transcript");
    // Limit/auth only from structured error events, and only when the CLI
    // failed or emitted an error/result event that says so.
    if !saw_error_event && status.success() {
        classified = None;
    }
    // A CLI that failed with only a quota line on stderr (agy, #361) hit a
    // limit: classify it so the provider cools until the stated reset and
    // the task fails over, instead of ending `failed`.
    if classified.is_none() && !status.success() {
        if let Some(line) = crate::providers::stderr_quota_line(&stderr_text) {
            classified = Some(ErrorClass::Limit);
            if snippet.trim().is_empty() {
                snippet = line.chars().take(400).collect();
            }
        }
    }
    // Every usage/result event counts. A recovered permission denial on an
    // earlier event must not return true from result_needs_attention, or a
    // later PASS is still stored as needs_attention.
    let blocked = usage_raw.iter().any(result_needs_attention);
    let outcome = if blocked {
        "needs_attention"
    } else if status.success() && !saw_error_event {
        "success"
    } else {
        match classified {
            Some(ErrorClass::Limit) => "limit",
            Some(ErrorClass::Auth) => "auth",
            Some(ErrorClass::Unavailable) => "unavailable",
            _ => "failed",
        }
    };

    if outcome != "success" {
        if db.run_outcome(run_id).ok().flatten().as_deref() == Some("restarted") {
            // `atr serve` is stopping and killed this CLI itself, after it
            // ended the run and queued the task again (#292). Not a failure.
            tracing::info!(
                exit = ?code,
                "CLI ended by the stop of atr serve"
            );
        } else {
            tracing::warn!(
                exit = ?code,
                outcome,
                stderr = %truncate(&stderr_text, 2000),
                last_output = %last_lines(&stdout_blob, 12),
                "CLI run failed"
            );
        }
    }

    if let Some(sid) = &session_id_found {
        db.set_run_session(run_id, sid).or_log("db.set_run_session");
        db.set_provider_session(task_key, Some(&provider.name), Some(sid))
            .or_log("db.set_provider_session");
        if provider.kind == "codex" && provider.model.trim().is_empty() {
            // `codex exec --json` never names the model; its rollout does.
            let home = codex_home();
            let sid_owned = sid.clone();
            if let Ok(Some(model)) = crate::util::spawn_blocking_in_span(move || {
                codex_model_from_rollout(&home?, &sid_owned)
            })
            .await
            {
                db.set_run_model(run_id, &model).or_log("db.set_run_model");
            }
        }
        if provider.kind == "grok" {
            if let Some(u) = read_grok_usage(&provider.cli, sid).await {
                usage = u.clone();
                usage_raw.push(serde_json::json!({
                    "source": "grok usage",
                    "sessionId": sid,
                    "usage": {
                        "inputTokens": u.input + u.cache_read,
                        "cachedReadTokens": u.cache_read,
                        "cacheCreationTokens": u.cache_write,
                        "outputTokens": u.output,
                        "cost_usd": u.cost_usd,
                    }
                }));
            }
        }
    }
    let _ = turn_id;
    // #665: the turns of usage found only at the end (a plain JSON result,
    // `grok usage`).
    budget.note_turns(db, run_id, &provider.kind, &usage_raw);

    Ok(finish(
        outcome,
        code,
        session_id_found,
        usage,
        usage_raw,
        snippet,
        classified,
        stderr_text,
    ))
}

/// The kill-switch watch of one run (#665): the turns it has taken, and the
/// stop that streamed usage set off. A CLI that crossed a limit gets
/// `grace` (at most 2 s) to end by itself before its process group is
/// stopped; a limit its own final result crosses never stops it.
struct BudgetWatch {
    guard: Option<crate::kill_switch::RunGuard>,
    turns: u64,
    stop: Option<(Instant, crate::kill_switch::Stop)>,
    grace: Duration,
}

impl BudgetWatch {
    fn new(guard: Option<crate::kill_switch::RunGuard>, kill_grace: Duration) -> Self {
        Self {
            guard,
            turns: 0,
            stop: None,
            grace: kill_grace.min(Duration::from_secs(2)),
        }
    }

    /// Store the run's turns when they grew.
    fn note_turns(&mut self, db: &Db, run_id: i64, kind: &str, raw: &[serde_json::Value]) {
        let turns = crate::kill_switch::run_turns(kind, raw);
        if turns > self.turns {
            self.turns = turns;
            db.set_run_turns(run_id, turns).or_log("db.set_run_turns");
        }
    }

    /// After a streamed usage event.
    fn observe(
        &mut self,
        db: &Db,
        run_id: i64,
        kind: &str,
        usage: &UsageNumbers,
        raw: &[serde_json::Value],
    ) {
        self.note_turns(db, run_id, kind, raw);
        let terminal = raw
            .last()
            .is_some_and(|r| crate::kill_switch::is_terminal_event(kind, r));
        if terminal || self.stop.is_some() {
            return;
        }
        if let Some(g) = &self.guard {
            let live = crate::kill_switch::run_usage(kind, usage, raw);
            self.stop = g.check(&live, self.turns).map(|s| (Instant::now(), s));
        }
    }

    /// The stop to carry out now: its grace is over.
    fn due(&mut self) -> Option<crate::kill_switch::Stop> {
        let grace = self.grace;
        self.stop
            .take_if(|(at, _)| at.elapsed() >= grace)
            .map(|(_, s)| s)
    }

    /// The grace an armed stop has left, `None` when none is armed.
    fn left(&self) -> Option<Duration> {
        self.stop
            .as_ref()
            .map(|(at, _)| self.grace.saturating_sub(at.elapsed()))
    }

    /// The armed stop, grace or not.
    fn take(&mut self) -> Option<crate::kill_switch::Stop> {
        self.stop.take().map(|(_, s)| s)
    }

    /// `wait`, or less when a stop's grace ends sooner.
    fn wait(&self, wait: Duration) -> Duration {
        match &self.stop {
            Some((at, _)) => wait.min(self.grace.saturating_sub(at.elapsed())),
            None => wait,
        }
    }
}

/// The CLI, its process id, the descendants seen and the stderr reader.
type KillTarget<'a> = (
    u32,
    &'a mut tokio::process::Child,
    &'a HashMap<u32, String>,
    tokio::task::JoinHandle<()>,
);

/// Carry out a kill-switch stop (#665): end the process group like the run
/// cap (`SIGTERM`, `kill_grace`, `SIGKILL`), stop what it left behind and
/// store the `budget_exceeded` event. Returns the reason and the stderr.
async fn budget_kill(
    db: &Db,
    run_id: i64,
    cfg: &Config,
    provider: &Provider,
    (pid, child, seen, stderr_handle): KillTarget<'_>,
    err_buf: &Arc<Mutex<String>>,
    stop: crate::kill_switch::Stop,
) -> (String, String) {
    let line = stop.describe(&provider.name);
    tracing::warn!(run_id, "{line}; killing process group");
    terminate(pid, cfg.kill_grace).await;
    let _ = child.wait().await;
    reap_leftovers_async(seen, cfg.kill_grace).await;
    let _ = tokio::time::timeout(Duration::from_millis(200), stderr_handle).await;
    let stderr_text = err_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    db.insert_event(
        run_id,
        crate::kill_switch::BUDGET_OUTCOME,
        &serde_json::json!({"type": crate::kill_switch::BUDGET_OUTCOME, "reason": line})
            .to_string(),
    )
    .or_log("db.insert_event");
    (line, stderr_text)
}

/// Shadow mode: put the `gh` shim first on PATH, drop GitHub tokens from the
/// agent's env and point the shim at the real `gh`.
fn apply_shadow_env(cmd: &mut Command, cfg: &Config, worktree: &Path, extra: &Path) -> Result<()> {
    let mut path = extra.display().to_string();
    if let Ok(old) = std::env::var("PATH") {
        path.push(':');
        path.push_str(&old);
    }
    cmd.env("PATH", path);
    cmd.env("ATR_SHADOW", "1");
    cmd.env(
        "ATR_SHADOW_GH_LOG",
        worktree.join(".atr").join("gh.log").display().to_string(),
    );
    cmd.env_remove("GH_TOKEN");
    cmd.env_remove("GITHUB_TOKEN");
    if !cfg.shadow.gh_token_env.is_empty() {
        cmd.env_remove(&cfg.shadow.gh_token_env);
    }
    if !cfg.github.cli.is_empty() {
        match crate::shadow::resolve_github_cli(&cfg.github.cli) {
            Ok(real) => {
                cmd.env("ATR_SHADOW_GH_REAL", real.display().to_string());
            }
            Err(e) => {
                tracing::error!("shadow gh resolve: {e:#}");
                anyhow::bail!("{e:#}");
            }
        }
    }
    Ok(())
}

/// Aborts the task it holds when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The prompt goes in from its own task, so the read loop in
/// `run_cli_with_options` keeps draining output and keeps its timeouts while the CLI is slow to read. Dropping
/// the handle closes stdin (EOF for the CLI). A write error is a CLI that
/// exited or closed stdin early (broken pipe): its exit status and stderr
/// say why, so the error is only logged. The guard aborts a writer still
/// blocked when this function returns, e.g. after a timeout kill where a
/// leftover process keeps the pipe open.
fn spawn_stdin_writer(
    text: Option<String>,
    stdin: Option<tokio::process::ChildStdin>,
    run_id: i64,
) -> Option<AbortOnDrop> {
    match (text, stdin) {
        (Some(text), Some(mut stdin)) => Some(AbortOnDrop(tokio::spawn(
            async move {
                let res = async {
                    stdin.write_all(text.as_bytes()).await?;
                    stdin.shutdown().await
                }
                .await;
                if let Err(e) = res {
                    tracing::debug!(run_id, "stdin write: {e}");
                }
            }
            .in_current_span(),
        ))),
        _ => None,
    }
}

fn codex_home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("CODEX_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"))
}

/// Model from the first `turn_context` in Codex's rollout file for `sid`
/// (`<home>/sessions/YYYY/MM/DD/rollout-<ts>-<sid>.jsonl`). Newest dirs first.
pub fn codex_model_from_rollout(home: &Path, sid: &str) -> Option<String> {
    if sid.is_empty() || sid.contains('/') {
        return None;
    }
    let suffix = format!("-{sid}.jsonl");
    let file = find_newest(&home.join("sessions"), &suffix, 4)?;
    let text = std::fs::read_to_string(file).ok()?;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let model = match v.get("type").and_then(|t| t.as_str()) {
            Some("turn_context") => v.pointer("/payload/model"),
            Some("event_msg") => v.pointer("/payload/thread_settings/model"),
            _ => None,
        };
        if let Some(m) = model.and_then(|m| m.as_str()).filter(|m| !m.is_empty()) {
            return Some(m.to_string());
        }
    }
    None
}

fn find_newest(dir: &Path, suffix: &str, depth: u32) -> Option<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    entries.reverse();
    for p in entries {
        if p.is_dir() {
            if depth > 0 {
                if let Some(f) = find_newest(&p, suffix, depth - 1) {
                    return Some(f);
                }
            }
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(suffix))
        {
            return Some(p);
        }
    }
    None
}

/// Longest the usage lookup after a grok run may take (#692).
const GROK_USAGE_TIMEOUT: Duration = Duration::from_secs(30);

async fn read_grok_usage(cli: &Path, sid: &str) -> Option<UsageNumbers> {
    let mut cmd = tokio::process::Command::new(cli);
    cmd.args(["usage", sid]);
    let out = crate::util::output_retry_busy_timeout(&mut cmd, GROK_USAGE_TIMEOUT)
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    crate::providers::parse_grok_usage_cli(&v)
}

#[allow(clippy::too_many_arguments)]
fn apply_event(
    kind: &str,
    ev: ParsedEvent,
    usage: &mut UsageNumbers,
    usage_raw: &mut Vec<serde_json::Value>,
    session_id_found: &mut Option<String>,
    snippet: &mut String,
    classified: &mut Option<ErrorClass>,
    saw_error_event: &mut bool,
    db: &Db,
    run_id: i64,
    task_key: &str,
    provider: &str,
) -> Result<()> {
    match ev {
        ParsedEvent::Heartbeat => {}
        ParsedEvent::Session(id) => {
            *session_id_found = Some(id.clone());
            db.set_run_session(run_id, &id).or_log("db.set_run_session");
            db.set_provider_session(task_key, Some(provider), Some(&id))
                .or_log("db.set_provider_session");
        }
        ParsedEvent::Usage {
            usage: u,
            raw,
            result_text,
            is_error,
        } => {
            if let Some(id) = session_id(&raw) {
                *session_id_found = Some(id.clone());
                db.set_run_session(run_id, &id).or_log("db.set_run_session");
                db.set_provider_session(task_key, Some(provider), Some(&id))
                    .or_log("db.set_provider_session");
            }
            if is_error {
                *saw_error_event = true;
                if classified.is_none() {
                    *classified = classify_error_value(&raw);
                }
            }
            usage.merge(&u);
            usage_raw.push(raw);
            if let Some(t) = result_text {
                *snippet = truncate(&t, 400);
            }
            if let Some(ratio) = cache_hit_ratio(kind, usage) {
                tracing::info!(
                    kind,
                    run_id,
                    hit = format!("{:.1}%", ratio * 100.0),
                    "cache-hit ratio"
                );
            }
        }
        ParsedEvent::Failed(msg) => {
            *saw_error_event = true;
            *snippet = truncate(&msg, 400);
            if classified.is_none() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&format!(
                    r#"{{"type":"turn.failed","error":{{"message":{}}}}}"#,
                    serde_json::Value::String(msg.clone())
                )) {
                    *classified = classify_error_value(&v);
                }
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish(
    outcome: &str,
    exit_code: Option<i32>,
    session_id: Option<String>,
    usage: UsageNumbers,
    usage_raw: Vec<serde_json::Value>,
    snippet: String,
    classified: Option<ErrorClass>,
    stderr: String,
) -> RunResult {
    RunResult {
        outcome: outcome.into(),
        exit_code,
        session_id,
        usage,
        usage_raw,
        snippet,
        classified,
        stderr,
    }
}

async fn terminate(pid: u32, grace: Duration) {
    if pid == 0 {
        return;
    }
    let tree = cli_tree_pids(pid);
    apply_kill(pid, &tree, libc::SIGTERM);
    let start = Instant::now();
    while start.elapsed() < grace {
        if tree_dead(pid, &tree) {
            return;
        }
        sleep(Duration::from_millis(40)).await;
    }
    if !tree_dead(pid, &tree) {
        apply_kill(pid, &tree, libc::SIGKILL);
    }
}

fn tree_dead(root: u32, tree: &[u32]) -> bool {
    !crate::db::pid_alive(i64::from(root))
        && tree.iter().all(|p| !crate::db::pid_alive(i64::from(*p)))
}

fn note_descendants(root: u32, into: &mut HashMap<u32, String>) {
    note_descendants_as(root, cli_root_token(root).as_deref(), into);
}

/// [`note_descendants`] with the CLI's start token given.
fn note_descendants_as(root: u32, token: Option<&str>, into: &mut HashMap<u32, String>) {
    if root == 0 {
        return;
    }
    for p in cli_tree_pids_as(root, token) {
        if into.contains_key(&p) {
            continue;
        }
        if let Some(tok) = crate::owner::process_start_token(i64::from(p)) {
            into.insert(p, tok);
        }
    }
}

/// How often a run looks for new descendants of its CLI.
const DESCENDANT_SCAN: Duration = Duration::from_millis(400);

/// Notes the descendants of a CLI whose output the runner does not read
/// itself (the Grok stdio session) while it runs, and stops what is left of
/// them when the run is over (#659). [`TreeWatch::finish`] is the normal end;
/// a watch dropped before `finish` has stopped everything (the run task was
/// aborted, also in the middle of `finish`) stops them from a thread of its
/// own.
pub(crate) struct TreeWatch {
    state: Arc<TreeState>,
    ticker: Option<tokio::task::JoinHandle<()>>,
    /// True once `finish` has stopped everything it found.
    done: bool,
}

struct TreeState {
    /// The run's shared CLI pid: empty until the CLI is spawned.
    pid: Arc<Mutex<Option<u32>>>,
    /// Held for the whole of one scan, so the last scan waits for one that
    /// is still on the blocking pool (an aborted ticker does not stop it).
    scanning: Mutex<()>,
    seen: Mutex<TreeSeen>,
}

#[derive(Default)]
struct TreeSeen {
    /// The CLI's pid, kept after the run cleared the shared one.
    root: u32,
    /// The CLI's start token ([`note_cli_root`]), kept for the last scan.
    token: Option<String>,
    pids: HashMap<u32, String>,
}

impl TreeState {
    /// Note the CLI's pid and every descendant it has now. Returns all the
    /// descendants noted so far.
    fn scan(&self) -> HashMap<u32, String> {
        let _one = crate::util::lock_or_recover(&self.scanning);
        let now = *crate::util::lock_or_recover(&self.pid);
        let (root, token, mut pids) = {
            let mut seen = crate::util::lock_or_recover(&self.seen);
            if let Some(p) = now.filter(|p| *p > 0) {
                if seen.root != p {
                    seen.token = None;
                }
                seen.root = p;
            }
            if seen.token.is_none() {
                seen.token = cli_root_token(seen.root);
            }
            (seen.root, seen.token.clone(), seen.pids.clone())
        };
        note_descendants_as(root, token.as_deref(), &mut pids);
        let mut seen = crate::util::lock_or_recover(&self.seen);
        seen.pids.extend(pids);
        seen.pids.clone()
    }
}

impl TreeState {
    /// The run is over: its CLI is no longer one whose session is followed.
    /// The spawn site noted it ([`note_cli_root`]) and cannot say when the
    /// leftovers are stopped; the watch can.
    fn forget_root(&self) {
        let root = crate::util::lock_or_recover(&self.seen).root;
        if root > 0 {
            forget_cli_root(root);
        }
    }
}

impl TreeWatch {
    /// `pid` is the run's shared CLI pid: empty until the CLI is spawned.
    pub(crate) fn start(pid: Arc<Mutex<Option<u32>>>) -> Self {
        let state = Arc::new(TreeState {
            pid,
            scanning: Mutex::new(()),
            seen: Mutex::new(TreeSeen::default()),
        });
        let shared = state.clone();
        let ticker = tokio::spawn(
            async move {
                let mut tick = tokio::time::interval(DESCENDANT_SCAN);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    let shared = shared.clone();
                    let _ = crate::util::spawn_blocking_in_span(move || {
                        shared.scan();
                    })
                    .await;
                }
            }
            .in_current_span(),
        );
        Self {
            state,
            ticker: Some(ticker),
            done: false,
        }
    }

    /// Stop what the CLI left behind: TERM, then KILL after `grace`. The
    /// last scan reads the shared pid itself, so a run shorter than one
    /// tick is covered too.
    pub(crate) async fn finish(mut self, grace: Duration) {
        if let Some(t) = self.ticker.take() {
            t.abort();
            let _ = t.await;
        }
        let state = self.state.clone();
        let pids = crate::util::spawn_blocking_in_span(move || state.scan())
            .await
            .unwrap_or_default();
        reap_leftovers_async(&pids, grace).await;
        self.state.forget_root();
        self.done = true;
    }
}

impl Drop for TreeWatch {
    fn drop(&mut self) {
        if let Some(t) = self.ticker.take() {
            t.abort();
        }
        if self.done {
            return;
        }
        // Not finished: the run task was aborted, maybe inside `finish`
        // between TERM and KILL. The noted pids are still in the state.
        let state = self.state.clone();
        let _ = std::thread::Builder::new()
            .name("atr-tree-reap".into())
            .spawn(move || {
                let pids: Vec<(u32, String)> = state.scan().into_iter().collect();
                reap_leftovers_now(&pids, Duration::from_secs(2));
                state.forget_root();
            });
    }
}

const MAX_STDERR_BYTES: usize = 256 * 1024;
const MAX_STDOUT_BLOB_BYTES: usize = 4 * 1024 * 1024;

fn push_capped_tail(buf: &mut String, line: &str, max_bytes: usize) {
    buf.push_str(line);
    buf.push('\n');
    if buf.len() <= max_bytes {
        return;
    }
    let excess = buf.len() - max_bytes;
    let mut cut = excess;
    while cut < buf.len() && !buf.is_char_boundary(cut) {
        cut += 1;
    }
    if let Some(nl) = buf[cut..].find('\n') {
        cut += nl + 1;
    }
    buf.drain(..cut);
}

async fn reap_leftovers_async(pids: &HashMap<u32, String>, grace: Duration) {
    let snapshot: Vec<(u32, String)> = pids.iter().map(|(&p, t)| (p, t.clone())).collect();
    let alive: Vec<(u32, String)> = crate::util::spawn_blocking_in_span(move || {
        snapshot
            .into_iter()
            .filter(|(p, token)| *p > 0 && crate::owner::owner_alive(i64::from(*p), token))
            .collect()
    })
    .await
    .unwrap_or_default();
    if alive.is_empty() {
        return;
    }
    tracing::info!(n = alive.len(), "reaping leftover descendant processes");
    for (p, token) in &alive {
        if *p == 0 || !crate::owner::owner_alive(i64::from(*p), token) {
            continue;
        }
        unsafe {
            libc::kill(-(*p as i32), libc::SIGTERM);
            libc::kill(*p as i32, libc::SIGTERM);
        }
    }
    let start = Instant::now();
    while start.elapsed() < grace {
        let check = alive.clone();
        let all_dead = crate::util::spawn_blocking_in_span(move || {
            check
                .iter()
                .all(|(p, tok)| *p == 0 || !crate::owner::owner_holds(i64::from(*p), tok))
        })
        .await
        .unwrap_or(true);
        if all_dead {
            return;
        }
        sleep(Duration::from_millis(40)).await;
    }
    for (p, token) in &alive {
        if *p > 0 && crate::owner::owner_alive(i64::from(*p), token) {
            unsafe {
                libc::kill(-(*p as i32), libc::SIGKILL);
                libc::kill(*p as i32, libc::SIGKILL);
            }
        }
    }
}

/// TERM then KILL leftover pids (and their groups) after the CLI has exited.
/// Each pid comes with the OS start token taken when it was found; a pid
/// whose token no longer matches (reused) or is missing is never signalled
/// (#556).
pub fn reap_leftovers_now(pids: &[(u32, String)], grace: Duration) -> Vec<u32> {
    let same = |p: u32, tok: &str| p > 0 && crate::owner::owner_alive(i64::from(p), tok);
    let alive: Vec<&(u32, String)> = pids.iter().filter(|(p, tok)| same(*p, tok)).collect();
    let signalled: Vec<u32> = alive.iter().map(|(p, _)| *p).collect();
    for (p, _) in &alive {
        unsafe {
            libc::kill(-(*p as i32), libc::SIGTERM);
            libc::kill(*p as i32, libc::SIGTERM);
        }
    }
    let start = std::time::Instant::now();
    while start.elapsed() < grace {
        if alive
            .iter()
            .all(|(p, tok)| !crate::owner::owner_holds(i64::from(*p), tok))
        {
            return signalled;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    for (p, tok) in &alive {
        if same(*p, tok) {
            unsafe {
                libc::kill(-(*p as i32), libc::SIGKILL);
                libc::kill(*p as i32, libc::SIGKILL);
            }
        }
    }
    signalled
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("{}…", crate::util::truncate_utf8(s, n))
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let mut lines: Vec<&str> = s.lines().collect();
    if lines.len() > n {
        lines = lines.split_off(lines.len() - n);
    }
    lines.join("\n")
}

/// The host slot class of a task (`testing`, `coding`, `research`, `exempt`)
/// for a log line; `None` (the field is left out) when there is no task row.
fn task_slot(db: &Db, cfg: &Config, task_key: &str) -> Option<&'static str> {
    let task = db.get_task(task_key).ok().flatten()?;
    Some(crate::slots::classify(cfg, &task).as_str())
}

fn display_args(spec: &CommandSpec) -> Vec<String> {
    spec.args
        .iter()
        .map(|a| {
            if a.len() > 80 {
                format!("{}…", crate::util::truncate_utf8(a, 80))
            } else {
                a.clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command as StdCommand, Stdio as StdStdio};

    #[test]
    fn budget_watch_counts_every_opencode_step() {
        // #670: the live kill-switch check adds up OpenCode's per-step usage.
        // Each step alone (7525 or 227 tokens, $0.25 or $0.50) is under both
        // limits; the run (7752 tokens, $0.75) is over each.
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-k", "/repo", None).unwrap();
        let run_id = db.start_run("acme-k", "opencode", "m").unwrap();
        let steps = crate::scheduler::tests::opencode_two_steps();
        for (limits, key) in [
            (
                crate::kill_switch::Limits {
                    max_tokens: Some(7600),
                    ..Default::default()
                },
                "max_tokens",
            ),
            (
                crate::kill_switch::Limits {
                    max_cost_usd: Some(0.6),
                    ..Default::default()
                },
                "max_cost_usd",
            ),
        ] {
            let guard = crate::kill_switch::RunGuard {
                limits,
                prior: Default::default(),
            };
            for step in &steps {
                let mut alone = BudgetWatch::new(Some(guard), Duration::ZERO);
                let u = crate::providers::extract_usage("opencode", step);
                alone.observe(&db, run_id, "opencode", &u, std::slice::from_ref(step));
                assert!(alone.stop.is_none(), "{key}: one step alone is under");
            }

            let mut watch = BudgetWatch::new(Some(guard), Duration::ZERO);
            let mut usage = UsageNumbers::default();
            let mut raw = Vec::new();
            for step in &steps {
                usage.merge(&crate::providers::extract_usage("opencode", step));
                raw.push(step.clone());
                watch.observe(&db, run_id, "opencode", &usage, &raw);
            }
            match watch.due() {
                Some(crate::kill_switch::Stop::Budget { limit, .. }) => assert_eq!(limit, key),
                other => panic!("{key}: {other:?}"),
            }
        }
    }

    #[test]
    fn opencode_prefix_attach_path_is_the_same_for_every_slot_and_task() {
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("state.db");
        let prefix = "STABLE SYSTEM\n\n## Provider contract\nkind=opencode\n";
        // Two pool slots and two dir-workspace tasks: their own files dirs differ.
        let dirs = [
            runtime_files_dir(&db, "app-1", Path::new("/wt/opencode-0"), false),
            runtime_files_dir(&db, "app-2", Path::new("/wt/opencode-1"), false),
            runtime_files_dir(&db, "dir-1", Path::new("/data/a"), true),
            runtime_files_dir(&db, "dir-2", Path::new("/data/b"), true),
        ];
        assert_eq!(
            dirs.iter().collect::<std::collections::HashSet<_>>().len(),
            4
        );
        let paths: Vec<_> = dirs
            .iter()
            .map(|d| {
                write_attach_prefix(&db, &crate::providers::tests::stub("opencode"), d, prefix)
                    .unwrap()
            })
            .collect();
        assert!(paths.windows(2).all(|w| w[0] == w[1]), "{paths:?}");
        let path = &paths[0];
        assert!(path.starts_with(state.path().join("prefix").join("opencode")));
        assert_eq!(std::fs::read_to_string(path).unwrap(), prefix);
        // The attach argv is byte-identical for both slots.
        let p = crate::providers::tests::stub("opencode");
        let args = |wt: &str| {
            crate::providers::build_command_opts(
                &p,
                Path::new(wt),
                Path::new("/prompt.md"),
                "var",
                None,
                true,
                None,
                Some(path),
            )
            .unwrap()
            .args
        };
        let (a, b) = (args("/wt/opencode-0"), args("/wt/opencode-1"));
        let at = a.iter().position(|x| x == "--file").unwrap();
        assert_eq!(a[..at + 2], b[..at + 2]);
        assert_eq!(a[at + 1], path.display().to_string());
        // Another prefix (another repo) gets its own file, never a shared one.
        let other = write_shared_prefix(&db, "opencode", "OTHER\n").unwrap();
        assert_ne!(&other, path);
        assert_eq!(std::fs::read_to_string(path).unwrap(), prefix);
        assert_eq!(
            shared_prefix_path(&db, "a/b", prefix).parent().unwrap(),
            state.path().join("prefix").join("a_b")
        );
    }

    #[test]
    fn other_kinds_attach_the_prefix_from_their_files_dir() {
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("state.db");
        let files = state.path().join("wt").join(".atr");
        let p = write_attach_prefix(&db, &crate::providers::tests::stub("claude"), &files, "P\n")
            .unwrap();
        assert_eq!(p, files.join("system.md"));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "P\n");
        assert!(!state.path().join("prefix").exists());
    }

    #[test]
    fn shared_prefix_sweep_drops_only_files_unused_for_seven_days() {
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("state.db");
        let old = write_shared_prefix(&db, "opencode", "OLD\n").unwrap();
        let fresh = write_shared_prefix(&db, "opencode", "FRESH\n").unwrap();
        let dir = old.parent().unwrap().to_path_buf();
        let stale_tmp = dir.join(".x.md.1.0.tmp");
        std::fs::write(&stale_tmp, "half").unwrap();
        let keep_other = dir.join("notes.txt");
        std::fs::write(&keep_other, "not a prefix").unwrap();
        let eight_days = std::time::SystemTime::now()
            - SHARED_PREFIX_KEEP
            - std::time::Duration::from_secs(24 * 3600);
        let six_days = std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 24 * 3600);
        for (p, when) in [
            (&old, eight_days),
            (&stale_tmp, eight_days),
            (&fresh, six_days),
        ] {
            std::fs::File::options()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(when)
                .unwrap();
        }
        let current = write_shared_prefix(&db, "opencode", "CURRENT\n").unwrap();
        assert!(!old.exists(), "a prefix unused for 8 days is removed");
        assert!(!stale_tmp.exists(), "a stale temp file is removed");
        assert!(fresh.exists(), "a prefix used 6 days ago is kept");
        assert!(keep_other.exists(), "other files are left alone");
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "CURRENT\n");
        // A stale file of the prefix being written is refreshed, not removed.
        std::fs::File::options()
            .write(true)
            .open(&current)
            .unwrap()
            .set_modified(eight_days)
            .unwrap();
        let again = write_shared_prefix(&db, "opencode", "CURRENT\n").unwrap();
        assert_eq!(again, current);
        assert_eq!(std::fs::read_to_string(&again).unwrap(), "CURRENT\n");
        assert!(std::fs::metadata(&again).unwrap().modified().unwrap() > six_days);
    }

    #[test]
    fn concurrent_shared_prefix_writes_publish_whole_files() {
        let state = tempfile::tempdir().unwrap();
        let db = state.path().join("state.db");
        let a = "A".repeat(256 * 1024);
        let b = "B".repeat(128 * 1024);
        std::thread::scope(|s| {
            for i in 0..8 {
                let (db, text) = (&db, if i % 2 == 0 { &a } else { &b });
                s.spawn(move || {
                    for _ in 0..20 {
                        let p = write_shared_prefix(db, "opencode", text).unwrap();
                        assert_eq!(&std::fs::read_to_string(&p).unwrap(), text);
                    }
                });
            }
        });
        let dir = state.path().join("prefix").join("opencode");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "no temp files left: {names:?}");
    }

    #[test]
    fn kill_process_tree_reaches_setsid_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let parent_file = dir.path().join("parent.pid");
        let orphan_file = dir.path().join("orphan.pid");
        let script = format!(
            r#"
import os, sys, time
open({parent:?}, "w").write(str(os.getpid()) + "\n")
pid = os.fork()
if pid == 0:
    os.setsid()
    open({orphan:?}, "w").write(str(os.getpid()) + "\n")
    time.sleep(600)
    os._exit(0)
time.sleep(600)
"#,
            parent = parent_file,
            orphan = orphan_file
        );
        let mut child = StdCommand::new("python3")
            .arg("-c")
            .arg(script)
            .stdin(StdStdio::null())
            .stdout(StdStdio::null())
            .stderr(StdStdio::null())
            .spawn()
            .expect("spawn python tree");
        let parent_pid = child.id();
        let start = std::time::Instant::now();
        let orphan = loop {
            if let Ok(text) = std::fs::read_to_string(&orphan_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                let _ = child.kill();
                panic!("orphan pid file not written");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            crate::db::pid_alive(i64::from(orphan)),
            "setsid grandchild should be alive before kill"
        );
        terminate_tree_now(parent_pid);
        let _ = child.wait();
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !crate::db::pid_alive(i64::from(parent_pid)),
            "parent should be dead"
        );
        assert!(
            !crate::db::pid_alive(i64::from(orphan)),
            "setsid grandchild {orphan} must not be left under init"
        );
    }

    #[test]
    fn reap_leftovers_after_parent_exits() {
        let dir = tempfile::tempdir().unwrap();
        let orphan_file = dir.path().join("orphan.pid");
        let script = format!(
            r#"
import os, time
pid = os.fork()
if pid == 0:
    os.setsid()
    open({orphan:?}, "w").write(str(os.getpid()) + "\n")
    time.sleep(600)
    os._exit(0)
os._exit(0)
"#,
            orphan = orphan_file
        );
        let status = StdCommand::new("python3")
            .arg("-c")
            .arg(script)
            .stdin(StdStdio::null())
            .stdout(StdStdio::null())
            .stderr(StdStdio::null())
            .status()
            .expect("spawn python orphan");
        assert!(status.success(), "parent should exit 0");
        let start = std::time::Instant::now();
        let orphan = loop {
            if let Ok(text) = std::fs::read_to_string(&orphan_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            if start.elapsed() > Duration::from_secs(3) {
                panic!("orphan pid file not written");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(
            crate::db::pid_alive(i64::from(orphan)),
            "setsid child must survive a normal parent exit"
        );
        let token = crate::owner::process_start_token(i64::from(orphan)).expect("orphan token");
        reap_leftovers_now(&[(orphan, token)], Duration::from_millis(200));
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            !crate::db::pid_alive(i64::from(orphan)),
            "leftover {orphan} must be reaped after a normal run exit"
        );
    }

    /// A leftover pid whose start token no longer matches (the PID was
    /// reused) or was never captured is not signalled (#556).
    #[test]
    fn reap_leftovers_now_skips_mismatched_or_missing_token() {
        use std::os::unix::process::CommandExt;
        let mut child = StdCommand::new("sleep")
            .arg("60")
            .stdin(StdStdio::null())
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        reap_leftovers_now(
            &[(pid, "stale-start-token".into()), (pid, String::new())],
            Duration::from_millis(100),
        );
        std::thread::sleep(Duration::from_millis(80));
        let survived = child.try_wait().unwrap().is_none();
        let token = crate::owner::process_start_token(i64::from(pid)).expect("live token");
        reap_leftovers_now(&[(pid, token)], Duration::from_millis(500));
        let end = std::time::Instant::now() + Duration::from_secs(5);
        let mut killed = false;
        while std::time::Instant::now() < end {
            if child.try_wait().unwrap().is_some() {
                killed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !killed {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(
            survived,
            "mismatched or missing token must not be signalled"
        );
        assert!(killed, "matching token must be reaped");
    }

    #[test]
    fn dir_workspace_prompt_lives_in_state_dir() {
        let state = Path::new("/var/lib/atr/state.db");
        let wt = Path::new("/Users/me/notes");
        let dir = runtime_files_dir(state, "task-notes", wt, true);
        assert_eq!(dir, Path::new("/var/lib/atr/prompts/task-notes"));
        let git = runtime_files_dir(state, "task-git", wt, false);
        assert_eq!(git, Path::new("/Users/me/notes/.atr"));
    }

    #[test]
    fn silence_is_live_needs_output_and_activity() {
        assert!(
            !silence_is_live(false, true, true, true),
            "startup timeout is unchanged even if a child or wakeup exists"
        );
        assert!(
            silence_is_live(true, true, false, false),
            "descendant CPU/IO extends the heartbeat"
        );
        assert!(
            silence_is_live(true, false, true, false),
            "worktree or liveness_paths file activity extends the heartbeat"
        );
        assert!(
            silence_is_live(true, false, false, true),
            "pending ScheduleWakeup extends the heartbeat"
        );
        assert!(
            !silence_is_live(true, false, false, false),
            "true CLI hang still stalls"
        );
    }

    #[test]
    fn a_listing_without_an_answer_is_tried_again() {
        let tries = std::cell::Cell::new(0);
        let got = listed_or_retry(|| {
            tries.set(tries.get() + 1);
            if tries.get() == 1 {
                Err(NoAnswer)
            } else {
                Ok(vec![7])
            }
        });
        assert_eq!(got, vec![7]);
    }

    /// A child seen earlier is stopped also while `ps` gives no answer: its
    /// identity does not come from `ps`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn seen_children_are_stopped_while_ps_is_silent() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let token = crate::owner::process_start_token(i64::from(pid)).unwrap();
        PS_SILENT.set(true);
        let stopped = reap_leftovers_now(&[(pid, token)], Duration::from_millis(200));
        PS_SILENT.set(false);
        let _ = child.kill();
        let status = child.wait().unwrap();
        assert_eq!(stopped, vec![pid]);
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGTERM)
        );
    }

    #[test]
    fn a_heartbeat_without_a_process_sample_is_not_a_stall() {
        let idle = HashMap::from([(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 0,
            },
        )]);
        let mut last = Some(idle.clone());
        assert!(!activity_since(&mut last, Some(idle.clone())), "a stall");
        let grew = activity_since(&mut last, None);
        assert!(silence_is_live(true, grew, false, false));
        assert_eq!(last.as_ref(), Some(&idle), "the last sample is kept");
        assert!(!activity_since(&mut last, Some(idle.clone())));
        let mut none = None;
        assert!(activity_since(&mut none, Some(idle.clone())));
        assert_eq!(none, Some(idle));
        PS_SILENT.set(true);
        let sample = sample_tree_activity(std::process::id());
        PS_SILENT.set(false);
        assert_eq!(sample, Err(NoAnswer), "a sample without the tree is none");
        assert!(sample_tree_activity(std::process::id()).is_ok());
    }

    #[test]
    fn tree_activity_grew_on_cpu_io_not_idle_or_new_pid() {
        let mut prev = HashMap::new();
        prev.insert(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 4,
            },
        );
        let mut same = HashMap::new();
        same.insert(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 4,
            },
        );
        assert!(!tree_activity_grew(&prev, &same));

        let mut noise = same.clone();
        noise.insert(
            1,
            ProcActivity {
                cpu_ticks: 11,
                io_bytes: 4,
            },
        );
        assert!(
            !tree_activity_grew(&prev, &noise),
            "a single scheduler tick on a sleeping process is not liveness"
        );

        let mut cpu = same.clone();
        cpu.insert(
            1,
            ProcActivity {
                cpu_ticks: 16,
                io_bytes: 4,
            },
        );
        assert!(tree_activity_grew(&prev, &cpu));

        let mut io = same.clone();
        io.insert(
            1,
            ProcActivity {
                cpu_ticks: 10,
                io_bytes: 5000,
            },
        );
        assert!(tree_activity_grew(&prev, &io));

        let mut child = same;
        child.insert(
            2,
            ProcActivity {
                cpu_ticks: 80,
                io_bytes: 0,
            },
        );
        assert!(
            !tree_activity_grew(&prev, &child),
            "a new pid is a baseline, not proof of work (stall fixture children)"
        );
    }

    #[test]
    fn worktree_touched_since_sees_new_file_and_skips_atr() {
        let dir = tempfile::tempdir().unwrap();
        let before = SystemTime::now() - Duration::from_secs(2);
        std::fs::write(dir.path().join("out.log"), "driver\n").unwrap();
        assert!(worktree_touched_since(dir.path(), before));

        let future = SystemTime::now() + Duration::from_secs(60);
        assert!(!worktree_touched_since(dir.path(), future));

        let atr = dir.path().join(".atr");
        std::fs::create_dir_all(&atr).unwrap();
        std::fs::write(atr.join("prompt.md"), "atr file\n").unwrap();
        assert!(
            !worktree_touched_since(dir.path(), future),
            ".atr/ writes are atr's own and must not look like agent work"
        );
    }

    #[test]
    fn parse_cputime_linux_and_macos() {
        assert_eq!(super::parse_cputime("00:00:01"), Some(100));
        assert_eq!(super::parse_cputime("1-00:00:02"), Some(8_640_200));
        assert_eq!(super::parse_cputime("1:02.50"), Some(6250));
        assert_eq!(super::parse_cputime("0:00.05"), Some(5));
        assert_eq!(super::parse_cputime(""), None);
    }

    #[test]
    fn paths_touched_since_checks_configured_dirs_and_respects_bounds() {
        let before = SystemTime::now() - Duration::from_secs(2);
        assert!(
            !paths_touched_since(&[], before),
            "empty liveness_paths keeps default false"
        );

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(!paths_touched_since(std::slice::from_ref(&missing), before));

        let lane = dir.path().join("android-r2");
        std::fs::create_dir_all(&lane).unwrap();
        let shot = lane.join("step1.png");
        std::fs::write(&shot, "png").unwrap();

        assert!(paths_touched_since(&[dir.path().to_path_buf()], before));
        assert!(paths_touched_since(std::slice::from_ref(&shot), before));

        let future = SystemTime::now() + Duration::from_secs(60);
        assert!(!paths_touched_since(&[dir.path().to_path_buf()], future));

        // Depth beyond LIVENESS_MAX_DEPTH is ignored (bounded walk).
        let deep_root = tempfile::tempdir().unwrap();
        let mut p = deep_root.path().to_path_buf();
        for i in 0..=(LIVENESS_MAX_DEPTH + 1) {
            p = p.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("deep.log"), "x").unwrap();
        assert!(!paths_touched_since(
            &[deep_root.path().to_path_buf()],
            before
        ));
    }

    #[test]
    fn schedule_wakeup_tracks_pending_window_and_clears_properly() {
        let started = Instant::now();
        let run_cap = Duration::from_secs(3600);
        let grace = Duration::from_secs(120);
        let mut pending = None;

        // Non-claude providers ignore ScheduleWakeup.
        let wake_ev = serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "ScheduleWakeup",
                    "input": { "delaySeconds": 1800, "reason": "Maestro proof" }
                }]
            }
        });
        update_pending_wakeup(
            "grok",
            &mut pending,
            &wake_ev,
            started,
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_none());

        // Claude ScheduleWakeup sets deadline = now + delay + grace.
        update_pending_wakeup(
            "claude",
            &mut pending,
            &wake_ev,
            started,
            started,
            run_cap,
            grace,
        );
        let p = pending.clone().expect("pending wakeup set");
        assert_eq!(p.tool_use_id.as_deref(), Some("toolu_1"));
        assert_eq!(p.deadline, started + Duration::from_secs(1920));
        assert!(p.is_live(started + Duration::from_secs(1800)));
        assert!(p.is_live(started + Duration::from_secs(1919)));
        assert!(!p.is_live(started + Duration::from_secs(1920)));

        // Successful tool_result and turn-ending text keep the wakeup live.
        let ok_res = serde_json::json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_1",
                    "content": "Scheduled wakeup in 1800s"
                }]
            }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &ok_res,
            started + Duration::from_secs(1),
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_some());

        let text_end = serde_json::json!({
            "type": "assistant",
            "message": { "content": [{ "type": "text", "text": "Waiting 30m..." }] }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &text_end,
            started + Duration::from_secs(2),
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_some());

        // Failed tool_result for the matching id clears it.
        let err_res = serde_json::json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_1",
                    "is_error": true,
                    "content": "denied"
                }]
            }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &err_res,
            started + Duration::from_secs(3),
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_none());

        // Re-schedule, then another tool_use clears it.
        update_pending_wakeup(
            "claude",
            &mut pending,
            &wake_ev,
            started,
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_some());
        let bash_ev = serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_2",
                    "name": "Bash",
                    "input": { "command": "echo hi" }
                }]
            }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &bash_ev,
            started + Duration::from_secs(10),
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_none());

        // Re-schedule, then plain user prompt (wakeup fired) clears it.
        update_pending_wakeup(
            "claude",
            &mut pending,
            &wake_ev,
            started,
            started,
            run_cap,
            grace,
        );
        let user_prompt = serde_json::json!({
            "type": "user",
            "message": { "content": "Check Maestro now" }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &user_prompt,
            started + Duration::from_secs(10),
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_none());

        // stop: true or delaySeconds <= 0 clears it.
        update_pending_wakeup(
            "claude",
            &mut pending,
            &wake_ev,
            started,
            started,
            run_cap,
            grace,
        );
        let stop_ev = serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_3",
                    "name": "ScheduleWakeup",
                    "input": { "delaySeconds": 600, "stop": true }
                }]
            }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &stop_ev,
            started + Duration::from_secs(5),
            started,
            run_cap,
            grace,
        );
        assert!(pending.is_none());

        // Deadline is capped at started + run_cap (including overflow-huge delays).
        let huge_ev = serde_json::json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_4",
                    "name": "ScheduleWakeup",
                    "input": { "delaySeconds": u64::MAX }
                }]
            }
        });
        update_pending_wakeup(
            "claude",
            &mut pending,
            &huge_ev,
            started + Duration::from_secs(100),
            started,
            run_cap,
            grace,
        );
        assert_eq!(pending.unwrap().deadline, started + run_cap);
    }

    /// A dev server as a tool shell leaves it (#659): started by a short
    /// process that made its own process group and exited, so the server has
    /// no parent link to the CLI and is not in the CLI's process group. Only
    /// the session still names the CLI. The pid goes to the file in
    /// `sys.argv[1]`, and the starter returns once it is there.
    const LEAK_SERVER: &str = r#"
import os, sys, time
if os.fork() == 0:
    os.setpgid(0, 0)
    if os.fork() == 0:
        fd = os.open(os.devnull, os.O_RDWR)
        for n in (0, 1, 2):
            os.dup2(fd, n)
        tmp = sys.argv[1] + ".tmp"
        open(tmp, "w").write(str(os.getpid()))
        os.rename(tmp, sys.argv[1])
        time.sleep(600)
    os._exit(0)
os.wait()
while not os.path.exists(sys.argv[1]):
    time.sleep(0.02)
"#;

    fn leaked_pid(file: &Path) -> Option<u32> {
        std::fs::read_to_string(file).ok()?.trim().parse().ok()
    }

    /// True when the process `pid` had under `token` runs no more: the pid
    /// is free, holds another process, or holds what is left of one that
    /// exited and was not waited for yet.
    fn has_stopped(pid: u32, token: &str) -> bool {
        !crate::owner::owner_alive(i64::from(pid), token)
            || crate::owner::process_exited(i64::from(pid)) == Some(true)
    }

    /// Wait until `pid` has stopped ([`has_stopped`]). A signal is not
    /// instant, so this waits on the condition; the server sleeps for ten
    /// minutes and nothing but the code under test stops it. A pid that is
    /// still running after a long wait is killed so the test leaves
    /// nothing, and the answer is false.
    fn gone_soon(pid: u32, token: &str) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if has_stopped(pid, token) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        reap_leftovers_now(&[(pid, token.to_string())], Duration::from_millis(200));
        false
    }

    /// [`gone_soon`] from an async test.
    async fn gone_soon_async(pid: u32, token: &str) -> bool {
        let token = token.to_string();
        tokio::task::spawn_blocking(move || gone_soon(pid, &token))
            .await
            .unwrap()
    }

    /// A CLI stand-in in its own session, as the runner starts one: it
    /// leaves the server behind and then sleeps.
    fn spawn_session_root(pid_file: &Path) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        let mut cmd = StdCommand::new("python3");
        cmd.arg("-c")
            .arg(format!("{LEAK_SERVER}\ntime.sleep(600)\n"))
            .arg(pid_file)
            .stdin(StdStdio::null())
            .stdout(StdStdio::null())
            .stderr(StdStdio::null());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = crate::util::retry_exec_busy(|| cmd.spawn()).expect("spawn python root");
        let start = std::time::Instant::now();
        while leaked_pid(pid_file).is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(120),
                "the server pid file was not written"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        child
    }

    #[test]
    fn a_server_left_in_another_process_group_is_found_by_the_session_and_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("server.pid");
        let mut root = spawn_session_root(&pid_file);
        let _on_record = CliRoot::note(root.id());
        let server = leaked_pid(&pid_file).unwrap();
        let token = crate::owner::process_start_token(i64::from(server)).expect("server token");

        assert!(
            !descendant_pids(root.id()).contains(&server),
            "the parent links and the CLI's process group do not reach the server"
        );
        assert!(
            cli_tree_pids(root.id()).contains(&server),
            "the CLI's session does"
        );
        assert!(
            !sample_tree_activity(root.id())
                .unwrap()
                .contains_key(&server),
            "a left server's activity is not the CLI's heartbeat"
        );

        // The CLI ends; the server stays, as it did before #659. First the
        // moment the runner takes its last look in: the CLI has exited and
        // is not waited for yet. Its pid is still its own, by its token.
        let _ = root.kill();
        let start = std::time::Instant::now();
        while crate::owner::process_exited(i64::from(root.id())) != Some(true) {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "the CLI never exited"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(crate::db::pid_alive(i64::from(root.id())), "not waited yet");
        assert!(
            cli_tree_pids(root.id()).contains(&server),
            "found while the exited CLI is not waited for yet"
        );
        let mut unwaited = HashMap::new();
        note_descendants(root.id(), &mut unwaited);
        assert_eq!(unwaited.get(&server), Some(&token));
        // Then with the CLI waited for: the pid is free.
        let _ = root.wait();
        assert!(crate::owner::owner_alive(i64::from(server), &token));
        let mut seen = HashMap::new();
        note_descendants(root.id(), &mut seen);
        assert_eq!(seen.get(&server), Some(&token), "found after the CLI ended");
        let pids: Vec<(u32, String)> = seen.into_iter().collect();
        reap_leftovers_now(&pids, Duration::from_millis(200));
        assert!(gone_soon(server, &token), "server {server} must be stopped");
    }

    #[tokio::test]
    async fn tree_watch_stops_what_a_cli_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("server.pid");
        let shared = Arc::new(Mutex::new(None));
        let watch = TreeWatch::start(shared.clone());
        let pf = pid_file.clone();
        let mut root = tokio::task::spawn_blocking(move || spawn_session_root(&pf))
            .await
            .unwrap();
        note_cli_root(root.id());
        *shared.lock().unwrap() = Some(root.id());
        let server = leaked_pid(&pid_file).unwrap();
        let token = crate::owner::process_start_token(i64::from(server)).expect("server token");
        // The run that clears the shared pid when its CLI is gone: the watch
        // must have seen the pid once.
        let start = std::time::Instant::now();
        while crate::util::lock_or_recover(&watch.state.seen).root != root.id() {
            assert!(start.elapsed() < Duration::from_secs(120), "no scan ran");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = root.kill();
        let _ = root.wait();
        *shared.lock().unwrap() = None;
        watch.finish(Duration::from_millis(200)).await;
        assert!(
            gone_soon_async(server, &token).await,
            "server {server} must be stopped when the watch finishes"
        );
    }

    /// A CLI that is over before the watch ticked once with its pid: the
    /// last scan reads the shared pid itself.
    #[tokio::test]
    async fn tree_watch_covers_a_run_shorter_than_one_tick() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("server.pid");
        let pf = pid_file.clone();
        let mut root = tokio::task::spawn_blocking(move || spawn_session_root(&pf))
            .await
            .unwrap();
        // On record at the spawn, as the Grok stdio run does it.
        note_cli_root(root.id());
        let server = leaked_pid(&pid_file).unwrap();
        let token = crate::owner::process_start_token(i64::from(server)).expect("server token");
        let _ = root.kill();
        let _ = root.wait();
        // No tick ever saw the pid: the watch starts with an empty cell, and
        // the pid is published only when the CLI is gone already.
        let shared = Arc::new(Mutex::new(None));
        let watch = TreeWatch::start(shared.clone());
        assert_eq!(crate::util::lock_or_recover(&watch.state.seen).root, 0);
        *shared.lock().unwrap() = Some(root.id());
        watch.finish(Duration::from_millis(200)).await;
        assert!(
            gone_soon_async(server, &token).await,
            "server {server} must be stopped when the watch finishes"
        );
        assert_eq!(cli_root_token(root.id()), None, "the watch forgets the pid");
    }

    /// #659 review: a session id is its leader's pid, and a pid is used
    /// again. A pid on record that now holds another process (another start
    /// token) is not the CLI: its session is left alone, by the scan, by a
    /// kill of the tree and by the watch.
    #[tokio::test]
    async fn a_pid_that_now_holds_another_process_keeps_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("server.pid");
        let pf = pid_file.clone();
        // A live session leader with a member that has no parent link to
        // it: what a later, unrelated process at a reused pid looks like.
        let mut other = tokio::task::spawn_blocking(move || spawn_session_root(&pf))
            .await
            .unwrap();
        let member = leaked_pid(&pid_file).unwrap();
        let token = crate::owner::process_start_token(i64::from(member)).expect("member token");
        // The record of an earlier CLI that had this pid.
        crate::util::lock_or_recover(&CLI_ROOTS)
            .get_or_insert_with(HashMap::new)
            .insert(other.id(), "1".into());

        assert!(!cli_tree_pids(other.id()).contains(&member));
        let mut seen = HashMap::new();
        note_descendants(other.id(), &mut seen);
        assert!(!seen.contains_key(&member), "not a leftover of that CLI");
        let watch = TreeWatch::start(Arc::new(Mutex::new(Some(other.id()))));
        watch.finish(Duration::from_millis(200)).await;
        // Long enough for a signal to have shown: the watch waits out its
        // grace before it returns.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !has_stopped(member, &token),
            "a process of another session leader must not be signalled"
        );
        // With no record at all the session is not followed either.
        assert_eq!(cli_root_token(other.id()), None);
        assert!(!cli_tree_pids(other.id()).contains(&member));
        // The same pid on record with its own token is followed.
        let own = CliRoot::note(other.id());
        assert!(cli_tree_pids(other.id()).contains(&member));
        drop(own);

        let _ = other.kill();
        let _ = other.wait();
        reap_leftovers_now(&[(member, token)], Duration::from_millis(200));
    }

    /// A watch dropped before `finish` is through (the run task was aborted)
    /// still stops what it noted.
    #[tokio::test]
    async fn tree_watch_dropped_unfinished_still_stops_the_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("server.pid");
        let pf = pid_file.clone();
        let mut root = tokio::task::spawn_blocking(move || spawn_session_root(&pf))
            .await
            .unwrap();
        let server = leaked_pid(&pid_file).unwrap();
        let token = crate::owner::process_start_token(i64::from(server)).expect("server token");
        note_cli_root(root.id());
        let watch = TreeWatch::start(Arc::new(Mutex::new(Some(root.id()))));
        let _ = root.kill();
        let _ = root.wait();
        drop(watch);
        assert!(
            gone_soon_async(server, &token).await,
            "server {server} must be stopped by the dropped watch"
        );
    }

    /// One run of a fake CLI that leaves a server behind and then does
    /// `then`. `None` when the run was over before the server was started
    /// (a loaded host): the caller repeats with a longer cap. The CLI goes
    /// on only once the test has the server's start token (the `seen` file),
    /// so the answer is about that server, never a reused pid.
    async fn run_that_leaves_a_server(then: &str, cap: Duration) -> Option<(RunResult, bool)> {
        let scratch = tempfile::tempdir().unwrap();
        let pid_file = scratch.path().join("server.pid");
        let seen_file = scratch.path().join("seen");
        let leak = scratch.path().join("leak.py");
        std::fs::write(&leak, LEAK_SERVER).unwrap();
        let (_dir, db, cfg, mut provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            &format!(
                "python3 '{}' '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\necho '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s-leak\"}}'\n{then}\n",
                leak.display(),
                pid_file.display(),
                seen_file.display()
            ),
            Duration::from_secs(300),
            cap,
        );
        provider.health.startup_timeout = Duration::from_secs(300);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = {
            let (stop, pid_file, seen_file) = (stop.clone(), pid_file.clone(), seen_file.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Some(pid) = leaked_pid(&pid_file) {
                        let token = crate::owner::process_start_token(i64::from(pid))?;
                        std::fs::write(&seen_file, "").ok()?;
                        return Some((pid, token));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                None
            })
        };
        let res = run_cli_with_wakeup_grace(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[],
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let (server, token) = tokio::task::spawn_blocking(move || watcher.join().unwrap())
            .await
            .unwrap()?;
        // The run signalled the server before it returned; the wait is for
        // the signal to show (and cleans up a server that was left alone).
        let stopped = gone_soon_async(server, &token).await;
        Some((res, stopped))
    }

    #[tokio::test]
    async fn a_run_that_ends_leaves_no_server_in_the_worktree() {
        let (res, stopped) = run_that_leaves_a_server(
            r#"echo '{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":10,"output_tokens":5}}'"#,
            Duration::from_secs(300),
        )
        .await
        .expect("the CLI starts the server before it ends");
        assert_eq!(res.outcome, "success");
        assert!(stopped, "the server outlived a run that ended");
    }

    #[tokio::test]
    async fn a_run_that_fails_leaves_no_server_in_the_worktree() {
        let (res, stopped) = run_that_leaves_a_server("exit 3", Duration::from_secs(300))
            .await
            .expect("the CLI starts the server before it ends");
        assert_ne!(res.outcome, "success");
        assert!(stopped, "the server outlived a run that failed");
    }

    #[tokio::test]
    async fn a_run_that_hits_the_cap_leaves_no_server_in_the_worktree() {
        for cap in [3, 20, 120] {
            let Some((res, stopped)) =
                run_that_leaves_a_server("sleep 600", Duration::from_secs(cap)).await
            else {
                continue;
            };
            assert_eq!(res.outcome, crate::config::RUN_TIMEOUT_OUTCOME);
            assert!(stopped, "the server outlived a run that timed out");
            return;
        }
        panic!("the CLI never started the server inside the run cap");
    }

    fn make_runner_test_env(
        script_body: &str,
        heartbeat: Duration,
        run_timeout: Duration,
    ) -> (
        tempfile::TempDir,
        Db,
        Config,
        Provider,
        PathBuf,
        PathBuf,
        i64,
        i64,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let files_dir = dir.path().join("files");
        std::fs::create_dir_all(&files_dir).unwrap();
        let cli = dir.path().join("fake-claude.sh");
        crate::test_exec::write_exec(&cli, format!("#!/bin/sh\n{script_body}\n"));
        let prompt_file = dir.path().join("system.md");
        std::fs::write(&prompt_file, "sys\n").unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/wt"
repo_path = "{wt}"
system_prompt_file = "{pf}"
kill_grace = "200ms"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
                d = dir.path().display(),
                wt = wt.display(),
                pf = prompt_file.display(),
                cli = cli.display()
            ),
        )
        .unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        let db = Db::open(&cfg.state_db).unwrap();
        db.upsert_task("t-1", &wt.display().to_string(), None)
            .unwrap();
        let run_id = db.start_run("t-1", "claude", "opus").unwrap();
        let turn_id = db.start_turn(run_id, "t-1").unwrap();
        let mut provider = cfg.provider("claude").unwrap().clone();
        provider.heartbeat_timeout = heartbeat;
        provider.health.heartbeat_timeout = heartbeat;
        provider.health.startup_timeout = Duration::from_secs(5);
        provider.run_timeout = run_timeout;
        (dir, db, cfg, provider, wt, files_dir, run_id, turn_id)
    }

    #[tokio::test]
    async fn run_cli_default_still_stalls_without_liveness_or_wakeup() {
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-default"}'
sleep 30
"#,
            Duration::from_millis(250),
            Duration::from_secs(10),
        );
        let res = run_cli_with_wakeup_grace(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[],
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, "stalled");
    }

    #[tokio::test]
    async fn run_cli_stays_live_on_liveness_path_writes() {
        let ev_dir = tempfile::tempdir().unwrap();
        let ev_path = ev_dir.path().to_path_buf();
        let writer_dir = ev_path.clone();
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-ev"}'
sleep 0.9
echo '{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
            Duration::from_millis(250),
            Duration::from_secs(10),
        );
        let writer = tokio::spawn(async move {
            let lane = writer_dir.join("android-r2");
            let _ = std::fs::create_dir_all(&lane);
            // Write until the run ends (aborted below). A fixed count raced
            // CLI spawn latency: the writer could stop before the fake CLI's
            // last heartbeat window, which is then (correctly) a stall.
            let mut i = 0u64;
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = std::fs::write(lane.join(format!("shot-{i}.png")), "data");
                i += 1;
            }
        });
        let res = run_cli_with_wakeup_grace(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[ev_path],
            Duration::from_millis(100),
        )
        .await
        .unwrap();
        writer.abort();
        assert_eq!(res.outcome, "success");
    }

    #[tokio::test]
    async fn run_cli_stays_live_during_claude_schedule_wakeup() {
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-wake"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"ScheduleWakeup","input":{"delaySeconds":1,"reason":"wait for proof"}}]}}'
echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"scheduled"}]}}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Waiting for proof..."}]}}'
sleep 0.9
echo '{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
            Duration::from_millis(250),
            Duration::from_secs(10),
        );
        let res = run_cli_with_wakeup_grace(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[],
            Duration::from_millis(300),
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, "success");
    }

    #[tokio::test]
    async fn run_cli_stalls_after_claude_schedule_wakeup_grace_expires() {
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-wake-expire"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"ScheduleWakeup","input":{"delaySeconds":0.4}}]}}'
sleep 30
"#,
            Duration::from_millis(200),
            Duration::from_secs(10),
        );
        let started = Instant::now();
        let res = run_cli_with_wakeup_grace(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[],
            Duration::from_millis(150),
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, "stalled");
        assert!(
            started.elapsed() >= Duration::from_millis(500),
            "should stay alive until wake + grace, elapsed={:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "should stall promptly after wake + grace, elapsed={:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn run_cli_caps_claude_schedule_wakeup_at_run_timeout() {
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-wake-cap"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"ScheduleWakeup","input":{"delaySeconds":3600}}]}}'
sleep 30
"#,
            Duration::from_millis(200),
            Duration::from_millis(700),
        );
        let started = Instant::now();
        let res = run_cli_with_wakeup_grace(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[],
            Duration::from_secs(120),
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, crate::config::RUN_TIMEOUT_OUTCOME);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "wakeup must never outlive run_timeout, elapsed={:?}",
            started.elapsed()
        );
    }

    /// A prompt several times larger than a pipe buffer (64 KiB on Linux).
    fn big_prompt() -> String {
        "prompt line for the fake cli\n".repeat(12_000)
    }

    /// Runs the fake CLI with `prompt` on its stdin. A run that deadlocks
    /// fails here instead of hanging the test binary.
    async fn run_cli_with_stdin_prompt(
        script_body: &str,
        run_timeout: Duration,
        prompt: &str,
    ) -> RunResult {
        run_cli_with_stdin_prompt_and_startup(
            script_body,
            run_timeout,
            Duration::from_secs(5),
            prompt,
        )
        .await
    }

    async fn run_cli_with_stdin_prompt_and_startup(
        script_body: &str,
        run_timeout: Duration,
        startup_timeout: Duration,
        prompt: &str,
    ) -> RunResult {
        let (_dir, db, cfg, mut provider, wt, files_dir, run_id, turn_id) =
            make_runner_test_env(script_body, Duration::from_secs(5), run_timeout);
        provider.prompt_mode = "stdin".into();
        provider.health.startup_timeout = startup_timeout;
        tokio::time::timeout(
            Duration::from_secs(30),
            run_cli_with_wakeup_grace(
                &db,
                &cfg,
                &provider,
                &wt,
                prompt,
                None,
                true,
                run_id,
                turn_id,
                "t-1",
                Arc::new(Mutex::new(None)),
                None,
                None,
                None,
                true,
                &files_dir,
                &[],
                Duration::from_millis(100),
            ),
        )
        .await
        .expect("run_cli must not hang on the stdin write")
        .unwrap()
    }

    #[tokio::test]
    async fn run_cli_large_prompt_does_not_deadlock_on_cli_that_prints_first() {
        // The CLI fills stderr and stdout well past a pipe buffer before it
        // reads a byte of stdin, then reports how much stdin it got.
        let prompt = big_prompt();
        assert!(prompt.len() > 256 * 1024);
        let res = run_cli_with_stdin_prompt(
            r#"
line=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
i=0
while [ "$i" -lt 3000 ]; do
  echo "$line" >&2
  i=$((i + 1))
done
i=0
while [ "$i" -lt 3000 ]; do
  echo "$line"
  i=$((i + 1))
done
n=$(wc -c | tr -d ' ')
echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"stdin bytes: $n\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}"
"#,
            Duration::from_secs(20),
            &prompt,
        )
        .await;
        assert_eq!(res.outcome, "success", "stderr: {}", res.stderr);
        assert_eq!(res.exit_code, Some(0));
        assert!(
            res.snippet
                .contains(&format!("stdin bytes: {}", prompt.len())),
            "the CLI must get the whole prompt and then EOF, got {:?}",
            res.snippet
        );
    }

    #[tokio::test]
    async fn run_cli_run_timeout_fires_while_cli_never_reads_large_prompt() {
        let started = Instant::now();
        let res = run_cli_with_stdin_prompt(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-no-read"}'
sleep 30
"#,
            Duration::from_millis(700),
            &big_prompt(),
        )
        .await;
        assert_eq!(res.outcome, crate::config::RUN_TIMEOUT_OUTCOME);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the run cap must cover the stdin write, elapsed={:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn run_cli_keeps_exit_status_of_cli_that_exits_before_reading_stdin() {
        // The prompt write ends in a broken pipe; the run must still report
        // the CLI's own exit code and stderr.
        let res = run_cli_with_stdin_prompt(
            r#"
echo 'fake cli: bad flag' >&2
exit 3
"#,
            Duration::from_secs(20),
            &big_prompt(),
        )
        .await;
        assert_eq!(res.outcome, "failed");
        assert_eq!(res.exit_code, Some(3));
        assert!(res.stderr.contains("bad flag"), "stderr: {}", res.stderr);
    }

    #[tokio::test]
    async fn run_cli_cli_quiet_until_it_has_read_a_large_prompt_succeeds() {
        // Nothing on stdout until the whole prompt is read: the write must
        // not need any output from the CLI to make progress.
        let prompt = big_prompt();
        let res = run_cli_with_stdin_prompt(
            r#"
n=$(wc -c | tr -d ' ')
echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"stdin bytes: $n\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}"
"#,
            Duration::from_secs(20),
            &prompt,
        )
        .await;
        assert_eq!(res.outcome, "success", "stderr: {}", res.stderr);
        assert!(
            res.snippet
                .contains(&format!("stdin bytes: {}", prompt.len())),
            "{:?}",
            res.snippet
        );
    }

    #[tokio::test]
    async fn run_cli_startup_timeout_covers_a_cli_slow_to_read_a_large_prompt() {
        // The startup timeout counts while the prompt is still being written:
        // a CLI with no stdout by then is `unavailable`, even though it would
        // have read its stdin and answered later.
        let started = Instant::now();
        let res = run_cli_with_stdin_prompt_and_startup(
            r#"
sleep 5
cat > /dev/null
echo '{"type":"result","subtype":"success","result":"late","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
            Duration::from_secs(20),
            Duration::from_millis(400),
            &big_prompt(),
        )
        .await;
        assert_eq!(res.outcome, "unavailable");
        assert_eq!(res.classified, Some(ErrorClass::Unavailable));
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "startup timeout must fire before the CLI reads, elapsed={:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn run_cli_stops_proof_lane_early_on_hard_flow_failure() {
        let ev_dir = tempfile::tempdir().unwrap();
        let run_dir = ev_dir.path().join("E-356-M1-0bb1067b-android");
        std::fs::create_dir_all(&run_dir).unwrap();
        let lanes = run_dir.join("lanes.txt");
        let flow_log = run_dir.join("flow.log");
        let script = format!(
            r#"
echo '{{"type":"system","subtype":"init","session_id":"s-proof"}}'
cat > '{}' <<'EOF'
Running customer.smoke...
Unknown Property: visibilityPercentage in qa/e2e/maestro/flows/customer/smoke.yaml
EOF
cat > '{}' <<'EOF'
android drive start 09:57:47Z
android stopped on customer.smoke smoke FAIL rc=1
EOF
i=0
while [ "$i" -lt 200 ]; do
  echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"retrying flow..."}}]}}}}'
  sleep 0.05
  i=$((i + 1))
done
"#,
            flow_log.display(),
            lanes.display()
        );
        let (_dir, db, cfg, provider, wt, files_dir, _run_id, _turn_id) =
            make_runner_test_env(&script, Duration::from_secs(5), Duration::from_secs(60));
        db.upsert_task("app-repo-356-android", &wt.display().to_string(), Some(356))
            .unwrap();
        db.set_task_labels("app-repo-356-android", "proof").unwrap();
        let run_id = db
            .start_run("app-repo-356-android", "claude", "opus")
            .unwrap();
        let turn_id = db.start_turn(run_id, "app-repo-356-android").unwrap();

        let started = Instant::now();
        let res = run_cli_with_options(
            &db,
            &cfg,
            &provider,
            &wt,
            "run proof",
            None,
            true,
            run_id,
            turn_id,
            "app-repo-356-android",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[ev_dir.path().to_path_buf()],
            Duration::from_secs(120),
            Duration::from_millis(120),
            Duration::from_millis(40),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, crate::config::PROOF_HARD_FAIL_OUTCOME);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "should stop early instead of waiting for run_timeout, elapsed={:?}",
            started.elapsed()
        );
        assert!(
            res.snippet
                .contains("android stopped on customer.smoke smoke FAIL rc=1"),
            "{}",
            res.snippet
        );
        assert!(
            res.snippet
                .contains("Unknown Property: visibilityPercentage"),
            "{}",
            res.snippet
        );
        let events = db.events_for_run(run_id).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == crate::config::PROOF_HARD_FAIL_OUTCOME),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn run_cli_does_not_stop_non_proof_task_on_lanes_txt() {
        let ev_dir = tempfile::tempdir().unwrap();
        let lanes = ev_dir.path().join("lanes.txt");
        let script = format!(
            r#"
echo '{{"type":"system","subtype":"init","session_id":"s-code"}}'
printf 'android stopped on customer.smoke smoke FAIL rc=1\n' > '{}'
sleep 0.15
echo '{{"type":"result","subtype":"success","result":"done","usage":{{"input_tokens":5,"output_tokens":3}}}}'
"#,
            lanes.display()
        );
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) =
            make_runner_test_env(&script, Duration::from_secs(5), Duration::from_secs(60));
        let res = run_cli_with_options(
            &db,
            &cfg,
            &provider,
            &wt,
            "hi",
            None,
            true,
            run_id,
            turn_id,
            "t-1",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[ev_dir.path().to_path_buf()],
            Duration::from_secs(120),
            Duration::from_millis(30),
            Duration::from_millis(20),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, "success");
    }

    #[tokio::test]
    async fn run_cli_allows_proof_agent_to_exit_within_grace() {
        let ev_dir = tempfile::tempdir().unwrap();
        let run_dir = ev_dir.path().join("E-356-M1-0bb1067b-android");
        std::fs::create_dir_all(&run_dir).unwrap();
        let lanes = run_dir.join("lanes.txt");
        let script = format!(
            r#"
echo '{{"type":"system","subtype":"init","session_id":"s-grace"}}'
printf 'android stopped on customer.smoke smoke FAIL rc=1\n' > '{}'
sleep 0.1
echo '{{"type":"result","subtype":"success","result":"stopped cleanly","usage":{{"input_tokens":5,"output_tokens":3}}}}'
"#,
            lanes.display()
        );
        let (_dir, db, cfg, provider, wt, files_dir, _run_id, _turn_id) =
            make_runner_test_env(&script, Duration::from_secs(5), Duration::from_secs(60));
        db.upsert_task("app-repo-356-android", &wt.display().to_string(), Some(356))
            .unwrap();
        db.set_task_labels("app-repo-356-android", "proof").unwrap();
        let run_id = db
            .start_run("app-repo-356-android", "claude", "opus")
            .unwrap();
        let turn_id = db.start_turn(run_id, "app-repo-356-android").unwrap();

        let res = run_cli_with_options(
            &db,
            &cfg,
            &provider,
            &wt,
            "run proof",
            None,
            true,
            run_id,
            turn_id,
            "app-repo-356-android",
            Arc::new(Mutex::new(None)),
            None,
            None,
            None,
            true,
            &files_dir,
            &[ev_dir.path().to_path_buf()],
            Duration::from_secs(120),
            Duration::from_millis(600),
            Duration::from_millis(30),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(res.outcome, "success");
    }

    /// What this thread logs while the guard lives, `INFO` and up.
    struct LogCapture {
        buf: Arc<Mutex<Vec<u8>>>,
        _guard: tracing::subscriber::DefaultGuard,
    }

    impl LogCapture {
        fn start() -> Self {
            use tracing_subscriber::fmt::MakeWriter;

            #[derive(Clone)]
            struct Buf(Arc<Mutex<Vec<u8>>>);
            impl std::io::Write for Buf {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(buf);
                    Ok(buf.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            impl<'a> MakeWriter<'a> for Buf {
                type Writer = Buf;
                fn make_writer(&'a self) -> Self::Writer {
                    self.clone()
                }
            }

            let buf = Arc::new(Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(Buf(buf.clone()))
                .with_max_level(tracing::Level::INFO)
                .with_target(false)
                .with_ansi(false)
                .compact()
                .finish();
            // Not the bare tracing call: another test thread could cache a
            // line as "never" for this capture (see `crate::test_trace`).
            let guard = crate::test_trace::set_default(subscriber);
            LogCapture { buf, _guard: guard }
        }

        fn text(&self) -> String {
            String::from_utf8(self.buf.lock().unwrap().clone()).unwrap()
        }
    }

    /// #251: the `starting CLI` line and the cache-hit line name their task
    /// (and the start line its slot), so two runs that start close together
    /// can be told apart without guessing from the time.
    #[tokio::test]
    async fn starting_cli_and_cache_hit_lines_name_the_task_and_its_slot() {
        let (_dir, db, cfg, provider, wt, files_dir, run_id, turn_id) = make_runner_test_env(
            r#"
echo '{"type":"system","subtype":"init","session_id":"s-log"}'
echo '{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":10,"cache_read_input_tokens":30,"output_tokens":5}}'
"#,
            Duration::from_secs(5),
            Duration::from_secs(30),
        );
        // A proof lane next to the plain task `t-1`. It is a dry run: its
        // start line is written and no CLI is spawned.
        let proof = "reh-alpha-40-ios";
        db.upsert_task(proof, &wt.display().to_string(), Some(40))
            .unwrap();
        db.set_task_labels(proof, "proof").unwrap();
        let proof_run = db.start_run(proof, "claude", "opus").unwrap();
        let proof_turn = db.start_turn(proof_run, proof).unwrap();
        let mut dry = cfg.clone();
        dry.dry_run = true;

        let logs = LogCapture::start();
        for (cfg, key, run_id, turn_id) in [
            (&dry, proof, proof_run, proof_turn),
            (&cfg, "t-1", run_id, turn_id),
        ] {
            let res = run_cli_with_wakeup_grace(
                &db,
                cfg,
                &provider,
                &wt,
                "hi",
                None,
                true,
                run_id,
                turn_id,
                key,
                Arc::new(Mutex::new(None)),
                None,
                None,
                None,
                true,
                &files_dir,
                &[],
                Duration::from_millis(100),
            )
            .await
            .unwrap();
            assert_eq!(res.outcome, "success", "{key}");
        }
        let logs = logs.text();

        let starts: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("starting CLI"))
            .collect();
        assert_eq!(starts.len(), 2, "{logs}");
        assert!(
            starts[0].contains("INFO")
                && starts[0].ends_with(" task=reh-alpha-40-ios provider=claude")
                && starts[0].contains(" slot=\"testing\" ")
                && !starts[0].contains("task=reh-alpha-40-ios task="),
            "{logs}"
        );
        assert!(
            starts[1].ends_with(" task=t-1 provider=claude")
                && starts[1].contains(" slot=\"coding\" ")
                && starts[1].contains(&format!("worktree={}", wt.display())),
            "{logs}"
        );
        // The other fields are still there.
        assert!(
            starts[1].contains(" program=") && starts[1].contains(" args=["),
            "{logs}"
        );

        let hits: Vec<&str> = logs
            .lines()
            .filter(|l| l.contains("cache-hit ratio"))
            .collect();
        assert!(!hits.is_empty(), "{logs}");
        for hit in &hits {
            assert!(
                hit.ends_with(" task=t-1 provider=claude")
                    && hit.matches("provider=").count() == 1
                    && hit.contains(&format!(" run_id={run_id} "))
                    && hit.contains("hit=\"75.0%\""),
                "{logs}"
            );
        }
        // No line of these two runs is without a task.
        for line in logs.lines().filter(|l| !l.trim().is_empty()) {
            assert!(line.contains(" task="), "a run line without a task: {line}");
        }
    }
}

#[cfg(test)]
mod codex_model_tests {
    use super::*;

    #[test]
    fn codex_model_read_from_rollout_turn_context() {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/10/15");
        std::fs::create_dir_all(&day).unwrap();
        let sid = "01a13eb0-56b8-7781-8407-3b0cd30dfd82";
        std::fs::write(
            day.join(format!("rollout-2026-10-15T11-31-46-{sid}.jsonl")),
            concat!(
                r#"{"type":"session_meta","payload":{"id":"x"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"turn_id":"t","model":"gpt-6.1-sol"}}"#,
                "\n"
            ),
        )
        .unwrap();
        std::fs::write(day.join("rollout-other-zzz.jsonl"), "{}\n").unwrap();
        assert_eq!(
            codex_model_from_rollout(home.path(), sid).as_deref(),
            Some("gpt-6.1-sol")
        );
        assert_eq!(codex_model_from_rollout(home.path(), "missing"), None);
        assert_eq!(codex_model_from_rollout(home.path(), "../x"), None);
    }
    #[test]
    fn agent_command_sets_pwd_to_the_worktree() {
        let spec = crate::providers::CommandSpec {
            program: PathBuf::from("opencode"),
            args: vec!["run".into()],
            cwd: PathBuf::from("/wt/local-0"),
            stdin_text: None,
            env: vec![("OPENCODE_CONFIG_CONTENT".into(), "{}".into())],
        };
        let cmd = agent_command(&spec);
        let std = cmd.as_std();
        assert_eq!(std.get_current_dir(), Some(Path::new("/wt/local-0")));
        let envs: Vec<_> = std.get_envs().collect();
        assert!(
            envs.contains(&(
                std::ffi::OsStr::new("PWD"),
                Some(std::ffi::OsStr::new("/wt/local-0"))
            )),
            "{envs:?}"
        );
        assert!(envs
            .iter()
            .any(|(k, _)| *k == std::ffi::OsStr::new("OPENCODE_CONFIG_CONTENT")));
    }
}

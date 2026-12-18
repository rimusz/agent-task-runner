//! Self-check sweep (`[selfcheck]`): every `interval` (default 10m) look for
//! stuck work, apply the safe fixes, and alert once for the rest.
//!
//! Checks: stalled live run, provider cooling/degraded, `after`-held task whose
//! dependency is no longer failed, hub worker `/status` unreachable, hub lane
//! assigned but never picked up, finished task's pool slot left dirty, HTTP
//! listener not answering.
//!
//! Safe fixes: resume a stalled run once (interrupt + continue), release the
//! held task, ask the hub to reassign the lane (once), save leftovers and clean
//! the idle slot. Everything else is one Telegram alert plus, in hub mode, one
//! Tincan wake to the repo's `notify_agent`. Alerts are de-duplicated: a
//! problem alerts again only after a sweep where it was gone.
//!
//! The last sweep is stored in the `meta` table, so `atr doctor --live`
//! shows it without talking to serve. I/O sits behind [`Io`] so tests need no
//! network, Telegram, or live agent.

use crate::app::{InterruptOutcome, Shared};
use crate::config::Config;
use crate::db::{pid_alive, Db, Task, HUB_REASSIGN_MARK};
use crate::doctor::{Check, Report, Status};
use crate::hub_config::WorkerEntry;
use crate::util::ResultLogExt;
use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// `meta` key holding the last [`Sweep`] as JSON.
pub const LAST_META: &str = "selfcheck_last";
/// `meta` key: alert signatures already sent (cleared when a problem is gone).
const ALERTED_META: &str = "selfcheck_alerted";
/// `meta` key: tasks whose stall was already resumed once.
const STALL_META: &str = "selfcheck_stall_retried";

/// Every check name, in sweep order.
pub const CHECKS: &[&str] = &[
    "stall",
    "held",
    "provider",
    "worker",
    "assignment",
    "slot",
    "listener",
];

/// Message queued before a stall resume, so the resumed turn has a prompt.
pub const STALL_CONTINUE: &str =
    "atr self-check: the last turn made no progress for a long time and was stopped. \
     Continue the unfinished task from the current workspace state.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// One of [`CHECKS`].
    pub check: String,
    /// Task key, provider, worker, `repo#issue/lane`, or slot path.
    pub subject: String,
    /// GitHub `owner/name` or repo name when the finding belongs to a repo.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repo: String,
    pub detail: String,
    /// `fixed` (a safe action ran) or `alert` (needs a person).
    pub outcome: String,
}

impl Finding {
    fn sig(&self) -> String {
        format!("{}:{}", self.check, self.subject)
    }

    fn fixed(&self) -> bool {
        self.outcome == "fixed"
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Sweep {
    pub at: String,
    pub host: String,
    pub interval_secs: u64,
    pub fix: bool,
    pub findings: Vec<Finding>,
    /// Alerts sent by this sweep (new problems only).
    pub alerted: usize,
}

/// Side effects of a sweep. [`RealIo`] in serve, a mock in tests.
pub trait Io {
    /// A remote worker's `/status` JSON.
    fn worker_status(&self, w: &WorkerEntry) -> Result<Value>;
    /// `Some(false)` when this serve's HTTP listener does not answer;
    /// `None` when it cannot be checked (ephemeral port).
    fn listener_up(&self, cfg: &Config) -> Option<bool>;
    /// Stop the stalled run and resume its session with a continue prompt.
    /// `Ok(false)` = could not (provider cannot resume, nothing live).
    fn retry_stall(&self, key: &str) -> Result<bool>;
    fn telegram(&self, body: &str);
    fn wake(&self, agent: &str, message: &str) -> Result<()>;
}

pub struct RealIo {
    pub shared: Arc<Shared>,
    pub cfg: Config,
}

impl Io for RealIo {
    fn worker_status(&self, w: &WorkerEntry) -> Result<Value> {
        crate::hub::http_status(&w.status_url, Duration::from_secs(10))
    }

    fn listener_up(&self, cfg: &Config) -> Option<bool> {
        if !self
            .shared
            .http_bound
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Some(false);
        }
        probe_listen(&cfg.listen)
    }

    fn retry_stall(&self, key: &str) -> Result<bool> {
        let Some(task) = self.shared.db.get_task(key)? else {
            return Ok(false);
        };
        let resumable = task
            .provider
            .as_deref()
            .and_then(|p| self.cfg.provider(p))
            .is_some_and(crate::providers::supports_resume);
        if !resumable {
            return Ok(false);
        }
        if self.shared.db.pending_messages(key)?.is_empty() {
            self.shared
                .db
                .enqueue_message(key, STALL_CONTINUE, "selfcheck")?;
        }
        Ok(self.shared.interrupt_live(key)? == InterruptOutcome::Interrupted)
    }

    fn telegram(&self, body: &str) {
        crate::notify::notify(&self.cfg.telegram, body);
        crate::slack::send_unfiltered_alert(&self.cfg, body);
    }

    fn wake(&self, agent: &str, message: &str) -> Result<()> {
        crate::tincan::send_message(&self.cfg, agent, message, true)
    }
}

/// TCP connect to `listen` (a wildcard host is probed on loopback). `None`
/// for an unparsable address or port 0.
pub fn probe_listen(listen: &str) -> Option<bool> {
    let mut addr: SocketAddr = listen.to_socket_addrs().ok().and_then(|mut a| a.next())?;
    if addr.port() == 0 {
        return None;
    }
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    Some(TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok())
}

fn older_than(ts: &str, d: Duration) -> bool {
    let Some(t) = crate::rfc3339::parse(ts) else {
        return false;
    };
    Duration::try_from(Timestamp::now() - t).is_ok_and(|age| age >= d)
}

fn mins(d: Duration) -> u64 {
    d.as_secs().div_ceil(60)
}

fn load_set(db: &Db, key: &str) -> BTreeSet<String> {
    db.meta_get(key)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_set(db: &Db, key: &str, set: &BTreeSet<String>) {
    if let Ok(s) = serde_json::to_string(set) {
        db.meta_set(key, &s).or_log("db.meta_set");
    }
}

type CheckFn = fn(&mut Ctx) -> Result<()>;

struct Ctx<'a> {
    shared: &'a Shared,
    cfg: &'a Config,
    io: &'a dyn Io,
    tasks: Vec<Task>,
    out: Vec<Finding>,
}

impl Ctx<'_> {
    fn push(&mut self, check: &str, subject: &str, repo: &str, detail: String, fixed: bool) {
        let outcome = if fixed { "fixed" } else { "alert" };
        if fixed {
            tracing::info!(check, subject, %detail, "selfcheck fixed");
        } else {
            tracing::warn!(check, subject, %detail, "selfcheck alert");
        }
        self.out.push(Finding {
            check: check.into(),
            subject: subject.into(),
            repo: repo.into(),
            detail,
            outcome: outcome.into(),
        });
    }

    fn fix(&self) -> bool {
        self.cfg.selfcheck.fix
    }

    fn inflight(&self, key: &str) -> bool {
        crate::util::lock_or_recover(&self.shared.inflight).contains_key(key)
    }
}

/// One sweep: run every check, fix, alert new problems, store the result.
pub fn sweep(shared: &Shared, cfg: &Config, io: &dyn Io) -> Sweep {
    let tasks = shared.db.list_all_tasks().unwrap_or_default();
    let mut cx = Ctx {
        shared,
        cfg,
        io,
        tasks,
        out: Vec::new(),
    };
    let steps: [(&str, CheckFn); 7] = [
        ("stall", check_stall),
        ("held", check_held),
        ("provider", check_provider),
        ("worker", check_worker),
        ("assignment", check_assignment),
        ("slot", check_slot),
        ("listener", check_listener),
    ];
    for (name, f) in steps {
        if let Err(e) = f(&mut cx) {
            tracing::warn!(check = name, "selfcheck check failed: {e:#}");
        }
    }
    let findings = cx.out;
    if findings.iter().any(Finding::fixed) {
        shared.kick.notify_waiters();
    }
    let alerted = alert(shared, cfg, io, &findings);
    let s = Sweep {
        at: crate::db::now_rfc3339(),
        host: crate::selfheal::hostname(),
        interval_secs: cfg.selfcheck.interval.as_secs(),
        fix: cfg.selfcheck.fix,
        findings,
        alerted,
    };
    if let Ok(j) = serde_json::to_string(&s) {
        shared.db.meta_set(LAST_META, &j).or_log("db.meta_set");
    }
    s
}

/// A live (pid alive) serve-owned run whose last output or liveness touch is
/// older than `max(stall_after, provider heartbeat_timeout)`: the in-run
/// watchdog missed it. Resume once; a second stall alerts.
fn check_stall(cx: &mut Ctx) -> Result<()> {
    let db = &cx.shared.db;
    let mut retried = load_set(db, STALL_META);
    // Forget tasks that are no longer running so a later stall gets its one resume.
    retried.retain(|k| {
        cx.tasks
            .iter()
            .any(|t| &t.key == k && matches!(t.status.as_str(), "running" | "queued"))
    });
    let running: Vec<Task> = cx
        .tasks
        .iter()
        .filter(|t| t.status == "running" && crate::scheduler::serve_dispatches(&t.key))
        .cloned()
        .collect();
    for t in running {
        let Some(run) = db
            .open_run_for_task(&t.key)?
            .and_then(|id| db.run_by_id(id).ok().flatten())
        else {
            continue;
        };
        // A dead pid is the selfheal reaper's job.
        if !run.pid.filter(|p| *p > 0).is_some_and(pid_alive) {
            continue;
        }
        let hb = cx
            .cfg
            .provider(&run.provider)
            .map(|p| p.health.heartbeat_timeout)
            .unwrap_or_default();
        let limit = cx.cfg.selfcheck.stall_after.max(hb);
        let last = run.last_event_at.as_deref().unwrap_or(&run.started);
        if !older_than(last, limit) {
            continue;
        }
        let repo = t.repo.clone().unwrap_or_default();
        let base = format!(
            "no output for over {}m on {} (run {})",
            mins(limit),
            run.provider,
            run.id
        );
        if !cx.fix() {
            cx.push("stall", &t.key, &repo, base, false);
        } else if retried.contains(&t.key) {
            cx.push(
                "stall",
                &t.key,
                &repo,
                format!("{base}; already resumed once"),
                false,
            );
        } else {
            match cx.io.retry_stall(&t.key) {
                Ok(true) => {
                    retried.insert(t.key.clone());
                    cx.push(
                        "stall",
                        &t.key,
                        &repo,
                        format!("{base}; stopped and resumed once"),
                        true,
                    );
                }
                Ok(false) => cx.push(
                    "stall",
                    &t.key,
                    &repo,
                    format!("{base}; provider cannot resume"),
                    false,
                ),
                Err(e) => cx.push(
                    "stall",
                    &t.key,
                    &repo,
                    format!("{base}; resume failed: {e:#}"),
                    false,
                ),
            }
        }
    }
    save_set(db, STALL_META, &retried);
    Ok(())
}

/// `held` behind `after` deps that are no longer failed (retried, done, or
/// still running), for longer than `held_after`: put it back to `queued`.
fn check_held(cx: &mut Ctx) -> Result<()> {
    let held: Vec<Task> = cx
        .tasks
        .iter()
        .filter(|t| t.status == "held" && !t.deps.is_empty() && t.hold_reason.starts_with("after "))
        .cloned()
        .collect();
    for t in held {
        if matches!(
            crate::deps::decide(&cx.shared.db, &t)?,
            crate::deps::Decision::Held { .. }
        ) {
            continue;
        }
        if !older_than(&t.updated, cx.cfg.selfcheck.held_after) {
            continue;
        }
        let repo = t.repo.clone().unwrap_or_default();
        let base = format!(
            "held ({}) but its dependency is no longer failed",
            t.hold_reason
        );
        if cx.fix() {
            cx.shared.db.set_status(&t.key, "queued")?;
            cx.shared.db.clear_hold(&t.key)?;
            cx.push("held", &t.key, &repo, format!("{base}; released"), true);
        } else {
            cx.push("held", &t.key, &repo, base, false);
        }
    }
    Ok(())
}

/// Enabled provider in cooldown (limited) or marked degraded (failing).
fn check_provider(cx: &mut Ctx) -> Result<()> {
    let names: Vec<String> = cx
        .cfg
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| p.name.clone())
        .collect();
    for name in names {
        let (cooling, degraded) = cx.shared.db.provider_blocked(&name)?;
        let what = match (cooling, degraded) {
            (true, true) => "in cooldown and degraded",
            (true, false) => "in cooldown (limited)",
            (false, true) => "degraded (failing)",
            (false, false) => continue,
        };
        cx.push("provider", &name, "", what.to_string(), false);
    }
    Ok(())
}

/// Hub mode: a remote worker whose `/status` does not answer.
fn check_worker(cx: &mut Ctx) -> Result<()> {
    if !cx.cfg.hub.enabled {
        return Ok(());
    }
    let workers: Vec<WorkerEntry> = cx
        .cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local)
        .cloned()
        .collect();
    for w in workers {
        if let Err(e) = cx.io.worker_status(&w) {
            cx.push(
                "worker",
                &w.name,
                "",
                format!("no heartbeat: /status unreachable ({e:#})"),
                false,
            );
        }
    }
    Ok(())
}

/// Hub mode: a lane the hub assigned whose worker never showed a task for
/// `assign_after`. A remote lane not yet moved is marked for reassignment
/// (the hub moves it on its next poll); otherwise alert.
fn check_assignment(cx: &mut Ctx) -> Result<()> {
    if !cx.cfg.hub.enabled {
        return Ok(());
    }
    for mut lane in cx.shared.db.hub_active_lanes()? {
        if lane.intake.is_empty()
            || !lane.task_key.is_empty()
            || crate::db::reassign_mark(&lane.detail).is_some()
        {
            continue;
        }
        if !older_than(&lane.created, cx.cfg.selfcheck.assign_after) {
            continue;
        }
        let subject = if lane.lane.is_empty() {
            format!("{}#{}", lane.repo, lane.issue)
        } else {
            format!("{}#{}/{}", lane.repo, lane.issue, lane.lane)
        };
        let remote = cx
            .cfg
            .workers
            .iter()
            .find(|w| w.name == lane.worker)
            .is_some_and(|w| !w.local);
        let base = format!(
            "assigned to {} over {}m ago; no task picked it up",
            lane.worker,
            mins(cx.cfg.selfcheck.assign_after)
        );
        let repo = lane.repo.clone();
        if cx.fix() && remote && lane.tries == 0 {
            lane.detail = HUB_REASSIGN_MARK.into();
            cx.shared.db.hub_update_lane(&lane)?;
            cx.push(
                "assignment",
                &subject,
                &repo,
                format!("{base}; reassign requested"),
                true,
            );
        } else {
            let why = if !remote {
                "; local worker"
            } else if lane.tries > 0 {
                "; already moved once"
            } else {
                ""
            };
            cx.push("assignment", &subject, &repo, format!("{base}{why}"), false);
        }
    }
    Ok(())
}

/// Pool slot (`.atr/wt/...`) whose newest owner is done, failed, or
/// cancelled, untouched for `slot_idle`, with uncommitted changes. No live,
/// queued, held, idle, or in-flight task may use the path. Leftovers are
/// saved under `refs/atr/leftover/...` first.
fn check_slot(cx: &mut Ctx) -> Result<()> {
    let mut by_path: BTreeMap<String, Vec<&Task>> = BTreeMap::new();
    for t in &cx.tasks {
        if let Some(p) = t.worktree.as_deref().filter(|p| !p.is_empty()) {
            if crate::worktree::is_pool_worktree(Path::new(p)) {
                by_path.entry(p.to_string()).or_default().push(t);
            }
        }
    }
    let mut todo: Vec<(String, String, String)> = Vec::new();
    for (path, owners) in by_path {
        let busy = owners.iter().any(|t| {
            !matches!(t.status.as_str(), "done" | "failed" | "cancelled") || cx.inflight(&t.key)
        });
        if busy {
            continue;
        }
        let Some(newest) = owners.iter().max_by(|a, b| a.updated.cmp(&b.updated)) else {
            continue;
        };
        if !older_than(&newest.updated, cx.cfg.selfcheck.slot_idle) {
            continue;
        }
        if !Path::new(&path).is_dir() || !crate::worktree::is_dirty(Path::new(&path)) {
            continue;
        }
        todo.push((
            path,
            newest.key.clone(),
            newest.repo.clone().unwrap_or_default(),
        ));
    }
    for (path, key, repo) in todo {
        let base = format!("idle slot of {key} has uncommitted changes");
        if !cx.fix() {
            cx.push("slot", &path, &repo, base, false);
            continue;
        }
        match crate::worktree::clean_idle_slot(Path::new(&path)) {
            Ok(saved) => {
                let kept = saved
                    .map(|r| format!(" (saved as {r})"))
                    .unwrap_or_default();
                cx.push("slot", &path, &repo, format!("{base}; cleaned{kept}"), true);
            }
            Err(e) => cx.push(
                "slot",
                &path,
                &repo,
                format!("{base}; clean failed: {e:#}"),
                false,
            ),
        }
    }
    Ok(())
}

fn check_listener(cx: &mut Ctx) -> Result<()> {
    if cx.io.listener_up(cx.cfg) == Some(false) {
        let listen = cx.cfg.listen.clone();
        cx.push(
            "listener",
            &listen,
            "",
            format!("HTTP listener {listen} does not answer"),
            false,
        );
    }
    Ok(())
}

fn alert_line(f: &Finding) -> String {
    format!("- {} {}: {}", f.check, f.subject, f.detail)
}

/// Send one Telegram message (and, in hub mode, one wake per notify agent)
/// for problems not alerted before. Returns how many were new.
fn alert(shared: &Shared, cfg: &Config, io: &dyn Io, findings: &[Finding]) -> usize {
    let prev = load_set(&shared.db, ALERTED_META);
    let open: Vec<&Finding> = findings.iter().filter(|f| !f.fixed()).collect();
    let now: BTreeSet<String> = open.iter().map(|f| f.sig()).collect();
    save_set(&shared.db, ALERTED_META, &now);
    let new: Vec<&Finding> = open
        .into_iter()
        .filter(|f| !prev.contains(&f.sig()))
        .collect();
    if new.is_empty() || !cfg.selfcheck.alert {
        return 0;
    }
    let lines: Vec<String> = new.iter().map(|f| alert_line(f)).collect();
    let body = format!(
        "self-check: {} problem(s) need a look\n{}",
        new.len(),
        lines.join("\n")
    );
    io.telegram(&body);
    if cfg.hub.enabled && cfg.notify.tincan.enabled {
        let mut by_agent: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for f in &new {
            let agent = if f.repo.is_empty() {
                cfg.hub.notify_agent.clone()
            } else {
                cfg.hub_notify_agent(&f.repo)
            };
            if !agent.trim().is_empty() {
                by_agent.entry(agent).or_default().push(alert_line(f));
            }
        }
        for (agent, lines) in by_agent {
            let msg = format!("atr self-check needs a look:\n{}", lines.join("\n"));
            if let Err(e) = io.wake(&agent, &msg) {
                tracing::warn!(%agent, "selfcheck wake failed: {e:#}");
            }
        }
    }
    new.len()
}

/// Serve loop. First sweep one minute after start, then every `interval`.
pub async fn run_loop(shared: Arc<Shared>) {
    let mut first = true;
    loop {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        let wait = if !cfg.selfcheck.enabled {
            Duration::from_secs(60)
        } else if first {
            cfg.selfcheck.interval.min(Duration::from_secs(60))
        } else {
            cfg.selfcheck.interval
        };
        tokio::time::sleep(wait.max(Duration::from_secs(1))).await;
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        if !cfg.selfcheck.enabled {
            continue;
        }
        first = false;
        let s = shared.clone();
        let res = tokio::task::spawn_blocking(move || {
            let io = RealIo {
                shared: s.clone(),
                cfg: cfg.clone(),
            };
            sweep(&s, &cfg, &io)
        })
        .await;
        match res {
            Ok(s) => tracing::info!(
                findings = s.findings.len(),
                alerted = s.alerted,
                "selfcheck sweep"
            ),
            Err(e) => tracing::warn!("selfcheck sweep panicked: {e}"),
        }
    }
}

pub fn last_sweep(db: &Db) -> Option<Sweep> {
    db.meta_get(LAST_META)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// `atr doctor --live`: freshness of the last sweep, a listener probe from
/// this CLI, and one line per check from the last sweep.
pub fn live_report(cfg: &Config, db: &Db) -> Report {
    let mut checks = Vec::new();
    let sc = &cfg.selfcheck;
    let last = last_sweep(db);
    let sweep_check = match (&last, sc.enabled) {
        (_, false) => Check {
            name: "self-check".into(),
            status: Status::Warn,
            detail: "disabled ([selfcheck] enabled = false)".into(),
            hint: None,
        },
        (None, true) => Check {
            name: "self-check".into(),
            status: Status::Warn,
            detail: "no sweep recorded yet".into(),
            hint: Some("atr serve runs the first sweep a minute after start".into()),
        },
        (Some(s), true) => {
            let stale = sc.interval * 2 + Duration::from_secs(60);
            let age = crate::rfc3339::parse(&s.at)
                .and_then(|t| Duration::try_from(Timestamp::now() - t).ok());
            let ago = age
                .map(|a| format!("{}m ago", a.as_secs() / 60))
                .unwrap_or_else(|| "unknown age".into());
            let fixed = s.findings.iter().filter(|f| f.fixed()).count();
            let open = s.findings.len() - fixed;
            let detail = format!(
                "last sweep {} ({ago}) on {}; every {}m; fix={}; {fixed} fixed, {open} open",
                s.at,
                s.host,
                mins(sc.interval),
                if s.fix { "on" } else { "off" }
            );
            if age.is_none_or(|a| a > stale) {
                Check {
                    name: "self-check".into(),
                    status: Status::Fail,
                    detail: format!("stale: {detail}"),
                    hint: Some("atr serve is down or its self-check loop stopped".into()),
                }
            } else {
                Check {
                    name: "self-check".into(),
                    status: Status::Ok,
                    detail,
                    hint: None,
                }
            }
        }
    };
    checks.push(sweep_check);
    match probe_listen(&cfg.listen) {
        Some(true) => checks.push(Check {
            name: "listener".into(),
            status: Status::Ok,
            detail: format!("{} answers", cfg.listen),
            hint: None,
        }),
        Some(false) => checks.push(Check {
            name: "listener".into(),
            status: Status::Fail,
            detail: format!("{} does not answer", cfg.listen),
            hint: Some("is atr serve running? atr service status".into()),
        }),
        None => {}
    }
    if let Some(s) = &last {
        for name in CHECKS.iter().filter(|c| **c != "listener") {
            let mine: Vec<&Finding> = s.findings.iter().filter(|f| f.check == *name).collect();
            let open: Vec<&Finding> = mine.iter().copied().filter(|f| !f.fixed()).collect();
            let detail = if mine.is_empty() {
                "none".to_string()
            } else {
                mine.iter()
                    .map(|f| format!("{} [{}]: {}", f.subject, f.outcome, f.detail))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            checks.push(Check {
                name: format!("self-check {name}"),
                status: if open.is_empty() {
                    Status::Ok
                } else {
                    Status::Warn
                },
                detail,
                hint: None,
            });
        }
    }
    let problems = checks.iter().filter(|c| c.status != Status::Ok).count();
    Report { checks, problems }
}

#[cfg(test)]
mod tests;

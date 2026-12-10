//! Worker -> hub push (#211): task reports and a periodic heartbeat.
//!
//! A worker with `[hub_report] hub_url` POSTs a small JSON report to the
//! hub's `POST /hub/report`: at once when one of its tasks is queued, starts,
//! finishes or fails, and every `heartbeat_interval` otherwise. The hub
//! stores the last report per worker (`hub_heartbeats`) and, when a report
//! carries a task event, reads that worker's `/status` right away instead of
//! waiting for `[hub] status_poll_interval`.
//!
//! A report is a doorbell, not a verdict: lane outcomes still come only from
//! the worker's `/status`. So a forged report can make the hub poll early and
//! show a wrong heartbeat age, and nothing else; no token crosses hosts and
//! the hub gains no write path to a worker.
//!
//! A single process that is both hub and worker (`local = true`) delivers the
//! same report in process, with no HTTP.

use crate::app::Shared;
use crate::config::Config;
use crate::db::{HubHeartbeat, TaskReportRow};
use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// The hub route workers POST to.
pub const ROUTE: &str = "/hub/report";
/// Largest report body the hub accepts. A full report (every queued event
/// and running key at its longest) stays under it.
pub const MAX_BODY: usize = 64 * 1024;
/// How often the worker looks at its own task table for a change.
const TICK: Duration = Duration::from_secs(2);
/// HTTP budget for one report.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest wait before a failed report is tried again.
const RETRY_MAX: Duration = Duration::from_secs(15);
/// Task events kept while the hub is unreachable (oldest dropped first).
const MAX_QUEUED_EVENTS: usize = 100;
/// Running task keys carried by one heartbeat.
const MAX_RUNNING_KEYS: usize = 50;
const MAX_KEY_BYTES: usize = 200;
const MAX_NOTE_BYTES: usize = 300;
/// `meta` key: the worker's last delivery state, for `atr doctor`.
const META_STATE: &str = "hub_report_state";

/// A worker silent for this long is treated as "reporting turned off", not
/// as a fault, by `atr doctor`.
const QUIET_AFTER_SECS: u64 = 24 * 3600;

pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
const MIN_INTERVAL: Duration = Duration::from_secs(5);
const MAX_INTERVAL: Duration = Duration::from_secs(600);

/// Task report kinds. `queue`: the task is waiting when the worker looks. The
/// first report for a new task (`queue`, or `start` when an idle worker began
/// it inside the same look) is the lane's ack.
pub const KINDS: [&str; 4] = ["queue", "start", "finish", "fail"];

// ------------------------------------------------------------- settings

/// `[hub_report]` as written. Off unless `hub_url` is set.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RawHubReport {
    /// Base URL of the hub's HTTP listener, for example
    /// `https://mini.example.ts.net` or `http://127.0.0.1:7421`.
    #[serde(default)]
    pub hub_url: String,
    /// This host's `[[worker]]` name in the hub's config.
    #[serde(default)]
    pub worker: String,
    /// Time between heartbeats. Default `30s` (5s to 10m).
    #[serde(default)]
    pub heartbeat_interval: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Empty = this host does not report over HTTP.
    pub hub_url: String,
    pub worker: String,
    pub heartbeat_interval: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hub_url: String::new(),
            worker: String::new(),
            heartbeat_interval: DEFAULT_INTERVAL,
        }
    }
}

pub fn parse_settings(raw: RawHubReport) -> Result<Settings> {
    let heartbeat_interval = if raw.heartbeat_interval.trim().is_empty() {
        DEFAULT_INTERVAL
    } else {
        let d = crate::duration::parse_duration(&raw.heartbeat_interval)
            .context("[hub_report] heartbeat_interval")?;
        if d < MIN_INTERVAL || d > MAX_INTERVAL {
            bail!("[hub_report] heartbeat_interval must be between 5s and 10m");
        }
        d
    };
    let written = raw.hub_url.trim();
    let worker = raw.worker.trim().to_string();
    if written.is_empty() {
        return Ok(Settings {
            hub_url: String::new(),
            worker,
            heartbeat_interval,
        });
    }
    let (scheme, rest) = if let Some(r) = written.strip_prefix("https://") {
        ("https://", r)
    } else if let Some(r) = written.strip_prefix("http://") {
        ("http://", r)
    } else {
        bail!("[hub_report] hub_url must start with http:// or https://");
    };
    // The base URL or the full route, with or without a trailing slash.
    let rest = rest.trim_end_matches('/');
    let rest = rest
        .strip_suffix(ROUTE)
        .unwrap_or(rest)
        .trim_end_matches('/');
    let url = format!("{scheme}{rest}");
    // No userinfo, query or fragment: the URL is shown in `/status` and logs.
    if rest.is_empty()
        || rest.starts_with('/')
        || rest
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '@' | '?' | '#'))
    {
        bail!("[hub_report] hub_url must be a plain base URL (host, optional port and path; no user, query or fragment)");
    }
    if !crate::config::valid_repo_name(&worker) {
        bail!("[hub_report] worker must be this host's [[worker]] name on the hub (letters, digits, '-' or '_')");
    }
    Ok(Settings {
        hub_url: url,
        worker,
        heartbeat_interval,
    })
}

/// Where this process sends its reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `[hub_report] hub_url`: POST to another atr.
    Http { url: String, worker: String },
    /// This process is the hub and its own `local = true` worker.
    Local { worker: String },
}

impl Target {
    pub fn worker(&self) -> &str {
        match self {
            Target::Http { worker, .. } | Target::Local { worker } => worker,
        }
    }
}

pub fn target(cfg: &Config) -> Option<Target> {
    if !cfg.hub_report.hub_url.is_empty() {
        return Some(Target::Http {
            url: format!("{}{ROUTE}", cfg.hub_report.hub_url),
            worker: cfg.hub_report.worker.clone(),
        });
    }
    if !cfg.hub.enabled {
        return None;
    }
    cfg.workers
        .iter()
        .find(|w| w.local && w.enabled)
        .map(|w| Target::Local {
            worker: w.name.clone(),
        })
}

// ----------------------------------------------------------------- wire

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub worker: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub interval_secs: u64,
    /// First report after the worker started (or was pointed at this hub).
    #[serde(default)]
    pub boot: bool,
    #[serde(default)]
    pub heartbeat: Beat,
    #[serde(default)]
    pub events: Vec<TaskEvent>,
}

/// What the worker says about itself in every report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Beat {
    /// Task keys with a live run.
    #[serde(default)]
    pub running: Vec<String>,
    #[serde(default)]
    pub queued: u64,
    #[serde(default)]
    pub held: u64,
    #[serde(default)]
    pub intake_paused: bool,
    /// The worker's `/status` `host.slots` object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEvent {
    /// One of [`KINDS`].
    pub kind: String,
    /// Task key on the worker.
    pub task: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub issue: Option<i64>,
    /// Worker clock, RFC 3339.
    #[serde(default)]
    pub at: String,
    /// Repo owner agent for an owned `needs_attention` task; empty otherwise.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    /// One-line note for the hub to send to `owner` (at most 300 bytes).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

// ------------------------------------------------- worker: what changed

/// What the reporter remembered of one task at its last look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    status: String,
    last_run: i64,
}

pub type Snapshot = HashMap<String, Seen>;

/// Top-level work tasks only: no plan/reflect/review helpers, no compare
/// arms, no chat sessions (they flip between running and waiting per message).
pub fn reportable(row: &TaskReportRow) -> bool {
    (row.role.is_empty() || row.role == "worker")
        && row.parent.is_empty()
        && !crate::telegram::is_assistant_key(&row.key)
        && !crate::tui::is_tui_key(&row.key)
}

fn terminal(status: &str) -> bool {
    matches!(
        status,
        "done" | "waiting" | "failed" | "needs_attention" | "cancelled"
    )
}

/// The report kind for a task that is now in `status`. `last_outcome` is the
/// outcome of its last finished run; the hub reads `done`/`waiting` the same
/// way (`hub::lane_outcome`). `None` for a status the hub does not act on.
pub fn kind_for(status: &str, last_outcome: Option<&str>) -> Option<&'static str> {
    match status {
        "queued" | "held" => Some("queue"),
        "running" => Some("start"),
        "failed" | "needs_attention" | "cancelled" => Some("fail"),
        "done" | "waiting" => Some(
            if last_outcome.is_some_and(|o| crate::hub::is_fail_outcome(o.trim())) {
                "fail"
            } else {
                "finish"
            },
        ),
        _ => None,
    }
}

/// Compare the task table with the last look. `prev = None` is the first look
/// after start: it only sets the baseline (the `boot` report makes the hub
/// read `/status` anyway). A task that ran again between two looks and ended
/// in the same status is still reported, through its newer run id.
pub fn diff(
    prev: Option<&Snapshot>,
    rows: &[TaskReportRow],
    last_outcome: &dyn Fn(&str) -> Option<String>,
    now: &str,
) -> (Snapshot, Vec<TaskEvent>) {
    let mut next = Snapshot::with_capacity(rows.len());
    let mut events = Vec::new();
    for row in rows.iter().filter(|r| reportable(r)) {
        let seen = Seen {
            status: row.status.clone(),
            last_run: row.last_run,
        };
        let changed = match prev.map(|p| p.get(&row.key)) {
            None => false,
            Some(None) => true,
            Some(Some(old)) => {
                old.status != seen.status
                    || (old.last_run != seen.last_run && terminal(&seen.status))
            }
        };
        if changed {
            let outcome = terminal(&row.status)
                .then(|| last_outcome(&row.key))
                .flatten();
            if let Some(kind) = kind_for(&row.status, outcome.as_deref()) {
                events.push(TaskEvent {
                    kind: kind.to_string(),
                    task: clip(&row.key),
                    status: clip(&row.status),
                    repo: clip(&row.repo),
                    issue: row.issue,
                    at: now.to_string(),
                    owner: String::new(),
                    note: String::new(),
                });
            }
        }
        next.insert(row.key.clone(), seen);
    }
    events.sort_by(|a, b| a.task.cmp(&b.task));
    (next, events)
}

// ------------------------------------------------------ worker: sending

/// Worker-side reporter state between ticks.
#[derive(Default)]
pub struct Reporter {
    target: Option<Target>,
    prev: Option<Snapshot>,
    queue: Vec<TaskEvent>,
    booted: bool,
    last_attempt: Option<Instant>,
    last_ok: Option<Instant>,
    /// RFC 3339 of the last delivered report; empty = none yet.
    last_ok_at: String,
    failures: u32,
    /// Kept task events given up (oldest first, over [`MAX_QUEUED_EVENTS`])
    /// since the hub last answered.
    dropped: usize,
    /// What the hub last said about draining this worker; `None` = it never
    /// said (no answer yet, or a hub older than #242).
    drain: Option<bool>,
}

/// The one warning of an outage, written at the first failed report. It
/// carries no count (#248): the events of the outage are still to come, so a
/// number here was stale at once. [`recovered_line`] has the count.
fn outage_line(error: &str) -> String {
    format!(
        "hub report failed: keeping task events from now on (up to {MAX_QUEUED_EVENTS}) \
         and retrying: {error}"
    )
}

/// The one line that ends an outage: how many kept task events the report
/// the hub just answered carried, and how many were given up before it.
fn recovered_line(sent: usize, dropped: usize) -> String {
    let mut line = format!("hub report: the hub answers again, sent {sent} kept event(s)");
    if dropped > 0 {
        line.push_str(&format!(
            "; {dropped} older event(s) were dropped (at most {MAX_QUEUED_EVENTS} are kept)"
        ));
    }
    line
}

impl Reporter {
    /// Look at the task table once. Returns the report to send now, if one is
    /// due: a task event is waiting, the heartbeat interval has passed, or
    /// nothing was sent yet. A failed report is retried after a short wait.
    pub fn step(&mut self, shared: &Shared, cfg: &Config, target: &Target) -> Option<Report> {
        if self.target.as_ref() != Some(target) {
            *self = Reporter {
                target: Some(target.clone()),
                ..Reporter::default()
            };
        }
        let rows = match shared.db.task_report_rows() {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("hub report: task read failed: {e:#}");
                return None;
            }
        };
        let now = crate::db::now_rfc3339();
        let (next, mut events) = diff(
            self.prev.as_ref(),
            &rows,
            &|key| shared.db.last_run_outcome(key).ok().flatten(),
            &now,
        );
        if matches!(target, Target::Http { .. }) {
            enrich_owner_events(shared, cfg, target.worker(), &mut events);
        }
        self.prev = Some(next);
        self.queue.extend(events);
        if self.queue.len() > MAX_QUEUED_EVENTS {
            let drop = self.queue.len() - MAX_QUEUED_EVENTS;
            self.queue.drain(..drop);
            if self.dropped == 0 {
                tracing::warn!(
                    "hub report: more than {MAX_QUEUED_EVENTS} task events are waiting for \
                     the hub, dropping the oldest"
                );
            }
            self.dropped += drop;
        }
        let interval = cfg.hub_report.heartbeat_interval;
        let retry = interval.min(RETRY_MAX);
        let due = match (self.last_attempt, self.last_ok) {
            (None, _) => true,
            // The last report failed: wait `retry`, whatever is queued.
            (Some(at), _) if self.failures > 0 => at.elapsed() >= retry,
            (Some(_), Some(ok)) => !self.queue.is_empty() || ok.elapsed() >= interval,
            (Some(at), None) => at.elapsed() >= retry,
        };
        if !due {
            return None;
        }
        self.last_attempt = Some(Instant::now());
        Some(Report {
            worker: target.worker().to_string(),
            version: crate::VERSION.to_string(),
            interval_secs: interval.as_secs(),
            boot: !self.booted,
            heartbeat: beat(shared, cfg, &rows),
            events: self.queue.clone(),
        })
    }

    /// Record how the report from [`Self::step`] went. `sent` is how many
    /// task events it carried; they leave the queue only on success.
    pub fn settle(&mut self, shared: &Shared, sent: usize, result: &Result<Value>) {
        let target = self.target.clone();
        let was_failing = self.failures > 0;
        match result {
            Ok(reply) => {
                let sent = sent.min(self.queue.len());
                self.queue.drain(..sent);
                self.drain = reply.get("drain").and_then(Value::as_bool);
                self.booted = true;
                self.last_ok = Some(Instant::now());
                self.last_ok_at = crate::db::now_rfc3339();
                self.failures = 0;
                if was_failing {
                    tracing::info!("{}", recovered_line(sent, self.dropped));
                }
                self.dropped = 0;
            }
            Err(e) => {
                self.failures = self.failures.saturating_add(1);
                if was_failing {
                    tracing::debug!(
                        "hub report failed again ({} task event(s) kept so far): {e:#}",
                        self.queue.len()
                    );
                } else {
                    tracing::warn!("{}", outage_line(&format!("{e:#}")));
                }
            }
        }
        let link = Link {
            target: target.as_ref().map(describe).unwrap_or_default(),
            worker: target
                .as_ref()
                .map(|t| t.worker().to_string())
                .unwrap_or_default(),
            last_ok: self.last_ok_at.clone(),
            last_error: match result {
                Ok(_) => String::new(),
                Err(e) => crate::util::truncate_utf8(&format!("{e:#}"), 300).to_string(),
            },
            failures: self.failures,
            pending_events: self.queue.len(),
            drain: self.drain,
        };
        // In the state db, not in memory: `atr status` and `atr doctor` are
        // other processes and must see the same delivery state as `/status`.
        if let Ok(text) = serde_json::to_string(&link) {
            let _ = shared.db.meta_set(META_STATE, &text);
        }
    }
}

fn describe(t: &Target) -> String {
    match t {
        Target::Http { url, .. } => url.clone(),
        Target::Local { .. } => "this process".to_string(),
    }
}

fn clip(s: &str) -> String {
    crate::util::truncate_utf8(s, MAX_KEY_BYTES).to_string()
}

/// [`clip`] for text another host sent: control characters (a newline in a
/// "task key" would forge a log or status line) become `?`.
fn clean(s: &str) -> String {
    clip(s.trim())
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn clean_note(s: &str) -> String {
    let flat: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    crate::util::truncate_utf8(flat.trim(), MAX_NOTE_BYTES).to_string()
}

/// The note names the worker's owner. The hub asks its own agent, so the
/// line the owner reads names that agent.
fn note_for_hub_owner(note: &str, owner: &str) -> String {
    let Some(start) = note.find("owner=") else {
        return note.to_string();
    };
    let value_at = start + "owner=".len();
    let end = note[value_at..]
        .find(char::is_whitespace)
        .map(|i| value_at + i)
        .unwrap_or(note.len());
    if note[value_at..end] == *owner {
        return note.to_string();
    }
    let mut out = String::with_capacity(note.len() + owner.len());
    out.push_str(&note[..value_at]);
    out.push_str(owner);
    out.push_str(&note[end..]);
    out
}

fn enrich_owner_events(shared: &Shared, cfg: &Config, worker: &str, events: &mut [TaskEvent]) {
    for ev in events.iter_mut().filter(|e| e.status == "needs_attention") {
        let Ok(Some(t)) = shared.db.get_task(&ev.task) else {
            continue;
        };
        // Shadow tasks are not pinged. Leave `owner` empty so the hub
        // does not forward a note (the report row has no shadow flag).
        if t.shadow {
            continue;
        }
        let stored = shared
            .db
            .meta_get(&format!("{}{}", crate::notify::ATTENTION_CLASS_META, t.key))
            .ok()
            .flatten();
        let (Some(owner), class) =
            crate::notify::task_sent_back_to_with(cfg, &t, stored.as_deref())
        else {
            continue;
        };
        let repo_entry = cfg.repo_for_task(&t);
        if let Some(r) = &repo_entry {
            let repo_id = if !r.github.is_empty() {
                r.github.as_str()
            } else {
                r.name.as_str()
            };
            ev.repo = clip(repo_id);
        }
        ev.owner = clip(&owner);
        let mut msg = format!(
            "atr needs_attention {} owner={owner} class={class} worker={worker}",
            ev.task
        );
        if !ev.repo.is_empty() {
            msg.push_str(&format!(" repo={}", ev.repo));
        }
        if let Some(n) = t.issue {
            msg.push_str(&format!(" issue={n}"));
        }
        let pr = t.result_pr_url.trim();
        if !pr.is_empty() {
            msg.push_str(&format!(" pr={pr}"));
        }
        let why = crate::status::first_line(&t.result_text, 120);
        if !why.is_empty() {
            msg.push_str(&format!(": {why}"));
        }
        let redacted = crate::github_auth::redact_secrets(&msg);
        ev.note = clean_note(&redacted);
    }
}

fn notify_hub_owners(
    shared: &Shared,
    cfg: &Config,
    worker: &crate::hub_config::WorkerEntry,
    events: &[&TaskEvent],
) -> Result<()> {
    if worker.local {
        return Ok(());
    }
    for e in events.iter().filter(|e| e.status == "needs_attention") {
        // A non-empty owner is the worker's signal that this needs_attention
        // was sent back. The agent is this hub's `[[repo]] owner`, never the
        // name the worker put on the event.
        if clean(&e.owner).is_empty() {
            continue;
        }
        let repo = clean(&e.repo);
        let task_key = clean(&e.task);
        let Some(owner) = cfg.repo_owner_for(&repo, &task_key) else {
            continue;
        };
        let at = clean(&e.at);
        let meta_key = format!("hub_owner_notified:{}:{task_key}", worker.name);
        if !at.is_empty()
            && shared.db.meta_get(&meta_key).ok().flatten().as_deref() == Some(at.as_str())
        {
            continue;
        }
        let note = clean_note(&e.note);
        let msg = if note.is_empty() {
            format!(
                "atr needs_attention {task_key} owner={owner} worker={}",
                worker.name
            )
        } else {
            note_for_hub_owner(&note, &owner)
        };
        // Wait for Tincan. The worker drops the event on HTTP 200, and a
        // needs_attention that stays in that status is not reported again.
        crate::tincan::send_message(cfg, &owner, &msg, true)
            .with_context(|| format!("hub owner ping {task_key} from {}", worker.name))?;
        if !at.is_empty() {
            let _ = shared.db.meta_set(&meta_key, &at);
        }
    }
    Ok(())
}

fn beat(shared: &Shared, cfg: &Config, rows: &[TaskReportRow]) -> Beat {
    let mut running: Vec<String> = crate::util::lock_or_recover(&shared.inflight)
        .keys()
        .cloned()
        .collect();
    running.sort();
    let slots = crate::slots::live_counts(cfg, &shared.db, running.iter().map(String::as_str))
        .to_json(&cfg.host);
    running.truncate(MAX_RUNNING_KEYS);
    let count = |s: &str| rows.iter().filter(|r| r.status == s).count() as u64;
    Beat {
        running,
        queued: count("queued"),
        held: count("held"),
        intake_paused: shared.intake_paused.load(Ordering::Relaxed),
        slots: Some(slots),
    }
}

/// POST one report. No redirects: a report goes to the configured hub only.
pub fn post(url: &str, report: &Report) -> Result<Value> {
    let resp = ureq::AgentBuilder::new()
        .timeout(SEND_TIMEOUT)
        .redirects(0)
        .build()
        .post(url)
        .send_json(report);
    match resp {
        Ok(r) if r.status() == 200 => Ok(r.into_json().unwrap_or(Value::Null)),
        Ok(r) => bail!("POST {url}: HTTP {}", r.status()),
        Err(ureq::Error::Status(code, r)) => {
            let body: Value = r.into_json().unwrap_or(Value::Null);
            let why = body.get("error").and_then(|e| e.as_str()).unwrap_or("");
            bail!("POST {url}: HTTP {code} {why}")
        }
        Err(e) => bail!("POST {url}: {e}"),
    }
}

fn deliver(shared: &Shared, target: &Target, report: Report) -> Result<Value> {
    match target {
        Target::Http { url, .. } => post(url, &report),
        Target::Local { .. } => {
            let reply = receive(shared, report);
            if reply.code == 200 {
                Ok(reply.body)
            } else {
                bail!(
                    "hub refused the report: {}",
                    reply
                        .body
                        .get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("")
                )
            }
        }
    }
}

/// The worker's background loop. Idle unless this host reports to a hub
/// (`[hub_report] hub_url`) or is a hub with a `local = true` worker.
/// `hub_here` is whether this process also runs the hub loop: a
/// `--role worker` process never reports in process, even when its config
/// still carries a `[hub]` table, because no hub loop would hear it.
pub async fn report_loop(shared: Arc<Shared>, hub_here: bool) {
    let mut rep = Reporter::default();
    loop {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        let tgt = target(&cfg).filter(|t| hub_here || matches!(t, Target::Http { .. }));
        let Some(tgt) = tgt else {
            if rep.target.is_some() {
                rep = Reporter::default();
                let _ = shared.db.meta_set(META_STATE, "");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        };
        let s = shared.clone();
        let step = tokio::task::spawn_blocking(move || {
            let report = rep.step(&s, &cfg, &tgt);
            if let Some(report) = report {
                let sent = report.events.len();
                let result = deliver(&s, &tgt, report);
                rep.settle(&s, sent, &result);
            }
            rep
        })
        .await;
        rep = match step {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("hub report tick panicked: {e}");
                Reporter::default()
            }
        };
        tokio::time::sleep(TICK).await;
    }
}

// ------------------------------------------------------ runtime (Shared)

/// The worker's delivery state, for `/status` and `atr doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// Where reports go; empty = this host does not report.
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub worker: String,
    /// RFC 3339; empty = the hub never answered.
    #[serde(default)]
    pub last_ok: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub failures: u32,
    #[serde(default)]
    pub pending_events: usize,
    /// The hub's last word on draining this worker (`[[worker]] drain` in the
    /// hub's config). `None` = the hub never said.
    #[serde(default)]
    pub drain: Option<bool>,
}

/// How this host's reports to its hub are going, from the state db (the
/// reporter in `atr serve` writes it after every attempt). `None` when this
/// host does not report. A record left by another target is ignored.
pub fn delivery(cfg: &Config, db: &crate::db::Db) -> Option<Link> {
    let tgt = target(cfg)?;
    let stored: Option<Link> = db
        .meta_get(META_STATE)
        .ok()
        .flatten()
        .and_then(|t| serde_json::from_str(&t).ok());
    Some(
        stored
            .filter(|l| l.target == describe(&tgt) && l.worker == tgt.worker())
            .unwrap_or_else(|| Link {
                target: describe(&tgt),
                worker: tgt.worker().to_string(),
                ..Link::default()
            }),
    )
}

/// Per-process state on a hub: the "a worker reported" flag the hub loop
/// waits on.
#[derive(Default)]
pub struct Runtime {
    pushed: AtomicBool,
    wake: tokio::sync::Notify,
}

impl Runtime {
    /// A worker reported a task event: the hub loop should read `/status` now.
    pub fn push(&self) {
        self.pushed.store(true, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// True once per [`Self::push`] (several pushes fold into one).
    pub fn take_pushed(&self) -> bool {
        self.pushed.swap(false, Ordering::SeqCst)
    }

    /// A push the hub loop has not taken yet.
    pub fn is_pending(&self) -> bool {
        self.pushed.load(Ordering::SeqCst)
    }

    /// Resolves at the next [`Self::push`] (or at once if one is pending).
    pub async fn pushed(&self) {
        self.wake.notified().await
    }
}

// --------------------------------------------------------- hub: receive

pub struct Reply {
    pub code: u16,
    pub body: Value,
}

fn refuse(code: u16, error: &str) -> Reply {
    Reply {
        code,
        body: json!({"ok": false, "error": error}),
    }
}

/// Take one report on the hub: store the heartbeat and, when it carries a
/// task event (or is the worker's first report), ask the hub loop for an
/// outcome pass now. Nothing in the report decides a lane.
pub fn receive(shared: &Shared, report: Report) -> Reply {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if !cfg.hub.enabled {
        return refuse(404, "this atr is not a hub ([hub] enabled is off)");
    }
    let Some(worker) = cfg.workers.iter().find(|w| w.name == report.worker) else {
        return refuse(
            404,
            "unknown worker: [hub_report] worker must be a [[worker]] name in the hub's config",
        );
    };
    let events: Vec<&TaskEvent> = report
        .events
        .iter()
        .filter(|e| KINDS.contains(&e.kind.as_str()) && !e.task.trim().is_empty())
        .collect();
    let mut beat = report.heartbeat.clone();
    beat.running.truncate(MAX_RUNNING_KEYS);
    for k in &mut beat.running {
        *k = clean(k);
    }
    // `slots` is the worker's own JSON: keep it only when it is small.
    if beat
        .slots
        .as_ref()
        .is_some_and(|s| s.to_string().len() > 1024)
    {
        beat.slots = None;
    }
    let now = crate::db::now_rfc3339();
    let last = events.last();
    let row = HubHeartbeat {
        worker: worker.name.clone(),
        at: now.clone(),
        version: crate::util::truncate_utf8(&clean(&report.version), 40).to_string(),
        interval_secs: report.interval_secs.min(MAX_INTERVAL.as_secs()) as i64,
        running: beat.running.len() as i64,
        queued: beat.queued.min(1_000_000) as i64,
        detail: serde_json::to_string(&beat).unwrap_or_default(),
        last_event: last
            .map(|e| format!("{} {}", e.kind, clean(&e.task)))
            .unwrap_or_default(),
        last_event_at: if last.is_some() { now } else { String::new() },
        reports: 0,
    };
    if let Err(e) = shared.db.hub_record_heartbeat(&row) {
        tracing::warn!(worker = %worker.name, "hub: heartbeat not stored: {e:#}");
        return refuse(500, "the hub could not store the report");
    }
    for e in &events {
        tracing::info!(
            worker = %worker.name,
            kind = %e.kind,
            task = %clean(&e.task),
            "hub: worker report"
        );
    }
    if let Err(e) = notify_hub_owners(shared, &cfg, worker, &events) {
        tracing::warn!(worker = %worker.name, "hub: owner ping failed: {e:#}");
        return refuse(
            503,
            "the hub could not send the needs_attention note; the worker should retry",
        );
    }
    let poll = !events.is_empty() || report.boot;
    if poll {
        shared.hub_link.push();
    } else {
        tracing::debug!(worker = %worker.name, "hub: heartbeat");
    }
    let open_lanes = shared
        .db
        .hub_active_lanes()
        .map(|l| l.iter().filter(|l| l.worker == worker.name).count())
        .unwrap_or(0);
    Reply {
        code: 200,
        body: json!({
            "ok": true,
            "worker": worker.name,
            "hub_version": crate::VERSION,
            "events": events.len(),
            "poll": poll,
            "open_lanes": open_lanes,
            // So the worker's own page can say it is draining (#242).
            "drain": worker.drain,
        }),
    }
}

// ------------------------------------------------------- hub: the view

/// Seconds since `at` (RFC 3339), never negative.
fn age_secs(at: &str, now: Timestamp) -> Option<u64> {
    let t = crate::rfc3339::parse(at)?;
    Some(now.duration_since(t).as_secs().max(0) as u64)
}

/// A heartbeat is late after three missed intervals (at least 90s).
pub fn stale_after(interval_secs: i64) -> u64 {
    (interval_secs.max(0) as u64 * 3).max(90)
}

pub fn fmt_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 48 * 3600 {
        let (h, m) = (secs / 3600, (secs % 3600) / 60);
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    } else {
        format!("{}d", secs / 86400)
    }
}

/// One worker's heartbeat as shown by `/status`, `atr worker list` and the
/// dashboard JSON.
pub fn heartbeat_json(h: &HubHeartbeat, now: Timestamp) -> Value {
    let age = age_secs(&h.at, now);
    let detail: Value = serde_json::from_str(&h.detail).unwrap_or(Value::Null);
    json!({
        "worker": h.worker,
        "at": h.at,
        "age_secs": age,
        "stale": age.is_some_and(|a| a > stale_after(h.interval_secs)),
        "interval_secs": h.interval_secs,
        "version": h.version,
        "running": h.running,
        "queued": h.queued,
        "last_event": h.last_event,
        "last_event_at": h.last_event_at,
        "last_event_age_secs": age_secs(&h.last_event_at, now),
        "reports": h.reports,
        "detail": detail,
    })
}

/// Heartbeats of the configured workers, by name. A worker that never
/// reported has no entry.
pub fn heartbeats(cfg: &Config, db: &crate::db::Db, now: Timestamp) -> Vec<Value> {
    let rows = db.hub_heartbeats().unwrap_or_default();
    cfg.workers
        .iter()
        .filter_map(|w| rows.iter().find(|h| h.worker == w.name))
        .map(|h| heartbeat_json(h, now))
        .collect()
}

/// `heartbeat 12s ago` / `heartbeat LATE 9m ago` / `no heartbeat yet`, plus
/// the last task report. `None` when `hb` is not a heartbeat object.
pub fn heartbeat_text(hb: Option<&Value>) -> String {
    let Some(hb) = hb.filter(|v| v.is_object()) else {
        return "no heartbeat yet".to_string();
    };
    let age = hb.get("age_secs").and_then(|v| v.as_u64()).unwrap_or(0);
    let late = hb.get("stale").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut out = format!(
        "heartbeat {}{} ago",
        if late { "LATE " } else { "" },
        fmt_age(age)
    );
    let ev = hb.get("last_event").and_then(|v| v.as_str()).unwrap_or("");
    if !ev.is_empty() {
        out.push_str(&format!(", last report {ev}"));
        if let Some(a) = hb.get("last_event_age_secs").and_then(|v| v.as_u64()) {
            out.push_str(&format!(" {} ago", fmt_age(a)));
        }
    }
    out
}

/// `/status` on a hub: `hub_heartbeats`, one entry per configured worker
/// that has reported.
pub fn hub_status_json(cfg: &Config, db: &crate::db::Db) -> Option<Value> {
    cfg.hub
        .enabled
        .then(|| Value::Array(heartbeats(cfg, db, Timestamp::now())))
}

/// `/status` on a worker: `hub_report`, where it reports and how the last
/// report went. `None` when this host does not report.
pub fn worker_status_json(cfg: &Config, db: &crate::db::Db) -> Option<Value> {
    let link = delivery(cfg, db)?;
    let now = Timestamp::now();
    Some(json!({
        "target": link.target,
        "worker": link.worker,
        "interval_secs": cfg.hub_report.heartbeat_interval.as_secs(),
        "last_ok": link.last_ok,
        "last_ok_age_secs": age_secs(&link.last_ok, now),
        "last_error": link.last_error,
        "failures": link.failures,
        "pending_events": link.pending_events,
        "drain": link.drain,
    }))
}

/// `atr status` lines for both sides.
pub fn status_lines(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(r) = v.get("hub_report").filter(|r| r.is_object()) {
        let s = |k: &str| r.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let state = if !s("last_error").is_empty() {
            format!("FAILING ({})", s("last_error"))
        } else {
            match r.get("last_ok_age_secs").and_then(|x| x.as_u64()) {
                Some(a) => format!("last ok {} ago", fmt_age(a)),
                None => "nothing sent yet".to_string(),
            }
        };
        out.push(format!(
            "hub report: as {} to {} — {state}",
            s("worker"),
            s("target")
        ));
    }
    if let Some(list) = v.get("hub_heartbeats").and_then(|x| x.as_array()) {
        if !list.is_empty() {
            let parts: Vec<String> = list
                .iter()
                .map(|h| {
                    format!(
                        "{} {}",
                        h.get("worker").and_then(|x| x.as_str()).unwrap_or("?"),
                        heartbeat_text(Some(h))
                    )
                })
                .collect();
            out.push(format!("hub heartbeats: {}", parts.join("; ")));
        }
    }
    out
}

// --------------------------------------------------------------- doctor

/// One `atr doctor` finding: `(name, ok, detail, hint)`.
pub type Finding = (String, bool, String, Option<String>);

/// Worker side: is the last report through? Hub side: is a worker that has
/// reported before now late? Reads only the config and the state db.
pub fn doctor_findings(cfg: &Config, db: &crate::db::Db, now: Timestamp) -> Vec<Finding> {
    let mut out = Vec::new();
    if let Some(Target::Http { url, worker }) = target(cfg) {
        let link = delivery(cfg, db).unwrap_or_default();
        let name = "hub report".to_string();
        let limit = stale_after(cfg.hub_report.heartbeat_interval.as_secs() as i64);
        let age = age_secs(&link.last_ok, now);
        if !link.last_error.is_empty() {
            out.push((
                name,
                false,
                format!("as {worker} to {url}: failing ({})", link.last_error),
                Some("check [hub_report] hub_url and worker, that the hub runs with [hub] enabled, and that it lists this host as a [[worker]]".into()),
            ));
        } else if let Some(a) = age.filter(|a| *a <= limit) {
            out.push((
                name,
                true,
                format!("as {worker} to {url}: last ok {} ago", fmt_age(a)),
                None,
            ));
        } else {
            out.push((
                name,
                false,
                match age {
                    Some(a) => format!("as {worker} to {url}: last ok {} ago", fmt_age(a)),
                    None => format!("as {worker} to {url}: nothing sent yet"),
                },
                Some("reports are sent by a running `atr serve` (role worker or both); is the service up?".into()),
            ));
        }
    }
    if cfg.hub.enabled {
        let beats = db.hub_heartbeats().unwrap_or_default();
        let hm = cfg.display_timezone.now_local_hm();
        for w in cfg.workers.iter().filter(|w| w.enabled) {
            let Some(h) = beats.iter().find(|h| h.worker == w.name) else {
                continue;
            };
            let v = heartbeat_json(h, now);
            let late = v.get("stale").and_then(|x| x.as_bool()).unwrap_or(false);
            let age = v.get("age_secs").and_then(|x| x.as_u64()).unwrap_or(0);
            let text = heartbeat_text(Some(&v));
            // Late is a problem only for a worker that should be up and was
            // reporting until recently. A laptop outside its window is off on
            // purpose; a worker silent for a day has had reporting turned off.
            let (ok, detail) = if !late {
                (true, text)
            } else if !w.in_window(hm) {
                (true, format!("{text} (outside its daytime window)"))
            } else if age > QUIET_AFTER_SECS {
                (true, format!("{text} (no longer reporting)"))
            } else {
                (false, text)
            };
            out.push((
                format!("hub heartbeat {}", w.name),
                ok,
                detail,
                (!ok).then(|| {
                    "the worker stopped reporting: is its `atr serve` up, and can it reach this hub's URL? Outcomes still come from the /status poll".to_string()
                }),
            ));
        }
    }
    out
}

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
//! show a wrong heartbeat age, and nothing else, when `[hub]
//! command_token_file` is set (#553): the hub takes only the heartbeat from a
//! report without that key and answers `doorbell: true`. Without a key a
//! report is also taken as before: for a needs_attention left to the hub
//! (#424) one line of its text goes to an agent the hub's own config already
//! names as a `[[repo]] owner`, and, on a hub whose chat bot is on, a task
//! alert card's text is posted to the hub's own chats (#447, [`alerts`]); no
//! token crosses hosts and the hub gains no write path to a worker.
//!
//! A single process that is both hub and worker (`local = true`) delivers the
//! same report in process, with no HTTP.

use crate::app::{ConfigHandle, FleetState, Shared};
use crate::config::Config;
use crate::db::{Db, HubHeartbeat, TaskReportRow};
use crate::util::ResultLogExt;
use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

mod alerts;
#[cfg(test)]
mod tests;

pub(crate) use alerts::MAX_REPLY_BYTES;
pub use alerts::{
    emit_task_alert, flush_chat_alerts, hub_sends_alerts, hub_sends_replies, hub_takes_alerts,
    leave_alert_to_hub, leave_bot_notice_to_hub, leave_chat_to_hub, leave_item_question_to_hub,
    leave_reply_to_hub, leave_watch_to_hub, requeue_worker_card, ChatAlert,
};

/// `hub_notes` kind of a task a chat `/drain <worker> --cancel` asked that
/// worker to stop. The row is `(worker, 0, CANCEL_NOTE, task key)`, so the
/// request survives a hub restart and needs no schema change.
const CANCEL_NOTE: &str = "worker_cancel";

/// Remember task keys to cancel on `worker`. Every report reply to that
/// worker lists them until the worker acks the cancel (`Report::cancelled`)
/// or reports the task over (a `finish` or `fail` event).
/// Returns any keys whose cancel could not be stored in the state db.
pub(crate) fn queue_worker_cancels(
    db: &crate::db::Db,
    worker: &str,
    keys: &[String],
) -> Vec<String> {
    let mut failed = Vec::new();
    for key in keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()) {
        if let Err(e) = db.hub_note(worker, 0, CANCEL_NOTE, key) {
            tracing::warn!(worker, task = key, "hub: cancel not queued: {e:#}");
            failed.push(key.to_string());
        }
    }
    failed
}

/// Drop every cancel still waiting for `worker` (an undrain). Returns how
/// many were dropped. A cancel the worker already applied is not undone.
pub(crate) fn clear_worker_cancels(db: &crate::db::Db, worker: &str) -> usize {
    let n = pending_worker_cancels(db, worker).len();
    if let Err(e) = db.hub_notes_clear(worker, 0, CANCEL_NOTE) {
        tracing::warn!(worker, "hub: cancels not cleared: {e:#}");
        return 0;
    }
    n
}

/// Keys still waiting for `worker` to stop them, oldest first.
pub(crate) fn pending_worker_cancels(db: &crate::db::Db, worker: &str) -> Vec<String> {
    let mut keys = db.hub_notes_of(worker, 0, CANCEL_NOTE).unwrap_or_default();
    keys.reverse();
    keys
}

/// Forget the cancels this report settles: the keys the worker acked, and
/// tasks it reports over. Then list what is still to cancel.
fn cancels_for_reply(db: &crate::db::Db, worker: &str, report: &Report) -> Vec<String> {
    let done = report.cancelled.iter().map(String::as_str).chain(
        report
            .events
            .iter()
            .filter(|e| matches!(e.kind.as_str(), "finish" | "fail"))
            .map(|e| e.task.as_str()),
    );
    for key in done.map(str::trim).filter(|k| !k.is_empty()) {
        db.hub_note_forget(worker, 0, CANCEL_NOTE, key)
            .or_log("db.hub_note_forget");
    }
    pending_worker_cancels(db, worker)
}

/// Stop one task the hub asked this host to cancel. True when nothing is
/// left to do: the task was stopped, is not known here, or already rests (a
/// task that finished meanwhile keeps its result). False on an error, so
/// the cancel is not acked and the hub asks again.
pub(crate) fn cancel_for_hub(shared: &Shared, key: &str) -> bool {
    match shared.db.get_task(key) {
        Ok(None) => true,
        Ok(Some(t)) if crate::db::is_resting_status(&t.status) => true,
        Ok(Some(_)) => match shared.cancel(key, true) {
            Ok(()) => {
                tracing::info!(task = key, "hub asked this worker to cancel the task");
                true
            }
            Err(e) => {
                tracing::warn!(task = key, "hub cancel: {e:#}");
                false
            }
        },
        Err(e) => {
            tracing::warn!(task = key, "hub cancel: {e:#}");
            false
        }
    }
}

/// Hub cancels that failed here, so the next reply tries the others first
/// (#555): one that always fails does not hold back the keys behind it.
#[derive(Debug, Default)]
pub(crate) struct CancelBacklog {
    /// Key -> the reply round its cancel last failed in.
    failed: HashMap<String, u64>,
    round: u64,
}

/// Apply the `cancel` list of a hub reply. Returns the keys to ack.
fn apply_hub_cancel(shared: &Shared, reply: &Value, backlog: &mut CancelBacklog) -> Vec<String> {
    apply_cancels(reply, backlog, |k| cancel_for_hub(shared, k))
}

/// [`apply_hub_cancel`] with the cancel itself passed in. At most
/// [`MAX_CANCELS`] per reply (#555); the hub asks again for the rest. Keys
/// that never failed go first, in the hub's order, then failed ones, the
/// longest untried first.
fn apply_cancels(
    reply: &Value,
    backlog: &mut CancelBacklog,
    mut cancel: impl FnMut(&str) -> bool,
) -> Vec<String> {
    let Some(keys) = reply.get("cancel").and_then(Value::as_array) else {
        return Vec::new();
    };
    backlog.round += 1;
    let mut keys: Vec<&str> = keys
        .iter()
        .filter_map(|k| k.as_str().map(str::trim).filter(|k| !k.is_empty()))
        .collect();
    let asked: std::collections::HashSet<&str> = keys.iter().copied().collect();
    // A key the hub no longer asks for is forgotten.
    backlog.failed.retain(|k, _| asked.contains(k.as_str()));
    keys.sort_by_key(|k| backlog.failed.get(*k).map_or((0, 0), |r| (1, *r)));
    let mut acks = Vec::new();
    for k in keys.into_iter().take(MAX_CANCELS) {
        if cancel(k) {
            backlog.failed.remove(k);
            acks.push(k.to_string());
        } else {
            backlog.failed.insert(k.to_string(), backlog.round);
        }
    }
    acks
}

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
/// Longest atr version text kept from another host.
const MAX_VERSION_BYTES: usize = 40;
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
    /// `https://mhost.example.ts.net` or `http://127.0.0.1:7421`.
    #[serde(default)]
    pub hub_url: String,
    /// This host's `[[worker]]` name in the hub's config.
    #[serde(default)]
    pub worker: String,
    /// Time between heartbeats. Default `30s` (5s to 10m).
    #[serde(default)]
    pub heartbeat_interval: String,
    /// File with the hub's key (the same key as the hub's `[hub]
    /// command_token_file`): a bot here sends it to the hub's `POST
    /// /hub/command`, `POST /worker/chat` checks it, and reports carry it.
    /// Empty = all three are off.
    #[serde(default)]
    pub command_token_file: String,
    /// Act on the hub's answers (cancels, drain, the upgrade slot) although
    /// `hub_url` is plain `http://` to another host (#555). Only for a
    /// network that already encrypts and authenticates hosts (a VPN or
    /// tailnet). Default false.
    #[serde(default)]
    pub trust_plain_http: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Empty = this host does not report over HTTP.
    pub hub_url: String,
    pub worker: String,
    pub heartbeat_interval: Duration,
    /// `[hub_report] command_token_file`. `None` = not set.
    pub command_token_file: Option<std::path::PathBuf>,
    /// `[hub_report] trust_plain_http` (#555).
    pub trust_plain_http: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hub_url: String::new(),
            worker: String::new(),
            heartbeat_interval: DEFAULT_INTERVAL,
            command_token_file: None,
            trust_plain_http: false,
        }
    }
}

/// A key file setting: empty = `None`, `~` expanded.
pub fn token_path(raw: &str) -> Option<std::path::PathBuf> {
    let t = raw.trim();
    (!t.is_empty()).then(|| crate::config::expand_path(t))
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
    let command_token_file = token_path(&raw.command_token_file);
    let trust_plain_http = raw.trust_plain_http;
    if written.is_empty() {
        return Ok(Settings {
            hub_url: String::new(),
            worker,
            heartbeat_interval,
            command_token_file,
            trust_plain_http,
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
        command_token_file,
        trust_plain_http,
    })
}

/// `hub_url` is plain `http://` to another host (#555): anyone on the path
/// can read and change the hub's answers. Loopback and `https://` are not.
pub fn plain_http_remote(hub_url: &str) -> bool {
    !hub_url.is_empty() && !crate::hub_command::safe_url(hub_url)
}

/// Whether this worker acts on what its hub answers (#555): the `cancel`
/// list, `drain`, the upgrade slot and hold (and so `[upgrade] follow_hub`).
/// False only for a plain-HTTP `hub_url` to another host without
/// `[hub_report] trust_plain_http = true`; such a worker still reports, and
/// the hub still places work on it.
pub fn hub_trusted(cfg: &Config) -> bool {
    !plain_http_remote(&cfg.hub_report.hub_url) || cfg.hub_report.trust_plain_http
}

/// The warning for a worker that does not act on its hub's answers.
pub fn untrusted_line(hub_url: &str) -> String {
    format!(
        "[hub_report] hub_url {hub_url} is plain http to another host: this worker ignores the hub's cancels, drain and upgrade slot (and [upgrade] follow_hub) from it. Use https (for example Tailscale Serve), or set [hub_report] trust_plain_http = true on a network that already encrypts traffic between hosts"
    )
}

/// `atr doctor` warning (detail, hint) for the transport to the hub (#555):
/// `None` when there is nothing to say (no hub, loopback or https).
pub fn transport_finding(cfg: &Config) -> Option<(String, String)> {
    let url = &cfg.hub_report.hub_url;
    if !plain_http_remote(url) {
        return None;
    }
    Some(if cfg.hub_report.trust_plain_http {
        (
            format!("{url} is plain http to another host; trusted by [hub_report] trust_plain_http = true"),
            "only on a network that already encrypts traffic between hosts; https is safer".into(),
        )
    } else {
        (
            untrusted_line(url),
            "set hub_url to an https:// address".into(),
        )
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
    /// Task keys from the hub's `cancel` list this worker has dealt with
    /// (stopped, unknown or already over). The hub stops asking for them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled: Vec<String>,
    /// The atr version this worker wants to upgrade to now, asking the hub
    /// for the one upgrade slot (#418, `[upgrade] follow_hub`). Empty = it
    /// does not ask (and gives back a slot it held). Optional on the wire:
    /// an older hub ignores it, an older worker never sends it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub upgrade_to: String,
    /// Task alert cards this worker leaves to the hub's chat bot (#447),
    /// until the hub answers `alerts_stored` / `alerts_refused` for them.
    /// Optional on the wire: an older hub ignores it (and never says
    /// `chat_alerts`, so it gets none), an older worker never sends it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alerts: Vec<ChatAlert>,
    /// Active macOS prompts waiting on a human (`[prompt_alert] enabled`, #510).
    /// `None` when disabled, non-macOS, or before the first check completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_state: Option<Vec<crate::prompt_alert::PromptState>>,
    /// Checked CLI login health (`[prompt_alert] login_check`, #510).
    /// `None` when disabled or before the first check completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_health: Option<Vec<crate::prompt_alert::LoginStatus>>,
}

/// What the worker says about itself in every report.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Beat {
    /// Task keys with a live run.
    #[serde(default)]
    pub running: Vec<String>,
    /// `live_state` and `last_output_age_secs` of each running task (#331).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live: Vec<LiveRun>,
    #[serde(default)]
    pub queued: u64,
    #[serde(default)]
    pub held: u64,
    #[serde(default)]
    pub intake_paused: bool,
    /// The worker's `/status` `host.slots` object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<Value>,
    /// #513: this worker runs `[telegram.watch]` itself (on, with a chat to
    /// tell). The hub's own watch then leaves this worker's incidents to it,
    /// so one incident is never told twice. An older hub ignores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watch: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRun {
    pub task: String,
    pub live_state: String,
    #[serde(default)]
    pub last_output_age_secs: Option<u64>,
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
    /// On the `finish` of a proof lane (#362): its `VERDICT:` word (`PASS`,
    /// `FAIL`, `FLAKY`, `NOT PROVEN`), or `none` when it wrote no verdict
    /// line. Empty for everything else. For the hub's log only: the lane's
    /// outcome still comes from `/status`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verdict: String,
    /// On the `fail` of a `needs_attention` task its repo owner has (#424):
    /// the worker's `[[repo]] owner`. The worker posted nothing itself
    /// ([`crate::notify::left_to_hub`]); the hub sends [`Self::note`] on.
    /// Empty for everything else.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub owner: String,
    /// One line for the owner: what happened and where the work is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// #513: on the `fail` of a `failed` task, the outcome of its last run
    /// (`failed`, `unavailable`, `limit`, …). The hub's watch reads the
    /// likely cause from it and [`Self::error`]. Empty for everything else.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub outcome: String,
    /// #513: on the `fail` of a `failed` task, the end of what it said (the
    /// CLI's error first), at most [`MAX_ERROR_BYTES`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    /// True when the worker task is a shadow task (hub skips `[notify.tincan]` pings).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shadow: bool,
    /// Lifecycle `[notify.tincan]` event name (`finished`, `failed`,
    /// `needs_attention`, `cancelled`) that the worker suppressed at `emit` /
    /// `notify_run` for this transition. Empty means the worker did not suppress
    /// a ping (e.g. an older worker, an interrupt/empty-inbox return to
    /// `waiting`, or a local ping such as `cap_reached`/`compare`), so the hub
    /// sends nothing.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tincan_event: String,
    /// True when this event carries only a deferred `[notify.tincan]` ping
    /// whose status transition was already reported on an earlier tick, so
    /// `hub_watch::note_report` does not move the stuck clock or create a
    /// duplicate incident.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tincan_only: bool,
    /// Task labels (comma-separated, carried for `[labels.*] notify_agent`
    /// routing on hub `[notify.tincan]` pings).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub labels: String,
    /// Worker side only: the state-db id of the deferred `[notify.tincan]`
    /// ping this event carries (#614), cleared once a report with it lands.
    #[serde(skip)]
    pub deferred: String,
}

/// Longest failure text a `fail` report carries (#513). An event carries a
/// note (needs_attention) or an error (failed), never both.
pub const MAX_ERROR_BYTES: usize = 200;

/// The last [`MAX_ERROR_BYTES`] (at most) of `text`, cut on a char boundary.
fn error_tail(text: &str) -> String {
    let t = text.trim();
    let mut start = t.len().saturating_sub(MAX_ERROR_BYTES);
    while !t.is_char_boundary(start) {
        start += 1;
    }
    t[start..].to_string()
}

/// The verdict a `finish` report carries for `key` (#362), see
/// [`TaskEvent::verdict`].
pub fn finish_verdict(cfg: &Config, task: &crate::db::Task) -> String {
    if !crate::slots::is_proof_lane(cfg, task) {
        return String::new();
    }
    crate::lane_verdict::parse(&task.result_text)
        .map(|(v, _)| v.as_str().to_string())
        .unwrap_or_else(|| "none".into())
}

/// Longest owner note a report carries (#424). 100 kept events with a note
/// each still fit in [`MAX_BODY`].
const MAX_NOTE_BYTES: usize = 300;

/// `meta` prefix of a hub-sent `[notify.tincan]` ping for a worker report
/// event, so a retried report does not ping twice.
const TINCAN_PING_SENT: &str = "hub_tincan_ping:";

/// `meta` key on a worker remembering whether its hub advertises
/// `tincan_pings: true` in its report reply (an older hub or a doorbell reply
/// omits it, so the worker keeps sending `[notify.tincan]` locally).
const META_TINCAN_PINGS: &str = "hub_tincan_pings";

/// `meta` prefix of a needs_attention this worker left to its hub and the
/// hub has not stored yet (#424). Kept in the state db, so a restart or a
/// long outage does not lose it.
const HELD: &str = "hub_held:";
/// How long a held needs_attention waits for the hub before this worker
/// sends it the usual way after all.
const HELD_FALLBACK_SECS: i64 = 30 * 60;
/// Least time between two reports that carry only held events.
const HELD_GAP: Duration = Duration::from_secs(15);

/// One needs_attention held for the hub: the event and notify body the
/// worker did not send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    pub at: String,
    pub event: String,
    pub body: String,
}

/// Hold a needs_attention this worker leaves to its hub (#424): it rides on
/// every report until the hub says it stored it. One per task (the latest).
/// An error means nothing is held: the caller sends it the usual way.
pub fn hold_for_hub(
    db: &crate::db::Db,
    task_key: &str,
    event: crate::notify::Event,
    body: &str,
) -> Result<()> {
    let held = Held {
        at: crate::db::now_rfc3339(),
        event: event.as_str().to_string(),
        body: crate::util::truncate_utf8(body, 4000).to_string(),
    };
    db.meta_set(&format!("{HELD}{task_key}"), &serde_json::to_string(&held)?)
}

fn has_held(db: &Db) -> bool {
    db.meta_with_prefix(HELD).is_ok_and(|rows| !rows.is_empty())
}

/// The report events for what is held: the owner and a note for each task
/// that still rests in needs_attention. One the hub has not stored after
/// [`HELD_FALLBACK_SECS`] is sent the usual way here instead; one whose task
/// moved on (retried, cancelled, removed) is dropped.
fn held_events(db: &Db, fleet: &FleetState, cfg: &Config) -> Vec<TaskEvent> {
    let now = Timestamp::now();
    let mut out = Vec::new();
    for (key, raw) in db.meta_with_prefix(HELD).unwrap_or_default() {
        let meta = format!("{HELD}{key}");
        let task = db.get_task(&key).ok().flatten();
        let held = serde_json::from_str::<Held>(&raw).ok();
        let (Some(task), Some(held)) = (task, held) else {
            db.meta_delete(&meta).or_log("db.meta_delete");
            continue;
        };
        if task.status != "needs_attention" {
            db.meta_delete(&meta).or_log("db.meta_delete");
            continue;
        }
        let Some(owner) = crate::notify::task_sent_back_to(cfg, db, &task) else {
            notify_here(db, fleet, cfg, &task, &held);
            db.meta_delete(&meta).or_log("db.meta_delete");
            continue;
        };
        let age = crate::rfc3339::parse(&held.at).map(|t| now.duration_since(t).as_secs());
        if age.is_none_or(|a| a > HELD_FALLBACK_SECS) {
            tracing::warn!(task = %key, "the hub did not take a needs_attention in time; sending it from this worker");
            notify_here(db, fleet, cfg, &task, &held);
            db.meta_delete(&meta).or_log("db.meta_delete");
            continue;
        }
        let class = crate::notify::task_class(db, &task);
        let note = crate::tincan::sent_back_note(cfg, &task, &class);
        out.push(TaskEvent {
            kind: "fail".into(),
            task: clip(&task.key),
            status: "needs_attention".into(),
            repo: clip(task.repo.as_deref().unwrap_or("")),
            issue: task.issue,
            at: held.at.clone(),
            verdict: String::new(),
            owner,
            note: crate::util::truncate_utf8(&note, MAX_NOTE_BYTES).to_string(),
            ..TaskEvent::default()
        });
        if out.len() >= MAX_HELD_PER_REPORT {
            break;
        }
    }
    out
}

/// Held events one report carries at most (the rest go with the next).
const MAX_HELD_PER_REPORT: usize = 20;

/// What the hub answered about the held events of a report: `stored` ones
/// leave this worker; `refused` ones (the hub names no owner for them) are
/// sent the usual way here. A hub that says neither (one older than #424)
/// leaves them held, and [`held_events`] sends them here after a while.
fn settle_held(shared: &Shared, sent: &[(String, String)], reply: &Value) {
    let ids = |k: &str| -> Vec<String> {
        reply
            .get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (stored, refused) = (ids("sent_back_stored"), ids("sent_back_refused"));
    let cfg = shared.config.snapshot();
    for (task, at) in sent {
        let id = format!("{task}|{at}");
        let meta = format!("{HELD}{task}");
        let held = shared
            .db
            .meta_get(&meta)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Held>(&raw).ok());
        // A newer hold of the same task, written while the report was on its
        // way, is not the one the hub answered about: it stays.
        let Some(held) = held.filter(|h| &h.at == at) else {
            continue;
        };
        if stored.contains(&id) {
            shared.db.meta_delete(&meta).or_log("db.meta_delete");
        } else if refused.contains(&id) {
            tracing::warn!(task = %task, "the hub will not send this needs_attention; sending it from this worker");
            if let Some(t) = shared.db.get_task(task).ok().flatten() {
                notify_here(&shared.db, &shared.fleet, &cfg, &t, &held);
            }
            shared.db.meta_delete(&meta).or_log("db.meta_delete");
        }
    }
}

/// Send a held needs_attention the usual way, from this worker: the card to
/// Telegram and Slack and the `[notify.tincan]` ping (the owner, if any).
fn notify_here(db: &Db, fleet: &FleetState, cfg: &Config, task: &crate::db::Task, held: &Held) {
    let event = crate::notify::Event::parse_in(&held.event, "held event")
        .unwrap_or(crate::notify::Event::NeedsAttention);
    let card = crate::telegram::alert::build_task_alert(db, cfg, event, &held.body, task);
    crate::notify::emit_chat_alert(cfg, event, &card, task.shadow);
    crate::tincan::notify(cfg, event, &held.body, task.shadow, Some(task));
    crate::telegram::report_back(db, fleet, cfg, event, &card, task);
}

/// Who the hub sends a worker's needs_attention to (#424): its own `[[repo]]
/// owner` of the task's repo, else the worker's `owner` when the hub's config
/// names that agent as the owner of some repo. `None`: not sent.
fn hub_owner(cfg: &Config, repo: &str, task: &str, theirs: &str) -> Option<String> {
    let repo = (!repo.is_empty()).then_some(repo);
    if let Some(o) = cfg.repo_owner_for(repo, task) {
        return Some(o);
    }
    let theirs = crate::tincan::validate_agent("owner", theirs).ok()?;
    cfg.effective_repos()
        .iter()
        .any(|r| !r.owner.is_empty() && r.owner == theirs)
        .then_some(theirs)
}

/// `meta` prefix of a needs_attention the hub still has to send on (#424).
const OUTBOX: &str = "sent_back_outbox:";
/// `meta` prefix of one it sent: a report that comes again is not sent twice.
const SENT: &str = "sent_back_done:";
/// How long a sent marker is kept, and how long an unsendable one is tried.
const KEEP_SECS: i64 = 7 * 86_400;
const GIVE_UP_SECS: i64 = 86_400;

/// One needs_attention the hub sends on to a repo owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outgoing {
    pub owner: String,
    pub message: String,
    /// RFC 3339: when the hub took it.
    pub at: String,
    #[serde(default)]
    pub tries: u32,
    /// RFC 3339: no try before this; empty = now.
    #[serde(default)]
    pub next: String,
    /// Explicit urgency override (`None` = `[notify.tincan] urgent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urgent: Option<bool>,
}

/// The hub's half of [`crate::notify::left_to_hub`] (#424): each
/// `needs_attention` event a worker left to the hub goes into the hub's
/// outbox (its state db) before the hub answers the report, so a stored
/// event is never lost: [`flush_sent_back`] sends it to the owner over
/// `[notify.tincan]` and tries again until it goes (for a day). An outbox
/// write that fails makes the report fail, and the worker keeps the event.
/// A `local = true` worker notified in process and is skipped.
fn send_back(
    cfg: &Config,
    db: &crate::db::Db,
    worker: &crate::hub_config::WorkerEntry,
    events: &[&TaskEvent],
) -> Result<(Vec<String>, Vec<String>)> {
    let (mut stored, mut refused) = (Vec::new(), Vec::new());
    if worker.local {
        return Ok((stored, refused));
    }
    for e in events
        .iter()
        .filter(|e| e.status == "needs_attention" && !e.owner.trim().is_empty())
    {
        let task = clean(&e.task);
        // What the worker matches the answer on: its own key and time.
        let answer = format!("{}|{}", e.task, e.at);
        // A hub that cannot send (Tincan off) does not take it: the worker
        // sends it the usual way instead.
        if !cfg.notify.tincan.enabled {
            tracing::warn!(
                worker = %worker.name,
                task = %task,
                "hub: needs_attention left to the hub, but [notify.tincan] is off here; \
                 the worker sends it itself"
            );
            refused.push(answer);
            continue;
        }
        let Some(owner) = hub_owner(cfg, &clean(&e.repo), &task, &clean(&e.owner)) else {
            tracing::warn!(
                worker = %worker.name,
                task = %task,
                "hub: needs_attention left to the hub, but no [[repo]] owner here names it; \
                 the worker sends it itself"
            );
            refused.push(answer);
            continue;
        };
        let id = format!("{}|{task}|{}", worker.name, clean(&e.at));
        if db.meta_get(&format!("{SENT}{id}"))?.is_some()
            || db.meta_get(&format!("{OUTBOX}{id}"))?.is_some()
        {
            stored.push(answer);
            continue;
        }
        let note: String = crate::util::truncate_utf8(e.note.trim(), MAX_NOTE_BYTES)
            .chars()
            .map(|c| if c.is_control() { '?' } else { c })
            .collect();
        let out = Outgoing {
            message: format!(
                "atr needs_attention {task} sent back to {owner}\nworker={}\n{note}",
                worker.name
            ),
            owner,
            at: crate::db::now_rfc3339(),
            tries: 0,
            next: String::new(),
            urgent: None,
        };
        db.meta_set(&format!("{OUTBOX}{id}"), &serde_json::to_string(&out)?)?;
        stored.push(answer);
    }
    Ok((stored, refused))
}

/// Enqueue a hub-originated owner notice (e.g., per-PR watch sent-back or
/// quiet ping, #511) into the `#424` durable outbox so [`flush_sent_back`]
/// delivers it to `owner` over `[notify.tincan]` with the same dedupe and
/// retry behaviour. Control characters (other than `\n` line breaks between
/// structured fields) are replaced with `?`, and `urgent` is preserved when
/// sending. Returns an error when `[notify.tincan]` is off or the owner name
/// is invalid.
pub fn enqueue_owner_notice(
    cfg: &Config,
    db: &crate::db::Db,
    id: &str,
    owner: &str,
    message: &str,
    urgent: bool,
) -> Result<()> {
    if !cfg.notify.tincan.enabled {
        anyhow::bail!("[notify.tincan] is off on the hub");
    }
    let owner = crate::tincan::validate_agent("owner", owner)?;
    if owner.is_empty() {
        anyhow::bail!("owner agent is empty");
    }
    let id = clean(id);
    if id.is_empty() {
        anyhow::bail!("notice id is empty");
    }
    if db.meta_get(&format!("{SENT}{id}"))?.is_some()
        || db.meta_get(&format!("{OUTBOX}{id}"))?.is_some()
    {
        return Ok(());
    }
    let sanitized: String = crate::util::truncate_utf8(message.trim(), 2 * MAX_NOTE_BYTES)
        .chars()
        .map(|c| {
            if c == '\n' {
                '\n'
            } else if c.is_control() {
                '?'
            } else {
                c
            }
        })
        .collect();
    let out = Outgoing {
        owner,
        message: sanitized,
        at: crate::db::now_rfc3339(),
        tries: 0,
        next: String::new(),
        urgent: Some(urgent),
    };
    db.meta_set(&format!("{OUTBOX}{id}"), &serde_json::to_string(&out)?)
}

/// Send what the hub's outbox holds (#424). The hub loop calls it on every
/// pass. A sent one leaves the outbox and is remembered (seven days); a
/// failed one waits (five minutes per try, at most an hour) and is dropped,
/// with a warning, after a day.
pub fn flush_sent_back(cfg: &Config, db: &crate::db::Db) {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    // Cleared on every way out, a panic too.
    struct Free;
    impl Drop for Free {
        fn drop(&mut self) {
            BUSY.store(false, Ordering::SeqCst);
        }
    }
    let _free = Free;
    let now = Timestamp::now();
    let age = |at: &str| crate::rfc3339::parse(at).map(|t| now.duration_since(t).as_secs());
    for (id, at) in db.meta_with_prefix(SENT).unwrap_or_default() {
        if age(&at).is_none_or(|a| a > KEEP_SECS) {
            db.meta_delete(&format!("{SENT}{id}"))
                .or_log("db.meta_delete");
        }
    }
    for (id, at) in db.meta_with_prefix(TINCAN_PING_SENT).unwrap_or_default() {
        if age(&at).is_none_or(|a| a > KEEP_SECS) {
            db.meta_delete(&format!("{TINCAN_PING_SENT}{id}"))
                .or_log("db.meta_delete");
        }
    }
    for (id, raw) in db.meta_with_prefix(OUTBOX).unwrap_or_default() {
        let key = format!("{OUTBOX}{id}");
        let Ok(mut out) = serde_json::from_str::<Outgoing>(&raw) else {
            db.meta_delete(&key).or_log("db.meta_delete");
            continue;
        };
        if crate::rfc3339::parse(&out.next).is_some_and(|t| t > now) {
            continue;
        }
        // Sent already (its outbox row was not removed): do not send twice.
        if db.meta_get(&format!("{SENT}{id}")).ok().flatten().is_some() {
            db.meta_delete(&key).or_log("db.meta_delete");
            continue;
        }
        let urgent = out.urgent.unwrap_or(cfg.notify.tincan.urgent);
        match crate::tincan::send_message(cfg, &out.owner, &out.message, urgent) {
            Ok(()) => {
                tracing::info!(owner = %out.owner, id = %id, "hub: needs_attention sent back to the repo owner");
                db.meta_set(&format!("{SENT}{id}"), &crate::db::now_rfc3339())
                    .or_log("db.meta_set");
                db.meta_delete(&key).or_log("db.meta_delete");
            }
            Err(e) if age(&out.at).is_none_or(|a| a > GIVE_UP_SECS) => {
                tracing::warn!(owner = %out.owner, id = %id, "hub: needs_attention for the repo owner dropped after a day: {e:#}");
                db.meta_delete(&key).or_log("db.meta_delete");
            }
            Err(e) => {
                out.tries += 1;
                let wait = (300 * i64::from(out.tries)).min(3600);
                out.next = crate::rfc3339::secs(now + jiff::SignedDuration::from_secs(wait));
                tracing::warn!(owner = %out.owner, id = %id, tries = out.tries, "hub: needs_attention for the repo owner not sent yet: {e:#}");
                if let Ok(text) = serde_json::to_string(&out) {
                    db.meta_set(&key, &text).or_log("db.meta_set");
                }
            }
        }
    }
}

// ------------------------------------------------- worker: what changed

/// What the reporter remembered of one task at its last look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    status: String,
    last_run: i64,
}

pub type Snapshot = HashMap<String, Seen>;

fn is_reportable_fields(key: &str, role: &str, parent: &str) -> bool {
    (role.is_empty() || role == "worker")
        && parent.is_empty()
        && !crate::telegram::is_assistant_key(key)
        && !crate::tui::is_tui_key(key)
}

/// Top-level work tasks only: no plan/reflect/review helpers, no compare
/// arms, no chat sessions (they flip between running and waiting per message).
pub fn reportable(row: &TaskReportRow) -> bool {
    is_reportable_fields(&row.key, &row.role, &row.parent)
}

/// Same predicate as [`reportable`] for a full [`crate::db::Task`] row.
pub fn task_reportable(task: &crate::db::Task) -> bool {
    is_reportable_fields(
        &task.key,
        &task.role,
        task.parent_key.as_deref().unwrap_or(""),
    )
}

/// Per-`state_db` cache of whether the hub has advertised `tincan_pings: true`
/// in its report reply. Defaults to `false` until confirmed so a worker talking
/// to an older hub keeps sending `[notify.tincan]` locally.
static HUB_TINCAN_PINGS: std::sync::LazyLock<std::sync::Mutex<HashMap<std::path::PathBuf, bool>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

pub(crate) fn set_hub_tincan_pings(state_db: &std::path::Path, enabled: bool) {
    let mut map = HUB_TINCAN_PINGS.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(state_db.to_path_buf(), enabled);
}

fn hub_accepts_tincan_pings(cfg: &Config) -> bool {
    let map = HUB_TINCAN_PINGS.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&cfg.state_db).copied().unwrap_or(false)
}

fn settle_tincan_pings(config: &ConfigHandle, db: &Db, takes: bool) {
    db.meta_set(META_TINCAN_PINGS, if takes { "1" } else { "0" })
        .or_log("db.meta_set");
    let state_db = config.read().state_db.clone();
    set_hub_tincan_pings(&state_db, takes);
}

fn seed_hub_tincan_pings(db: &Db, cfg: &Config, untrusted: bool) {
    if untrusted {
        // #555: a flag stored from an earlier link does not carry over to an
        // untrusted one.
        set_hub_tincan_pings(&cfg.state_db, false);
        return;
    }
    let already = HUB_TINCAN_PINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&cfg.state_db);
    if !already {
        let takes = db.meta_get(META_TINCAN_PINGS).ok().flatten().as_deref() == Some("1");
        set_hub_tincan_pings(&cfg.state_db, takes);
    }
}

/// Whether the hub will send the same `[notify.tincan]` lifecycle ping for
/// `(event, task)` when this worker reports to `[hub_report] hub_url`.
///
/// Only `finished`, `failed`, `needs_attention`, and `cancelled` on terminal
/// tasks that pass [`task_reportable`] — and only after the hub has confirmed
/// `tincan_pings: true` in a report reply — are deferred to the hub. Other
/// events (`stalled`, `cap_reached`, `review`, `held`, `waiting_for_input`,
/// `upgrade_done`, `upgrade_failed`, …), non-reportable tasks, non-terminal
/// tasks, and older hubs keep their local worker ping.
pub fn hub_handles_tincan(
    cfg: &Config,
    event: crate::notify::Event,
    task: Option<&crate::db::Task>,
) -> bool {
    if cfg.hub_report.hub_url.trim().is_empty() {
        return false;
    }
    if !hub_accepts_tincan_pings(cfg) {
        return false;
    }
    // A process that is both hub and a `local = true` worker skips hub-side
    // report pings for itself, so it keeps sending locally.
    if cfg.hub.enabled
        && cfg
            .workers
            .iter()
            .any(|w| w.local && w.name == cfg.hub_report.worker)
    {
        return false;
    }
    let Some(task) = task else {
        return false;
    };
    if !task_reportable(task) || !terminal(&task.status) {
        return false;
    }
    matches!(
        event,
        crate::notify::Event::Finished
            | crate::notify::Event::Failed
            | crate::notify::Event::NeedsAttention
            | crate::notify::Event::Cancelled
    )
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingTincan {
    /// Its `meta` key after [`DEFERRED`]; not stored in the value.
    #[serde(skip)]
    id: String,
    task: String,
    kind: String,
    status: String,
    repo: String,
    issue: Option<i64>,
    labels: String,
    shadow: bool,
    tincan_event: String,
    at: String,
    /// Read back from the state db ([`requeue_deferred`]): it may have been on
    /// the wire already, so it keeps its `at` and never joins a newer diff
    /// row (#616).
    #[serde(skip)]
    requeued: bool,
}

/// Pending worker-suppressed `[notify.tincan]` events keyed by `state_db` path
/// as an ordered list so multiple suppressions for the same task are never
/// overwritten and [`annotate_report_events`] attaches each only to a matching
/// `(task, kind, status)` diff row (or emits a `tincan_only` extra).
static SUPPRESSED_TINCAN: std::sync::LazyLock<
    std::sync::Mutex<HashMap<std::path::PathBuf, Vec<PendingTincan>>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// `meta` prefix of a `[notify.tincan]` ping this worker deferred to its hub
/// and no report carrying it has landed yet (#614). A restart sends what is
/// left from this worker, so a crash does not lose it.
const DEFERRED: &str = "hub_tincan_deferred:";

/// If the hub should send the `[notify.tincan]` ping for `(event, task)`,
/// record the event for the worker's next report and return `true` so the
/// caller skips the local worker ping. The record is kept in the state db
/// first (#614); if it cannot be, this returns `false` and the worker pings.
pub fn defer_tincan_to_hub(
    cfg: &Config,
    event: crate::notify::Event,
    task: Option<&crate::db::Task>,
) -> bool {
    if !hub_handles_tincan(cfg, event, task) {
        return false;
    }
    if let Some(t) = task {
        let kind = if event == crate::notify::Event::Finished {
            "finish"
        } else {
            "fail"
        };
        let mut entry = PendingTincan {
            id: String::new(),
            task: clip(&t.key),
            kind: kind.to_string(),
            status: clip(&t.status),
            repo: clip(t.repo.as_deref().unwrap_or("")),
            issue: t.issue,
            labels: clip(&t.labels),
            shadow: t.shadow,
            tincan_event: event.as_str().to_string(),
            at: crate::db::now_rfc3339(),
            requeued: false,
        };
        entry.id = format!("{}|{}|{}", entry.task, entry.tincan_event, entry.at);
        if let Err(e) = store_deferred(&cfg.state_db, &entry) {
            tracing::warn!(task = %entry.task, "tincan ping for the hub not kept, sending it from here: {e:#}");
            return false;
        }
        push_pending(&cfg.state_db, entry);
    }
    true
}

/// Queue `entry` for the next report unless it is queued already (a restart
/// can read its row back while it is being deferred).
fn push_pending(state_db: &std::path::Path, entry: PendingTincan) {
    let mut map = SUPPRESSED_TINCAN.lock().unwrap_or_else(|e| e.into_inner());
    let list = map.entry(state_db.to_path_buf()).or_default();
    if !list.iter().any(|p| p.id == entry.id) {
        list.push(entry);
    }
}

fn store_deferred(state_db: &std::path::Path, entry: &PendingTincan) -> Result<()> {
    let db = crate::db::Db::open(state_db)?;
    db.meta_set(
        &format!("{DEFERRED}{}", entry.id),
        &serde_json::to_string(entry)?,
    )
}

/// After a restart (or a new hub target), when a full report queue drops
/// their events, or when the hub did not take them (`only`, #616): the
/// deferred `[notify.tincan]` pings to put back on a report (#614), so the
/// hub still sends them. If the hub no longer takes pings, this worker sends
/// them itself and returns none.
fn requeue_deferred(db: &Db, cfg: &Config, only: Option<&[String]>) -> Vec<PendingTincan> {
    let takes = hub_accepts_tincan_pings(cfg);
    let mut out = Vec::new();
    for (id, raw) in db.meta_with_prefix(DEFERRED).unwrap_or_default() {
        if only.is_some_and(|ids| !ids.contains(&id)) {
            continue;
        }
        let key = format!("{DEFERRED}{id}");
        let parsed = serde_json::from_str::<PendingTincan>(&raw)
            .ok()
            .and_then(|p| Some((report_tincan_event(&p.kind, &p.tincan_event)?, p)));
        let Some((event, mut p)) = parsed else {
            db.meta_delete(&key).or_log("db.meta_delete");
            continue;
        };
        p.id = id;
        p.requeued = true;
        let age =
            crate::rfc3339::parse(&p.at).map(|t| Timestamp::now().duration_since(t).as_secs());
        if age.is_none_or(|a| a > GIVE_UP_SECS) {
            tracing::warn!(task = %p.task, "dropping a tincan ping left to the hub over a day ago");
            db.meta_delete(&key).or_log("db.meta_delete");
        } else if takes {
            tracing::info!(task = %p.task, "tincan ping for the hub not taken yet; it goes with the next report");
            out.push(p);
        } else if send_deferred_here(cfg, event, p) {
            db.meta_delete(&key).or_log("db.meta_delete");
        }
    }
    out
}

/// [`requeue_deferred`] onto the next report's pending pings.
fn requeue_deferred_pending(db: &Db, cfg: &Config, only: Option<&[String]>) {
    for p in requeue_deferred(db, cfg, only) {
        push_pending(&cfg.state_db, p);
    }
}

/// Send a deferred ping from this worker, the way the hub would have: same
/// fields, no owner routing (`worker` set). `true` only once the tincan queue
/// took it (or it is a shadow task's): `false` keeps the row, also when this
/// worker's own `[notify.tincan]` would send nothing (off, filtered, no agent).
fn send_deferred_here(cfg: &Config, event: crate::notify::Event, p: PendingTincan) -> bool {
    if p.shadow {
        return true;
    }
    let task = crate::tincan::TincanTask {
        key: p.task,
        worker: cfg.hub_report.worker.clone(),
        labels: p.labels,
        repo: (!p.repo.is_empty()).then_some(p.repo),
        issue: p.issue,
        status: p.status,
        ..crate::tincan::TincanTask::default()
    };
    if !cfg.notify.tincan.enabled
        || !crate::notify::tincan_allows(&cfg.notify.tincan, event)
        || crate::tincan::route_agent(cfg, Some(&task)).is_none()
    {
        tracing::warn!(task = %task.key, "the hub no longer takes tincan pings and this worker would not send one; keeping it");
        return false;
    }
    tracing::info!(task = %task.key, "the hub no longer takes tincan pings; sending a deferred one from here");
    crate::tincan::try_notify_ctx(cfg, event, "", false, Some(&task))
}

/// A report that carried deferred pings landed. Those the hub names in
/// `tincan_taken` (its tincan queue took them, or it had sent them already,
/// or it has nothing to send for them) leave the state db (#616). The rest
/// are kept and their ids returned, to go again: a full hub queue does not
/// lose a ping. A hub older than #616 sends no `tincan_taken`, so it confirms
/// none and every row is kept until a later answer or the one-day drop; the
/// resend carries the same event (task, kind, status, `at`) and the hub's
/// dedupe marker keeps it from pinging twice.
fn settle_deferred(db: &Db, sent: &[TaskEvent], reply: &Value) -> Vec<String> {
    let taken: Vec<&str> = reply
        .get("tincan_taken")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut keep = Vec::new();
    for e in sent.iter().filter(|e| !e.deferred.is_empty()) {
        if taken.contains(&ping_ack_id(e).as_str()) {
            db.meta_delete(&format!("{DEFERRED}{}", e.deferred))
                .or_log("db.meta_delete");
        } else {
            keep.push(e.deferred.clone());
        }
    }
    keep
}

/// How the hub names a deferred ping in `tincan_taken` (#616): the event's
/// task, kind, status and `at`, cleaned the same way on both ends.
fn ping_ack_id(e: &TaskEvent) -> String {
    format!(
        "{}|{}|{}|{}",
        clean(&e.task),
        clean(&e.kind),
        clean(&e.status),
        clean(&e.at)
    )
}

/// A report event that carries only the deferred ping `p`.
fn tincan_only_event(p: PendingTincan) -> TaskEvent {
    TaskEvent {
        kind: p.kind,
        task: p.task,
        status: p.status,
        repo: p.repo,
        issue: p.issue,
        at: p.at,
        shadow: p.shadow,
        tincan_event: p.tincan_event,
        tincan_only: true,
        labels: p.labels,
        deferred: p.id,
        ..TaskEvent::default()
    }
}

fn drain_suppressed_tincan(state_db: &std::path::Path) -> Vec<PendingTincan> {
    let mut map = SUPPRESSED_TINCAN.lock().unwrap_or_else(|e| e.into_inner());
    map.remove(state_db).unwrap_or_default()
}

fn annotate_report_events(db: &Db, cfg: &Config, events: &mut Vec<TaskEvent>) {
    let pending = drain_suppressed_tincan(&cfg.state_db);
    let mut extras = Vec::new();
    for mut p in pending {
        // Attach only when task, kind, and status all match an unlabeled diff
        // row; otherwise leave the diff row unlabeled and emit a `tincan_only`
        // extra so unrelated rows (interrupt, queue) are never mis-labeled and
        // `hub_watch` does not move the stuck clock.
        if let Some(e) = events.iter_mut().find(|e| {
            !p.requeued
                && e.task == p.task
                && e.kind == p.kind
                && e.status == p.status
                && e.tincan_event.is_empty()
        }) {
            // #616: a resend (a `tincan_only` event) carries the `at` of
            // this event, so the hub's dedupe marker matches it. Only a ping
            // fresh from `defer_tincan_to_hub` gets here (not `requeued`), so
            // no `at` the hub may have marked is changed.
            if p.at != e.at {
                p.at = e.at.clone();
                if let Ok(raw) = serde_json::to_string(&p) {
                    let key = format!("{DEFERRED}{}", p.id);
                    db.meta_set(&key, &raw).or_log("db.meta_set");
                }
            }
            e.tincan_event = p.tincan_event;
            e.labels = p.labels;
            e.deferred = p.id;
        } else {
            extras.push(p);
        }
    }
    events.extend(extras.into_iter().map(tincan_only_event));
    for e in events
        .iter_mut()
        .filter(|e| e.kind == "finish" && !e.tincan_only)
    {
        if let Ok(Some(t)) = db.get_task(&e.task) {
            e.verdict = finish_verdict(cfg, &t);
        }
    }
    // #513: what a failed task said, so the hub's watch can tell a flake
    // from a code failure without the worker running watch.
    for e in events
        .iter_mut()
        .filter(|e| e.kind == "fail" && e.status == "failed" && !e.tincan_only)
    {
        if let Ok(Some(t)) = db.get_task(&e.task) {
            let (text, outcome) = crate::telegram::watch::failure_text(db, &t);
            e.error = error_tail(&text);
            e.outcome = clip(outcome.as_deref().unwrap_or(""));
        }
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
                    verdict: String::new(),
                    owner: String::new(),
                    note: String::new(),
                    shadow: row.shadow,
                    ..TaskEvent::default()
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
    /// The atr version the hub last answered with (#418); empty = none yet.
    hub_version: String,
    /// Hub cancels dealt with and not yet acked (`Report::cancelled`). They
    /// stay until a report carrying them is delivered.
    cancel_acks: Vec<String>,
    /// Hub cancels that failed here, tried after the others (#555).
    cancel_backlog: CancelBacklog,
    /// `upgrade_to` of the report in flight (#418).
    asked: String,
    /// The version the hub's last answer gave this worker the upgrade slot
    /// for; empty = no slot.
    upgrade_slot: String,
    /// The hub's last `upgrade_hold`; `None` = it never said (an older hub
    /// hands out no slot).
    upgrade_hold: Option<bool>,
    /// `(task, at)` of the held needs_attention events the report in flight
    /// carries (#424).
    held_in_flight: Vec<(String, String)>,
    /// Ids of the task alert cards the report in flight carries (#447).
    alerts_in_flight: Vec<String>,
    /// The hub answered a report as a doorbell (no key) and this was logged.
    keyless_warned: bool,
    /// The last answer was a doorbell: wait `retry` before the next report
    /// instead of resending the kept events every tick.
    doorbell: bool,
    /// Revision of `shared.prompt_alert` last sent (#510).
    prompt_alert_rev: u64,
    /// The hub's answers are not acted on (#555, [`hub_trusted`]).
    untrusted: bool,
    /// Hub cancels ignored for [`Self::untrusted`] since the last warning.
    ignored_cancels: usize,
    /// Deferred `[notify.tincan]` pings (their [`DEFERRED`] ids) a landed
    /// report carried but the hub did not say it took (#616): they ride the
    /// next report that goes anyway.
    retry_deferred: Vec<String>,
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
        let untrusted = matches!(target, Target::Http { .. }) && !hub_trusted(cfg);
        if untrusted && !self.untrusted {
            tracing::warn!("{}", untrusted_line(&cfg.hub_report.hub_url));
        }
        self.untrusted = untrusted;
        let rows = match shared.db.task_report_rows() {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("hub report: task read failed: {e:#}");
                return None;
            }
        };
        if self.prev.is_none() {
            seed_hub_tincan_pings(&shared.db, cfg, self.untrusted);
            requeue_deferred_pending(&shared.db, cfg, None);
        }
        let now = crate::db::now_rfc3339();
        let (next, events) = diff(
            self.prev.as_ref(),
            &rows,
            &|key| shared.db.last_run_outcome(key).ok().flatten(),
            &now,
        );
        self.prev = Some(next);
        let mut events = events;
        annotate_report_events(&shared.db, cfg, &mut events);
        self.queue.extend(events);
        if self.queue.len() > MAX_QUEUED_EVENTS {
            let drop = self.queue.len() - MAX_QUEUED_EVENTS;
            // #614: a deferred ping in a dropped event rides the next report.
            let lost: Vec<String> = self
                .queue
                .drain(..drop)
                .filter(|e| !e.deferred.is_empty())
                .map(|e| e.deferred)
                .collect();
            if !lost.is_empty() {
                requeue_deferred_pending(&shared.db, cfg, Some(&lost));
            }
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
        let upgrade_to = crate::follow_hub::asking(&shared.db);
        let (prompt_state, login_health, prompt_alert_rev) = shared.caches.prompt_alert.snapshot();
        // A chat reply was held since the last look: it goes now.
        let reply_now = shared.fleet.hub_link.take_reply();
        let due = match (self.last_attempt, self.last_ok) {
            (None, _) => true,
            // A new ask for the upgrade slot (or giving it back), or a
            // prompt/login health update, goes now.
            (Some(_), Some(_))
                if self.failures == 0
                    && (upgrade_to != self.asked || prompt_alert_rev != self.prompt_alert_rev) =>
            {
                true
            }
            // The last report failed: wait `retry`, whatever is queued.
            (Some(at), _) if self.failures > 0 => at.elapsed() >= retry,
            (Some(_), Some(ok)) => {
                !self.queue.is_empty()
                    || reply_now
                    || ok.elapsed() >= interval
                    || (ok.elapsed() >= HELD_GAP
                        && (has_held(&shared.db) || alerts::has_held(&shared.db)))
            }
            (Some(at), None) => at.elapsed() >= retry,
        };
        let backing_off = self.doorbell && self.last_attempt.is_some_and(|a| a.elapsed() < retry);
        if !due || backing_off {
            return None;
        }
        self.last_attempt = Some(Instant::now());
        self.asked = upgrade_to.clone();
        self.retry_deferred_pings(&shared.db, cfg);
        self.prompt_alert_rev = prompt_alert_rev;
        // #424: the needs_attention events held for the hub ride on every
        // report, after the queue, until the hub says it stored them.
        let held = if matches!(target, Target::Http { .. }) {
            held_events(&shared.db, &shared.fleet, cfg)
        } else {
            Vec::new()
        };
        self.held_in_flight = held
            .iter()
            .map(|e| (e.task.clone(), e.at.clone()))
            .collect();
        let mut events = self.queue.clone();
        events.extend(held);
        // #447: task alert cards left to the hub's chat bot, the same way.
        let alerts = if matches!(target, Target::Http { .. }) {
            alerts::held_alerts(&shared.db, cfg)
        } else {
            Vec::new()
        };
        self.alerts_in_flight = alerts.iter().map(|a| a.id.clone()).collect();
        Some(Report {
            worker: target.worker().to_string(),
            version: crate::VERSION.to_string(),
            interval_secs: interval.as_secs(),
            boot: !self.booted,
            heartbeat: beat(shared, cfg, &rows),
            events,
            cancelled: self.cancel_acks.clone(),
            upgrade_to,
            alerts,
            prompt_state,
            login_health,
        })
    }

    /// #616: deferred pings the hub did not take go with this report (or,
    /// if the hub no longer takes pings, from this worker), so a long-running
    /// worker does not wait for a restart or the one-day drop.
    fn retry_deferred_pings(&mut self, db: &Db, cfg: &Config) {
        if self.retry_deferred.is_empty() {
            return;
        }
        let ids = std::mem::take(&mut self.retry_deferred);
        let again = requeue_deferred(db, cfg, Some(&ids));
        // A row this worker could not send itself (the hub no longer takes
        // pings) stays in the state db: try it again with the next report.
        for id in ids {
            let kept = db.meta_get(&format!("{DEFERRED}{id}"));
            if !again.iter().any(|p| p.id == id) && kept.ok().flatten().is_some() {
                self.retry_deferred.push(id);
            }
        }
        self.queue.extend(again.into_iter().map(tincan_only_event));
    }

    /// #555: drop what an untrusted hub answered: no drain, no cancels, no
    /// upgrade slot or hold. Ignored cancels are logged once per 100.
    fn ignore_untrusted(&mut self, reply: &Value) {
        self.drain = None;
        self.cancel_acks.clear();
        self.upgrade_hold = None;
        self.upgrade_slot.clear();
        let n = reply
            .get("cancel")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if n > 0 {
            if self.ignored_cancels == 0 {
                tracing::warn!(
                    count = n,
                    "hub report: the hub asked to cancel task(s); ignored, hub_url is plain http to another host ([hub_report] trust_plain_http)"
                );
            }
            self.ignored_cancels = (self.ignored_cancels + 1) % 100;
        }
    }

    /// Record how the report from [`Self::step`] went. `sent` is how many
    /// task events it carried; they leave the queue only on success.
    pub fn settle(&mut self, shared: &Shared, sent: usize, result: &Result<Value>) {
        let target = self.target.clone();
        let was_failing = self.failures > 0;
        match result {
            Ok(reply) if reply.get("doorbell").and_then(Value::as_bool) == Some(true) => {
                // No key: the hub stored the heartbeat and nothing else.
                // Keep the events, cards and acks for a report with the key.
                self.held_in_flight.clear();
                self.alerts_in_flight.clear();
                self.hub_version = hub_version_of(reply);
                // The hub gave no slot to a report it did not trust: a grant
                // from an earlier keyed answer is not kept.
                self.upgrade_slot = String::new();
                // #555: an untrusted (plain-HTTP) answer sets no hold either.
                self.upgrade_hold = if self.untrusted {
                    None
                } else {
                    reply.get("upgrade_hold").and_then(Value::as_bool)
                };
                self.doorbell = true;
                settle_tincan_pings(&shared.config, &shared.db, false);
                self.booted = true;
                self.last_ok = Some(Instant::now());
                self.last_ok_at = crate::db::now_rfc3339();
                self.failures = 0;
                if !self.keyless_warned {
                    tracing::warn!("the hub took this worker's report without its key (it is a doorbell only); events and cards are kept until the key is accepted: check [hub_report] command_token_file");
                    self.keyless_warned = true;
                }
            }
            Ok(reply) => {
                self.keyless_warned = false;
                self.doorbell = false;
                let sent = sent.min(self.queue.len());
                for id in settle_deferred(&shared.db, &self.queue[..sent], reply) {
                    if !self.retry_deferred.contains(&id) {
                        self.retry_deferred.push(id);
                    }
                }
                self.queue.drain(..sent);
                settle_held(shared, &std::mem::take(&mut self.held_in_flight), reply);
                // A full report left rows behind: the next one goes now (#540).
                if self.alerts_in_flight.len() >= alerts::MAX_PER_REPORT {
                    shared.fleet.hub_link.reply_held();
                }
                alerts::settle_alerts(
                    &shared.config,
                    &shared.db,
                    &std::mem::take(&mut self.alerts_in_flight),
                    reply,
                );
                // #555: an untrusted answer cannot turn off this worker's own
                // lifecycle pings; `tincan_pings` is not read from it.
                let takes_tincan = !self.untrusted
                    && reply.get("tincan_pings").and_then(Value::as_bool) == Some(true);
                settle_tincan_pings(&shared.config, &shared.db, takes_tincan);
                self.hub_version = hub_version_of(reply);
                if self.untrusted {
                    // #555: a plain-HTTP answer from another host may have
                    // been changed on the way. Nothing in it that commands
                    // this worker (cancel, drain, upgrade) is acted on. Its
                    // delivery state above still is (`sent_back_*`,
                    // `alerts_*`, `chat_alerts`, `chat_replies`): ignored,
                    // a held card would ride every report until the
                    // fallback sent it a second time, a full report of them
                    // would hold back every newer card, and a worker with no bot of
                    // its own (its chat goes through the hub) could send
                    // none at all. A `refused` ack only makes this worker
                    // send the card itself. Someone on the path can fake a
                    // `stored` ack or the chat flags, as they can drop the
                    // reports; only https protects delivery.
                    self.ignore_untrusted(reply);
                } else {
                    self.drain = reply.get("drain").and_then(Value::as_bool);
                    // The acks went out with this report; the hub forgot them
                    // before it answered, so new ones only come from this reply.
                    self.cancel_acks = apply_hub_cancel(shared, reply, &mut self.cancel_backlog);
                    self.upgrade_hold = reply.get("upgrade_hold").and_then(Value::as_bool);
                    self.upgrade_slot =
                        if reply.get("upgrade_slot").and_then(Value::as_bool) == Some(true) {
                            self.asked.clone()
                        } else {
                            String::new()
                        };
                }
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
            hub_version: self.hub_version.clone(),
            upgrade_slot: self.upgrade_slot.clone(),
            upgrade_hold: self.upgrade_hold,
        };
        // In the state db, not in memory: `atr status` and `atr doctor` are
        // other processes and must see the same delivery state as `/status`.
        if let Ok(text) = serde_json::to_string(&link) {
            shared.db.meta_set(META_STATE, &text).or_log("db.meta_set");
        }
    }
}

/// The hub's `hub_version` from a report reply, cleaned like any text from
/// another host. Empty when the hub does not send one.
fn hub_version_of(reply: &Value) -> String {
    let v = reply
        .get("hub_version")
        .and_then(Value::as_str)
        .unwrap_or("");
    crate::util::truncate_utf8(&clean(v), MAX_VERSION_BYTES).to_string()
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

fn beat(shared: &Shared, cfg: &Config, rows: &[TaskReportRow]) -> Beat {
    let mut running: Vec<String> = crate::util::lock_or_recover(&shared.run.inflight)
        .keys()
        .cloned()
        .collect();
    running.sort();
    // With `[host] adaptive` on, the hub sees the total cap that applies
    // now (#508), so it does not hand over work the worker would hold.
    let adaptive = crate::host::adaptive_now(&cfg.host);
    let slots = crate::slots::live_counts(cfg, &shared.db, running.iter().map(String::as_str))
        .to_json(&crate::slots::effective_host(&cfg.host, adaptive.as_ref()));
    running.truncate(MAX_RUNNING_KEYS);
    let live = running
        .iter()
        .filter_map(|k| {
            let run = shared
                .db
                .open_run_for_task(k)
                .ok()
                .flatten()
                .and_then(|id| shared.db.run_by_id(id).ok().flatten())?;
            let f = crate::live_state::fields(&shared.db, cfg, "running", Some(&run));
            Some(LiveRun {
                task: k.clone(),
                live_state: f["live_state"].as_str()?.to_string(),
                last_output_age_secs: f["last_output_age_secs"].as_u64(),
            })
        })
        .collect();
    let count = |s: &str| rows.iter().filter(|r| r.status == s).count() as u64;
    Beat {
        running,
        live,
        queued: count("queued"),
        held: count("held"),
        intake_paused: shared.intake.paused.load(Ordering::Relaxed),
        slots: Some(slots),
        watch: crate::telegram::watch::enabled(&shared.db, cfg)
            && crate::telegram::watch::target(&shared.db, cfg).is_some(),
    }
}

/// POST one report. No redirects: a report goes to the configured hub only.
pub fn post(url: &str, report: &Report) -> Result<Value> {
    post_keyed(url, report, None)
}

/// [`post`] with the worker's key as a bearer token (#447 part 3), so the
/// hub keeps the buttons of the assistant's messages in it.
pub fn post_keyed(url: &str, report: &Report, key: Option<&str>) -> Result<Value> {
    // One client per process, so the connection to the hub is reused (#541).
    static AGENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        ureq::AgentBuilder::new()
            .timeout(SEND_TIMEOUT)
            .redirects(0)
            .build()
    });
    let mut req = AGENT.post(url);
    if let Some(k) = key {
        req = req.set("Authorization", &format!("Bearer {k}"));
    }
    let resp = req.send_json(report);
    match resp {
        Ok(r) if r.status() == 200 => Ok(crate::util::read_json(r).unwrap_or(Value::Null)),
        Ok(r) => bail!("POST {url}: HTTP {}", r.status()),
        Err(ureq::Error::Status(code, r)) => {
            let body: Value = crate::util::read_json(r).unwrap_or(Value::Null);
            let why = body.get("error").and_then(|e| e.as_str()).unwrap_or("");
            bail!("POST {url}: HTTP {code} {why}")
        }
        Err(e) => bail!("POST {url}: {e}"),
    }
}

/// The key a report carries (#447 part 3): `[hub_report] command_token_file`,
/// sent only to an `https://` or loopback `hub_url` (as chat `/drain` is).
/// With it the hub keeps every button of the assistant's, watch's and items'
/// messages the report carries; without it, only a task card's own.
pub fn report_key(cfg: &Config) -> Option<String> {
    let path = cfg.hub_report.command_token_file.as_deref()?;
    if !crate::hub_command::safe_url(&cfg.hub_report.hub_url) {
        return None;
    }
    crate::hub_command::read_key(path)
}

/// Hub side: whether a report's `Authorization` header holds this hub's
/// `[hub] command_token_file` key. A wrong or missing key is no error: the
/// report is taken as one without a key.
pub fn report_keyed(cfg: &Config, authorization: Option<&str>) -> bool {
    let Some(got) = authorization.and_then(crate::mcp::bearer_token) else {
        return false;
    };
    let want = cfg
        .hub
        .command_token_file
        .as_deref()
        .and_then(crate::hub_command::read_key);
    let ok = want.is_some_and(|w| crate::mcp::tokens_equal(&got, &w));
    if !ok {
        tracing::warn!("hub: a report came with a key that is not [hub] command_token_file; taken as one without a key");
    }
    ok
}

fn deliver(shared: &Shared, target: &Target, report: Report) -> Result<Value> {
    match target {
        Target::Http { url, .. } => {
            let key = report_key(&shared.config.read());
            post_keyed(url, &report, key.as_deref())
        }
        Target::Local { .. } => {
            // In process: there is no HTTP route to forge, so it counts as keyed.
            let reply = receive_keyed(shared, report, true);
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
        let cfg = shared.config.snapshot();
        let tgt = target(&cfg).filter(|t| hub_here || matches!(t, Target::Http { .. }));
        let Some(tgt) = tgt else {
            if rep.target.is_some() {
                rep = Reporter::default();
                shared.db.meta_set(META_STATE, "").or_log("db.meta_set");
            }
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        };
        let s = shared.clone();
        let step = tokio::task::spawn_blocking(move || {
            let report = rep.step(&s, &cfg, &tgt);
            if let Some(report) = report {
                let sent = report.events.len();
                let replies = report
                    .alerts
                    .iter()
                    .filter(|a| !a.reply_to.is_empty())
                    .count();
                let sending = Instant::now();
                let result = deliver(&s, &tgt, report);
                if replies > 0 {
                    tracing::info!(
                        replies,
                        ok = result.is_ok(),
                        ms = sending.elapsed().as_millis() as u64,
                        "hub report: chat reply handed to the hub"
                    );
                }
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
        // A held chat reply wakes the loop at once (#540): the
        // answer must not wait for the next tick.
        tokio::select! {
            _ = tokio::time::sleep(TICK) => {}
            _ = shared.fleet.hub_link.reply_wake() => {}
        }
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
    /// The atr version the hub last answered with (#418). Empty = the hub
    /// has not answered yet, or it sends no version.
    #[serde(default)]
    pub hub_version: String,
    /// The version the hub's last answer gave this worker the upgrade slot
    /// for (#418). Empty = no slot.
    #[serde(default)]
    pub upgrade_slot: String,
    /// The hub's last word on holding upgrades (`[hub] upgrade_hold`).
    /// `None` = the hub never said: it is too old to hand out a slot.
    #[serde(default)]
    pub upgrade_hold: Option<bool>,
}

impl Link {
    /// How this atr stands against the hub's version, when both are known.
    pub fn skew(&self) -> Option<crate::hub::dash::Skew> {
        crate::hub::dash::version_skew(crate::VERSION, &self.hub_version)
    }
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
    /// A worker's report stored a chat reply: the hub's chat-reply loop
    /// sends it now, not after the next full hub pass.
    chat: tokio::sync::Notify,
    /// Worker side: a chat reply was held for the hub since the report loop
    /// last looked, and the wake for that loop (#540).
    reply: AtomicBool,
    reply_wake: tokio::sync::Notify,
    /// Worker side: answers being held row by row ([`Self::hold_batch`]).
    holding: std::sync::atomic::AtomicUsize,
    /// Hub side: one chat-outbox flush at a time, so a reply is never sent
    /// twice (`alerts::flush_chat_alerts`).
    pub(crate) flush: std::sync::Mutex<()>,
}

thread_local! {
    /// The id of the answer this thread is holding (`<task>:<run>`), for
    /// its rows. Per thread: two chats' answers can be held at once.
    static BATCH_ANSWER: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// While alive, a held chat reply does not wake the report loop; dropping
/// it wakes the loop once if a reply was held meanwhile (#540).
pub struct HoldBatch<'a> {
    rt: &'a Runtime,
    /// This thread's answer id before the batch.
    before: String,
}

impl Drop for HoldBatch<'_> {
    fn drop(&mut self) {
        BATCH_ANSWER.with(|a| *a.borrow_mut() = std::mem::take(&mut self.before));
        if self.rt.holding.fetch_sub(1, Ordering::SeqCst) == 1
            && self.rt.reply.load(Ordering::SeqCst)
        {
            self.rt.reply_wake.notify_one();
        }
    }
}

/// Who holds the upgrade slot, for which version, until when (RFC 3339).
/// Kept in the hub's state db (`meta`), so a hub restart in the middle of a
/// worker's upgrade does not hand the slot to a second worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Lease {
    worker: String,
    version: String,
    until: String,
}

/// `meta` key of the hub's [`Lease`].
const META_LEASE: &str = "hub_upgrade_lease";

/// How long one grant of the upgrade slot lasts. The worker asks again with
/// every report while it still wants it, so the lease only runs out when the
/// worker went quiet (an upgrade that never came back).
pub const UPGRADE_LEASE: Duration = Duration::from_secs(15 * 60);

fn lease_live(l: &Lease, now: Timestamp) -> bool {
    crate::rfc3339::parse(&l.until).is_some_and(|t| t > now)
}

/// The upgrade slot for `worker` (#418), in one transaction on the hub's
/// state db. `want` is the version it asks to upgrade to now (empty = it
/// does not ask), `running` the version it runs. True when the slot is this
/// worker's: it was free, its lease ran out, or this worker holds it already
/// (the ask renews it). A worker that stops asking, or reports the version
/// it asked for, gives it back. A db error gives no slot.
pub fn upgrade_slot(
    db: &crate::db::Db,
    worker: &str,
    want: &str,
    running: &str,
    now: Timestamp,
) -> bool {
    let mut given = false;
    let res = db.meta_update(META_LEASE, |old| {
        let mut lease: Option<Lease> = old
            .filter(|t| !t.is_empty())
            .and_then(|t| serde_json::from_str(t).ok());
        let before = lease.clone();
        if lease.as_ref().is_some_and(|l| !lease_live(l, now)) {
            lease = None;
        }
        if let Some(l) = lease.as_ref().filter(|l| l.worker == worker) {
            let arrived = crate::hub::dash::version_skew(running, &l.version).is_none()
                && !running.trim().is_empty();
            if want.is_empty() || arrived {
                lease = None;
            }
        }
        // Nothing to ask for: empty, or the version it already runs.
        let runs_it =
            !running.trim().is_empty() && crate::hub::dash::version_skew(running, want).is_none();
        if !want.is_empty() && !runs_it && lease.as_ref().is_none_or(|l| l.worker == worker) {
            let until = now
                .checked_add(jiff::SignedDuration::from_secs(
                    UPGRADE_LEASE.as_secs() as i64
                ))
                .unwrap_or(now);
            lease = Some(Lease {
                worker: worker.to_string(),
                version: want.to_string(),
                until: until.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
            });
            given = true;
        }
        (lease != before).then(|| {
            lease
                .as_ref()
                .and_then(|l| serde_json::to_string(l).ok())
                .unwrap_or_default()
        })
    });
    if let Err(e) = res {
        tracing::warn!(worker, "hub: upgrade slot not read: {e:#}");
        return false;
    }
    given
}

/// The worker that holds the upgrade slot now, and the version, if any.
pub fn upgrade_holder(db: &crate::db::Db, now: Timestamp) -> Option<(String, String)> {
    db.meta_get(META_LEASE)
        .ok()
        .flatten()
        .filter(|t| !t.is_empty())
        .and_then(|t| serde_json::from_str::<Lease>(&t).ok())
        .filter(|l| lease_live(l, now))
        .map(|l| (l.worker, l.version))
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

    /// Worker side: a chat reply was held for the hub. The report loop
    /// sends it at once.
    pub fn reply_held(&self) {
        self.reply.store(true, Ordering::SeqCst);
        if self.holding.load(Ordering::SeqCst) == 0 {
            self.reply_wake.notify_one();
        }
    }

    /// Hold the rows of one answer (its parts, its Confirm card) and wake
    /// the report loop once, when the guard drops, so they go together.
    /// `answer` (`<task>:<run>`) goes on each of those rows.
    pub fn hold_batch(&self, answer: &str) -> HoldBatch<'_> {
        self.holding.fetch_add(1, Ordering::SeqCst);
        let before = BATCH_ANSWER.with(|a| std::mem::replace(&mut *a.borrow_mut(), answer.into()));
        HoldBatch { rt: self, before }
    }

    /// The id of the answer this thread is holding, empty outside a batch.
    pub fn batch_answer(&self) -> String {
        BATCH_ANSWER.with(|a| a.borrow().clone())
    }

    /// True once per [`Self::reply_held`] (several fold into one); false
    /// while an answer is still being held.
    pub fn take_reply(&self) -> bool {
        self.holding.load(Ordering::SeqCst) == 0 && self.reply.swap(false, Ordering::SeqCst)
    }

    /// Resolves at the next [`Self::reply_held`] (or at once if one is
    /// pending).
    pub async fn reply_wake(&self) {
        self.reply_wake.notified().await
    }

    /// A worker's report stored a chat reply for this hub's bot.
    pub fn push_chat(&self) {
        self.chat.notify_one();
    }

    /// Resolves at the next [`Self::push_chat`] (or at once if one is
    /// pending).
    pub async fn chat_pushed(&self) {
        self.chat.notified().await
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
    receive_keyed(shared, report, false)
}

/// Most entries of a list in a report or a reply that are looked at (#555):
/// the body limit alone lets a report carry thousands of tiny entries, each
/// a log line or a write. A worker never sends more than these.
const MAX_REPORT_EVENTS: usize = MAX_QUEUED_EVENTS + MAX_HELD_PER_REPORT;
/// Cancels a worker acks, or applies from one reply.
pub(crate) const MAX_CANCELS: usize = 100;
/// Prompt and login entries (one per provider and kind).
const MAX_PROMPT_ENTRIES: usize = 64;

/// Cut every list of a received report to what a worker sends (#555).
fn bound(report: &mut Report) {
    report.events.truncate(MAX_REPORT_EVENTS);
    report.cancelled.truncate(MAX_CANCELS);
    report.alerts.truncate(alerts::MAX_PER_REPORT * 4);
    report.heartbeat.running.truncate(MAX_RUNNING_KEYS);
    report.heartbeat.live.truncate(MAX_RUNNING_KEYS);
    if let Some(p) = report.prompt_state.as_mut() {
        p.truncate(MAX_PROMPT_ENTRIES);
    }
    if let Some(l) = report.login_health.as_mut() {
        l.truncate(MAX_PROMPT_ENTRIES);
    }
}

/// Parse the worker-suppressed `[notify.tincan]` lifecycle event carried on a
/// `finish` or `fail` report event, or `None` when the worker did not suppress
/// a ping for that transition.
fn report_tincan_event(kind: &str, tincan_event: &str) -> Option<crate::notify::Event> {
    use crate::notify::Event;
    if !matches!(kind, "finish" | "fail") {
        return None;
    }
    match tincan_event.trim() {
        "finished" => Some(Event::Finished),
        "failed" => Some(Event::Failed),
        "needs_attention" => Some(Event::NeedsAttention),
        "cancelled" => Some(Event::Cancelled),
        _ => None,
    }
}

/// Send one `[notify.tincan]` ping from the hub for each `finish` or `fail`
/// event in an accepted worker report whose worker suppressed its local ping
/// (`tincan_event` set), using the hub's own `[notify.tincan]` config and only
/// the fields the report already carries. A dedupe marker in `meta` keeps a
/// retried report from asking twice; it is written only after the tincan
/// queue took the ping (#614), so a full queue or a crash before the hand-off
/// leaves the ping to the worker's retry. Returns the [`ping_ack_id`]s of the
/// deferred pings this hub is done with (#616), for `tincan_taken`: the
/// worker keeps and resends the others.
fn notify_report_tincan(
    cfg: &Config,
    db: &crate::db::Db,
    worker: &crate::hub_config::WorkerEntry,
    events: &[&TaskEvent],
) -> Vec<String> {
    if worker.local || !cfg.notify.tincan.enabled {
        return Vec::new();
    }
    events
        .iter()
        .filter(|e| !e.tincan_event.is_empty())
        .filter(|e| report_ping_done(cfg, db, worker, e, events))
        .map(|e| ping_ack_id(e))
        .collect()
}

/// One event of [`notify_report_tincan`]: `false` only when a ping was due
/// and is not sent nor marked (a full tincan queue, a failed marker read).
fn report_ping_done(
    cfg: &Config,
    db: &crate::db::Db,
    worker: &crate::hub_config::WorkerEntry,
    e: &TaskEvent,
    events: &[&TaskEvent],
) -> bool {
    // `#424` held needs_attention events are delivered via `send_back`
    // and the hub's durable outbox, not the immediate ping path.
    if !e.owner.trim().is_empty() {
        return true;
    }
    if e.status == "needs_attention"
        && events
            .iter()
            .any(|h| !h.owner.trim().is_empty() && h.task == e.task)
    {
        return true;
    }
    if e.shadow {
        return true;
    }
    let Some(event) = report_tincan_event(&e.kind, &e.tincan_event) else {
        return true;
    };
    if !crate::notify::tincan_allows(&cfg.notify.tincan, event) {
        return true;
    }
    let task_key = clean(&e.task);
    let status = clean(&e.status);
    let repo = clean(&e.repo);
    let labels = clean(&e.labels);
    let task = crate::tincan::TincanTask {
        key: task_key.clone(),
        worker: worker.name.clone(),
        status: status.clone(),
        labels,
        repo: (!repo.is_empty()).then_some(repo),
        issue: e.issue,
        ..crate::tincan::TincanTask::default()
    };
    // Skip before persisting a dedupe marker when no recipient agent is
    // configured for this task (neither a matching label agent nor
    // `default_agent`).
    if crate::tincan::route_agent(cfg, Some(&task)).is_none() {
        return true;
    }
    let dedupe_key = format!(
        "{TINCAN_PING_SENT}{}|{}|{}|{}|{}",
        worker.name,
        task_key,
        e.kind,
        status,
        clean(&e.at),
    );
    send_report_ping_once(cfg, db, &dedupe_key, event, &task)
}

/// Hub side: one report ping check-and-send at a time, so two reports that
/// carry the same event at once do not both send it.
static REPORT_PING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Send one hub report ping unless `dedupe_key` says it went already, and
/// mark it sent only once the tincan queue took it (#614).
fn send_report_ping_once(
    cfg: &Config,
    db: &crate::db::Db,
    dedupe_key: &str,
    event: crate::notify::Event,
    task: &crate::tincan::TincanTask,
) -> bool {
    let _one = REPORT_PING.lock().unwrap_or_else(|e| e.into_inner());
    match db.meta_get(dedupe_key) {
        Ok(None) => {}
        Ok(Some(_)) => return true,
        Err(err) => {
            tracing::warn!(key = %dedupe_key, "hub: tincan dedupe read failed: {err:#}");
            return false;
        }
    }
    if !crate::tincan::try_notify_ctx(cfg, event, "", false, Some(task)) {
        // Not marked, nor in `tincan_taken`: the worker sends the same
        // event again and that report tries again.
        return false;
    }
    db.meta_set(dedupe_key, &crate::db::now_rfc3339())
        .or_log("db.meta_set");
    true
}

/// [`receive`]; `keyed`: the report came with the hub's key
/// ([`report_keyed`]), so the buttons of its chat messages are kept.
pub fn receive_keyed(shared: &Shared, mut report: Report, keyed: bool) -> Reply {
    bound(&mut report);
    let cfg = shared.config.snapshot();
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
    beat.live.truncate(MAX_RUNNING_KEYS);
    for l in &mut beat.live {
        l.task = clean(&l.task);
        l.live_state = clean(&l.live_state);
    }
    // `slots` is the worker's own JSON: keep it only when it is small.
    if beat
        .slots
        .as_ref()
        .is_some_and(|s| s.to_string().len() > 1024)
    {
        beat.slots = None;
    }
    let trusted = keyed || cfg.hub.command_token_file.is_none();
    let now = crate::db::now_rfc3339();
    let last = events.last();
    let row = HubHeartbeat {
        worker: worker.name.clone(),
        at: now.clone(),
        version: crate::util::truncate_utf8(&clean(&report.version), MAX_VERSION_BYTES).to_string(),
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
    // The hub's watch reads `intake_paused` from the stored heartbeat: an
    // unkeyed report keeps the stored value.
    let stored = if trusted {
        shared.db.hub_record_heartbeat(&row)
    } else {
        shared.db.hub_record_heartbeat_keeping_pause(&row)
    };
    if let Err(e) = stored {
        tracing::warn!(worker = %worker.name, "hub: heartbeat not stored: {e:#}");
        return refuse(500, "the hub could not store the report");
    }
    for e in &events {
        let verdict = crate::util::truncate_utf8(&clean(&e.verdict), 20).to_string();
        if verdict.is_empty() {
            tracing::info!(
                worker = %worker.name,
                kind = %e.kind,
                task = %clean(&e.task),
                "hub: worker report"
            );
        } else {
            tracing::info!(
                worker = %worker.name,
                kind = %e.kind,
                task = %clean(&e.task),
                verdict = %verdict,
                "hub: worker report"
            );
        }
    }
    // #424: stored before the answer, or the report fails and is sent again.
    // With `[hub] command_token_file` set, a report without the key is a
    // doorbell: heartbeat and an early poll, nothing that changes hub
    // state. What it carries the worker keeps and sends itself.
    let (sent_back_stored, sent_back_refused) = if trusted {
        match send_back(&cfg, &shared.db, worker, &events) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(worker = %worker.name, "hub: needs_attention outbox not stored: {e:#}");
                return refuse(500, "the hub could not store the report");
            }
        }
    } else {
        (
            Vec::new(),
            events
                .iter()
                .filter(|e| e.status == "needs_attention" && !e.owner.trim().is_empty())
                .map(|e| format!("{}|{}", e.task, e.at))
                .collect(),
        )
    };
    // #513: the hub's watch reads the report (cheap writes; it tells on the
    // hub loop's next pass) and takes the cards it speaks for.
    // Not for an unkeyed report when a key is set: a forged `fail` event
    // would queue a watch message.
    if trusted {
        crate::hub_watch::note_report(
            &shared.db,
            &shared.serve,
            &cfg,
            worker,
            &report.heartbeat,
            &events,
            keyed,
        );
    }
    let (watch_took, cards) = if trusted {
        crate::hub_watch::take_cards(
            &shared.db,
            &shared.serve,
            &cfg,
            worker,
            &report.alerts,
            keyed,
        )
    } else {
        (Vec::new(), report.alerts.clone())
    };
    // #447: task alert cards for this hub's chat bot, stored before the
    // answer like the needs_attention above, then handed to the bot.
    let takes_alerts = alerts::hub_takes_alerts(&shared.serve, &cfg);
    let (alerts_stored, alerts_refused) = match alerts::take_alerts(
        takes_alerts && trusted,
        &cfg,
        &shared.db,
        worker,
        &cards,
        keyed,
    ) {
        Ok((mut stored, refused)) => {
            stored.extend(watch_took);
            (stored, refused)
        }
        Err(e) => {
            tracing::warn!(worker = %worker.name, "hub: task alert outbox not stored: {e:#}");
            return refuse(500, "the hub could not store the report");
        }
    };
    // #510: worker-reported macOS human prompts and daily CLI login health.
    // Stored in the hub's state db before answering; flushed by hub::run_loop.
    let pa_alerts = if trusted {
        match crate::prompt_alert::take_report(
            &shared.db,
            &worker.name,
            report.prompt_state.as_deref(),
            report.login_health.as_deref(),
            Timestamp::now(),
        ) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(worker = %worker.name, "hub: prompt/login alert state not stored: {e:#}");
                return refuse(500, "the hub could not store the report");
            }
        }
    } else {
        0
    };
    // The hub loop hands stored cards to the bot on its next pass; the push
    // makes that pass now. Not here: a send must not hold up the answer.
    let tincan_taken = if trusted {
        notify_report_tincan(&cfg, &shared.db, worker, &events)
    } else {
        Vec::new()
    };
    let poll = !events.is_empty() || report.boot || !alerts_stored.is_empty() || pa_alerts > 0;
    // A chat reply (an assistant answer) goes out at once, on its own
    // short pass, not behind the GitHub and worker reads of a full pass.
    let replies = report
        .alerts
        .iter()
        .filter(|a| !a.reply_to.is_empty() && alerts_stored.contains(&a.id))
        .count();
    if replies > 0 {
        tracing::info!(worker = %worker.name, replies, "hub: worker chat reply stored; sending it now");
        shared.fleet.hub_link.push_chat();
    }
    if poll {
        shared.fleet.hub_link.push();
    } else {
        tracing::debug!(worker = %worker.name, "hub: heartbeat");
    }
    // The upgrade slot (#418): one worker at a time, none while held.
    let want =
        crate::util::truncate_utf8(&clean(&report.upgrade_to), MAX_VERSION_BYTES).to_string();
    let hold = cfg.hub.upgrade_hold;
    let now_t = Timestamp::now();
    let had = upgrade_holder(&shared.db, now_t).map(|(w, _)| w);
    // An unkeyed report neither takes nor releases the lease.
    let slot = trusted
        && upgrade_slot(
            &shared.db,
            &worker.name,
            if hold { "" } else { &want },
            &report.version,
            now_t,
        );
    if slot && had.as_deref() != Some(worker.name.as_str()) {
        tracing::info!(worker = %worker.name, version = %want, "hub: upgrade slot given");
    } else if trusted && !want.is_empty() && !slot {
        tracing::debug!(worker = %worker.name, version = %want, hold, "hub: upgrade slot not free");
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
            // The hub took only the heartbeat: the worker keeps its events,
            // cards and cancel acks and sends them again with the key.
            "doorbell": !trusted,
            "worker": worker.name,
            "hub_version": crate::VERSION,
            "events": events.len(),
            "poll": poll,
            "open_lanes": open_lanes,
            // So the worker's own page can say it is draining (#242).
            // `hold` is the operator hold; a window does not clear it.
            "drain": worker.held(),
            "cancel": if trusted {
                cancels_for_reply(&shared.db, &worker.name, &report)
            } else {
                Vec::new()
            },
            // #424: the needs_attention events the hub took (`task|at`), and
            // the ones it will not send (no owner here): the worker sends
            // those itself.
            "sent_back_stored": sent_back_stored,
            "sent_back_refused": sent_back_refused,
            // #447: whether this hub's chat bot sends the workers' task
            // alerts, and what it did with the cards of this report (the
            // worker sends refused ones itself).
            "chat_alerts": takes_alerts,
            "alerts_stored": alerts_stored,
            "alerts_refused": alerts_refused,
            // #447 part 2: the front ends whose replies of chat-started
            // tasks it also sends (`alerts[].reply_to`); a worker holds no
            // reply for one this list does not name.
            "chat_replies": alerts::reply_fronts(takes_alerts, &cfg),
            // Whether this hub sends `[notify.tincan]` pings for worker-deferred
            // `finish`/`fail` events; an older hub omits this key so workers
            // keep sending locally. A hub with `[notify.tincan]` off sends
            // none (`notify_report_tincan`), so it must not take them.
            "tincan_pings": trusted && !worker.local && cfg.notify.tincan.enabled,
            // #616: the deferred pings (`task|kind|status|at`) this hub is
            // done with: sent, sent before, or nothing to send. The worker
            // keeps the others (a full tincan queue) and sends them again.
            "tincan_taken": tincan_taken,
            // #418: whether this worker may upgrade now, and the hub's hold.
            "upgrade_slot": slot,
            "upgrade_hold": hold,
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
        "hub_version": link.hub_version,
        "version_skew": link.skew().map(|k| k.word()),
        // #418: the upgrade slot the hub last gave, and its hold.
        "upgrade_slot": link.upgrade_slot,
        "upgrade_hold": link.upgrade_hold,
        // #447: task alert cards go out through the hub's chat bot.
        "chat_alerts_by_hub": hub_sends_alerts(cfg, db),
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
        let mut hub = String::new();
        if !s("hub_version").is_empty() {
            hub = format!("; hub atr {}", short_version(s("hub_version")));
            if !s("version_skew").is_empty() {
                hub.push_str(&format!(" (this atr is {})", s("version_skew")));
            }
        }
        let chat = if r.get("chat_alerts_by_hub").and_then(Value::as_bool) == Some(true) {
            "; task alerts: sent by the hub's chat bot"
        } else {
            ""
        };
        out.push(format!(
            "hub report: as {} to {} — {state}{hub}{chat}",
            s("worker"),
            s("target")
        ));
    }
    if let Some(list) = v.get("hub_heartbeats").and_then(|x| x.as_array()) {
        if !list.is_empty() {
            let own = v.get("version").and_then(|x| x.as_str()).unwrap_or("");
            let parts: Vec<String> = list
                .iter()
                .map(|h| {
                    let version = h.get("version").and_then(|x| x.as_str()).unwrap_or("");
                    let mut atr = String::new();
                    if !version.is_empty() {
                        atr = format!(", atr {}", short_version(version));
                        if let Some(k) = crate::hub::dash::version_skew(version, own) {
                            atr.push_str(&format!(" ({})", k.of_hub()));
                        }
                    }
                    format!(
                        "{} {}{atr}",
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

/// `0.1.80` from `0.1.80 (abc1234)`: the release, without the git sha.
fn short_version(v: &str) -> &str {
    v.split_whitespace().next().unwrap_or("")
}

// --------------------------------------------------------------- doctor

/// One `atr doctor` finding: `(name, ok, detail, hint)`.
pub type Finding = (String, bool, String, Option<String>);

/// Worker side (#418): does this atr run the hub's version? `None` until the
/// hub has answered with one (a hub older than the field sends none).
fn hub_version_finding(link: &Link, own: &str) -> Option<Finding> {
    let hub = link.hub_version.trim();
    if hub.is_empty() {
        return None;
    }
    let (own_s, hub_s) = (short_version(own), short_version(hub));
    Some(match crate::hub::dash::version_skew(own, hub) {
        None => (
            "hub version".to_string(),
            true,
            format!("this atr {own_s}, hub atr {hub_s}"),
            None,
        ),
        Some(k) => (
            "hub version".to_string(),
            false,
            format!("this atr {own_s} is {} (atr {hub_s})", k.of_hub()),
            Some(match k {
                crate::hub::dash::Skew::Behind => {
                    format!("run `atr upgrade {hub_s}` on this host when it is idle")
                }
                crate::hub::dash::Skew::Ahead => {
                    format!("upgrade the hub's host to atr {own_s}, or run the hub's version here")
                }
            }),
        ),
    })
}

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
        if let Some(f) = hub_version_finding(&link, crate::VERSION) {
            out.push(f);
        }
    }
    if cfg.hub.enabled {
        let beats = db.hub_heartbeats().unwrap_or_default();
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
            } else if w.weekend_off(now) {
                (true, format!("{text} (weekend off)"))
            } else if !w.in_window(w.zone_hm(now, &cfg.display_timezone)) {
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

/// One report now, as the worker's loop sends it (tests of other modules).
/// `Err`: the hub did not answer.
#[cfg(test)]
pub(crate) fn report_now_for_test(shared: &Shared, cfg: &Config) -> Result<Value> {
    let target = target(cfg).expect("a hub to report to");
    let mut rep = Reporter::default();
    let report = rep.step(shared, cfg, &target).expect("a report is due");
    let sent = report.events.len();
    let result = deliver(shared, &target, report);
    rep.settle(shared, sent, &result);
    result
}

/// Make every card or reply held for the hub `secs` older (tests).
#[cfg(test)]
pub(crate) fn age_held_for_test(db: &Db, secs: i64) {
    alerts::age_held_for_test(db, secs)
}

/// [`alerts::task_buttons_only`] for tests of other modules.
#[cfg(test)]
pub(crate) fn task_buttons_only_for_test(markup: &Value, task: &str) -> Option<Value> {
    alerts::task_buttons_only(markup, task)
}

mod automations;
mod bot_mail;
mod hub;
mod items;
mod lessons;
mod migrate;
mod owners;
mod pool;
mod runs;
pub mod schema;
mod tasks;
mod usage;

#[cfg(test)]
mod tests;

pub use bot_mail::{BotSend, NewBotMessage};
pub use hub::{QUOTA_SAMPLE_EVERY_SECS, QUOTA_SAMPLE_KEEP_DAYS};
use owners::{count_live_provider_runs_locked, has_open_run_conn, task_open_run_live};
pub use pool::SlotHolder;
pub use schema::{Newer, SchemaTooNew, CURRENT_SCHEMA_VERSION};
pub use tasks::KeyClaimGuard;
pub use usage::hour_of;

use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// Strip Grok's `USAGE_PERIOD_TYPE_` prefix so `usage_period_type_weekly`
/// and `weekly` share one `provider_usage` primary key.
pub fn canonical_usage_window(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower
        .strip_prefix("usage_period_type_")
        .unwrap_or(&lower)
        .to_string()
}

/// Add the roster `bot` column (#673) to `table` when it is missing:
/// `TEXT NOT NULL DEFAULT ''`, so every row already there belongs to the
/// default assistant ([`crate::config::DEFAULT_BOT`]). Idempotent; for the
/// tables made on first write (items, automations), not a schema step. Two
/// processes on one state db may both try to add it: the one that loses the
/// race finds the column there and goes on.
pub(crate) fn ensure_bot_column(conn: &Connection, table: &str) -> Result<()> {
    // Only these tables; the name is never user input.
    let alter = match table {
        "items" => "ALTER TABLE items ADD COLUMN bot TEXT NOT NULL DEFAULT ''",
        "automations" => "ALTER TABLE automations ADD COLUMN bot TEXT NOT NULL DEFAULT ''",
        other => anyhow::bail!("ensure_bot_column: unexpected table {other:?}"),
    };
    if has_bot_column(conn, table)? {
        return Ok(());
    }
    match conn.execute(alter, []) {
        Ok(_) => Ok(()),
        Err(e)
            if e.to_string()
                .to_ascii_lowercase()
                .contains("duplicate column") =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

/// Whether `table` has the roster `bot` column (#673). A read only.
pub(crate) fn has_bot_column(conn: &Connection, table: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = 'bot'",
        params![table],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

pub fn now_rfc3339() -> String {
    crate::rfc3339::millis(Timestamp::now())
}

/// Keep-warm pings for one session since its last real run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepWarmSince {
    pub count: u32,
    pub last_at: Option<String>,
    /// The latest ping failed or found the cache cold.
    pub last_cold: bool,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub key: String,
    pub repo: Option<String>,
    pub issue: Option<i64>,
    pub status: String,
    pub provider: Option<String>,
    pub session_id: Option<String>,
    pub worktree: Option<String>,
    pub stall_retries: i64,
    pub handoff: Option<String>,
    pub tried: Option<String>,
    pub created: String,
    /// Last write to the row, for any reason. Not a finish time: see
    /// [`Task::finished_time`].
    pub updated: String,
    pub shadow: bool,
    pub verify_retries: i64,
    pub protect_tests_skip: bool,
    pub labels: String,
    pub parent_key: Option<String>,
    pub role: String,
    pub deps: String,
    pub review_rounds: i64,
    pub provider_hint: String,
    /// Model to use when the task runs on `provider_hint`; other providers
    /// keep their own. Empty = none.
    pub model_override: String,
    pub title: String,
    /// git | dir | none
    pub workspace_kind: String,
    /// reply | pr | issue_comment | branch | patch | text | webhook
    pub output_kind: String,
    /// webhook URL, patch path, telegram chat id, inbox results dir
    pub output_spec: String,
    /// github | mcp | cli | http | telegram | inbox
    pub source_kind: String,
    pub result_text: String,
    pub result_diff: String,
    pub result_pr_url: String,
    /// Comma list of required provider capabilities (browser, desktop).
    pub needs: String,
    /// Compare arm: run only on `provider`, never fail over to another one.
    pub pin_strict: bool,
    /// Compare parent: the judge's decision as JSON (empty until judged).
    pub compare_decision: String,
    /// When the per-task wall clock (`task_timeout`) was last restarted
    /// (retry or a new turn on a finished task); empty = first run.
    pub clock_started: String,
    /// Transient provider-error retries already scheduled (0 = none yet).
    pub retry_attempt: i64,
    /// RFC 3339; empty = not waiting on a retry.
    pub retry_next_at: String,
    pub retry_reason: String,
    /// Human-needed `after` hold (`held` status).
    pub hold_reason: String,
    pub hold_notified: bool,
    /// Proof/verification: success with no file changes is `checked`, not no-op.
    pub check_only: bool,
    /// Per-task `run_timeout` override (`90m`, `3h`). Empty = inherit.
    pub run_timeout: String,
    /// Per-task same-session resume budget. `None` = inherit.
    pub stall_resumes: Option<u32>,
    /// Per-task overflow-on-cap. `None` = inherit.
    pub overflow_on_cap: Option<bool>,
    /// Comma-separated Dev Client flow ids for an app proof lane. Empty = none.
    pub loop_flows: String,
    /// Why `loop_flows` was chosen (explicit, derived, fallback, or ignored).
    pub loop_flows_note: String,
    /// Per-task extra heartbeat liveness directories. `None` = inherit.
    pub liveness_paths: Option<Vec<String>>,
    /// One-line smart-router decision reason (tier, windows checked, host load).
    pub route_reason: String,
    /// When the task reached the status it rests in (`waiting`, `done`,
    /// `failed`, `cancelled`, `needs_attention`); empty while it is queued,
    /// running or held, and on rows finished by a binary older than #246.
    pub finished_at: String,
    /// The task's own kill-switch limits (#665). Unset keys inherit from
    /// `[labels.<name>]`, then `[[provider]]`.
    pub kill_switch: crate::kill_switch::Limits,
}

impl Default for Task {
    fn default() -> Self {
        Self {
            key: String::new(),
            repo: None,
            issue: None,
            status: "queued".into(),
            provider: None,
            session_id: None,
            worktree: None,
            stall_retries: 0,
            handoff: None,
            tried: None,
            created: String::new(),
            updated: String::new(),
            shadow: false,
            verify_retries: 0,
            protect_tests_skip: false,
            labels: String::new(),
            parent_key: None,
            role: "worker".into(),
            deps: String::new(),
            review_rounds: 0,
            provider_hint: String::new(),
            model_override: String::new(),
            title: String::new(),
            workspace_kind: "git".into(),
            output_kind: "reply".into(),
            output_spec: String::new(),
            source_kind: String::new(),
            result_text: String::new(),
            result_diff: String::new(),
            result_pr_url: String::new(),
            needs: String::new(),
            pin_strict: false,
            compare_decision: String::new(),
            clock_started: String::new(),
            retry_attempt: 0,
            retry_next_at: String::new(),
            retry_reason: String::new(),
            hold_reason: String::new(),
            hold_notified: false,
            check_only: false,
            run_timeout: String::new(),
            stall_resumes: None,
            overflow_on_cap: None,
            loop_flows: String::new(),
            loop_flows_note: String::new(),
            liveness_paths: None,
            route_reason: String::new(),
            finished_at: String::new(),
            kill_switch: crate::kill_switch::Limits::default(),
        }
    }
}

/// Statuses a task rests in after a turn or a failure. Reaching one stamps
/// `finished_at`; leaving for `queued`, `running` or `held` clears it.
pub const RESTING_STATUSES: [&str; 5] =
    ["waiting", "done", "failed", "cancelled", "needs_attention"];

pub fn is_resting_status(status: &str) -> bool {
    RESTING_STATUSES.contains(&status)
}

impl Task {
    /// When this task finished, if it is resting now: `finished_at`, or
    /// `updated` for a row finished before that column existed. `updated`
    /// alone is not a finish time; label, cursor, owner and slot writes move
    /// it too (#246).
    pub fn finished_time(&self) -> Option<&str> {
        if !is_resting_status(&self.status) {
            return None;
        }
        Some(if self.finished_at.is_empty() {
            self.updated.as_str()
        } else {
            self.finished_at.as_str()
        })
    }
}

pub(super) const TASK_SELECT: &str = "key, repo, issue, status, provider, session_id, worktree,
                          stall_retries, handoff, tried, created, updated, shadow,
                          verify_retries, protect_tests_skip, labels, parent_key, role,
                          deps, review_rounds, provider_hint, title,
                          workspace_kind, output_kind, output_spec, source_kind,
                          result_text, result_diff, result_pr_url, needs,
                          pin_strict, compare_decision, clock_started,
                          retry_attempt, retry_next_at, retry_reason,
                          hold_reason, hold_notified, model_override, check_only,
                          run_timeout, stall_resumes, overflow_on_cap,
                          loop_flows, loop_flows_note, liveness_paths, route_reason,
                          finished_at, kill_switch";

pub(super) const RUN_SELECT: &str = "id, task_key, provider, model, pid, started, ended, outcome,
                          last_event_at, exit_code, session_id, handoff, prefix_hash,
                          owner_pid, owner_started,
                          cache_class, cache_reason, cache_sig, cache_idle_secs,
                          pid_started";

#[derive(Debug, Clone)]
pub struct RunRow {
    pub id: i64,
    pub task_key: String,
    pub provider: String,
    pub model: Option<String>,
    pub pid: Option<i64>,
    pub pid_started: Option<String>,
    pub started: String,
    pub ended: Option<String>,
    pub outcome: Option<String>,
    pub last_event_at: Option<String>,
    pub exit_code: Option<i64>,
    pub session_id: Option<String>,
    pub handoff: Option<String>,
    pub prefix_hash: Option<String>,
    pub owner_pid: Option<i64>,
    pub owner_started: Option<String>,
    pub cache_class: Option<String>,
    pub cache_reason: Option<String>,
    pub cache_sig: Option<String>,
    pub cache_idle_secs: Option<i64>,
}

/// Previous finished run for the same `(session_id, provider)`.
#[derive(Debug, Clone)]
pub struct PriorSessionRun {
    pub id: i64,
    pub ended: String,
    pub model: Option<String>,
    pub prefix_hash: Option<String>,
    pub cache_sig: Option<String>,
    pub outcome: Option<String>,
}

/// Liveness and identity of a recorded child/agent PID (`runs.pid`,
/// `runs.pid_started`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPidState {
    /// No positive PID was recorded on this run.
    None,
    /// The recorded PID is alive (not a zombie) and its OS start token still
    /// matches `pid_started`.
    Live,
    /// The recorded process is gone: the PID exited (dead/zombie) or its OS
    /// start token no longer matches `pid_started` (PID was reused).
    Gone,
    /// A positive PID is recorded and currently exists (not a zombie) on the
    /// OS, but its identity cannot be checked: `pid_started` is missing
    /// (legacy migrated row) or reading the current start token failed.
    /// Never tree-kill on a bare PID match alone.
    Unknown,
}

pub fn run_pid_state(pid: Option<i64>, pid_started: Option<&str>) -> RunPidState {
    let Some(pid) = pid.filter(|p| *p > 0) else {
        return RunPidState::None;
    };
    if !pid_alive(pid) {
        return RunPidState::Gone;
    }
    let token = pid_started.filter(|s| !s.is_empty());
    match crate::owner::process_start_token(pid) {
        Some(current) => match token {
            Some(t) if t == current => RunPidState::Live,
            // Same PID, different start time: the PID was reused.
            Some(_) => RunPidState::Gone,
            None => RunPidState::Unknown,
        },
        // No token: a zombie (it has exited), or the read itself failed. A
        // failed read proves nothing, so the process may still be ours.
        None => match crate::owner::process_exited(pid) {
            Some(true) => RunPidState::Gone,
            _ => RunPidState::Unknown,
        },
    }
}

impl RunPidState {
    /// The run still holds its task and worktree: the recorded process is
    /// verified live, or a process exists at that PID whose identity cannot
    /// be checked (`Unknown`). Never kill on `Unknown`, but never hand its
    /// worktree to anyone else either (#556).
    pub fn occupies(self) -> bool {
        matches!(self, RunPidState::Live | RunPidState::Unknown)
    }
}

impl RunRow {
    /// `owner::owner_holds`: an owner that cannot be checked keeps the run.
    pub fn owner_alive(&self) -> bool {
        crate::owner::owner_holds(
            self.owner_pid.unwrap_or(0),
            self.owner_started.as_deref().unwrap_or(""),
        )
    }

    /// Check whether the run's recorded child/agent PID is still the same
    /// running process.
    pub fn pid_state(&self) -> RunPidState {
        run_pid_state(self.pid, self.pid_started.as_deref())
    }

    /// True only when a child/agent PID was recorded with a start token and
    /// that exact process is still alive (not a zombie).
    pub fn pid_live(&self) -> bool {
        self.pid_state() == RunPidState::Live
    }
}

#[derive(Debug, Clone)]
pub struct ProviderUsageRow {
    pub provider: String,
    pub window: String,
    pub utilization: Option<f64>,
    pub balance: Option<f64>,
    pub credit_usage_percent: Option<f64>,
    pub resets_at: Option<String>,
    pub status: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderRunStats {
    pub provider: String,
    pub runs: i64,
    pub successes: i64,
    pub tokens: i64,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderDayRunStats {
    pub day: String,
    pub provider: String,
    pub runs: i64,
    pub successes: i64,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub run_id: i64,
    pub kind: String,
    pub raw: String,
}

/// What [`Db::repair_output`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRepair {
    /// The output stored before.
    pub before: String,
    /// The task's status before.
    pub status: String,
    /// A turn was queued.
    pub queued: bool,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: i64,
    pub body: String,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct IdempotencyRow {
    pub id_key: String,
    pub request_hash: String,
    pub task_key: String,
    pub outcome: String,
}

#[derive(Debug, Clone)]
pub struct UsageDay {
    pub provider: String,
    pub day: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub runs: i64,
}

#[derive(Debug, Clone)]
pub struct UsageRow {
    pub run_id: i64,
    pub provider: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: Option<f64>,
    pub cost_kind: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UsageDetail {
    pub provider: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub is_resume: bool,
}

/// One lane of a hub-assigned issue (`lane` is `""` for a whole-issue task).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HubLane {
    pub repo: String,
    pub issue: i64,
    pub lane: String,
    pub intake: String,
    pub kind: String,
    pub worker: String,
    pub label: String,
    /// `assigned`, `passed`, `failed`, or `expired`.
    pub state: String,
    /// Retries/moves used (0 or 1).
    pub tries: i64,
    /// Consecutive status polls that could not reach the worker.
    pub misses: i64,
    pub task_key: String,
    pub detail: String,
    pub created: String,
    /// PR head commit SHA when the cycle started (empty for plain issues or unknown).
    pub head_sha: String,
    /// Canonical sorted comma-separated hub-relevant labels left on the issue.
    pub labels_sig: String,
    /// One-line smart-router decision reason (tier, windows checked, host load).
    pub route_reason: String,
    /// `detail` as it was read from the db (empty for a lane built in code).
    /// [`Db::hub_update_lane`] uses it so a write from an older read never
    /// clears an owner's reassign mark it did not see.
    pub seen_detail: String,
}

/// One lifecycle event recorded by the hub (ack timeout, expiry, supersede, reset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubEvent {
    pub id: i64,
    pub repo: String,
    pub issue: i64,
    pub lane: String,
    pub kind: String,
    pub detail: String,
    pub at: String,
}

/// One task as the worker-side hub reporter sees it (`src/hub/report.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TaskReportRow {
    pub key: String,
    pub status: String,
    pub repo: String,
    pub issue: Option<i64>,
    pub role: String,
    pub parent: String,
    /// Id of the task's newest run row (0 = never ran).
    pub last_run: i64,
    pub shadow: bool,
}

/// One reading of a provider quota window on a worker (`hub_quota_samples`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSample {
    pub worker: String,
    pub provider: String,
    /// The window name (`five_hour`, `seven_day`, ...).
    pub metric: String,
    pub pct: f64,
    /// RFC 3339, or empty when the window has no reset time.
    pub resets_at: String,
    /// RFC 3339, the hub's clock.
    pub at: String,
}

/// One day of one provider on one worker, as the hub rolls it up (#316).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HubUsageDay {
    pub worker: String,
    pub provider: String,
    pub day: String,
    pub kind: String,
    pub runs: i64,
    pub successes: i64,
    pub input: i64,
    pub cached: i64,
    pub cache_write: i64,
    pub output: i64,
    pub cost_usd: Option<f64>,
}

/// One status-poll reading of a worker's load and memory (`hub_worker_samples`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HubWorkerSample {
    pub worker: String,
    /// RFC 3339, whole seconds.
    pub at: String,
    pub load_per_core: f64,
    pub mem_avail_mb: Option<i64>,
    pub mem_free_pct: Option<f64>,
    /// Slots by class at that moment, as JSON (`{"coding":[used,max],..}`).
    pub slots_json: String,
}

/// The last report one worker pushed to this hub (`POST /hub/report`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HubHeartbeat {
    pub worker: String,
    /// When the hub received it (the hub's clock, RFC 3339).
    pub at: String,
    /// The worker's atr version.
    pub version: String,
    /// The worker's `[hub_report] heartbeat_interval`, in seconds.
    pub interval_secs: i64,
    pub running: i64,
    pub queued: i64,
    /// The heartbeat body as compact JSON (running task keys, slots, health).
    pub detail: String,
    /// Last task report, `"<kind> <task key>"`; empty until one arrives.
    pub last_event: String,
    pub last_event_at: String,
    /// Reports received from this worker since the row was created.
    pub reports: i64,
}

/// `detail` marker set by `/hub reassign`; the hub moves the lane on its next poll.
pub const HUB_REASSIGN_MARK: &str = "reassign requested";

/// `detail` marker set by `/drain <worker> --cancel` (#429): move the lane
/// like [`HUB_REASSIGN_MARK`], and stop its run on that worker. Only this
/// mark lets the hub cancel a run; `/hub reassign` never does.
pub const HUB_DRAIN_CANCEL_MARK: &str = "reassign requested (drain --cancel)";

/// Either owner reassign mark, if `detail` is one.
pub fn reassign_mark(detail: &str) -> Option<&'static str> {
    [HUB_REASSIGN_MARK, HUB_DRAIN_CANCEL_MARK]
        .into_iter()
        .find(|m| *m == detail)
}

pub(super) struct ForeignKeysOff<'a>(std::sync::MutexGuard<'a, Connection>);

impl<'a> ForeignKeysOff<'a> {
    pub(super) fn new(conn: std::sync::MutexGuard<'a, Connection>) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        Ok(Self(conn))
    }
}

impl Drop for ForeignKeysOff<'_> {
    fn drop(&mut self) {
        use crate::util::ResultLogExt;
        self.0
            .pragma_update(None, "foreign_keys", "ON")
            .or_log("db.pragma_update foreign_keys=ON");
    }
}

pub struct Db {
    conn: Mutex<Connection>,
}

/// How long a connection waits for a lock in normal use.
const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

impl Db {
    /// Open the state db at `path`, creating or migrating it as needed. A db
    /// of a newer schema is refused ([`SchemaTooNew`]) unless the process was
    /// started with `--allow-newer-db` ([`schema::allow_newer_read_only`]).
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, schema::newer_policy())
    }

    /// [`Db::open`] with the answer to a newer db given by the caller.
    pub fn open_with(path: &Path, newer: Newer) -> Result<Self> {
        Self::open_as_schema(path, CURRENT_SCHEMA_VERSION, newer)
    }

    /// [`Db::open_with`] as a binary whose schema is `schema`. Production
    /// passes [`CURRENT_SCHEMA_VERSION`]; a test passes a lower number to
    /// stand in for an older atr.
    pub(crate) fn open_as_schema(path: &Path, schema: i64, newer: Newer) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create db dir {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("open sqlite {}", path.display()))?;
        conn.busy_timeout(BUSY_WAIT)?;
        // Read before anything is set: a db this binary must not write is
        // left exactly as it was found.
        let version = schema::user_version(&conn)?;
        if version > schema {
            let too_new = SchemaTooNew::new(path, version, schema);
            if newer == Newer::Refuse {
                return Err(too_new.into());
            }
            drop(conn);
            let conn = Connection::open_with_flags(path, schema::read_only_flags())
                .with_context(|| format!("open sqlite {} read-only", path.display()))?;
            conn.busy_timeout(BUSY_WAIT)?;
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    "state db {} is schema {version}, this atr knows schema {schema}: opened read-only; what the newer atr added is not shown",
                    path.display()
                );
            });
            return Ok(Db {
                conn: Mutex::new(conn),
            });
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Db {
            conn: Mutex::new(conn),
        };
        db.migrate(path, schema)?;
        Ok(db)
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run raw SQL against the state db, for a test that needs a write to
    /// fail (a trigger that aborts it).
    #[cfg(test)]
    pub(crate) fn execute_batch_for_test(&self, sql: &str) -> Result<()> {
        self.lock().execute_batch(sql)?;
        Ok(())
    }
}

pub(super) fn row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        key: r.get(0)?,
        repo: r.get(1)?,
        issue: r.get(2)?,
        status: r.get(3)?,
        provider: r.get(4)?,
        session_id: r.get(5)?,
        worktree: r.get(6)?,
        stall_retries: r.get(7)?,
        handoff: r.get(8)?,
        tried: r.get(9)?,
        created: r.get(10)?,
        updated: r.get(11)?,
        shadow: r.get::<_, i64>(12).unwrap_or(0) != 0,
        verify_retries: r.get::<_, i64>(13).unwrap_or(0),
        protect_tests_skip: r.get::<_, i64>(14).unwrap_or(0) != 0,
        labels: r.get::<_, Option<String>>(15)?.unwrap_or_default(),
        parent_key: r.get::<_, Option<String>>(16).ok().flatten(),
        role: r
            .get::<_, Option<String>>(17)?
            .unwrap_or_else(|| "worker".into()),
        deps: r.get::<_, Option<String>>(18)?.unwrap_or_default(),
        review_rounds: r.get::<_, i64>(19).unwrap_or(0),
        provider_hint: r.get::<_, Option<String>>(20)?.unwrap_or_default(),
        title: r.get::<_, Option<String>>(21)?.unwrap_or_default(),
        workspace_kind: r.get::<_, Option<String>>(22)?.unwrap_or_default(),
        output_kind: r.get::<_, Option<String>>(23)?.unwrap_or_default(),
        output_spec: r.get::<_, Option<String>>(24)?.unwrap_or_default(),
        source_kind: r.get::<_, Option<String>>(25)?.unwrap_or_default(),
        result_text: r.get::<_, Option<String>>(26)?.unwrap_or_default(),
        result_diff: r.get::<_, Option<String>>(27)?.unwrap_or_default(),
        result_pr_url: r.get::<_, Option<String>>(28)?.unwrap_or_default(),
        needs: r.get::<_, Option<String>>(29)?.unwrap_or_default(),
        pin_strict: r.get::<_, Option<i64>>(30)?.unwrap_or(0) != 0,
        compare_decision: r.get::<_, Option<String>>(31)?.unwrap_or_default(),
        clock_started: r.get::<_, Option<String>>(32)?.unwrap_or_default(),
        retry_attempt: r.get::<_, Option<i64>>(33)?.unwrap_or(0),
        retry_next_at: r.get::<_, Option<String>>(34)?.unwrap_or_default(),
        retry_reason: r.get::<_, Option<String>>(35)?.unwrap_or_default(),
        hold_reason: r.get::<_, Option<String>>(36)?.unwrap_or_default(),
        hold_notified: r.get::<_, Option<i64>>(37)?.unwrap_or(0) != 0,
        model_override: r.get::<_, Option<String>>(38)?.unwrap_or_default(),
        check_only: r.get::<_, Option<i64>>(39)?.unwrap_or(0) != 0,
        run_timeout: r.get::<_, Option<String>>(40)?.unwrap_or_default(),
        stall_resumes: r
            .get::<_, Option<i64>>(41)?
            .and_then(|n| u32::try_from(n).ok()),
        overflow_on_cap: r.get::<_, Option<i64>>(42)?.map(|n| n != 0),
        loop_flows: r.get::<_, Option<String>>(43)?.unwrap_or_default(),
        loop_flows_note: r.get::<_, Option<String>>(44)?.unwrap_or_default(),
        liveness_paths: r
            .get::<_, Option<String>>(45)?
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok()),
        route_reason: r.get::<_, Option<String>>(46)?.unwrap_or_default(),
        finished_at: r.get::<_, Option<String>>(47)?.unwrap_or_default(),
        kill_switch: crate::kill_switch::Limits::from_column(
            &r.get::<_, Option<String>>(48)?.unwrap_or_default(),
        ),
    })
}

#[derive(Debug, Clone)]
pub struct ShadowResult {
    pub task_key: String,
    pub run_id: Option<i64>,
    pub provider: String,
    pub outcome: String,
    pub duration_ms: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub cache_hit: Option<f64>,
    pub tests: String,
    pub diff: String,
    pub diffstat: String,
    pub verify: String,
    pub recorded: String,
}

#[derive(Debug, Clone)]
pub struct VerifyCheck {
    pub command: String,
    pub passed: bool,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub output: String,
    pub recorded: String,
}

pub(super) fn row_to_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        task_key: r.get(1)?,
        provider: r.get(2)?,
        model: r.get(3)?,
        pid: r.get(4)?,
        pid_started: r.get(19).ok().flatten(),
        started: r.get(5)?,
        ended: r.get(6)?,
        outcome: r.get(7)?,
        last_event_at: r.get(8)?,
        exit_code: r.get(9)?,
        session_id: r.get(10)?,
        handoff: r.get(11)?,
        prefix_hash: r.get::<_, Option<String>>(12)?,
        owner_pid: r.get(13).ok().flatten(),
        owner_started: r.get(14).ok().flatten(),
        cache_class: r.get(15).ok().flatten(),
        cache_reason: r.get(16).ok().flatten(),
        cache_sig: r.get(17).ok().flatten(),
        cache_idle_secs: r.get(18).ok().flatten(),
    })
}

pub(super) fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        run_id: r.get(0)?,
        kind: r.get(1)?,
        raw: r.get(2)?,
    })
}

pub(super) fn row_to_idempotency(r: &rusqlite::Row<'_>) -> rusqlite::Result<IdempotencyRow> {
    Ok(IdempotencyRow {
        id_key: r.get(0)?,
        request_hash: r.get(1)?,
        task_key: r.get(2)?,
        outcome: r.get(3)?,
    })
}

pub fn pid_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn cooldown_rfc3339(d: std::time::Duration) -> String {
    let until =
        Timestamp::now() + SignedDuration::try_from(d).unwrap_or(SignedDuration::from_mins(30));
    crate::rfc3339::millis(until)
}

pub(super) fn future_ts(s: Option<&str>) -> bool {
    ts_in_future(s, Timestamp::now())
}

pub fn ts_in_future(s: Option<&str>, now: Timestamp) -> bool {
    s.and_then(crate::rfc3339::parse)
        .map(|t| t > now)
        .unwrap_or(false)
}

/// One stored lesson: a short, evidence-backed note for a repo. `task_key`,
/// `run_id` and `signal` come from atr's own records (or `manual`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Lesson {
    pub id: i64,
    pub repo: String,
    pub text: String,
    pub task_key: String,
    pub run_id: Option<i64>,
    pub signal: String,
    pub created: String,
    pub last_hit: Option<String>,
    pub hits: i64,
    pub pinned: bool,
    pub shadow: bool,
}

/// Fields for a new lesson.
#[derive(Debug, Clone, Default)]
pub struct NewLesson<'a> {
    pub repo: &'a str,
    pub text: &'a str,
    pub task_key: &'a str,
    pub run_id: Option<i64>,
    pub signal: &'a str,
    pub shadow: bool,
}

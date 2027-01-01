use crate::config::{load_config, Config};
use crate::db::Db;
use crate::http;
use crate::providers::{check_version, hit_ratio_from_sums, VersionCheck};
use crate::runner::terminate_tree_now;
use crate::scheduler::{self, reconcile};
use crate::status::{self, Caps, Enrich, GroupFilter, GroupRow};
use crate::util::ResultLogExt;
use anyhow::{bail, Result};
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

mod state;
pub use state::{Caches, ConfigHandle, FleetState, IntakeState, RunState, ServeState};

struct LiveRun {
    run_id: i64,
    provider: String,
    pid: u32,
    /// `Some(token)` for DB-sourced runs so we re-verify the OS start token
    /// before killing; `None` for in-process `inflight` children owned by this
    /// process.
    pid_started: Option<String>,
}

/// What [`LiveRun::kill_tree`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillResult {
    /// The process tree was signalled.
    Killed,
    /// The recorded process is gone (exited, or the PID now belongs to
    /// another process); nothing was signalled.
    Gone,
    /// A process exists at the PID but its start token could not be read,
    /// so it was not signalled. A failed `ps` or `/proc` read is not proof
    /// of PID reuse: the run must stay open (#556).
    Unverified,
}

impl LiveRun {
    fn kill_tree(&self) -> KillResult {
        self.kill_tree_with(crate::db::run_pid_state)
    }

    /// [`LiveRun::kill_tree`] with the last-moment identity check passed in
    /// (tests stand in a failed read).
    fn kill_tree_with(
        &self,
        check: impl FnOnce(Option<i64>, Option<&str>) -> crate::db::RunPidState,
    ) -> KillResult {
        if self.pid == 0 {
            return KillResult::Gone;
        }
        let Some(tok) = self.pid_started.as_deref() else {
            // This process's own unwaited child: its PID cannot be reused.
            terminate_tree_now(self.pid);
            return KillResult::Killed;
        };
        match check(Some(i64::from(self.pid)), Some(tok)) {
            crate::db::RunPidState::Live => {
                terminate_tree_now(self.pid);
                KillResult::Killed
            }
            crate::db::RunPidState::Gone => KillResult::Gone,
            crate::db::RunPidState::None | crate::db::RunPidState::Unknown => {
                KillResult::Unverified
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct InFlight {
    pub provider: String,
    pub pid: u32,
    pub run_id: i64,
    /// The live CLI pid. A new cell for every claim, so it also tells one
    /// run's entry from the next run's entry of the same task
    /// ([`Shared::release_inflight`]).
    pub kill: Arc<Mutex<Option<u32>>>,
    pub shadow: bool,
}

/// What a force-cancel leaves in a `kill` cell: `Some(0)`, never a real
/// pid. A child published into the cell later (the E2E install, #697)
/// sees it and kills itself, so a cancel that came first is not lost.
pub const KILL_CANCELLED: Option<u32> = Some(0);

/// Process-wide state of one atr: the config, the state db, and the
/// in-process parts in [`state`] (#557).
pub struct Shared {
    /// The live config and the file it came from.
    pub config: ConfigHandle,
    /// The state db (its own handle; functions that only need it take `&Db`).
    pub db: Db,
    /// Runs of this process: in-flight map, stop flag, dispatcher wakes and
    /// waits.
    pub run: RunState,
    /// GitHub intake pause and poller wake.
    pub intake: IntakeState,
    /// Hub and worker link state: reports, the hub's view of its workers,
    /// shared config.
    pub fleet: FleetState,
    /// State `/status` and the checks read: swarm tracker, held slots,
    /// prompt alerts.
    pub caches: Caches,
    /// What `atr serve` set: the role, and whether `cfg.listen` is bound.
    pub serve: ServeState,
}

/// One queued task waiting for a worktree pool slot.
#[derive(Debug, Clone)]
pub struct SlotWait {
    pub next_check: std::time::Instant,
    pub reason: String,
}

/// Result of [`Shared::interrupt_live`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptOutcome {
    /// The live run was stopped; the scheduler resumes the stored session
    /// with any pending messages (or leaves the task waiting if none).
    Interrupted,
    /// Nothing was running; pending messages start a normal turn.
    NotRunning,
    /// The provider cannot resume a session, so killing the turn would lose
    /// its work. Left running; pending messages wait for it to finish.
    NotResumable,
}

/// Filters applied when building `status_json` (CLI `--all` / `--since` / `--repo`).
#[derive(Debug, Clone, Default)]
pub struct StatusJsonOpts<'a> {
    pub repo: Option<&'a str>,
    pub include_reflect: bool,
    pub since: Option<Duration>,
    /// Drop tasks last updated before this instant unless they are live,
    /// `queued`, or `held`. Sets `hidden_older_failing` and `hidden_older_done`.
    pub since_ts: Option<Timestamp>,
}

/// CLI flags for `atr status` (human view, `--json`, `--check`, `--watch`).
#[derive(Debug, Clone, Default)]
pub struct StatusCli {
    pub json: bool,
    pub repo: Option<String>,
    pub failed: bool,
    pub running: bool,
    pub waiting: bool,
    pub done: bool,
    pub since: Option<Duration>,
    pub limit: Option<usize>,
    pub watch: Option<u64>,
    pub all: bool,
    pub check: bool,
}

impl StatusCli {
    fn query(&self) -> StatusJsonOpts<'_> {
        StatusJsonOpts {
            repo: self.repo.as_deref(),
            include_reflect: self.all,
            since: self.since,
            since_ts: None,
        }
    }

    fn filter(&self) -> GroupFilter {
        GroupFilter::from_flags(self.failed, self.running, self.waiting, self.done)
    }

    fn caps(&self) -> Caps {
        status::cli_caps(self.all, self.limit)
    }
}

impl InterruptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::NotRunning => "not_running",
            Self::NotResumable => "not_resumable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    Accepted,
    Queued,
}

#[derive(Debug, Clone, Default)]
pub struct SubmitOpts {
    pub workspace_kind: Option<String>,
    pub output_kind: Option<String>,
    pub output_spec: Option<String>,
    pub source_kind: Option<String>,
    pub title: Option<String>,
    /// When true, an empty repo stays empty (answer-only) instead of falling
    /// back to `repo_path`.
    pub allow_empty_repo: bool,
    /// Preferred provider. Stored before the task is queued so a running
    /// `serve` cannot dispatch it to the default provider first.
    pub provider_hint: Option<String>,
    /// Required provider capabilities (`browser`, `desktop`). Stored before
    /// queueing so the scheduler never hands the task to an incapable provider.
    pub needs: Vec<String>,
    /// Task keys this one waits for (`after:`). Empty = none.
    pub after: Vec<String>,
    /// Optional CLI `--agent` for grok/claude (Telegram `/add --agent`).
    pub agent: Option<String>,
    /// Proof/verification: no file changes is success (`checked`), not no-op.
    pub check_only: bool,
    /// Comma-separated labels (`proof`). Merged into `tasks.labels`.
    pub labels: String,
    /// Per-task `run_timeout` override (`3h`). Empty = inherit.
    pub run_timeout: String,
    /// Per-task same-session resume budget. `None` = inherit.
    pub stall_resumes: Option<u32>,
    /// Per-task overflow-on-cap. `None` = inherit.
    pub overflow_on_cap: Option<bool>,
    /// Per-task kill-switch limits (#665). Unset keys inherit.
    pub kill_switch: crate::kill_switch::Limits,
    /// Explicit `--loop-flows`. `None` = absent (brief field or derivation).
    /// `Some` wins over the brief, including an empty string.
    pub loop_flows: Option<String>,
    /// Pull request number used when deriving touched flows.
    pub pr: Option<u64>,
    /// Changed files for derivation. `None` lists them with `gh` when needed.
    /// `Some` is used as-is and never fetches.
    pub changed_files: Option<Vec<String>>,
    /// Per-task extra heartbeat liveness directories. `None` = inherit.
    pub liveness_paths: Option<Vec<String>>,
    /// Work on this existing branch of origin instead of `<prefix>/<key>`
    /// (`atr add --branch`, #302). `None` keeps what the task had.
    pub target_branch: Option<crate::target_branch::Target>,
    /// A soft model for the hinted provider (`/model`, `/task_model`,
    /// `/add --prefer`, #402): used only when the run is on that provider,
    /// never a pin. `Some("")` clears it. Stored before the task is queued.
    pub soft_model: Option<String>,
    /// With no `provider_hint`, clear the stored one (a chat turn with no
    /// pin after `/model reset` or `/assistant auto` goes back to the
    /// assistant order, #402).
    pub clear_provider_hint: bool,
}

impl Shared {
    /// Remove `key`'s in-flight entry only while it is still the one whose
    /// `kill` cell is `own`. A run that freed its chat early (#400) may find
    /// the next turn of the same task already claimed under the same key:
    /// removing that entry let selfheal requeue the live turn and start a
    /// second CLI next to it (#486). Returns whether an entry was removed.
    pub fn release_inflight(&self, key: &str, own: &Arc<Mutex<Option<u32>>>) -> bool {
        let mut map = crate::util::lock_or_recover(&self.run.inflight);
        if map.get(key).is_some_and(|i| Arc::ptr_eq(&i.kill, own)) {
            map.remove(key);
            true
        } else {
            false
        }
    }

    pub fn open(config_path: PathBuf) -> Result<Arc<Self>> {
        let config = load_config(&config_path)?;
        Self::from_config(config_path, config)
    }

    pub fn from_config(config_path: PathBuf, config: Config) -> Result<Arc<Self>> {
        crate::dashboard::mark_started();
        crate::worktree::set_slot_ignore_untracked(&config.cache.slot_ignore_untracked);
        let db = Db::open(&config.state_db)?;
        let paused = db.meta_get("intake_paused").ok().flatten().as_deref() == Some("1");
        Ok(Arc::new(Shared {
            config: ConfigHandle::new(config_path, config),
            db,
            run: RunState::default(),
            intake: IntakeState::new(paused),
            fleet: FleetState::default(),
            caches: Caches::default(),
            serve: ServeState::default(),
        }))
    }

    /// True once `atr serve` began to stop.
    pub fn is_stopping(&self) -> bool {
        self.run.is_stopping()
    }

    /// The role this process serves with (`Both` outside `atr serve`).
    pub fn role(&self) -> Role {
        self.serve.role()
    }

    pub fn reload(&self) -> Result<Config> {
        let cfg = self.config.load()?;
        self.run.kick.notify_waiters();
        self.intake.wake.notify_one();
        tracing::info!("config reloaded from {}", self.config.path.display());
        Ok(cfg)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &self,
        key: &str,
        body: &str,
        source: &str,
        repo: Option<&str>,
        issue: Option<i64>,
        shadow: bool,
        tests_ok: bool,
    ) -> Result<SubmitOutcome> {
        self.submit_with(
            key,
            body,
            source,
            repo,
            issue,
            shadow,
            tests_ok,
            SubmitOpts::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_with(
        &self,
        key: &str,
        body: &str,
        source: &str,
        repo: Option<&str>,
        issue: Option<i64>,
        shadow: bool,
        tests_ok: bool,
        opts: SubmitOpts,
    ) -> Result<SubmitOutcome> {
        self.submit_with_model(key, body, source, repo, issue, shadow, tests_ok, opts, None)
    }

    /// [`Self::submit_with`] plus a per-task model for `opts.provider_hint`,
    /// stored before queueing like the hint. Callers validate it first
    /// ([`crate::task::validate_overrides`]).
    #[allow(clippy::too_many_arguments)]
    pub fn submit_with_model(
        &self,
        key: &str,
        body: &str,
        source: &str,
        repo: Option<&str>,
        issue: Option<i64>,
        shadow: bool,
        tests_ok: bool,
        opts: SubmitOpts,
        model: Option<&str>,
    ) -> Result<SubmitOutcome> {
        let model = model.map(str::trim).filter(|s| !s.is_empty());
        let cfg = self.config.snapshot();
        let existing = self.db.get_task(key)?;
        let source_kind = opts
            .source_kind
            .clone()
            .or_else(|| {
                crate::task::SourceKind::parse(source)
                    .ok()
                    .map(|k| k.as_str().to_string())
            })
            .unwrap_or_else(|| {
                crate::task::infer_source_kind(issue, source)
                    .as_str()
                    .into()
            });
        if existing.is_none() {
            if let Ok(kind) = crate::task::SourceKind::parse(&source_kind) {
                if !cfg.intake_allows(kind)
                    && !matches!(
                        source,
                        "review" | "verify" | "shadow" | "shadow-comment" | "plan"
                    )
                {
                    bail!("intake source {kind:?} is disabled");
                }
            }
        }
        let workspace_kind = opts.workspace_kind.clone().or_else(|| {
            existing
                .as_ref()
                .map(|t| t.workspace_kind.clone())
                .filter(|s| !s.is_empty())
        });
        let none_ws = workspace_kind.as_deref() == Some("none") || opts.allow_empty_repo;
        let repo = match repo.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None if existing
                .as_ref()
                .and_then(|t| t.repo.as_deref())
                .is_some_and(|r| !r.is_empty()) =>
            {
                String::new()
            }
            None if none_ws && existing.is_none() => String::new(),
            None if shadow => crate::shadow::shadow_repo_path(&cfg).display().to_string(),
            None => cfg.repo_path.display().to_string(),
        };
        // New tasks, and an explicit --loop-flows on a follow-up, decide the
        // proof scope before any row is written so a bad list leaves no task.
        let scope_decision = if existing.is_none() || opts.loop_flows.is_some() {
            let labels_for_scope = if !opts.labels.trim().is_empty() {
                opts.labels.trim().to_string()
            } else {
                existing
                    .as_ref()
                    .map(|t| t.labels.clone())
                    .unwrap_or_default()
            };
            let repo_for_scope = if !repo.is_empty() {
                repo.clone()
            } else {
                existing
                    .as_ref()
                    .and_then(|t| t.repo.clone())
                    .unwrap_or_default()
            };
            let issue_for_scope = issue.or_else(|| existing.as_ref().and_then(|t| t.issue));
            match crate::proof_scope::prepare(crate::proof_scope::PrepareOpts {
                key,
                repo: &repo_for_scope,
                labels: &labels_for_scope,
                body,
                issue: issue_for_scope,
                explicit: opts.loop_flows.as_deref(),
                pr: opts.pr,
                changed_files: opts.changed_files.clone(),
                cfg: &cfg,
                config_path: &self.config.path,
            }) {
                Ok(d) => Some(d),
                Err(e) => bail!("{e}"),
            }
        } else {
            None
        };
        // A follow-up changes where a task came from only when the caller
        // says so (#299). The source guessed from the message (`github` for a
        // comment, `cli` for anything unknown) is for a new task; the output
        // is kept the same way inside `upsert_task_spec`.
        let keeps_source = opts.source_kind.is_none()
            && existing
                .as_ref()
                .is_some_and(|t| !t.source_kind.trim().is_empty());
        self.db.upsert_task_spec(
            key,
            &repo,
            issue,
            workspace_kind.as_deref(),
            opts.output_kind.as_deref(),
            opts.output_spec.as_deref(),
            (!keeps_source).then_some(source_kind.as_str()),
        )?;
        if let Some(title) = opts.title.as_deref().filter(|s| !s.is_empty()) {
            self.db
                .set_task_title(key, title)
                .or_log("db.set_task_title");
        }
        if shadow {
            self.db.mark_shadow(key)?;
        }
        if tests_ok {
            self.db.set_protect_tests_skip(key, true)?;
        }
        if opts.check_only {
            self.db.set_check_only(key, true)?;
        }
        if !opts.labels.trim().is_empty() {
            self.db.set_task_labels(key, opts.labels.trim())?;
        }
        if !opts.run_timeout.trim().is_empty() {
            crate::duration::parse_duration(opts.run_timeout.trim())?;
            self.db.set_run_timeout(key, opts.run_timeout.trim())?;
        }
        if opts.stall_resumes.is_some() {
            self.db.set_task_stall_resumes(key, opts.stall_resumes)?;
        }
        if opts.overflow_on_cap.is_some() {
            self.db.set_overflow_on_cap(key, opts.overflow_on_cap)?;
        }
        if !opts.kill_switch.normalized().is_off() {
            // A follow-up sets the keys it names; the task keeps the rest.
            self.db.merge_task_kill_switch(key, &opts.kill_switch)?;
        }
        if let Some(mut d) = scope_decision {
            // A new loop list on an existing task keeps a whole-suite first
            // pass the task asked for (#657).
            if let Some(t) = existing.as_ref() {
                crate::proof_scope::keep_full_request(&t.loop_flows_note, &mut d);
            }
            if !d.flows.is_empty() || !d.note.is_empty() {
                self.db.set_loop_flows(key, &d.flows, &d.note)?;
            }
        }
        if let Some(paths) = opts.liveness_paths.as_deref() {
            self.db.set_liveness_paths(key, Some(paths))?;
        }
        // A named model is one run on one provider: the planning turn would pin
        // the task to the driver and its subtasks would lose the override.
        // A task on a named branch is one change on that branch: subtasks
        // would each get a branch of their own. A proof or review lane checks
        // one tree and must start at the pull request head (#480).
        // Decided after the labels are on the row.
        if existing.is_none()
            && model.is_none()
            && opts.target_branch.is_none()
            && crate::plan::should_plan(&cfg, body)
            && !self
                .db
                .get_task(key)?
                .is_some_and(|t| crate::slots::never_plans(&cfg, &t))
        {
            self.db
                .set_task_role(key, "plan")
                .or_log("db.set_task_role");
        }
        if let Some(t) = opts.target_branch.as_ref() {
            crate::target_branch::set(&self.db, key, t)?;
        }
        if let Some(h) = opts
            .provider_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.db.set_provider_hint(key, h)?;
        } else if opts.clear_provider_hint {
            self.db.set_provider_hint(key, "")?;
        }
        if let Some(m) = model {
            self.db.set_model_override(key, m)?;
        }
        if let Some(m) = opts.soft_model.as_deref() {
            self.db
                .meta_set(&crate::scheduler::soft_model_key(key), m.trim())?;
        }
        if let Some(a) = opts
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.db.set_task_agent(key, a)?;
        }
        if !opts.needs.is_empty() {
            let needs = crate::task::parse_needs(&opts.needs)?;
            self.db.set_task_needs(key, &needs.join(","))?;
        }
        if existing.as_ref().is_some_and(|t| t.status == "held") {
            self.db.clear_hold(key)?;
            if opts.after.is_empty() {
                self.db.set_task_deps(key, "")?;
            }
        }
        if !opts.after.is_empty() {
            crate::deps::set_after(&self.db, key, &opts.after)?;
        }
        crate::scheduler::reclaim_dead_open_run(self, key)
            .or_log("scheduler.reclaim_dead_open_run");
        let running = crate::util::lock_or_recover(&self.run.inflight).contains_key(key)
            || self.db.task_is_running(key)?
            || self.db.open_run_for_task(key)?.is_some();
        // A new turn on a finished task restarts its wall clock (internal
        // follow-ups such as review/verify/plan do not).
        if !running
            && !matches!(
                source,
                "review" | "verify" | "shadow" | "shadow-comment" | "plan" | "compare"
            )
            && existing.as_ref().is_some_and(|t| {
                matches!(
                    t.status.as_str(),
                    "waiting" | "done" | "failed" | "needs_attention" | "cancelled" | "held"
                )
            })
        {
            self.db.restart_task_clock(key)?;
        }
        self.db.enqueue_message(key, body, source)?;
        if running {
            tracing::info!(task = %key, source, "queued follow-up; live run not interrupted");
            self.run.kick.notify_waiters();
            return Ok(SubmitOutcome::Queued);
        }
        // Atomic: the scheduler may claim the task between the check above
        // and here; never overwrite its `running` with `queued`.
        self.db.queue_unless_running(key)?;
        self.run.kick.notify_waiters();
        Ok(SubmitOutcome::Accepted)
    }

    pub fn set_intake_paused(&self, paused: bool) {
        self.intake.paused.store(paused, Ordering::Relaxed);
        self.db
            .meta_set("intake_paused", if paused { "1" } else { "0" })
            .or_log("db.meta_set");
        self.intake.wake.notify_one();
    }

    /// Re-queue a finished/failed/cancelled task (Telegram /retry, `atr retry`,
    /// POST /tasks/:key/retry). A running task is refused.
    pub fn retry(&self, key: &str) -> Result<()> {
        let Some(t) = self.db.get_task(key)? else {
            bail!("{}", unknown_task_line(&self.db, key)?);
        };
        if t.status == "running"
            || crate::util::lock_or_recover(&self.run.inflight).contains_key(key)
        {
            bail!("task {key} is running");
        }
        // A retry is a fresh attempt: restart the wall clock, and (unless the
        // task is strictly pinned, e.g. a compare arm) pick the provider again
        // from the current config instead of sticking to the last one.
        self.db.restart_task_clock(key)?;
        self.db.clear_retry(key)?;
        // Fresh session for a provider without a shell: a resumed local-model
        // session tends to say "already done" and stop. Providers with a shell
        // resume their session as in v0.1.34, except a planning run: its session
        // is read-only and the next run must not inherit it. The worktree is kept.
        let no_shell = self
            .config
            .read()
            .provider(t.provider.as_deref().unwrap_or_default())
            .is_some_and(|p| !p.has_shell());
        if (no_shell || t.role == "plan") && !crate::telegram::is_assistant_key(key) {
            self.db.clear_task_sessions(key)?;
        }
        // A proof lane that has its result is proved again from the start (#686).
        crate::proof_attempt::on_retry(&self.db, &self.config.snapshot(), &t)?;
        if t.status == "held" {
            self.db.clear_hold(key)?;
            self.db.set_task_deps(key, "")?;
        }
        if !t.pin_strict {
            self.reresolve_provider(&t)?;
        }
        // `runnable_keys` also requires an unconsumed message. A finished run
        // marks its prompt consumed; without unconsuming, retry would sit
        // queued forever (the scheduler ticks but finds nothing to start).
        if self.db.pending_messages(key)?.is_empty() {
            if let Some(run_id) = self.db.last_finished_run_id(key)? {
                self.db.unconsume_run(run_id)?;
            }
        }
        if !self.db.queue_unless_running(key)? {
            bail!("task {key} is running");
        }
        // Dependents held because this task failed go back to waiting.
        crate::deps::release_dependents(&self.db, key).or_log("deps.release_dependents");
        self.run.kick.notify_waiters();
        Ok(())
    }

    /// Drop the task's current provider pin and failover history so the
    /// scheduler chooses again from the current config. A Telegram assistant
    /// task is re-pinned to what `[telegram.assistant]` picks now. Per-provider
    /// sessions are kept here; `retry` clears them first (except assistant chats).
    fn reresolve_provider(&self, t: &crate::db::Task) -> Result<()> {
        self.db.set_tried(&t.key, None)?;
        self.db.set_stall_retries(&t.key, 0)?;
        self.db.set_provider_session(&t.key, None, None)?;
        if crate::telegram::is_assistant_key(&t.key) {
            if let Some(p) = crate::scheduler::assistant_provider_now(self, &t.key) {
                let sid = self.db.task_session(&t.key, &p).ok().flatten();
                self.db
                    .set_provider_session(&t.key, Some(&p), sid.as_deref())?;
            }
        } else if crate::tui::is_tui_key(&t.key) {
            if let Some(p) = crate::tui::tui_provider_now(self, &t.key) {
                let sid = self.db.task_session(&t.key, &p).ok().flatten();
                self.db
                    .set_provider_session(&t.key, Some(&p), sid.as_deref())?;
            }
        }
        Ok(())
    }

    pub fn cancel_ok_line(key: &str, force: bool) -> String {
        if force {
            format!("cancelled {key} (force)")
        } else {
            format!("cancelled {key}")
        }
    }

    /// Stop a task's live turn without cancelling the task. Enqueue the new
    /// message first (`submit`); the scheduler then sees outcome
    /// `interrupted`, keeps the provider session (no cooldown, no failover),
    /// and resumes it with the pending messages plus a "continue your
    /// unfinished task" preamble. If the run never reported a resumable
    /// session, its messages are unconsumed so a fresh run sees them again.
    pub fn interrupt_live(&self, key: &str) -> Result<InterruptOutcome> {
        let Some(live) = self.live_run(key)? else {
            return Ok(InterruptOutcome::NotRunning);
        };
        let resumable = {
            let cfg = self.config.read();
            cfg.providers
                .iter()
                .find(|p| p.name == live.provider)
                .map(crate::providers::supports_resume)
                .unwrap_or(false)
        };
        if !resumable {
            tracing::info!(task = %key, provider = %live.provider, "interrupt skipped; provider cannot resume");
            return Ok(InterruptOutcome::NotResumable);
        }
        tracing::info!(task = %key, run = live.run_id, "interrupt live run");
        if live.pid_started.is_none() {
            // This process's own child. Mark first so our scheduler reads
            // `interrupted`, not a failure, when the child exits.
            self.db.finish_run(live.run_id, "interrupted", Some(-2))?;
            live.kill_tree();
            self.run.kick.notify_waiters();
            return Ok(InterruptOutcome::Interrupted);
        }
        let kill = live.kill_tree();
        self.settle_db_interrupt(key, &live, kill)
    }

    /// Close a DB-sourced run only after its kill went through. When the
    /// last-moment start-token check declines, the run stays open, as in
    /// `reap_orphans_at_start` (#556).
    fn settle_db_interrupt(
        &self,
        key: &str,
        live: &LiveRun,
        kill: KillResult,
    ) -> Result<InterruptOutcome> {
        match kill {
            KillResult::Killed => {
                self.db.finish_run(live.run_id, "interrupted", Some(-2))?;
                self.run.kick.notify_waiters();
                Ok(InterruptOutcome::Interrupted)
            }
            // Exited on its own; reconcile closes the run.
            KillResult::Gone => Ok(InterruptOutcome::NotRunning),
            KillResult::Unverified => bail!(
                "task {key}: could not verify run pid {} (start token read failed); not interrupted, try again",
                live.pid
            ),
        }
    }

    /// Force-cancel of a DB-sourced run: close it only when the kill went
    /// through or the process is already gone. A declined check leaves it
    /// open and holding its worktree (#556).
    fn settle_db_force_cancel(&self, key: &str, live: &LiveRun, kill: KillResult) -> Result<()> {
        match kill {
            KillResult::Killed => {
                self.db
                    .finish_run(live.run_id, "cancelled", Some(-2))
                    .or_log("db.finish_run");
                Ok(())
            }
            KillResult::Gone => {
                self.db
                    .finish_run_if_open(live.run_id, "cancelled", Some(-2))
                    .or_log("db.finish_run_if_open");
                Ok(())
            }
            KillResult::Unverified => bail!(
                "task {key}: could not verify run pid {} (start token read failed); not cancelled, try again",
                live.pid
            ),
        }
    }

    /// PID of the task's open run when a process exists at that PID whose
    /// identity cannot be verified (`RunPidState::Unknown`).
    fn unverified_run_pid(&self, key: &str) -> Result<Option<i64>> {
        let Some(run_id) = self.db.open_run_for_task(key)? else {
            return Ok(None);
        };
        Ok(self
            .db
            .list_runs(Some(key))?
            .into_iter()
            .rev()
            .find(|r| r.id == run_id)
            .filter(|r| r.pid_state() == crate::db::RunPidState::Unknown)
            .and_then(|r| r.pid))
    }

    /// The task's live run: this process's in-flight slot (`pid_started: None`
    /// — owned by this process), else an open run in the DB whose PID still
    /// matches its OS start token (#556).
    fn live_run(&self, key: &str) -> Result<Option<LiveRun>> {
        if let Some(info) = crate::util::lock_or_recover(&self.run.inflight)
            .get(key)
            .cloned()
        {
            if info.run_id <= 0 {
                return Ok(None);
            }
            let pid = info
                .kill
                .lock()
                .ok()
                .and_then(|g| *g)
                .filter(|p| *p > 0)
                .unwrap_or(info.pid);
            return Ok(Some(LiveRun {
                run_id: info.run_id,
                provider: info.provider,
                pid,
                pid_started: None,
            }));
        }
        let Some(run_id) = self.db.open_run_for_task(key)? else {
            return Ok(None);
        };
        let row = self
            .db
            .list_runs(Some(key))?
            .into_iter()
            .rev()
            .find(|r| r.id == run_id);
        Ok(row.and_then(|r| {
            if !r.pid_live() {
                return None;
            }
            let pid = r
                .pid
                .and_then(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)?;
            Some(LiveRun {
                run_id: r.id,
                provider: r.provider,
                pid,
                pid_started: r.pid_started,
            })
        }))
    }

    pub fn cancel(&self, key: &str, force: bool) -> Result<()> {
        let running = crate::util::lock_or_recover(&self.run.inflight)
            .get(key)
            .cloned();
        if let Some(info) = running {
            if !force {
                bail!("task {key} is running; re-run with --force to kill the live process group");
            }
            tracing::warn!(task = %key, "force-cancel live run");
            let pid = {
                let mut cell = crate::util::lock_or_recover(&info.kill);
                let pid = cell.filter(|p| *p > 0).unwrap_or(info.pid);
                *cell = KILL_CANCELLED;
                pid
            };
            if pid > 0 {
                terminate_tree_now(pid);
            }
            self.db.finish_run(info.run_id, "cancelled", Some(-2))?;
            self.db.set_status(key, "failed")?;
            self.db
                .release_pool_slots(key)
                .or_log("db.release_pool_slots");
            self.release_inflight(key, &info.kill);
            self.caches.swarm.prune_if_settled(&self.db, key);
            crate::deps::hold_dependents(&self.db, key).or_log("deps.hold_dependents");
            {
                let cfg = self.config.snapshot();
                crate::runnerlock::release_for_task(&cfg, key);
            }
            return Ok(());
        }
        if let Some(task) = self.db.get_task(key)? {
            if let Some(live) = self.live_run(key)? {
                if !force {
                    bail!(
                        "task {key} is running; re-run with --force to kill the live process group"
                    );
                }
                let kill = live.kill_tree();
                self.settle_db_force_cancel(key, &live, kill)?;
            } else if let Some(pid) = self.unverified_run_pid(key)? {
                // Cannot kill it safely and must not free its worktree (#556).
                bail!(
                    "task {key}: a process still runs at its run pid {pid}, which atr cannot verify (no start token; the pid may have been reused). Check that it is the agent before stopping it, then cancel again"
                );
            } else if task.status == "running" && !force {
                bail!("task {key} is running; re-run with --force to cancel");
            } else if force {
                if let Ok(Some(run_id)) = self.db.open_run_for_task(key) {
                    self.db
                        .finish_run_if_open(run_id, "cancelled", Some(-2))
                        .or_log("db.finish_run_if_open");
                }
            }
            self.db.set_status(key, "failed")?;
            self.db
                .release_pool_slots(key)
                .or_log("db.release_pool_slots");
            crate::deps::hold_dependents(&self.db, key).or_log("deps.hold_dependents");
            {
                let cfg = self.config.snapshot();
                crate::runnerlock::release_for_task(&cfg, key);
            }
            // The task is over: its own worktree goes when nothing in it is
            // undelivered (#282). A cancel of a live in-process run gets
            // the same from the scheduler when that run returns.
            let _ = crate::util::blocking_here(|| crate::gc::on_task_end(self, key));
            Ok(())
        } else {
            bail!("{}", unknown_task_line(&self.db, key)?)
        }
    }

    pub fn status_json(&self) -> Value {
        self.status_json_filtered(None)
    }

    pub fn status_json_filtered(&self, repo: Option<&str>) -> Value {
        self.status_json_opts(&StatusJsonOpts {
            repo,
            ..StatusJsonOpts::default()
        })
    }

    pub fn status_json_opts(&self, opts: &StatusJsonOpts<'_>) -> Value {
        let cfg = self.config.snapshot();
        let inflight = crate::util::lock_or_recover(&self.run.inflight).clone();
        let tasks = if opts.include_reflect {
            self.db.list_all_tasks().unwrap_or_default()
        } else {
            self.db.list_tasks().unwrap_or_default()
        };
        let totals = self.db.usage_totals(1).unwrap_or_default();
        let clock = crate::clock::Clock::system();
        let mut top_reset: Option<Timestamp> = None;
        let providers: Vec<Value> = cfg
            .providers
            .iter()
            .enumerate()
            .map(|(idx, p)| {
                let order = idx + 1;
                let (cooling, degraded) =
                    self.db.provider_blocked(&p.name).unwrap_or((false, false));
                // The same count the slot gate uses: chat runs are not in it.
                let n =
                    crate::scheduler::live_provider_count(&self.db, &inflight, &p.name) as usize;
                let usage = totals.iter().find(|u| u.provider == p.name);
                let hit = usage.and_then(|u| {
                    hit_ratio_from_sums(&p.kind, u.input, u.cache_read, u.cache_write)
                });
                let windows = crate::quota::snapshots(&self.db, p, &clock).unwrap_or_default();
                let reported_over =
                    crate::reported::reported_over(&self.db, p, &clock).unwrap_or(false);
                let agy_plan_over = crate::quota::agy_plan_usage_over(&self.db, p, &clock);
                let skip_new = cooling
                    || crate::quota::limit_reset_active(&self.db, &p.name, &clock).unwrap_or(false)
                    || windows.iter().any(|w| w.over)
                    || reported_over
                    || agy_plan_over;
                let cli_reset = self.db.quota_reset_at(&p.name).ok().flatten();
                let mut reset_at =
                    crate::quota::earliest_reset(&windows, cli_reset.as_deref(), clock.now());
                for t in crate::reported::reported_resets(&self.db, &p.name, clock.now()) {
                    reset_at = Some(match reset_at {
                        Some(cur) => cur.min(t),
                        None => t,
                    });
                }
                if agy_plan_over {
                    if let Some(t) = crate::quota::agy_plan_usage_reset(p, clock.now()) {
                        reset_at = Some(match reset_at {
                            Some(cur) => cur.min(t),
                            None => t,
                        });
                    }
                }
                if cooling {
                    if let Some(until) = self.db.cooldown_until(&p.name).ok().flatten() {
                        if let Some(t) = crate::rfc3339::parse(&until) {
                            reset_at = Some(match reset_at {
                                Some(cur) => cur.min(t),
                                None => t,
                            });
                        }
                    }
                }
                if let Some(t) = reset_at {
                    top_reset = Some(match top_reset {
                        Some(cur) => cur.min(t),
                        None => t,
                    });
                }
                let enabled = self
                    .db
                    .enabled_override(&p.name)
                    .ok()
                    .flatten()
                    .unwrap_or(p.enabled);
                json!({
                    "order": order,
                    "name": p.name,
                    "kind": p.kind,
                    "enabled": enabled,
                    "inflight": n,
                    "max_parallel": p.max_parallel,
                    "cooling": cooling,
                    "degraded": degraded,
                    "cache_hit": hit,
                    "skip_new": skip_new,
                    "quota_reset": reset_at.map(|t| cfg.display_timezone.format(t)),
                    "quota": windows
                        .iter()
                        .map(|w| w.to_json_tz(Some(&cfg.display_timezone)))
                        .collect::<Vec<_>>(),
                    "reported_usage": if p.reported_usage.is_empty() {
                        "none"
                    } else {
                        p.reported_usage.as_str()
                    },
                    "model": crate::model_fallback::active_label(&self.db, p),
                    "usage": cli_status_usage(p, &self.db, &cfg.display_timezone, clock.now()),
                    "reported": crate::reported::reported_json(
                        &self.db,
                        &p.name,
                        &cfg.display_timezone,
                        clock.now(),
                    ),
                })
            })
            .collect();
        let cache = crate::usage::report(&self.config, &self.db, &crate::usage::Period::Days(7))
            .ok()
            .map(|r| {
                json!({
                    "headline_min_input": r.headline_min_input,
                    "headline_hit": r.headline.hit,
                    "first_run_hit": r.first_run.hit,
                    "resume_hit": r.resume.hit,
                    "short_hit": r.short.hit,
                    "headline_runs": r.headline.runs,
                    "first_run_runs": r.first_run.runs,
                    "resume_runs": r.resume.runs,
                    "short_runs": r.short.runs,
                })
            })
            .unwrap_or_else(|| json!({"headline_min_input": cfg.cache.headline_min_input}));
        let host_tripped = *crate::util::lock_or_recover(&self.run.host_gate_tripped_at);
        let (host, slot_holders, external_heavy) =
            crate::compute::host_status(crate::compute::HostStatusIn {
                cfg: &cfg,
                db: &self.db,
                inflight_keys: inflight.keys().map(String::as_str).collect(),
                tripped_at: host_tripped,
                disk_path: &cfg.worktree_root,
            });
        let host_wait = host
            .get("waiting")
            .and_then(|w| w.as_str())
            .map(str::to_string);
        let caps = crate::compute::caps_from_status(&cfg.host, &host);
        let last_start = *crate::util::lock_or_recover(&self.run.last_host_start);
        let cutoff = opts.since.map(|d| {
            Timestamp::now()
                - SignedDuration::try_from(d).unwrap_or(SignedDuration::from_hours(24 * 30))
        });
        let inflight_keys: HashSet<String> = inflight.keys().cloned().collect();
        let live_open: HashSet<String> = self
            .db
            .live_open_runs(None)
            .unwrap_or_default()
            .into_iter()
            .map(|r| r.task_key)
            .collect();
        // One list of what is running (#247): the `running` field, the
        // `running:` line of `atr status` and the running group all read it.
        let mut running = status::running_keys(&tasks, &inflight_keys, &live_open);
        let mut open_by_key: HashMap<String, crate::db::RunRow> = HashMap::new();
        for r in self.db.open_runs().unwrap_or_default() {
            open_by_key.entry(r.task_key.clone()).or_insert(r);
        }
        let latest_by_key = self.db.latest_runs_by_task().unwrap_or_default();
        let secrets = crate::dashboard::collect_secrets(&cfg);
        let tz = &cfg.display_timezone;
        let mut task_vals = Vec::new();
        let mut grouped = Vec::new();
        // What a resting task left undelivered in its worktree, recorded
        // when it finished (#299). One read; no git here.
        let undelivered = crate::output::undelivered_notes(&self.db);
        // A hub lane's result (#356), recorded when its turn ended.
        let verdicts = crate::lane_result::all(&self.db);
        let mut hidden_older_failing = 0usize;
        let mut hidden_older_done = 0usize;
        for t in &tasks {
            if let Some(f) = opts.repo {
                if !cfg.task_matches_repo(t, f) {
                    // Another repo's task: in neither the list nor `running`.
                    running.remove(&t.key);
                    continue;
                }
            }
            let live = running.contains(&t.key);
            if let Some(cut) = cutoff {
                if let Some(u) = crate::rfc3339::parse(&t.updated) {
                    // A task that is running now is never too old to show.
                    if u < cut && !live {
                        continue;
                    }
                }
            }
            if let Some(day_cut) = opts.since_ts {
                let fresh = crate::rfc3339::parse(&t.updated).is_some_and(|u| u >= day_cut);
                let sticky = live || t.status == "queued" || t.status == "held";
                if !fresh && !sticky {
                    match status::classify(&t.status, false) {
                        status::Bucket::Failing => hidden_older_failing += 1,
                        status::Bucket::Done => hidden_older_done += 1,
                        _ => {}
                    }
                    continue;
                }
            }
            let mut val = crate::output::with_task_model(
                json!({
                    "key": t.key,
                    "status": t.status,
                    "provider": t.provider,
                    "session_id": t.session_id,
                    "shadow": t.shadow,
                    "repo": cfg.task_repo_name(t),
                    "parent": t.parent_key,
                    "role": t.role,
                    "title": t.title,
                    "deps": t.deps,
                    "after": crate::deps::split_deps(&t.deps),
                    "issue": t.issue,
                    "workspace": t.workspace_kind,
                    "output": t.output_kind,
                    "source": t.source_kind,
                    "retry_attempt": t.retry_attempt,
                    "retry_next_at": t.retry_next_at,
                    "retry_reason": t.retry_reason,
                    "hold_reason": t.hold_reason,
                    "route_reason": t.route_reason,
                    "updated": t.updated,
                    // RFC 3339, null unless the task rests (#246). `updated`
                    // is the last write to the row, not a finish time.
                    "finished_at": t.finished_time(),
                }),
                t,
            );
            let pr = t.result_pr_url.trim();
            if pr.starts_with("http://") || pr.starts_with("https://") {
                val["pr_url"] = json!(pr);
            }
            // #363: when the task's latest run started, null when it never
            // ran. Unlike `updated` (a label poll rewrites it) this never
            // moves, so the hub can tell a run of its own cycle from one that
            // began before the lane was handed over.
            val["run_started_at"] = json!(latest_by_key.get(&t.key).map(|r| r.started.as_str()));
            // When that run ended, null while it is open (or never ran): the
            // hub's watch does not time a task claimed again from a run that
            // is over (#537).
            val["run_ended_at"] = json!(latest_by_key
                .get(&t.key)
                .and_then(|r| r.ended.as_deref())
                .filter(|e| !e.is_empty()));
            let is_proof = crate::slots::is_proof_lane(&cfg, t);
            // A proof/test lane, by its label or its key: the hub's watch
            // never retries one automatically (#537).
            val["proof"] = json!(is_proof);
            if matches!(t.status.as_str(), "waiting" | "done") {
                if let Some(left) = undelivered.get(&t.key) {
                    val["undelivered"] = json!(left);
                }
                // #362: a proof lane says whether it proved anything on its
                // last `VERDICT:` line. Null when it wrote none; the hub
                // passes a proof lane only on `PASS`. A code-lane task on an
                // existing pull request (#512) also reports its verdict.
                let is_pr_code = !is_proof
                    && crate::target_branch::get(&self.db, &t.key)
                        .is_some_and(|tb| tb.is_existing_pr());
                if is_proof || is_pr_code {
                    let found = crate::lane_verdict::parse(&t.result_text);
                    // #504: flow runs carried over from an earlier run.
                    let credit = is_proof
                        .then(|| {
                            crate::proof_credit::used(&self.db, &t.key).filter(|u| u.count > 0)
                        })
                        .flatten();
                    val["verdict"] = json!(found.as_ref().map(|(v, _)| v.as_str()));
                    val["verdict_line"] = json!(found.map(|(_, line)| {
                        crate::proof_credit::verdict_line_with(&line, credit.as_ref())
                    }));
                    if is_proof {
                        val["proof_credit"] = json!(credit.map(|u| u.note()));
                    }
                }
            }
            if let Some(v) = verdicts.get(&t.key) {
                val["lane_result"] = v.clone();
            }
            if let Some(issue_url) = crate::telegram::alert::issue_url_for_task(&cfg, t) {
                val["issue_url"] = json!(issue_url);
            }
            // #424: who a needs_attention task went back to; the hub and
            // the Telegram "Other hosts" view read it from here.
            if t.status == "needs_attention" {
                // Only when a notify went out for this rest (#424).
                if let Some(class) = crate::notify::notified_class(&self.db, t) {
                    val["attention_class"] = json!(class);
                }
                if let Some(owner) = crate::notify::task_sent_back_to(&cfg, &self.db, t) {
                    val["sent_back_to"] = json!(owner);
                }
            }
            task_vals.push(val.clone());
            let bucket = status::classify(&t.status, live);
            let last = latest_by_key.get(&t.key);
            let open = open_by_key.get(&t.key);
            let mut why = match bucket {
                status::Bucket::Failing => {
                    status::failing_why(&t.result_text, last.and_then(|r| r.outcome.as_deref()))
                }
                status::Bucket::Waiting => status::waiting_why(t),
                status::Bucket::Running | status::Bucket::Done | status::Bucket::Other => {
                    String::new()
                }
            };
            // Same order as the dispatcher: the host gate and the slot caps
            // hold a task before any provider is picked, so a full slot is
            // the reason even when its class list has no free provider (#249).
            if why.is_empty() && t.status == "queued" {
                if let Some(reason) = crate::compute::queued_wait_reason(
                    &cfg,
                    t,
                    host_wait.as_deref(),
                    &slot_holders,
                    external_heavy,
                    &caps,
                    last_start,
                ) {
                    why = reason;
                }
            }
            if why.is_empty() && bucket == status::Bucket::Waiting {
                if let Some(reason) =
                    crate::scheduler::strict_wait_reason(&cfg, &self.db, &inflight, t, &clock)
                {
                    why = reason;
                }
            }
            // A queued task whose providers are cooling (a quota with a stated
            // reset, #361) says which and until when, also behind a class list.
            if why.is_empty() || why.starts_with("waiting on ") {
                if let Some(reason) =
                    crate::scheduler::cooldown_wait_reason(&cfg, &self.db, &inflight, t, &clock)
                {
                    why = if why.is_empty() {
                        reason
                    } else {
                        format!("{why}; {reason}")
                    };
                }
            }
            if why.is_empty() {
                if let Some(reason) =
                    crate::scheduler::slot_wait_reason(&cfg, &self.db, &inflight, t, &clock)
                {
                    why = reason;
                }
            }
            if why.is_empty() && !t.loop_flows_note.is_empty() {
                why = t.loop_flows_note.clone();
            }
            let finished = matches!(bucket, status::Bucket::Done | status::Bucket::Failing);
            let (elapsed, elapsed_s) = if let Some(r) = open {
                (
                    Some(crate::dashboard::format_elapsed(&r.started)),
                    status::elapsed_secs(&r.started),
                )
            } else if finished {
                match last.and_then(|r| {
                    let ended = r.ended.as_deref()?;
                    status::run_elapsed_secs(&r.started, ended)
                }) {
                    Some(secs) => (Some(crate::dashboard::secs_human(secs as u64)), Some(secs)),
                    None => (None, None),
                }
            } else {
                (None, None)
            };
            let (tokens, cost_usd) = if finished {
                match last {
                    Some(r) => match self.db.run_totals(r.id) {
                        Ok((tok, cost)) => ((tok > 0).then_some(tok), cost),
                        Err(_) => (None, None),
                    },
                    None => (None, None),
                }
            } else {
                (None, None)
            };
            let progress = open
                .map(|r| {
                    crate::dashboard::first_line(
                        &crate::dashboard::progress_for_run(&self.db, r.id, &secrets),
                        80,
                    )
                })
                .unwrap_or_default();
            let model = if bucket == status::Bucket::Running {
                let from_run = open.and_then(|r| r.model.clone()).filter(|s| !s.is_empty());
                Some(from_run.unwrap_or_else(|| {
                    if t.model_override.is_empty() {
                        "-".into()
                    } else {
                        t.model_override.clone()
                    }
                }))
            } else {
                None
            };
            let item = status::enrich_item(
                val,
                Enrich {
                    exit_code: last.and_then(|r| r.exit_code),
                    last_outcome: last.and_then(|r| r.outcome.clone()),
                    elapsed,
                    elapsed_s,
                    tokens,
                    cost_usd,
                    progress: if progress.is_empty() {
                        None
                    } else {
                        Some(progress)
                    },
                    why,
                    updated: tz.format_str(&t.updated),
                    finished_at: t.finished_time().map(|at| tz.format_str(at)),
                    model,
                    stall_retries: t.stall_retries,
                },
            );
            let mut item = item;
            if let Value::Object(extra) = crate::live_state::fields(
                &self.db,
                &cfg,
                &t.status,
                open.filter(|_| bucket == status::Bucket::Running),
            ) {
                for (k, v) in extra {
                    item[k.as_str()] = v.clone();
                    if let Some(row) = task_vals.last_mut() {
                        row[k.as_str()] = v;
                    }
                }
            }
            grouped.push(GroupRow {
                bucket,
                // Finished rows sort by when they finished.
                updated: t.finished_time().unwrap_or(&t.updated).to_string(),
                status: t.status.clone(),
                item,
            });
        }
        let groups = status::assemble_groups(grouped);
        // Shadow tasks among the running ones, from the same list: the
        // in-memory map alone is empty in an `atr status` process.
        let shadow_running: HashSet<&str> = inflight
            .iter()
            .filter(|(_, i)| i.shadow)
            .map(|(k, _)| k.as_str())
            .chain(
                tasks
                    .iter()
                    .filter(|t| t.shadow && running.contains(&t.key))
                    .map(|t| t.key.as_str()),
            )
            .collect();
        let mut v = json!({
            "version": crate::VERSION,
            "listen": cfg.listen,
            "timezone": cfg.display_timezone.label,
            "quota_reset": top_reset.map(|t| cfg.display_timezone.format(t)),
            "intake_paused": self.intake.paused.load(Ordering::Relaxed),
            "github_intake": crate::github::poller_state(&cfg, self.intake.paused.load(Ordering::Relaxed)).json(),
            "github_auth": crate::gh_token::status_json(&cfg, &self.config.path, Timestamp::now()),
            "telegram_health": crate::telegram_health::status_json(&cfg, &self.config.path, Timestamp::now()),
            "slack_health": crate::slack::health_status_json(&cfg, &self.config.path, Timestamp::now()),
            "running": running,
            "providers": providers,
            "shadow": {
                "enabled": cfg.shadow.enabled,
                "inflight": shadow_running.len(),
                "max_parallel": cfg.shadow.max_parallel,
            },
            "repos": crate::dashboard::repo_rows(&cfg, &self.config.path),
            "telegram_assistant": crate::dashboard::telegram_assistant(&cfg, &self.db),
            "tasks": task_vals,
            "groups": groups,
            "host": host,
            "hub_placement": cfg.hub.enabled.then(crate::hub::placement::status_json),
            "hub_routing": cfg.hub.enabled.then(crate::hub::router::status_json),
            "hub_versions": cfg.hub.enabled.then(|| crate::hub::dash::host_versions(&self.db, &self.fleet, &cfg)),
            "shared_config": crate::shared_config::status_json(
                &cfg,
                &self.db,
                &self.fleet.shared_cfg,
                self.serve.http_bound.load(Ordering::Relaxed),
            ),
            "plan_usage": crate::plan_usage::cached_rows(),
            "runner_lock": crate::runnerlock::status_for(&self.db, &self.serve, &cfg).to_json(),
            "capabilities": crate::hostcaps::capabilities().to_json(),
            "hub_heartbeats": crate::hub_report::hub_status_json(&cfg, &self.db),
            "hub_report": crate::hub_report::worker_status_json(&cfg, &self.db),
            "follow_hub": crate::follow_hub::status_json(&cfg, &self.db),
            "simulators": crate::simidle::status_json(&cfg, &self.db, Timestamp::now()),
            "emulators": crate::emuidle::status_json(&cfg, &self.db, Timestamp::now()),
            "retry": {
                "enabled": cfg.retry.enabled,
                "max_attempts": cfg.retry.max_attempts,
                "backoff": cfg.retry.backoff_raw,
            },
            "restart": { "resume": cfg.restart.resume },
            "selfheal": crate::selfheal::status_json(&self.config, &self.db),
            "run_metrics": self.run.metrics.to_json(),
            "driver": cfg.driver_name(),
            "class_lists": cfg.class_lists_value(),
            "held_slots": if cfg.cache.worktree_pool {
                crate::poolslots::held_json_cached(&self.db, &self.caches, &cfg, Timestamp::now())
            } else {
                json!([])
            },
            "planner": cfg.planner.mode.as_str(),
            "review": cfg.review.enabled,
            "cache": cache,
        });
        if opts.since_ts.is_some() {
            v["hidden_older_failing"] = json!(hidden_older_failing);
            v["hidden_older_done"] = json!(hidden_older_done);
        }
        // telegram agent: counts only, and only while the agent is on.
        if let Some(extra) = crate::tgagent::dashboard_field(&cfg) {
            v["telegram_agent"] = extra;
        }
        v
    }
}

async fn prepare_serve(
    shared: &Arc<Shared>,
    foreground: bool,
) -> Result<(Config, TcpListener, SocketAddr)> {
    let n = crate::util::blocking_here(|| reconcile(shared))?;
    if n > 0 {
        tracing::warn!(n, "reconciled orphan runs");
    }
    let cfg = shared.config.snapshot();
    cfg.validate_for_serve()?;
    if foreground {
        match crate::mcp::ensure_token(&cfg.mcp) {
            Ok(true) => tracing::info!(
                file = %cfg.mcp.token_file.display(),
                "created HTTP token file (0600) for write routes and /mcp"
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!("could not create HTTP token file: {e:#}"),
        }
    }
    crate::opencode_cfg::apply_ollama_keep_alive(&cfg);
    crate::util::write_pid_for(&cfg, &shared.config.path)?;
    shared
        .db
        .register_owner(crate::owner::KIND_SERVE)
        .or_log("db.register_owner");
    if cfg.shadow.enabled {
        crate::shadow::validate_github_cli(&cfg.github.cli)?;
    }
    if foreground && !cfg.listen_is_loopback() {
        tracing::warn!(listen = %cfg.listen, "HTTP listen is not loopback");
    }
    crate::providers::warn_versions_recorded(&cfg.providers, Some(&shared.config.path)).await;
    crate::reported::refresh_grok_billing_at_start(
        &shared.db,
        &cfg.providers,
        &crate::clock::Clock::system(),
    )
    .await;
    let listener = TcpListener::bind(&cfg.listen).await?;
    let addr = listener.local_addr()?;
    shared.serve.http_bound.store(true, Ordering::Relaxed);
    // The first `/status` then finds held pool slots already read.
    crate::poolslots::refresh_held_in_background(shared.clone());
    Ok((cfg, listener, addr))
}

/// Which loops `atr serve` runs. `Both` is the single-process default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Role {
    /// Hub loop plus the task runner (single host; the default).
    #[default]
    Both,
    /// Hub control loop, `/status`, Telegram and dashboard only. Runs no tasks
    /// and polls no GitHub labels of its own.
    Hub,
    /// Task runner and pollers only; no hub loop.
    Worker,
}

impl Role {
    pub fn runs_tasks(self) -> bool {
        self != Role::Hub
    }
    pub fn runs_hub(self) -> bool {
        self != Role::Worker
    }
}

/// Run `f` when `on`, otherwise never complete (so `select!` ignores it).
async fn gated<F: std::future::Future<Output = ()>>(on: bool, f: F) {
    if on {
        f.await
    } else {
        std::future::pending::<()>().await
    }
}

pub async fn serve(shared: Arc<Shared>, role: Role) -> Result<()> {
    let k = scheduler::reap_orphans_at_start(&shared.db, &shared.run)?;
    if k > 0 {
        tracing::warn!(k, "killed orphaned CLI runs from a previous serve");
    }
    let resumed = scheduler::recover_restart_orphans(&shared)?;
    if resumed > 0 {
        tracing::info!(resumed, "resumed tasks interrupted by atr restart");
    }
    match scheduler::backfill_lane_outcomes(&shared) {
        Ok(0) => {}
        Ok(n) => tracing::info!(n, "proof lane outcomes set from their verdicts"),
        Err(e) => tracing::warn!("proof lane outcomes: {e:#}"),
    }
    let (cfg, listener, addr) = prepare_serve(&shared, true).await?;
    tracing::info!(%addr, "atr listening");
    let _ = shared.serve.role.set(role);
    // A previous serve may have been SIGKILLed after the lock dir was removed.
    crate::runnerlock::maintain_for(&shared.db, &shared.serve, &cfg);
    let port = addr.port();
    match crate::dashboard::surface(&cfg, role) {
        crate::dashboard::Surface::Hub => tracing::info!(
            "hub dashboard http://{}:{port}/ (this machine's own page: /machine, local only)",
            cfg.dashboard.bind
        ),
        crate::dashboard::Surface::Machine => tracing::info!(
            bind = %cfg.dashboard.bind,
            "dashboard http://{}:{}/",
            cfg.dashboard.bind,
            port
        ),
        crate::dashboard::Surface::Worker { full } => tracing::info!(
            "worker page http://127.0.0.1:{port}/ (local only{}); /status stays for the hub",
            if full { ", full page at /machine" } else { "" }
        ),
        crate::dashboard::Surface::Off => {}
    }
    // A worker never opens the extra (non-loopback) dashboard listener.
    let extra_bind = match crate::dashboard::surface(&cfg, role) {
        crate::dashboard::Surface::Hub | crate::dashboard::Surface::Machine => {
            crate::dashboard::extra_bind(&cfg.listen, &cfg.dashboard.bind)
        }
        _ => {
            if crate::dashboard::extra_bind(&cfg.listen, &cfg.dashboard.bind).is_some()
                && cfg.dashboard.enabled
            {
                tracing::warn!(
                    bind = %cfg.dashboard.bind,
                    "[dashboard] bind is ignored in the worker role: the page is local only"
                );
            }
            None
        }
    };
    if let Some(extra) = extra_bind {
        match TcpListener::bind(&extra).await {
            Ok(extra_l) => {
                let dash = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = http::serve_app(extra_l, http::dashboard_only(dash)).await {
                        tracing::warn!("dashboard bind: {e:#}");
                    }
                });
                tracing::info!(%extra, "dashboard extra bind");
            }
            Err(e) => tracing::warn!(%extra, "dashboard bind failed: {e}"),
        }
    }

    let http = shared.clone();
    let sched = shared.clone();
    let gh = shared.clone();
    let shadow = shared.clone();
    let tg = shared.clone();
    let sl = shared.clone();
    let inbox = shared.clone();
    let gc = shared.clone();
    let hup = shared.clone();
    let rec = shared.clone();
    let kw = shared.clone();
    let report = shared.clone();
    let heal = shared.clone();
    let hub = shared.clone();
    let check = shared.clone();
    let swarm = shared.clone();

    // Dropped on every exit, including an HTTP error. Main already selects on
    // SIGTERM and Ctrl-C (`shutdown_signal`); this guard reaps in-flight
    // dev servers when that arm (or any other) ends `serve`.
    tracing::info!(?role, "atr serve role");
    let _stop = ServeShutdown(shared.clone());
    tokio::select! {
        r = http::serve_app(listener, http::router(http)) => r?,
        // Every role (#549): the hub service runs its own assistant's turns
        // with `[hub] assistant_worker = "local"`, and nothing else
        // (`dispatch_matching` reads the setting live).
        _ = scheduler::reconcile_loop(rec) => {}
        _ = scheduler::scheduler_loop(sched) => {}
        _ = gated(role.runs_tasks(), crate::github::poll_loop(gh)) => {}
        _ = gated(role.runs_tasks(), crate::shadow::poll_loop(shadow)) => {}
        _ = crate::telegram::bot_loop(tg) => {}
        _ = crate::slack::bot_loop(sl) => {}
        _ = crate::inbox::poll_loop(inbox) => {}
        _ = crate::gc::daily_loop(gc) => {}
        _ = crate::selfheal::selfheal_loop(heal) => {}
        _ = crate::selfcheck::run_loop(check) => {}
        _ = sighup_loop(hup) => {}
        _ = gated(role.runs_tasks(), crate::keepwarm::keepwarm_loop(kw)) => {}
        _ = gated(
            role.runs_tasks(),
            crate::hub_report::report_loop(report, role.runs_hub()),
        ) => {}
        _ = gated(role.runs_tasks(), crate::swarm::awareness_loop(swarm)) => {}
        _ = gated(role.runs_tasks(), crate::follow_hub::follow_loop(shared.clone())) => {}
        _ = gated(role.runs_tasks(), crate::auth_probe::daily_loop(shared.clone())) => {}
        _ = gated(role.runs_tasks(), crate::prompt_alert::worker_loop(shared.clone())) => {}
        _ = gated(role.runs_tasks(), crate::simidle::idle_loop(shared.clone())) => {}
        _ = gated(role.runs_tasks(), crate::emuidle::idle_loop(shared.clone())) => {}
        _ = gated(role.runs_hub(), crate::hub::run_loop(hub)) => {}
        _ = gated(!role.runs_tasks(), crate::hub_chat::placement::tend_loop(shared.clone())) => {}
        _ = crate::shared_config::pull_loop(shared.clone()) => {}
        _ = shutdown_signal() => {
            tracing::info!("shutdown signal received; stopping atr serve");
            // From here on the process must be gone well inside the time
            // the service manager gives a stop (launchd: 60 seconds at the
            // most), whatever still runs on a blocking thread.
            exit_after(STOP_DEADLINE, || {
                tracing::warn!(
                    "atr serve did not exit {}s after the stop signal; exiting now",
                    STOP_DEADLINE.as_secs()
                );
                std::process::exit(0);
            });
            // Every loop above is dropped by now: nothing is dispatched any
            // more. Each running task is queued again before its agent CLI
            // is killed, so the stop cannot end one as failed (#292).
            scheduler::stop_runs(&shared).await;
        }
    }
    Ok(())
}

/// How long `atr serve` may take to exit after a stop signal. The stop
/// itself (queue the running tasks again, kill their agent CLIs, release
/// the runner lock) takes well under a second; this is for what could hold
/// the exit after it, like a blocking network call another loop is in.
/// launchd kills a stopping service after 60 seconds at the most (macOS
/// 27.2.1), systemd after 90 by default.
pub const STOP_DEADLINE: Duration = Duration::from_secs(30);

/// Run `exit` after `deadline`, on its own thread. The process normally
/// ends before that, and the thread with it.
fn exit_after(deadline: Duration, exit: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("stop-deadline".into())
        .spawn(move || {
            std::thread::sleep(deadline);
            exit();
        });
}

struct ServeShutdown(Arc<Shared>);

impl Drop for ServeShutdown {
    fn drop(&mut self) {
        // After a stop signal `stop_runs` already did all of this and
        // nothing is in flight. When `serve` ends another way (an HTTP
        // error, a loop that returned), this is the stop: the same steps
        // without the wait for the run tasks, which needs the runtime.
        let tasks = scheduler::stop_runs_begin(&self.0);
        scheduler::stop_runs_finish(&self.0.config, &self.0.db, &tasks);
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

pub async fn serve_background(shared: Arc<Shared>) -> Result<SocketAddr> {
    let (_cfg, listener, addr) = prepare_serve(&shared, false).await?;
    let http = shared.clone();
    tokio::spawn(async move {
        if let Err(e) = http::serve_app(listener, http::router(http)).await {
            tracing::error!("http: {e:#}");
        }
    });
    let sched = shared.clone();
    tokio::spawn(async move {
        scheduler::scheduler_loop(sched).await;
    });
    let gh = shared.clone();
    tokio::spawn(async move {
        crate::github::poll_loop(gh).await;
    });
    let shadow = shared.clone();
    tokio::spawn(async move {
        crate::shadow::poll_loop(shadow).await;
    });
    let tg = shared.clone();
    tokio::spawn(async move {
        crate::telegram::bot_loop(tg).await;
    });
    let sl = shared.clone();
    tokio::spawn(async move {
        crate::slack::bot_loop(sl).await;
    });
    let inbox = shared.clone();
    tokio::spawn(async move {
        crate::inbox::poll_loop(inbox).await;
    });
    let gc = shared.clone();
    tokio::spawn(async move {
        crate::gc::daily_loop(gc).await;
    });
    let hup = shared.clone();
    tokio::spawn(async move {
        sighup_loop(hup).await;
    });
    let heal = shared.clone();
    tokio::spawn(async move {
        crate::selfheal::selfheal_loop(heal).await;
    });
    let check = shared.clone();
    tokio::spawn(async move {
        crate::selfcheck::run_loop(check).await;
    });
    let auth = shared.clone();
    tokio::spawn(async move {
        crate::auth_probe::daily_loop(auth).await;
    });
    let pa = shared.clone();
    tokio::spawn(async move {
        crate::prompt_alert::worker_loop(pa).await;
    });
    let sims = shared.clone();
    tokio::spawn(async move {
        crate::simidle::idle_loop(sims).await;
    });
    let emus = shared.clone();
    tokio::spawn(async move {
        crate::emuidle::idle_loop(emus).await;
    });
    let report = shared.clone();
    tokio::spawn(async move {
        crate::hub_report::report_loop(report, true).await;
    });
    let hub = shared.clone();
    tokio::spawn(async move {
        crate::hub::run_loop(hub).await;
    });
    let swarm = shared.clone();
    tokio::spawn(async move {
        crate::swarm::awareness_loop(swarm).await;
    });
    let follow = shared.clone();
    tokio::spawn(async move {
        crate::shared_config::pull_loop(follow).await;
    });
    Ok(addr)
}

/// Reload on SIGHUP, and also when the config file changes on disk (checked
/// every few seconds), so an edit whose SIGHUP missed this daemon still lands (#425).
async fn sighup_loop(shared: Arc<Shared>) {
    let mut hup = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
        Ok(h) => Some(h),
        Err(_) => {
            tracing::warn!("SIGHUP handler unavailable; continuing without SIGHUP reload");
            None
        }
    };
    let mut seen = config_stamp(&shared.config.path);
    let mut tick = tokio::time::interval(CONFIG_WATCH_EVERY);
    loop {
        let signalled = tokio::select! {
            r = async {
                match hup.as_mut() {
                    Some(h) => h.recv().await,
                    None => std::future::pending().await,
                }
            } => r.is_some(),
            _ = tick.tick() => false,
        };
        let now = config_stamp(&shared.config.path);
        if !signalled && (now == seen || now.is_none()) {
            continue;
        }
        seen = now;
        let why = if signalled {
            "SIGHUP"
        } else {
            "config file changed"
        };
        match shared.reload() {
            Ok(_) => tracing::info!("{why}: config reloaded"),
            Err(e) => tracing::error!("{why}: reload failed: {e:#}"),
        }
    }
}

const CONFIG_WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

fn config_stamp(path: &std::path::Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

pub async fn doctor(config: &Config) -> (bool, Vec<VersionCheck>) {
    let mut ok = true;
    if config.providers.is_empty() {
        ok = false;
    }
    if !config.system_prompt_file.exists() {
        ok = false;
    }
    if config.shadow.enabled && crate::shadow::validate_github_cli(&config.github.cli).is_err() {
        ok = false;
    }
    let mut checks = Vec::new();
    for p in &config.providers {
        let v = check_version(p).await;
        if !v.ok_path {
            ok = false;
        }
        checks.push(v);
    }
    (ok, checks)
}

/// Where a provider's stable prefix goes: the CLI's system-prompt slot, or
/// the top of the prompt text (agy has no slot, #524). A plugin-mode Grok
/// starts its sessions over `grok agent stdio`, which has no `--rules`, so
/// its prefix goes in the prompt (#625); resumed turns keep it from there.
pub fn prefix_place(p: &crate::config::Provider) -> String {
    if p.kind == "grok" && p.plugin && crate::providers::has_system_prompt_slot(p) {
        return "prompt (plugin grok: `grok agent stdio` has no --rules)".into();
    }
    if !crate::providers::has_system_prompt_slot(p) {
        return if p.kind == "agy" {
            "prompt (agy has no system-prompt slot)".into()
        } else {
            "prompt".into()
        };
    }
    if p.kind == "codex" {
        return crate::providers::CODEX_INSTRUCTIONS_KEY.into();
    }
    p.system_prompt_flag.trim().to_string()
}

/// Render two prompts per provider and check the cache prefix is stable.
pub fn doctor_cache(config: &Config) -> (bool, String) {
    let mut ok = true;
    let mut out = String::new();
    for p in &config.providers {
        let stable = crate::prompt::assemble_stable(config, p, &config.repo_path);
        let hash = crate::prompt::hash_prefix(&stable);
        let a = crate::prompt::render(
            &stable,
            "acme-cache-a",
            std::path::Path::new("/tmp/wt-a"),
            "/tmp/repo-a",
            Some(1),
            &config.shell_command_timeout_raw,
            Some("handoff one"),
            &["first task body".into()],
            false,
            config.checklist.enabled,
            Some("- [ ] cache-a"),
        );
        let b = crate::prompt::render(
            &stable,
            "acme-cache-b",
            std::path::Path::new("/tmp/wt-b"),
            "/tmp/repo-b",
            Some(2),
            &config.shell_command_timeout_raw,
            Some("handoff two"),
            &["second task body".into()],
            true,
            config.checklist.enabled,
            Some("- [x] cache-b"),
        );
        let Some((ha, ta)) = crate::prompt::split_variable(&a) else {
            ok = false;
            out.push_str(&format!(
                "cache\t{}\tFAIL\tmissing variable marker\n",
                p.name
            ));
            continue;
        };
        let Some((hb, tb)) = crate::prompt::split_variable(&b) else {
            ok = false;
            out.push_str(&format!(
                "cache\t{}\tFAIL\tmissing variable marker\n",
                p.name
            ));
            continue;
        };
        let prefix_ok = ha == hb
            && ha.trim_end() == stable.trim_end()
            && !ha.contains("acme-cache-a")
            && !ha.contains("handoff one")
            && ta.contains("acme-cache-a")
            && tb.contains("acme-cache-b")
            && !ha.contains("Checklist")
            && ha.contains("## Task header")
            && ha.contains("## Provider contract");
        if prefix_ok {
            out.push_str(&format!(
                "cache\t{}\tok\tsha256={hash}\tprefix={}\n",
                p.name,
                prefix_place(p)
            ));
        } else {
            ok = false;
            out.push_str(&format!(
                "cache\t{}\tFAIL\tprefix not stable across tasks/handoffs\n",
                p.name
            ));
        }
    }
    (ok, out)
}

/// Split each CLI argument on whitespace so `atr tasks rm "a b"` removes both.
pub fn expand_task_keys(keys: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in keys {
        for part in raw.split_whitespace() {
            if !part.is_empty() {
                out.push(part.to_string());
            }
        }
    }
    if out.is_empty() {
        bail!("atr tasks rm requires at least one task key");
    }
    Ok(out)
}

pub fn remove_tasks(shared: &Shared, keys: &[String], dry_run: bool) -> Result<()> {
    let keys = expand_task_keys(keys)?;
    let mut errors = Vec::new();
    let live: std::collections::HashSet<String> =
        crate::util::lock_or_recover(&shared.run.inflight)
            .keys()
            .cloned()
            .collect();
    for key in &keys {
        if live.contains(key) {
            errors.push(format!("task {key} is running"));
            continue;
        }
        if let Some(reason) = shared.db.delete_refuse_reason(key)? {
            errors.push(reason);
            continue;
        }
        if dry_run {
            println!("would remove\t{key}");
            continue;
        }
        shared.db.delete_task(key)?;
        let state_db = shared.config.read().state_db.clone();
        crate::intake::remove_attachments(&state_db, key);
        println!("removed\t{key}");
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    Ok(())
}

pub fn print_tasks(
    shared: &Shared,
    key: Option<&str>,
    verbose: bool,
    repo: Option<&str>,
) -> Result<()> {
    if let Some(key) = key {
        print_task_detail(shared, key, verbose)?;
        return Ok(());
    }
    let cfg = shared.config.snapshot();
    let tz = &cfg.display_timezone;
    println!("key\trepo\tstatus\tprovider\tsession\tworktree\tshadow\tupdated");
    // Sampled once for the whole list, on the first queued task.
    let mut view: Option<QueuedWaitView> = None;
    for t in shared.db.list_tasks()? {
        if let Some(f) = repo {
            if !cfg.task_matches_repo(&t, f) {
                continue;
            }
        }
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            t.key,
            cfg.task_repo_name(&t),
            status::display_status(&t.status),
            t.provider.as_deref().unwrap_or("-"),
            t.session_id.as_deref().unwrap_or("-"),
            t.worktree.as_deref().unwrap_or("-"),
            if t.shadow { "shadow" } else { "-" },
            tz.format_str(&t.updated)
        );
        let wait = (t.status == "queued")
            .then(|| {
                let view =
                    view.get_or_insert_with(|| QueuedWaitView::take(&shared.db, &shared.run, &cfg));
                task_slot_wait_in(&shared.db, &cfg, &t, view)
            })
            .flatten();
        if let Some(wait) = wait {
            println!("wait\t{}\t{wait}", t.key);
        }
        if verbose {
            if !t.route_reason.is_empty() {
                println!("route\t{}\t{}", t.key, t.route_reason);
            }
            if let Some(h) = t.handoff.as_deref().filter(|s| !s.is_empty()) {
                println!("pending_handoff\t{}\n{h}", t.key);
            }
        }
    }
    Ok(())
}

/// What a queued task's wait reason is read against, taken once per listing:
/// the host gate, the slot holders, external heavy jobs, the caps that apply
/// now (the `[host] adaptive` total) and the last host start (#508 review).
/// The same inputs `atr status` and the dashboard pass to
/// [`crate::compute::queued_wait_reason`].
struct QueuedWaitView {
    inflight: HashMap<String, InFlight>,
    host_wait: Option<String>,
    holders: crate::slots::SlotHolders,
    external_heavy: u32,
    caps: crate::config::HostConfig,
    last_start: Option<std::time::Instant>,
}

impl QueuedWaitView {
    fn take(db: &Db, run_state: &RunState, cfg: &Config) -> Self {
        let inflight = crate::util::lock_or_recover(&run_state.inflight).clone();
        let tripped_at = *crate::util::lock_or_recover(&run_state.host_gate_tripped_at);
        let (host, holders, external_heavy) =
            crate::compute::host_status(crate::compute::HostStatusIn {
                cfg,
                db,
                inflight_keys: inflight.keys().map(String::as_str).collect(),
                tripped_at,
                disk_path: &cfg.worktree_root,
            });
        let host_wait = host
            .get("waiting")
            .and_then(|w| w.as_str())
            .map(str::to_string);
        let caps = crate::compute::caps_from_status(&cfg.host, &host);
        let last_start = *crate::util::lock_or_recover(&run_state.last_host_start);
        Self {
            inflight,
            host_wait,
            holders,
            external_heavy,
            caps,
            last_start,
        }
    }
}

/// Why a queued task has not started, when that is the host or a slot: the
/// host gate, a full `[host]` slot cap (#249: `waiting for a testing slot: 1
/// of 1 in use by <task>`), the adaptive settle gap, the heavy-run cap
/// (device boots count, #508) or a held worktree pool slot (#212). In the
/// dispatcher's order, through the same [`crate::compute::queued_wait_reason`]
/// as `atr status` and the dashboard; a task that is still waiting on
/// `after:` or a retry is not at the slot check yet.
fn task_slot_wait(
    db: &Db,
    run_state: &RunState,
    cfg: &Config,
    t: &crate::db::Task,
) -> Option<String> {
    if t.status != "queued" {
        return None;
    }
    task_slot_wait_in(db, cfg, t, &QueuedWaitView::take(db, run_state, cfg))
}

fn task_slot_wait_in(
    db: &Db,
    cfg: &Config,
    t: &crate::db::Task,
    view: &QueuedWaitView,
) -> Option<String> {
    if t.status != "queued" {
        return None;
    }
    if status::waiting_why(t).is_empty() {
        if let Some(why) = crate::compute::queued_wait_reason(
            cfg,
            t,
            view.host_wait.as_deref(),
            &view.holders,
            view.external_heavy,
            &view.caps,
            view.last_start,
        ) {
            return Some(why);
        }
    }
    crate::scheduler::slot_wait_reason(cfg, db, &view.inflight, t, &crate::clock::Clock::system())
}

pub fn task_verbose_text(shared: &Shared, key: &str) -> Result<String> {
    let mut buf = String::new();
    let Some(t) = shared.db.get_task(key)? else {
        bail!("{}", unknown_task_line(&shared.db, key)?);
    };
    let cfg = shared.config.snapshot();
    let tz = &cfg.display_timezone;
    buf.push_str(&format!(
        "key\t{}\nrepo\t{}\nstatus\t{}\nprovider\t{}\nsession\t{}\nworktree\t{}\nshadow\t{}\ncreated\t{}\nupdated\t{}\ntimezone\t{}\n",
        t.key,
        cfg.task_repo_name(&t),
        status::display_status(&t.status),
        t.provider.as_deref().unwrap_or("-"),
        t.session_id.as_deref().unwrap_or("-"),
        t.worktree.as_deref().unwrap_or("-"),
        t.shadow,
        tz.format_str(&t.created),
        tz.format_str(&t.updated),
        tz.label
    ));
    if let Some(at) = t.finished_time() {
        buf.push_str(&format!("finished\t{}\n", tz.format_str(at)));
    }
    if !t.model_override.is_empty() {
        buf.push_str(&format!("model\t{}\n", t.model_override));
    }
    if let Some(wait) = task_slot_wait(&shared.db, &shared.run, &cfg, &t) {
        buf.push_str(&format!("wait\t{wait}\n"));
    }
    if !t.route_reason.is_empty() {
        buf.push_str(&format!("route\t{}\n", t.route_reason));
    }
    if let Some(h) = t.handoff.as_deref().filter(|s| !s.is_empty()) {
        buf.push_str("\n--- pending handoff ---\n");
        buf.push_str(h);
        if !h.ends_with('\n') {
            buf.push('\n');
        }
    }
    if let Some(wt) = t.worktree.as_deref() {
        let max = shared.config.read().checklist.max_bytes;
        if let Some(c) = crate::checklist::load(std::path::Path::new(wt), max) {
            buf.push_str("\n--- checklist ---\n");
            buf.push_str(&c);
            if !c.ends_with('\n') {
                buf.push('\n');
            }
        }
    }
    for r in shared.db.list_runs(Some(key))? {
        buf.push_str(&format!(
            "run\t{}\t{}\t{}\t{}\t{}\t{}\n",
            r.id,
            r.provider,
            r.outcome.as_deref().unwrap_or("-"),
            r.session_id.as_deref().unwrap_or("-"),
            tz.format_str(&r.started),
            tz.format_opt(r.ended.as_deref())
        ));
        if let Some(cc) = r.cache_class.as_deref().filter(|s| !s.is_empty()) {
            let reason = r.cache_reason.as_deref().unwrap_or("");
            buf.push_str(&format!("run_cache\t{}\t{cc}\t{reason}\n", r.id));
        }
        if !t.model_override.is_empty() {
            let model = r.model.as_deref().filter(|m| !m.is_empty()).unwrap_or("-");
            buf.push_str(&format!("run_model\t{}\t{model}\n", r.id));
            for e in shared.db.events_for_run(r.id).unwrap_or_default() {
                if e.kind == crate::scheduler::MODEL_PIN_EVENT {
                    let detail: Value = serde_json::from_str(&e.raw).unwrap_or_default();
                    let reason = detail["reason"].as_str().unwrap_or_default();
                    buf.push_str(&format!("run_failure\t{}\t{reason}\n", r.id));
                }
            }
        }
        if let Some(h) = r.handoff.as_deref().filter(|s| !s.is_empty()) {
            buf.push_str(&format!("--- handoff (run {}) ---\n", r.id));
            buf.push_str(h);
            if !h.ends_with('\n') {
                buf.push('\n');
            }
        }
        if let Ok(v) = shared.db.verify_summary_for_run(r.id) {
            if !v.is_empty() {
                buf.push_str(&format!("--- verify (run {}) ---\n", r.id));
                buf.push_str(&v);
                if !v.ends_with('\n') {
                    buf.push('\n');
                }
            }
        }
        if let Ok(Some(c)) = shared.db.run_checklist(r.id) {
            if !c.trim().is_empty() {
                buf.push_str(&format!("--- checklist (run {}) ---\n", r.id));
                buf.push_str(&c);
                if !c.ends_with('\n') {
                    buf.push('\n');
                }
            }
        }
    }
    Ok(buf)
}

pub fn task_detail_text(shared: &Shared, key: &str, verbose: bool) -> Result<String> {
    if verbose {
        return task_verbose_text(shared, key);
    }
    let Some(t) = shared.db.get_task(key)? else {
        bail!("{}", unknown_task_line(&shared.db, key)?);
    };
    let cfg = shared.config.snapshot();
    let tz = &cfg.display_timezone;
    let mut out = format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        t.key,
        status::display_status(&t.status),
        t.provider.as_deref().unwrap_or("-"),
        t.session_id.as_deref().unwrap_or("-"),
        t.worktree.as_deref().unwrap_or("-"),
        if t.shadow { "shadow" } else { "-" },
        tz.format_str(&t.updated)
    );
    if let Some(wait) = task_slot_wait(&shared.db, &shared.run, &cfg, &t) {
        out.push_str(&format!("wait\t{wait}\n"));
    }
    if !t.route_reason.is_empty() {
        out.push_str(&format!("route\t{}\n", t.route_reason));
    }
    if let Some(last) = shared.db.list_runs(Some(key))?.into_iter().last() {
        if let Some(cc) = last.cache_class.as_deref().filter(|s| !s.is_empty()) {
            let reason = last.cache_reason.as_deref().unwrap_or("");
            out.push_str(&format!("cache\t{cc}\t{reason}\n"));
        }
    }
    Ok(out)
}

fn unknown_task_line(db: &crate::db::Db, key: &str) -> Result<String> {
    let known: Vec<String> = db.list_tasks()?.into_iter().map(|t| t.key).collect();
    Ok(suggest_task_key(key, &known))
}

/// `unknown task <key>`, plus up to three close keys when any exist.
pub fn suggest_task_key(key: &str, known: &[String]) -> String {
    let mut best: Vec<(usize, &str)> = known
        .iter()
        .filter(|k| k.as_str() != key)
        .filter_map(|k| {
            let d = edit_distance(key, k);
            (d <= 2 || k.contains(key) || key.contains(k)).then_some((d, k.as_str()))
        })
        .collect();
    best.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
    best.dedup_by(|a, b| a.1 == b.1);
    best.truncate(3);
    if best.is_empty() {
        format!("unknown task {key}")
    } else {
        let names: Vec<&str> = best.iter().map(|(_, n)| *n).collect();
        format!("unknown task {key}; close matches: {}", names.join(", "))
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().take(64).collect();
    let b: Vec<char> = b.chars().take(64).collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn print_task_detail(shared: &Shared, key: &str, verbose: bool) -> Result<()> {
    print!("{}", task_detail_text(shared, key, verbose)?);
    Ok(())
}

/// `atr status` usage column. Same line as the dashboard (plan cache merged
/// with stored windows, no billing). Spark is `-`. No meter stays
/// `usage: not reported`.
fn cli_status_usage(
    p: &crate::config::Provider,
    db: &Db,
    tz: &crate::tz::DisplayTz,
    now: jiff::Timestamp,
) -> String {
    if crate::dashboard::spark_usage_hidden(&p.name, &p.preset, &p.model) {
        return "-".into();
    }
    let view = crate::reported::provider_usage_view(db, &p.name);
    let line = crate::dashboard::dashboard_usage_line(&p.name, &view, tz, now);
    if line == "-" {
        "usage: not reported".into()
    } else {
        line
    }
}

pub fn format_status_table(shared: &Shared, repo: Option<&str>) -> String {
    format_status_table_opts(
        shared,
        &StatusCli {
            repo: repo.map(str::to_string),
            ..StatusCli::default()
        },
    )
}

pub fn format_status_table_opts(shared: &Shared, cli: &StatusCli) -> String {
    let v = snapshot_for_cli(shared, cli);
    format_status_table_from(&shared.config, &shared.intake, cli, &v)
}

fn format_status_table_from(
    config: &ConfigHandle,
    intake: &IntakeState,
    cli: &StatusCli,
    v: &Value,
) -> String {
    let cfg = config.snapshot();
    let tz = cfg.display_timezone.label.clone();
    let listen = v.get("listen").and_then(|x| x.as_str()).unwrap_or("-");
    let paused = intake.paused.load(Ordering::Relaxed);
    // `intake=` is the pause switch only; `github=` is the label poller, so
    // GitHub intake that is off is not hidden behind `intake=on` (#245).
    let gh_state = v
        .pointer("/github_intake/state")
        .and_then(|x| x.as_str())
        .unwrap_or("?");
    let mut out = format!(
        "status ({tz})  listen={listen}  intake={}  github={gh_state}\n",
        if paused { "paused" } else { "on" }
    );
    if gh_state == "off" {
        let why = v
            .pointer("/github_intake/reason")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        out.push_str(&format!("github intake: off  ({why})\n"));
    }
    if let Some(th) = v.get("telegram_health") {
        let level = th
            .get("level")
            .and_then(|x| x.as_str())
            .unwrap_or("unknown");
        if level != "off" {
            let msg = th.get("message").and_then(|x| x.as_str()).unwrap_or("");
            let tag = match level {
                "fail" => "FAIL",
                "warn" => "warn",
                "ok" => "ok",
                _ => "?",
            };
            out.push_str(&format!("telegram: {tag}  {msg}\n"));
        }
    }
    if let Some(ga) = v.get("github_auth") {
        let level = ga
            .get("level")
            .and_then(|x| x.as_str())
            .unwrap_or("unknown");
        // `off` = GitHub not configured: omit the line (same as telegram).
        if level != "off" {
            let tag = |level: &str| match level {
                "fail" => "FAIL",
                "warn" => "warn",
                "ok" => "ok",
                _ => "?",
            };
            let toks = ga
                .get("tokens")
                .and_then(|t| t.as_array())
                .cloned()
                .unwrap_or_default();
            if toks.is_empty() {
                let msg = ga.get("message").and_then(|x| x.as_str()).unwrap_or("");
                out.push_str(&format!("github auth: {}  {msg}\n", tag(level)));
            }
            for t in toks {
                let level = t.get("level").and_then(|x| x.as_str()).unwrap_or("unknown");
                let msg = t.get("message").and_then(|x| x.as_str()).unwrap_or("");
                out.push_str(&format!("github auth: {}  {msg}\n", tag(level)));
            }
        }
    }
    let providers = v
        .get("providers")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rows: Vec<[String; 8]> = Vec::new();
    for p in &providers {
        let skip = {
            let mut s = Vec::new();
            if p.get("cooling").and_then(|x| x.as_bool()).unwrap_or(false) {
                s.push("cool");
            }
            if p.get("degraded").and_then(|x| x.as_bool()).unwrap_or(false) {
                s.push("degraded");
            }
            if p.get("skip_new").and_then(|x| x.as_bool()).unwrap_or(false) {
                s.push("skip");
            }
            if s.is_empty() {
                "-".into()
            } else {
                s.join(",")
            }
        };
        let inflight = format!(
            "{}/{}",
            p.get("inflight").and_then(|x| x.as_u64()).unwrap_or(0),
            p.get("max_parallel").and_then(|x| x.as_u64()).unwrap_or(0)
        );
        rows.push([
            p.get("order")
                .and_then(|x| x.as_u64())
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".into()),
            {
                let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("-");
                let model = p.get("model").and_then(|x| x.as_str()).unwrap_or("");
                if model.is_empty() || model == "-" {
                    name.to_string()
                } else {
                    format!("{name} [{model}]")
                }
            },
            p.get("kind")
                .and_then(|x| x.as_str())
                .unwrap_or("-")
                .to_string(),
            if p.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false) {
                "yes".into()
            } else {
                "no".into()
            },
            inflight,
            skip,
            p.get("quota_reset")
                .and_then(|x| x.as_str())
                .unwrap_or("-")
                .to_string(),
            p.get("usage")
                .and_then(|x| x.as_str())
                .unwrap_or("-")
                .to_string(),
        ]);
    }
    let headers = [
        "#", "name", "kind", "enabled", "inflight", "skip", "reset", "usage",
    ];
    let widths: Vec<usize> = (0..headers.len())
        .map(|i| {
            rows.iter()
                .map(|r| r[i].chars().count())
                .chain(std::iter::once(headers[i].chars().count()))
                .max()
                .unwrap_or(1)
        })
        .collect();
    let mut header_line = String::new();
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            header_line.push_str("  ");
        }
        header_line.push_str(&format!("{:<w$}", h, w = widths[i]));
    }
    out.push_str(&header_line);
    out.push('\n');
    if rows.is_empty() {
        out.push_str("(no providers)\n");
    } else {
        for r in &rows {
            for (i, cell) in r.iter().enumerate() {
                if i > 0 {
                    out.push_str("  ");
                }
                out.push_str(&format!("{:<w$}", cell, w = widths[i]));
            }
            out.push('\n');
        }
    }
    if let Some(lines) = v.get("class_lists").and_then(|c| c.as_array()) {
        for c in lines {
            if let Some(line) = c.get("line").and_then(|s| s.as_str()) {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    let running = v
        .get("running")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(none)".into());
    if let Some(repos) = v.get("repos").and_then(|x| x.as_array()) {
        if !repos.is_empty() {
            out.push_str("repos:\n");
            for r in repos {
                let name = r.get("name").and_then(|x| x.as_str()).unwrap_or("-");
                let en = if r.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false) {
                    "yes"
                } else {
                    "no"
                };
                let gh = r.get("github").and_then(|x| x.as_str()).unwrap_or("-");
                let label = r.get("label").and_then(|x| x.as_str()).unwrap_or("-");
                out.push_str(&format!("  {name}  en={en}  {gh}  {label}\n"));
            }
        }
    }
    if let Some(line) = v
        .get("telegram_assistant")
        .and_then(crate::dashboard::telegram_assistant_line)
    {
        out.push_str(&line);
        out.push('\n');
    }
    // telegram agent: one line only while the agent is on.
    if let Some(line) = crate::tgagent::status_line(&cfg) {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(&format!("running: {running}\n"));
    if let Some(held) = v.get("held_slots") {
        for line in crate::poolslots::held_status_lines(held) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if let Some(line) = v
        .get("host")
        .and_then(|h| h.get("line"))
        .and_then(|x| x.as_str())
    {
        out.push_str(line);
        out.push('\n');
    }
    for line in crate::hub_report::status_lines(v) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(line) = crate::follow_hub::status_line(v) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(line) = crate::simidle::status_line(v, &cfg.display_timezone) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(line) = crate::emuidle::status_line(v, &cfg.display_timezone) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(rm) = v.get(crate::served::RUN_KEY) {
        let tz = &cfg.display_timezone;
        for line in crate::scheduler::metrics::status_lines(rm, &|t| tz.format(t)) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if let Some(hp) = v.get("hub_placement") {
        for line in crate::served::hub_lines(hp) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if let Some(line) = v.get("hub_versions").and_then(crate::versions::status_line) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(line) = v
        .get("shared_config")
        .and_then(crate::shared_config::status_line)
    {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(line) = crate::selfheal::status_line(&cfg.selfheal) {
        out.push_str(&format!("selfheal: {line}\n"));
    }
    if let Some(sh) = v.get("shadow") {
        if sh.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false) {
            out.push_str(&format!(
                "shadow inflight={}/{}\n",
                sh.get("inflight").and_then(|x| x.as_u64()).unwrap_or(0),
                sh.get("max_parallel").and_then(|x| x.as_u64()).unwrap_or(0)
            ));
        }
    }
    let groups = v.get("groups").cloned().unwrap_or_else(|| json!({}));
    out.push_str(&status::format_cli_task_sections(
        &groups,
        cli.filter(),
        cli.caps(),
    ));
    if let Some(c) = v.get("cache") {
        out.push_str(&crate::usage::format_status_cache_line(c));
    }
    out
}

fn snapshot_for_cli(shared: &Shared, cli: &StatusCli) -> Value {
    let mut v = shared.status_json_opts(&cli.query());
    if let Some(groups) = v.get("groups").cloned() {
        v["groups"] = status::apply_group_filter(&groups, cli.filter());
    }
    v
}

fn unknown_repo_message(config: &ConfigHandle, repo: &str) -> String {
    let names: Vec<String> = config
        .read()
        .effective_repos()
        .into_iter()
        .map(|r| r.name)
        .collect();
    format!("unknown repo {repo:?}; configured: {}", names.join(", "))
}

fn check_exit(cli: &StatusCli, v: &Value) -> ExitCode {
    if !cli.check {
        return ExitCode::SUCCESS;
    }
    let n = if cli.filter().shows(status::Bucket::Failing) {
        status::failing_count(v.get("groups").unwrap_or(&Value::Null))
    } else {
        0
    };
    if n > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

/// The snapshot `atr status` prints: this process's own, plus what only the
/// serving process knows. On a hub that is the placement view (which worker
/// is free or blocked, why an issue waits): it lives in the memory of `atr
/// serve`, and this command's copy of it is always empty (#252).
fn snapshot_for_command(shared: &Shared, cli: &StatusCli) -> Value {
    let mut v = snapshot_for_cli(shared, cli);
    let (hub, listen) = {
        let cfg = shared.config.read();
        (cfg.hub.enabled, cfg.listen.clone())
    };
    // Hub or not, the run counters are only in the serving process (#557).
    let served = crate::served::fetch(&listen, crate::served::TIMEOUT);
    crate::served::overlay_runs(&mut v, &served, &listen);
    if hub {
        crate::served::overlay(&mut v, served, &listen);
    }
    v
}

/// Clear the screen and print `body` as one write, so a slow snapshot
/// never leaves a blank terminal between the two.
fn watch_redraw(body: &str) -> String {
    format!("\x1b[H\x1b[2J{body}")
}

fn print_status_once(shared: &Shared, cli: &StatusCli) -> Value {
    let v = snapshot_for_command(shared, cli);
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
    } else {
        print!(
            "{}",
            format_status_table_from(&shared.config, &shared.intake, cli, &v)
        );
        let _ = io::stdout().flush();
    }
    v
}

fn sleep_or_stdin_eof(dur: Duration, eof: &std::sync::mpsc::Receiver<()>, tty: bool) -> bool {
    let wait = if dur.is_zero() {
        Duration::from_secs(1)
    } else {
        dur
    };
    if tty {
        std::thread::sleep(wait);
        false
    } else {
        match eof.recv_timeout(wait) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => true,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => false,
        }
    }
}

/// Print `atr status`. Exit 2 for unknown `--repo`; `--check` is 1 when a
/// shown failing section is non-empty.
pub fn run_status(shared: &Shared, cli: &StatusCli) -> ExitCode {
    if let Some(repo) = cli.repo.as_deref() {
        if shared.config.read().resolve_repo_filter(repo).is_none() {
            eprintln!("{}", unknown_repo_message(&shared.config, repo));
            return ExitCode::from(2);
        }
    }
    if let Some(secs) = cli.watch {
        if cli.json {
            eprintln!("--watch cannot be combined with --json");
            return ExitCode::from(2);
        }
        let tty = io::stdin().is_terminal();
        let (tx, rx) = std::sync::mpsc::channel();
        if !tty {
            std::thread::spawn(move || {
                let mut buf = [0u8; 8];
                loop {
                    match io::stdin().read(&mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(());
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            });
        }
        let interval = Duration::from_secs(secs);
        let redraw = io::stdout().is_terminal();
        loop {
            // Build the frame before clearing. A hub fetch can take seconds,
            // and wiping first would leave the terminal blank until it returns.
            let last = if redraw {
                let v = snapshot_for_command(shared, cli);
                let body = format_status_table_from(&shared.config, &shared.intake, cli, &v);
                print!("{}", watch_redraw(&body));
                let _ = io::stdout().flush();
                v
            } else {
                print_status_once(shared, cli)
            };
            if sleep_or_stdin_eof(interval, &rx, tty) {
                return check_exit(cli, &last);
            }
        }
    }
    let v = print_status_once(shared, cli);
    check_exit(cli, &v)
}

pub fn print_usage(
    config: &ConfigHandle,
    db: &Db,
    period: &crate::usage::Period,
    by: crate::usage::GroupBy,
    repo: Option<&str>,
) -> Result<()> {
    let cfg = config.snapshot();
    let tz = &cfg.display_timezone;
    let report = crate::usage::report_filtered(config, db, period, repo)?;
    print!("{}", crate::usage::format_table(&report, by));
    let clock = crate::clock::Clock::system();
    let mut header = false;
    for p in &cfg.providers {
        let windows = crate::quota::snapshots(db, p, &clock)?;
        if windows.is_empty() {
            continue;
        }
        if !header {
            println!();
            println!(
                "{:<10} {:<8} {:<8} {:>10} {:>10} {:>10} {:>6} reset ({})",
                "provider", "window", "unit", "used", "budget", "remain", "pct", tz.label
            );
            header = true;
        }
        for w in windows {
            let reset = w
                .reset
                .map(|t| tz.format(t))
                .or_else(|| {
                    db.quota_reset_at(&p.name)
                        .ok()
                        .flatten()
                        .map(|s| tz.format_str(&s))
                })
                .unwrap_or_else(|| "-".into());
            println!(
                "{:<10} {:<8} {:<8} {:>10.2} {:>10.2} {:>10.2} {:>5.0}% {}",
                p.name,
                w.window_raw,
                w.unit.as_str(),
                w.used,
                w.budget,
                w.remaining,
                w.ratio * 100.0,
                reset
            );
        }
    }
    Ok(())
}

pub const EX_TEMPFAIL: i32 = 75;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn unknown_task_names_close_keys() {
        let known = vec!["demo-12".into(), "demo-2".into(), "other".into()];
        let msg = suggest_task_key("demo-1", &known);
        assert!(msg.contains("unknown task demo-1"), "{msg}");
        assert!(msg.contains("demo-12"), "{msg}");
        assert!(!msg.contains("other"), "{msg}");
        assert_eq!(
            suggest_task_key("missing", &["zzzz".into()]),
            "unknown task missing"
        );
    }

    /// #292: a stopping `atr serve` exits by itself when something holds it
    /// past the deadline. Here the "exit" is a flag.
    #[test]
    fn exit_after_runs_the_exit_once_the_deadline_passed() {
        // launchd applies 60 seconds at the most: the deadline is inside it.
        assert!(STOP_DEADLINE <= Duration::from_secs(45));
        let hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = hit.clone();
        let began = std::time::Instant::now();
        exit_after(Duration::from_millis(150), move || {
            flag.store(true, Ordering::SeqCst)
        });
        assert!(!hit.load(Ordering::SeqCst), "exit ran at once");
        while !hit.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(60), "exit never ran");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(began.elapsed() >= Duration::from_millis(150));
    }

    // #246: `updated` is the last write to the row; the done list, `/status`
    // and the task detail show `finished_at`.
    #[test]
    fn status_shows_when_a_task_finished_not_when_its_row_was_last_written() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        let db = &shared.db;
        for (key, finished) in [
            ("fin-early", "2026-12-03T09:00:00.000Z"),
            ("fin-late", "2026-12-03T10:00:00.000Z"),
        ] {
            db.upsert_task(key, "/repo", None).unwrap();
            assert!(db.claim_task(key).unwrap());
            db.set_status(key, "waiting").unwrap();
            db.set_finished_at(key, finished).unwrap();
        }
        // The earlier one was written last (a title, a label, a cursor).
        db.set_task_title("fin-late", "late").unwrap();
        db.set_task_title("fin-early", "early").unwrap();
        db.upsert_task("queued-1", "/repo", None).unwrap();

        let v = shared.status_json();
        let task = |key: &str| {
            v["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["key"] == key)
                .unwrap()
                .clone()
        };
        assert_eq!(task("fin-early")["finished_at"], "2026-12-03T09:00:00.000Z");
        assert_ne!(
            task("fin-early")["updated"],
            task("fin-early")["finished_at"]
        );
        assert!(task("queued-1")["finished_at"].is_null(), "{v}");
        let done = v["groups"]["done"].as_array().unwrap();
        let order: Vec<&str> = done.iter().map(|t| t["key"].as_str().unwrap()).collect();
        assert_eq!(order, ["fin-late", "fin-early"], "newest finish first");
        assert_eq!(done[0]["finished_at"], "2026-12-03 10:00 UTC");
        assert!(v["groups"]["waiting"][0]["finished_at"].is_null(), "{v}");

        let text = format_status_table(&shared, None);
        let row = |key: &str| {
            text.lines()
                .find(|l| l.split_whitespace().next() == Some(key))
                .unwrap_or_else(|| panic!("no {key} in\n{text}"))
                .to_string()
        };
        assert!(row("fin-late").ends_with("2026-12-03 10:00 UTC"), "{text}");
        assert!(row("fin-early").ends_with("2026-12-03 09:00 UTC"), "{text}");

        let detail = task_verbose_text(&shared, "fin-late").unwrap();
        assert!(
            detail.contains("finished\t2026-12-03 10:00 UTC\n"),
            "{detail}"
        );
        let queued = task_verbose_text(&shared, "queued-1").unwrap();
        assert!(!queued.contains("finished\t"), "{queued}");
        std::mem::forget(dir);
    }

    #[test]
    fn tasks_list_includes_timezone_updated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        shared.db.upsert_task("acme-1", "/repo", None).unwrap();
        let mut buf = Vec::new();
        {
            use std::io::Write;
            let tz = &shared.config.read().display_timezone;
            let t = shared.db.get_task("acme-1").unwrap().unwrap();
            writeln!(
                &mut buf,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                t.key,
                t.status,
                t.provider.as_deref().unwrap_or("-"),
                t.session_id.as_deref().unwrap_or("-"),
                t.worktree.as_deref().unwrap_or("-"),
                if t.shadow { "shadow" } else { "-" },
                tz.format_str(&t.updated)
            )
            .unwrap();
        }
        let line = String::from_utf8(buf).unwrap();
        assert!(line.contains("acme-1"));
        assert!(line.contains("UTC"), "{line}");
        let status = shared.status_json();
        assert_eq!(status["timezone"], "UTC");
        assert_eq!(status["version"], crate::VERSION);
        // github intake off: placeholder default repo hidden
        assert!(status["repos"]
            .as_array()
            .is_some_and(|a| a.iter().all(|r| r["shorthand"] != true)));
        assert_eq!(status["tasks"][0]["repo"], "repo");
        assert_eq!(status["tasks"][0]["check_only"], false);
        std::mem::forget(dir);
    }

    #[test]
    fn follow_up_without_repo_keeps_existing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let shadow = dir.path().join("shadow-src");
        std::fs::create_dir_all(&shadow).unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}/atr-scratch"
system_prompt_file = "{root}/p.md"
[shadow]
repo_path = "{shadow}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            shadow = shadow.display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        shared
            .submit(
                "acme-shadow-1",
                "first",
                "test",
                Some(&shadow.display().to_string()),
                Some(1),
                true,
                false,
            )
            .unwrap();
        let first = shared.db.get_task("acme-shadow-1").unwrap().unwrap();
        assert_eq!(first.repo.as_deref(), Some(shadow.to_str().unwrap()));
        shared
            .submit(
                "acme-shadow-1",
                "follow-up",
                "shadow-comment",
                None,
                Some(1),
                true,
                false,
            )
            .unwrap();
        let again = shared.db.get_task("acme-shadow-1").unwrap().unwrap();
        assert_eq!(
            again.repo.as_deref(),
            Some(shadow.to_str().unwrap()),
            "follow-up must not replace the shadow repo with repo_path"
        );
        std::mem::forget(dir);
    }

    fn test_shared(dir: &tempfile::TempDir) -> Arc<Shared> {
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        Shared::from_config(dir.path().join("c.toml"), parsed).unwrap()
    }

    /// #508 review: `atr tasks` reads a queued task's wait through the same
    /// `queued_wait_reason` as `atr status`, so it names the adaptive settle
    /// gap and the heavy-run cap (device lanes count), not just the total.
    #[test]
    fn task_wait_names_the_settle_gap_and_the_heavy_cap() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        let mut cfg = shared.config.snapshot();
        cfg.host.max_total = 1;
        cfg.host.adaptive = true;
        cfg.host.max_total_adaptive = 4;
        let t = shared
            .db
            .upsert_task_spec("code-2", "/repo", None, Some("git"), Some("pr"), None, None)
            .unwrap();
        assert_eq!(t.status, "queued");
        let mut caps = cfg.host.clone();
        caps.max_total = 4;
        let mut view = QueuedWaitView {
            inflight: HashMap::new(),
            host_wait: None,
            holders: crate::slots::SlotHolders {
                coding: vec!["code-1".into()],
                ..Default::default()
            },
            external_heavy: 0,
            caps,
            last_start: Some(std::time::Instant::now()),
        };
        let why = task_slot_wait_in(&shared.db, &cfg, &t, &view).unwrap();
        assert!(
            why.starts_with("waiting: adaptive start above max_total 1: settle"),
            "{why}"
        );
        // Past the settle gap, a device lane fills the heavy cap.
        view.last_start = None;
        assert_eq!(task_slot_wait_in(&shared.db, &cfg, &t, &view), None);
        cfg.host.max_heavy = 1;
        view.holders = crate::slots::SlotHolders {
            testing: vec!["app-7-ios".into()],
            device: vec!["app-7-ios".into()],
            ..Default::default()
        };
        let why = task_slot_wait_in(&shared.db, &cfg, &t, &view).unwrap();
        assert!(why.contains("heavy runs full (1/1"), "{why}");
        // The host gate comes first, as in `atr status`.
        view.host_wait = Some("CPU load high".into());
        assert_eq!(
            task_slot_wait_in(&shared.db, &cfg, &t, &view).as_deref(),
            Some("waiting: CPU load high")
        );
    }

    #[test]
    fn watch_redraw_clears_and_prints_in_one_string() {
        let frame = watch_redraw("Needs you: 1 failing, 0 waiting\n");
        assert!(frame.starts_with("\x1b[H\x1b[2JNeeds you:"), "{frame}");
    }

    #[test]
    fn status_table_is_human_not_json() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        crate::plan_usage::cache_clear();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("acme-1", "/repo", None).unwrap();
        let text = format_status_table(&shared, None);
        assert!(text.starts_with("status"), "{text}");
        assert!(text.contains("intake=on"), "{text}");
        // No `[github]` table: GitHub intake is off, and the header says so.
        assert!(text.contains("intake=on  github=off"), "{text}");
        assert!(text.contains("claude"), "{text}");
        assert!(text.contains("acme-1"), "{text}");
        assert!(text.contains("cache headline="), "{text}");
        assert!(!text.trim_start().starts_with('{'), "{text}");
        assert!(text.contains("waiting (1)"), "{text}");
        let usage_cell = text
            .lines()
            .find(|l| l.contains("claude") && l.contains("usage: not reported"))
            .unwrap_or("");
        assert!(usage_cell.contains("usage: not reported"), "{text}");
        assert!(
            !text.contains("github auth:"),
            "GitHub not configured must not appear in status text:\n{text}"
        );
        std::mem::forget(dir);
    }

    /// The `running:` names of the status text, as a list.
    fn running_line(text: &str) -> Vec<String> {
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix("running: "))
            .unwrap_or_else(|| panic!("no running: line in\n{text}"));
        if line == "(none)" {
            return Vec::new();
        }
        line.split(", ").map(str::to_string).collect()
    }

    /// The keys under the `running (n)` section of the status text.
    fn running_rows(text: &str) -> Vec<String> {
        text.lines()
            .skip_while(|l| !l.starts_with("running ("))
            .skip(1)
            .take_while(|l| l.starts_with("  "))
            .filter_map(|l| l.split_whitespace().next().map(str::to_string))
            .collect()
    }

    // #247: `atr status` is its own process, so nothing is in flight in its
    // memory. The `running:` line read only that map and said `(none)` while
    // the running section and the provider count, read from the state db,
    // showed the task.
    #[test]
    fn status_running_line_and_running_section_are_one_list() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        // A run another process (the service) started: an open run with a
        // live owner in the state db, nothing in this process's memory.
        shared.db.upsert_task("reh-beta-22", "/repo", None).unwrap();
        assert!(shared.db.claim_task("reh-beta-22").unwrap());
        shared
            .db
            .start_run("reh-beta-22", "claude", "claude-sonnet-5-5")
            .unwrap();
        // Claimed, its run row not written yet.
        shared.db.upsert_task("reh-beta-23", "/repo", None).unwrap();
        assert!(shared.db.claim_task("reh-beta-23").unwrap());
        shared.db.upsert_task("reh-beta-24", "/repo", None).unwrap();
        assert!(crate::util::lock_or_recover(&shared.run.inflight).is_empty());

        let v = shared.status_json();
        assert_eq!(v["running"], json!(["reh-beta-22", "reh-beta-23"]), "{v}");
        let mut listed: Vec<&str> = v["groups"]["running"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect();
        listed.sort_unstable();
        assert_eq!(listed, ["reh-beta-22", "reh-beta-23"]);
        assert_eq!(v["providers"][0]["inflight"], 1, "{v}");

        let text = format_status_table(&shared, None);
        assert!(!text.contains("running: (none)"), "{text}");
        assert_eq!(running_line(&text), ["reh-beta-22", "reh-beta-23"]);
        assert!(text.contains("running (2)"), "{text}");
        let mut rows = running_rows(&text);
        rows.sort_unstable();
        assert_eq!(rows, running_line(&text), "{text}");

        // Finished: gone from both at once.
        shared.db.set_status("reh-beta-23", "waiting").unwrap();
        let text = format_status_table(&shared, None);
        assert_eq!(running_line(&text), ["reh-beta-22"], "{text}");
        assert_eq!(running_rows(&text), ["reh-beta-22"], "{text}");
        std::mem::forget(dir);
    }

    #[test]
    fn status_running_line_follows_the_filters_of_the_list() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        for name in ["app", "web"] {
            std::fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{root}/s.db"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app"
path = "{root}/app"
github = "acme/app"
[[repo]]
name = "web"
path = "{root}/web"
github = "acme/web"
"#,
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        for (key, repo) in [("app-1", "app"), ("web-1", "web")] {
            let path = dir.path().join(repo).display().to_string();
            shared.db.upsert_task(key, &path, None).unwrap();
            assert!(shared.db.claim_task(key).unwrap());
            shared.db.start_run(key, "claude", "m").unwrap();
        }
        // Running for longer than the `--since` window.
        shared
            .db
            .set_timestamps("app-1", "2020-01-01T00:00:00Z", "2020-01-01T00:00:00Z")
            .unwrap();

        let all = format_status_table(&shared, None);
        assert_eq!(running_line(&all), ["app-1", "web-1"], "{all}");

        let web = format_status_table(&shared, Some("web"));
        assert_eq!(running_line(&web), ["web-1"], "{web}");
        assert_eq!(running_rows(&web), ["web-1"], "{web}");

        let recent = format_status_table_opts(
            &shared,
            &StatusCli {
                since: Some(Duration::from_secs(3600)),
                ..StatusCli::default()
            },
        );
        assert_eq!(running_line(&recent), ["app-1", "web-1"], "{recent}");
        let mut rows = running_rows(&recent);
        rows.sort_unstable();
        assert_eq!(rows, ["app-1", "web-1"], "{recent}");

        // `--failed` hides the running section, not what is running.
        let failed = format_status_table_opts(
            &shared,
            &StatusCli {
                failed: true,
                ..StatusCli::default()
            },
        );
        assert_eq!(running_line(&failed), ["app-1", "web-1"], "{failed}");
        assert!(!failed.contains("running ("), "{failed}");
        std::mem::forget(dir);
    }

    #[test]
    fn status_counts_a_running_shadow_task_without_the_in_memory_map() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("shadow-1", "/repo", None).unwrap();
        shared.db.mark_shadow("shadow-1").unwrap();
        assert!(shared.db.claim_task("shadow-1").unwrap());
        shared.db.start_run("shadow-1", "claude", "m").unwrap();
        shared.db.upsert_task("plain-1", "/repo", None).unwrap();
        assert!(shared.db.claim_task("plain-1").unwrap());
        let v = shared.status_json();
        assert_eq!(v["running"], json!(["plain-1", "shadow-1"]), "{v}");
        assert_eq!(v["shadow"]["inflight"], 1, "{v}");
        std::mem::forget(dir);
    }

    #[test]
    fn status_usage_column_matches_dashboard_line() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "grok"
kind = "grok"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "cursor"
kind = "cursor"
[[provider]]
name = "codex"
kind = "codex"
[[provider]]
name = "spark"
kind = "opencode"
preset = "spark"
model = "spark/deepseek-v4-flash-0731"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        shared
            .db
            .upsert_provider_usage(
                "grok",
                "weekly",
                Some(0.12),
                Some(140.32),
                Some(12.0),
                Some("2026-11-27T04:36:36Z"),
                None,
                "2026-11-26T09:00:00Z",
            )
            .unwrap();
        crate::plan_usage::cache_clear();
        crate::plan_usage::cache_put(vec![
            plan_ok("claude", "five_hour", 1.0, "2026-11-26T13:40:00Z"),
            plan_ok("claude", "seven_day", 4.0, "2026-11-28T00:00:00Z"),
            plan_ok("cursor", "cursor_models", 67.3, "2026-12-16T00:00:00Z"),
            plan_ok("cursor", "on_demand_usd", 101.1, "2026-12-16T00:00:00Z"),
            plan_ok("cursor", "other_models", 100.0, "2026-12-16T00:00:00Z"),
            crate::plan_usage::PlanRow {
                provider: "codex".into(),
                metric: "plan".into(),
                used: None,
                limit: None,
                pct: None,
                resets_at: None,
                source: "codex".into(),
                read_at: "t".into(),
                error: None,
                status: "unknown".into(),
                reason: Some(crate::plan_usage::CODEX_API_KEY_REASON.into()),
            },
        ]);
        let text = format_status_table(&shared, None);
        let row = |name: &str| {
            text.lines()
                .find(|l| l.split_whitespace().nth(1) == Some(name))
                .unwrap_or("")
                .to_string()
        };
        let grok = row("grok");
        assert!(
            grok.contains("weekly 12% · resets Nov 27"),
            "{grok}\n{text}"
        );
        assert!(!grok.to_ascii_lowercase().contains("credit"), "{grok}");
        assert!(!grok.contains('$'), "{grok}");
        assert!(
            row("claude").contains("5h 1% · 7d 4% · resets Nov 28"),
            "{text}"
        );
        assert!(
            row("cursor").contains("models 67.3% · other 100% · on-demand 101.1% · resets Dec 16"),
            "{text}"
        );
        assert!(
            row("codex").contains("API key; usage not supported"),
            "{text}"
        );
        assert!(
            row("spark").contains(" -") || row("spark").ends_with('-'),
            "{text}"
        );
        let spark = row("spark");
        assert!(spark.trim_end().ends_with('-'), "{spark}");
        assert!(!spark.contains("usage"), "{spark}");
        crate::plan_usage::cache_clear();
        std::mem::forget(dir);
    }

    fn plan_ok(provider: &str, metric: &str, pct: f64, reset: &str) -> crate::plan_usage::PlanRow {
        crate::plan_usage::PlanRow {
            provider: provider.into(),
            metric: metric.into(),
            used: Some(pct),
            limit: Some(100.0),
            pct: Some(pct),
            resets_at: Some(reset.into()),
            source: "test".into(),
            read_at: "t".into(),
            error: None,
            status: "ok".into(),
            reason: None,
        }
    }

    /// `test_shared` with a `[github]` table (and anything else in `extra`).
    fn github_shared(dir: &tempfile::TempDir, extra: &str) -> Arc<Shared> {
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
        );
        let parsed = crate::config::parse_config_toml(&cfg).unwrap();
        Shared::from_config(dir.path().join("c.toml"), parsed).unwrap()
    }

    /// #245: the header never reads `intake=on` alone while GitHub intake is
    /// off, and `/status` carries the same state and reason.
    #[test]
    fn status_header_says_whether_github_intake_is_on_off_or_paused() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let header = |s: &Shared| {
            let text = format_status_table(s, None);
            text.lines().next().unwrap_or("").to_string()
        };

        // On.
        let dir = tempfile::tempdir().unwrap();
        let on = github_shared(
            &dir,
            "[github]\nenabled = true\nrepo = \"acme/app\"\nlabel = \"for:atr\"\n",
        );
        assert_eq!(
            header(&on),
            "status (UTC)  listen=127.0.0.1:0  intake=on  github=on"
        );
        let text = format_status_table(&on, None);
        assert!(!text.contains("github intake: off"), "{text}");
        let v = on.status_json();
        assert_eq!(v["github_intake"]["state"], "on", "{v}");
        assert_eq!(
            v["github_intake"]["reason"],
            "[github] enabled = true; watching 1 repo(s) every 1m"
        );

        // Paused: the poller is idle, and both keys say so.
        on.set_intake_paused(true);
        assert_eq!(
            header(&on),
            "status (UTC)  listen=127.0.0.1:0  intake=paused  github=paused"
        );
        assert_eq!(on.status_json()["github_intake"]["state"], "paused");
        on.set_intake_paused(false);
        assert_eq!(on.status_json()["github_intake"]["state"], "on");

        // Off by `[github] enabled = false`: header plus one line with the reason.
        let dir2 = tempfile::tempdir().unwrap();
        let off = github_shared(&dir2, "[github]\nenabled = false\nrepo = \"acme/app\"\n");
        assert_eq!(
            header(&off),
            "status (UTC)  listen=127.0.0.1:0  intake=on  github=off"
        );
        let text = format_status_table(&off, None);
        assert!(
            text.contains("github intake: off  ([github] enabled = false)\n"),
            "{text}"
        );
        assert!(!text.contains("github auth:"), "{text}");
        let v = off.status_json();
        assert_eq!(v["github_intake"]["state"], "off", "{v}");
        assert_eq!(v["github_intake"]["reason"], "[github] enabled = false");
        // Off wins over paused: `atr resume` would not start the poller.
        off.set_intake_paused(true);
        assert_eq!(
            header(&off),
            "status (UTC)  listen=127.0.0.1:0  intake=paused  github=off"
        );

        // Off by an explicit `[[source]]`, which wins over `[github] enabled`.
        let dir3 = tempfile::tempdir().unwrap();
        let src = github_shared(
            &dir3,
            "[github]\nenabled = true\nrepo = \"acme/app\"\n[[source]]\nkind = \"github\"\nenabled = false\n",
        );
        let text = format_status_table(&src, None);
        assert!(
            text.contains("github intake: off  ([[source]] kind = \"github\" enabled = false)\n"),
            "{text}"
        );
        for d in [dir, dir2, dir3] {
            std::mem::forget(d);
        }
    }

    #[test]
    fn status_table_github_auth_when_configured_and_failing() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[github]
enabled = true
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
        );
        std::fs::write(
            dir.path().join("github-auth.json"),
            r#"{"state":"failing","failing_since":"x","last_error":"401"}"#,
        )
        .unwrap();
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        let text = format_status_table(&shared, None);
        assert!(text.contains("github auth: FAIL"), "{text}");
        std::mem::forget(dir);
    }

    fn seed_status_groups(db: &Db) {
        db.upsert_task("fail-1", "/repo", None).unwrap();
        db.set_status("fail-1", "failed").unwrap();
        db.set_task_result("fail-1", "boom\nmore", "", None)
            .unwrap();
        let run = db.start_run("fail-1", "claude", "").unwrap();
        db.finish_run(run, "error", Some(1)).unwrap();

        db.upsert_task("run-1", "/repo", None).unwrap();
        db.set_status("run-1", "running").unwrap();
        let rid = db.start_run("run-1", "claude", "sonnet").unwrap();
        db.insert_event(rid, "tool", r#"{"tool":"Read","text":"src/app.rs"}"#)
            .unwrap();

        db.upsert_task("hold-1", "/repo", None).unwrap();
        db.set_status("hold-1", "held").unwrap();
        db.set_hold("hold-1", "after x failed", false).unwrap();

        db.upsert_task("idle-1", "/repo", None).unwrap();
        db.set_status("idle-1", "waiting").unwrap();

        db.upsert_task("done-1", "/repo", None).unwrap();
        db.set_status("done-1", "done").unwrap();
    }

    #[test]
    fn status_groups_order_and_json_keeps_tasks() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        seed_status_groups(&shared.db);
        let text = format_status_table(&shared, None);
        let fail = text.find("failing (").expect(&text);
        let run = text.find("running (").expect(&text);
        let wait = text.find("waiting (").expect(&text);
        let done = text.find("done (").expect(&text);
        assert!(fail < run && run < wait && wait < done, "{text}");
        assert!(text.contains("fail-1"), "{text}");
        assert!(text.contains("run-1"), "{text}");
        assert!(text.contains("hold-1"), "{text}");
        assert!(text.contains("idle-1"), "{text}");
        let idle = text.find("idle-1").unwrap();
        assert!(idle > done, "stored waiting belongs in done:\n{text}");
        let idle_line = text[done..].lines().find(|l| l.contains("idle-1")).unwrap();
        assert!(idle_line.contains("idle"), "{idle_line}");
        assert!(!idle_line.contains("waiting"), "{idle_line}");
        assert!(!text.contains("tasks:"), "{text}");

        let json = shared.status_json();
        assert!(json.get("groups").is_some(), "{json}");
        let pressure = json["host"]["memory_pressure"].as_str().unwrap_or("");
        assert!(
            matches!(pressure, "normal" | "warn" | "critical" | "unknown"),
            "{pressure}"
        );
        assert!(
            json["host"]["memory_free_pct"].is_null()
                || json["host"]["memory_free_pct"]
                    .as_u64()
                    .is_some_and(|n| n <= 100),
            "{}",
            json["host"]
        );
        assert!(
            json["host"].get("swap_used_mb").is_some(),
            "{}",
            json["host"]
        );
        assert!(
            json["host"]["line"]
                .as_str()
                .unwrap_or("")
                .contains("pressure"),
            "{}",
            json["host"]
        );
        let tasks = json["tasks"].as_array().unwrap();
        let keys: Vec<&str> = tasks.iter().map(|t| t["key"].as_str().unwrap()).collect();
        assert!(keys.contains(&"fail-1") && keys.contains(&"idle-1"));
        assert!(tasks[0].get("why").is_none(), "{json}");
        assert!(tasks[0].get("groups").is_none(), "{json}");
        assert_eq!(json["groups"]["failing"][0]["key"], "fail-1");
        assert_eq!(json["groups"]["failing"][0]["exit_code"], 1);
        assert_eq!(json["groups"]["done"].as_array().unwrap().len(), 2);
        assert!(json["groups"]["done"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["key"] == "idle-1" && t["status"] == "waiting"));
        let idle_json = json["groups"]["done"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "idle-1")
            .unwrap();
        assert_eq!(idle_json["check_only"], false);

        let failed_only = format_status_table_opts(
            &shared,
            &StatusCli {
                failed: true,
                ..StatusCli::default()
            },
        );
        assert!(failed_only.contains("failing ("), "{failed_only}");
        assert!(!failed_only.contains("running ("), "{failed_only}");
        assert!(!failed_only.contains("waiting ("), "{failed_only}");
        assert!(!failed_only.contains("done ("), "{failed_only}");

        let running_only = format_status_table_opts(
            &shared,
            &StatusCli {
                running: true,
                ..StatusCli::default()
            },
        );
        assert!(running_only.contains("running ("), "{running_only}");
        assert!(!running_only.contains("failing ("), "{running_only}");

        let combo = format_status_table_opts(
            &shared,
            &StatusCli {
                failed: true,
                done: true,
                ..StatusCli::default()
            },
        );
        let f = combo.find("failing (").expect(&combo);
        let d = combo.find("done (").expect(&combo);
        assert!(f < d, "{combo}");
        assert!(!combo.contains("running ("), "{combo}");
        std::mem::forget(dir);
    }

    /// A hub's `Shared` as the `atr status` command opens it: its own, empty
    /// placement memo, and `listen` where the serving process would answer.
    fn hub_command_shared(dir: &tempfile::TempDir, listen: &str) -> Arc<Shared> {
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "{listen}"
state_db = "{root}/s.db"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[hub]
enabled = true
[[worker]]
name = "w1"
status_url = "http://127.0.0.1:1/status"
"#,
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        Shared::from_config(dir.path().join("c.toml"), parsed).unwrap()
    }

    // #252: the hub's placement view lives in the memory of `atr serve`. The
    // command printed none of it; now it asks the serving process.
    #[test]
    fn status_command_on_a_hub_prints_the_serving_process_hub_lines() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let served = json!({
            "version": "served",
            "hub_placement": {
                "workers": [
                    {"name": "w1", "state": "coding_busy", "reason": null, "running": 1,
                     "compute": null},
                    {"name": "w2", "state": "blocked", "reason": "GitHub intake off",
                     "running": 0, "compute": null},
                ],
                "waiting": [{
                    "issue": "acme/app#8",
                    "reason": "no worker under limits (w1: busy (coding); w2: GitHub intake off)",
                }],
            },
            "hub_routing": {"waiting": [{"issue": "acme/app#8", "tier": "normal"}]},
            // #557: every serve's run counters, read on a hub as anywhere.
            "run_metrics": {"since": "2026-01-01T00:00:00Z",
                            "runs": {"started": 2, "finished": 2, "failed": 0, "in_progress": 0}},
            // #418: the hub's release summary, one rule for every front end.
            "hub_versions": crate::versions::summary(
                "0.1.82",
                &[("w1".into(), "0.1.82".into()), ("w2".into(), "0.1.81".into())],
            ),
        });
        let (addr, server) = crate::served::testing::serve_once(served.to_string());
        let dir = tempfile::tempdir().unwrap();
        let shared = hub_command_shared(&dir, &addr);
        let cli = StatusCli::default();

        let v = snapshot_for_command(&shared, &cli);
        assert_eq!(server.join().unwrap(), "GET /status HTTP/1.1");
        assert_eq!(v["hub_placement"], served["hub_placement"]);
        assert_eq!(v["hub_routing"], served["hub_routing"]);
        assert_eq!(v["hub_versions"], served["hub_versions"]);
        assert_eq!(v["run_metrics"], served["run_metrics"]);
        assert_eq!(
            v["version"],
            crate::VERSION,
            "the rest is the command's own"
        );
        let text = format_status_table_from(&shared.config, &shared.intake, &cli, &v);
        for want in [
            "hub workers: w1 coding_busy · w2 blocked (GitHub intake off)\n",
            "hub versions: 1 host not on 0.1.82: w2 atr 0.1.81 (behind the hub)\n",
            "hub waiting: acme/app#8 — no worker under limits \
             (w1: busy (coding); w2: GitHub intake off)\n",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        std::mem::forget(dir);
    }

    #[test]
    fn status_command_on_a_hub_says_when_the_serving_process_does_not_answer() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let addr = crate::served::testing::closed_port();
        let dir = tempfile::tempdir().unwrap();
        let shared = hub_command_shared(&dir, &addr);
        let cli = StatusCli::default();
        let v = snapshot_for_command(&shared, &cli);
        let why = v["hub_placement"]["unread"].as_str().unwrap();
        assert!(
            why.starts_with(&format!("atr serve does not answer on {addr}: ")),
            "{why}"
        );
        let text = format_status_table_from(&shared.config, &shared.intake, &cli, &v);
        assert!(
            text.contains(&format!("hub workers: unknown ({why})\n")),
            "{text}"
        );
        // #418: no release summary from this process's own (empty) view.
        assert_eq!(v["hub_versions"]["unread"], why);
        assert!(
            text.contains(&format!("hub versions: unknown ({why})\n")),
            "{text}"
        );
        assert_eq!(text.matches("hub versions:").count(), 1, "{text}");
        assert!(!text.contains("hub waiting:"), "{text}");
        assert_eq!(v["run_metrics"]["unread"], why);
        // The rest of the status is printed as before.
        assert!(text.contains("running: (none)"), "{text}");
        std::mem::forget(dir);
    }

    // Not a hub: the command asks the serving process only for its run
    // counters (#557). The hub fields stay the command's own (none).
    #[test]
    fn status_command_without_a_hub_reads_only_the_served_run_counters() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let served = json!({
            "hub_placement": {"workers": [{"name": "w1", "state": "free"}], "waiting": []},
            "run_metrics": {
                "since": "2026-01-01T00:00:00Z",
                "runs": {"started": 5, "finished": 3, "failed": 1, "in_progress": 1},
                "lanes": {"code": 5},
                "outcomes": {"success": 3},
                "phases": [{"phase": "cli", "count": 4, "total_ms": 8000,
                            "avg_ms": 2000, "max_ms": 5000, "last_ms": 1000}],
            },
        });
        let (addr, server) = crate::served::testing::serve_once(served.to_string());
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.config.write().listen = addr;
        let cli = StatusCli::default();
        let v = snapshot_for_command(&shared, &cli);
        assert_eq!(server.join().unwrap(), "GET /status HTTP/1.1");
        assert!(v["hub_placement"].is_null(), "{}", v["hub_placement"]);
        assert_eq!(v["run_metrics"], served["run_metrics"]);
        let text = format_status_table_from(&shared.config, &shared.intake, &cli, &v);
        for want in [
            ": 5 started · 3 finished · 1 failed · 1 in progress\n",
            "run lanes: code 5\n",
            "run outcomes: success 3\n",
            "run phases (avg / max): cli 2.0s / 5.0s\n",
        ] {
            assert!(text.contains(want), "missing {want:?} in\n{text}");
        }
        assert!(!text.contains("hub workers:"), "{text}");
        std::mem::forget(dir);
    }

    #[test]
    fn status_command_says_when_no_serving_process_has_the_run_counters() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let addr = crate::served::testing::closed_port();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.config.write().listen = addr.clone();
        let cli = StatusCli::default();
        let v = snapshot_for_command(&shared, &cli);
        let why = v["run_metrics"]["unread"].as_str().unwrap();
        assert!(
            why.starts_with(&format!("atr serve does not answer on {addr}: ")),
            "{why}"
        );
        let text = format_status_table_from(&shared.config, &shared.intake, &cli, &v);
        assert!(text.contains(&format!("runs: unknown ({why})\n")), "{text}");
        assert!(!text.contains("runs since"), "{text}");
        assert!(v["hub_placement"].is_null(), "{}", v["hub_placement"]);
        std::mem::forget(dir);
    }

    #[test]
    fn status_check_and_unknown_repo_exit_codes() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        seed_status_groups(&shared.db);
        let ok = run_status(
            &shared,
            &StatusCli {
                running: true,
                check: true,
                ..StatusCli::default()
            },
        );
        assert_eq!(ok, ExitCode::SUCCESS);
        let fail = run_status(
            &shared,
            &StatusCli {
                check: true,
                ..StatusCli::default()
            },
        );
        assert_eq!(fail, ExitCode::from(1));
        let unknown = run_status(
            &shared,
            &StatusCli {
                repo: Some("nope".into()),
                check: true,
                ..StatusCli::default()
            },
        );
        assert_eq!(unknown, ExitCode::from(2));
        std::mem::forget(dir);
    }

    #[test]
    fn status_json_all_includes_reflect_and_since_filters() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("work-1", "/repo", None).unwrap();
        shared.db.set_status("work-1", "done").unwrap();
        shared
            .db
            .upsert_task("work-1-reflect", "/repo", None)
            .unwrap();
        shared
            .db
            .set_task_role("work-1-reflect", "reflect")
            .unwrap();
        shared.db.set_status("work-1-reflect", "done").unwrap();
        let old = "2020-01-01T00:00:00.000Z";
        shared.db.set_timestamps("work-1", old, old).unwrap();

        let default = shared.status_json();
        let keys: Vec<&str> = default["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["key"].as_str())
            .collect();
        assert!(!keys.contains(&"work-1-reflect"), "{keys:?}");

        let all = shared.status_json_opts(&StatusJsonOpts {
            include_reflect: true,
            ..StatusJsonOpts::default()
        });
        let keys: Vec<&str> = all["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["key"].as_str())
            .collect();
        assert!(keys.contains(&"work-1-reflect"), "{keys:?}");

        let since = shared.status_json_opts(&StatusJsonOpts {
            since: Some(Duration::from_secs(86400)),
            ..StatusJsonOpts::default()
        });
        assert!(since["tasks"].as_array().unwrap().is_empty(), "{since}");
        std::mem::forget(dir);
    }

    #[test]
    fn cancel_running_without_force_hints_rerun() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("acme-run", "/repo", None).unwrap();
        shared.db.set_status("acme-run", "running").unwrap();
        let err = shared.cancel("acme-run", false).unwrap_err().to_string();
        assert!(
            err.contains("re-run with --force"),
            "status-running path: {err}"
        );

        crate::util::lock_or_recover(&shared.run.inflight).insert(
            "acme-live".into(),
            InFlight {
                provider: "claude".into(),
                pid: 0,
                run_id: 1,
                kill: Arc::new(Mutex::new(None)),
                shadow: false,
            },
        );
        let err = shared.cancel("acme-live", false).unwrap_err().to_string();
        assert!(err.contains("re-run with --force"), "inflight path: {err}");
        shared.cancel("acme-run", true).unwrap();
        assert_eq!(
            shared.db.get_task("acme-run").unwrap().unwrap().status,
            "failed"
        );
        assert_eq!(
            Shared::cancel_ok_line("acme-run", true),
            "cancelled acme-run (force)"
        );
        assert_eq!(
            Shared::cancel_ok_line("acme-run", false),
            "cancelled acme-run"
        );
        std::mem::forget(dir);
    }

    #[test]
    fn retry_unconsumes_last_run_so_task_is_runnable() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("real-1", "/repo", None).unwrap();
        let mid = shared
            .db
            .enqueue_message("real-1", "do the work", "cli")
            .unwrap();
        let run = shared.db.start_run("real-1", "claude", "").unwrap();
        shared.db.mark_consumed(&[mid], run).unwrap();
        shared.db.finish_run(run, "success", None).unwrap();
        shared.db.set_status("real-1", "waiting").unwrap();
        assert!(shared.db.pending_messages("real-1").unwrap().is_empty());
        assert!(
            !shared
                .db
                .runnable_keys()
                .unwrap()
                .iter()
                .any(|k| k == "real-1"),
            "consumed waiting task must not be dispatchable"
        );

        shared.db.set_status("real-1", "running").unwrap();
        let err = shared.retry("real-1").unwrap_err().to_string();
        assert!(err.contains("is running"), "{err}");
        shared.db.set_status("real-1", "waiting").unwrap();

        shared
            .db
            .set_provider_session("real-1", Some("claude"), Some("ses_old"))
            .unwrap();
        shared.retry("real-1").unwrap();
        // A provider with a shell resumes its session (no-shell providers
        // start fresh: tests/retry.rs).
        assert_eq!(
            shared
                .db
                .task_session("real-1", "claude")
                .unwrap()
                .as_deref(),
            Some("ses_old"),
            "retry keeps a shell provider's session"
        );
        assert_eq!(
            shared.db.get_task("real-1").unwrap().unwrap().status,
            "queued"
        );
        assert_eq!(shared.db.pending_messages("real-1").unwrap().len(), 1);
        assert!(
            shared
                .db
                .runnable_keys()
                .unwrap()
                .iter()
                .any(|k| k == "real-1"),
            "retry must leave an unconsumed message so the scheduler can dispatch"
        );
        std::mem::forget(dir);
    }

    #[test]
    fn retry_of_a_planning_run_drops_its_session() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("plan-1", "/repo", None).unwrap();
        shared.db.set_task_role("plan-1", "plan").unwrap();
        shared
            .db
            .set_provider_session("plan-1", Some("claude"), Some("ses_plan"))
            .unwrap();
        shared.db.set_status("plan-1", "failed").unwrap();
        shared.retry("plan-1").unwrap();
        assert_eq!(shared.db.task_session("plan-1", "claude").unwrap(), None);
        std::mem::forget(dir);
    }

    #[test]
    fn status_reset_shows_cooldown_end() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
        shared.db.set_cooldown("claude", &until).unwrap();
        let text = format_status_table(&shared, None);
        assert!(text.contains("cool"), "{text}");
        let reset_cell = text
            .lines()
            .find(|l| l.contains("claude"))
            .expect("claude row");
        assert!(
            !reset_cell.split_whitespace().any(|w| w == "-")
                || reset_cell.contains("UTC")
                || reset_cell.contains(':'),
            "cooldown end must appear in reset column:\n{reset_cell}\n{text}"
        );
        let json = shared.status_json();
        let reset = json["providers"][0]["quota_reset"].as_str().unwrap_or("");
        assert!(!reset.is_empty(), "{json}");
        assert!(json.get("groups").is_some(), "{json}");
        std::mem::forget(dir);
    }

    /// #424: a needs_attention task of a repo with `[[repo]] owner` is
    /// "sent back to" that owner in `/status`, MCP and `atr status`; the
    /// owner resolves it with `atr retry`, `atr cancel` or `atr tasks rm`,
    /// and each takes it out of the count. A human class is not counted.
    #[test]
    fn owner_resolve_takes_a_task_out_of_the_sent_back_count() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}/wt"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[notify]
human_classes = ["tests_modified"]
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app"
path = "{app}"
github = "example/app-repo"
owner = "app-bot"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            app = app.display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        let repo = app.display().to_string();
        for key in ["app-1", "app-2", "app-3", "app-4"] {
            shared.db.upsert_task(key, &repo, Some(1)).unwrap();
            shared
                .db
                .set_task_result(key, "NO-OP: no file changes in the worktree", "", None)
                .unwrap();
            shared.db.set_status(key, "needs_attention").unwrap();
            // What `notify_run` keeps for a needs_attention it sent.
            let t = shared.db.get_task(key).unwrap().unwrap();
            crate::notify::record_class(&shared.db, &t, "NO-OP: no file changes in the worktree");
        }
        // The notify named tests_modified, a human class: not sent back.
        crate::notify::record_class(
            &shared.db,
            &shared.db.get_task("app-4").unwrap().unwrap(),
            "needs_attention app-4 (tests_modified)",
        );

        let owners = |shared: &Shared| -> Vec<String> {
            let v = shared.status_json();
            v["groups"]["failing"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["sent_back_to"].as_str().map(str::to_string))
                .collect()
        };
        assert_eq!(owners(&shared), vec!["app-bot"; 3]);
        let text = format_status_table(&shared, None);
        assert!(
            text.contains("failing (4) · sent back to app-bot (3)"),
            "{text}"
        );
        assert!(text.contains("sent back to app-bot"), "{text}");
        let row4 = text.lines().find(|l| l.contains("app-4")).unwrap();
        assert!(row4.contains("needs_attention"), "{row4}");
        assert!(!row4.contains("sent back"), "{row4}");
        let t1 = shared.db.get_task("app-1").unwrap().unwrap();
        assert_eq!(
            crate::notify::task_sent_back_to(&shared.config.read(), &shared.db, &t1).as_deref(),
            Some("app-bot")
        );

        // A shadow task is never sent anywhere, so `/status` does not say
        // it was sent back.
        shared.db.upsert_task("app-5", &repo, Some(5)).unwrap();
        shared
            .db
            .set_task_result("app-5", "NO-OP: no file changes in the worktree", "", None)
            .unwrap();
        shared.db.set_status("app-5", "needs_attention").unwrap();
        shared.db.mark_shadow("app-5").unwrap();
        let v = shared.status_json();
        let row5 = v["groups"]["failing"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "app-5")
            .unwrap()
            .clone();
        assert!(row5.get("sent_back_to").is_none(), "{row5}");
        assert_eq!(owners(&shared).len(), 3);
        shared.db.delete_task("app-5").unwrap();

        // A park that told nobody (self-heal sets needs_attention and sends
        // nothing) is not "sent back": no notify, no class, it stays a
        // person's. A class kept for an earlier rest does not count either.
        shared.db.upsert_task("app-6", &repo, Some(6)).unwrap();
        shared
            .db
            .set_task_result("app-6", "NO-OP: no file changes in the worktree", "", None)
            .unwrap();
        shared.db.set_status("app-6", "needs_attention").unwrap();
        let t6 = shared.db.get_task("app-6").unwrap().unwrap();
        crate::notify::record_class(&shared.db, &t6, "NO-OP app-6: no file changes");
        assert_eq!(owners(&shared).len(), 4);
        shared.db.set_status("app-6", "queued").unwrap();
        shared
            .db
            .set_task_result(
                "app-6",
                "selfheal: agent process gone after one automatic re-queue",
                "",
                None,
            )
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        shared.db.set_status("app-6", "needs_attention").unwrap();
        let v = shared.status_json();
        let row6 = v["groups"]["failing"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "app-6")
            .unwrap()
            .clone();
        assert!(row6.get("sent_back_to").is_none(), "{row6}");
        assert!(row6.get("attention_class").is_none(), "{row6}");
        assert_eq!(owners(&shared).len(), 3);
        shared.db.delete_task("app-6").unwrap();

        shared.retry("app-1").unwrap();
        assert_eq!(owners(&shared).len(), 2, "retry");
        shared.cancel("app-2", false).unwrap();
        assert_eq!(owners(&shared).len(), 1, "cancel");
        remove_tasks(&shared, &["app-3".to_string()], false).unwrap();
        assert!(owners(&shared).is_empty(), "tasks rm");
        assert!(shared
            .db
            .meta_get(&crate::notify::class_meta_key("app-3"))
            .unwrap()
            .is_none());
        let text = format_status_table(&shared, None);
        assert!(!text.contains("sent back to"), "{text}");
    }

    #[test]
    fn remove_tasks_dry_run_and_refuses_running() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("done-1", "/repo", None).unwrap();
        shared.db.set_status("done-1", "waiting").unwrap();
        shared.db.upsert_task("live-1", "/repo", None).unwrap();
        shared.db.set_status("live-1", "running").unwrap();

        remove_tasks(&shared, &["done-1".into()], true).unwrap();
        assert!(shared.db.get_task("done-1").unwrap().is_some());

        let err = remove_tasks(&shared, &["live-1".into()], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("running"), "{err}");
        assert!(shared.db.get_task("live-1").unwrap().is_some());

        remove_tasks(&shared, &["done-1".into()], false).unwrap();
        assert!(shared.db.get_task("done-1").unwrap().is_none());
        std::mem::forget(dir);
    }

    #[test]
    fn remove_tasks_allows_needs_attention_refuses_queued() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("attn-1", "/repo", None).unwrap();
        shared.db.set_status("attn-1", "needs_attention").unwrap();
        shared.db.upsert_task("q-1", "/repo", None).unwrap();
        shared.db.set_status("q-1", "queued").unwrap();

        remove_tasks(&shared, &["attn-1".into()], false).unwrap();
        assert!(shared.db.get_task("attn-1").unwrap().is_none());

        let err = remove_tasks(&shared, &["q-1".into()], false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("queued"), "{err}");
        assert!(shared.db.get_task("q-1").unwrap().is_some());
        std::mem::forget(dir);
    }

    #[test]
    fn remove_tasks_splits_whitespace_quoted_keys() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("done-a", "/repo", None).unwrap();
        shared.db.set_status("done-a", "waiting").unwrap();
        shared.db.upsert_task("done-b", "/repo", None).unwrap();
        shared.db.set_status("done-b", "waiting").unwrap();
        shared.db.upsert_task("done-c", "/repo", None).unwrap();
        shared.db.set_status("done-c", "waiting").unwrap();

        assert_eq!(
            expand_task_keys(&["done-a done-b".into(), "done-c".into()]).unwrap(),
            vec!["done-a", "done-b", "done-c"]
        );
        remove_tasks(&shared, &["done-a done-b".into()], false).unwrap();
        assert!(shared.db.get_task("done-a").unwrap().is_none());
        assert!(shared.db.get_task("done-b").unwrap().is_none());
        assert!(shared.db.get_task("done-c").unwrap().is_some());

        let err = expand_task_keys(&["".into(), "   ".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("at least one task key"), "{err}");
        std::mem::forget(dir);
    }

    #[test]
    fn submit_after_and_retry_clears_hold() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("build", "/repo", None).unwrap();
        shared
            .submit_with(
                "deploy",
                "ship it",
                "cli",
                None,
                None,
                false,
                false,
                SubmitOpts {
                    after: vec!["build".into()],
                    ..SubmitOpts::default()
                },
            )
            .unwrap();
        assert_eq!(shared.db.get_task("deploy").unwrap().unwrap().deps, "build");
        let err = shared
            .submit_with(
                "loop",
                "x",
                "cli",
                None,
                None,
                false,
                false,
                SubmitOpts {
                    after: vec!["loop".into()],
                    ..SubmitOpts::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("itself"), "{err}");
        shared.db.set_status("build", "failed").unwrap();
        crate::deps::hold_dependents(&shared.db, "build").unwrap();
        assert_eq!(
            shared.db.get_task("deploy").unwrap().unwrap().status,
            "held"
        );
        shared.retry("deploy").unwrap();
        let t = shared.db.get_task("deploy").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert!(t.deps.is_empty());
        assert!(t.hold_reason.is_empty());
        std::mem::forget(dir);
    }

    #[test]
    fn retrying_a_failed_dependency_releases_held_chain() {
        use crate::deps::{decide, Decision};
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("a", "/repo", None).unwrap();
        for (k, dep) in [("b", "a"), ("c", "b")] {
            shared
                .submit_with(
                    k,
                    "x",
                    "cli",
                    None,
                    None,
                    false,
                    false,
                    SubmitOpts {
                        after: vec![dep.into()],
                        ..SubmitOpts::default()
                    },
                )
                .unwrap();
        }
        shared.db.set_status("a", "failed").unwrap();
        crate::deps::hold_dependents(&shared.db, "a").unwrap();
        // c is held behind held b, as the scheduler does on its next tick.
        shared.db.set_status("c", "held").unwrap();
        shared.db.set_hold("c", "after b is held", true).unwrap();
        assert_eq!(shared.db.get_task("b").unwrap().unwrap().status, "held");

        shared.retry("a").unwrap();
        for k in ["b", "c"] {
            let t = shared.db.get_task(k).unwrap().unwrap();
            assert_eq!(t.status, "queued", "{k}");
            assert!(t.hold_reason.is_empty(), "{k}");
        }
        let b = shared.db.get_task("b").unwrap().unwrap();
        let c = shared.db.get_task("c").unwrap().unwrap();
        // While a runs, b waits; c waits behind b.
        assert!(matches!(
            decide(&shared.db, &b).unwrap(),
            Decision::Waiting { .. }
        ));
        // a succeeds: b is runnable, c still waits for b.
        shared.db.set_status("a", "done").unwrap();
        assert_eq!(decide(&shared.db, &b).unwrap(), Decision::Ready);
        assert!(matches!(
            decide(&shared.db, &c).unwrap(),
            Decision::Waiting { .. }
        ));
        shared.db.set_status("b", "done").unwrap();
        assert_eq!(decide(&shared.db, &c).unwrap(), Decision::Ready);
        std::mem::forget(dir);
    }

    #[test]
    fn retried_dependency_failing_again_holds_dependents_again() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("a", "/repo", None).unwrap();
        shared
            .submit_with(
                "b",
                "x",
                "cli",
                None,
                None,
                false,
                false,
                SubmitOpts {
                    after: vec!["a".into()],
                    ..SubmitOpts::default()
                },
            )
            .unwrap();
        shared.db.set_status("a", "failed").unwrap();
        crate::deps::hold_dependents(&shared.db, "a").unwrap();
        shared.retry("a").unwrap();
        assert_eq!(shared.db.get_task("b").unwrap().unwrap().status, "queued");
        shared.db.set_status("a", "failed").unwrap();
        crate::deps::hold_dependents(&shared.db, "a").unwrap();
        assert_eq!(shared.db.get_task("b").unwrap().unwrap().status, "held");
        std::mem::forget(dir);
    }

    #[test]
    fn naming_another_provider_drops_the_model_override() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        let submit = |provider: &str, model: Option<&str>| {
            shared
                .submit_with_model(
                    "ov-1",
                    "x",
                    "cli",
                    None,
                    None,
                    false,
                    false,
                    SubmitOpts {
                        provider_hint: Some(provider.into()),
                        ..SubmitOpts::default()
                    },
                    model,
                )
                .unwrap();
            shared.db.get_task("ov-1").unwrap().unwrap().model_override
        };
        assert_eq!(submit("codex", Some("gpt-5.6-sol")), "gpt-5.6-sol");
        assert_eq!(
            submit("codex", None),
            "gpt-5.6-sol",
            "same provider keeps it"
        );
        assert_eq!(submit("grok", None), "", "a codex id must not reach grok");
        std::mem::forget(dir);
    }

    #[test]
    fn model_override_skips_the_planner() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.config.write().planner.mode = crate::config::PlannerMode::Always;
        let submit = |key: &str, model: Option<&str>| {
            shared
                .submit_with_model(
                    key,
                    "x",
                    "cli",
                    None,
                    None,
                    false,
                    false,
                    SubmitOpts {
                        provider_hint: Some("claude".into()),
                        ..SubmitOpts::default()
                    },
                    model,
                )
                .unwrap();
            shared.db.get_task(key).unwrap().unwrap().role
        };
        assert_eq!(submit("ov-plan", None), "plan");
        assert_eq!(submit("ov-noplan", Some("claude-opus-5-5")), "worker");
        std::mem::forget(dir);
    }

    #[test]
    fn task_detail_and_verbose_show_cache_class_and_reason() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("cache-1", "/repo", None).unwrap();
        let r1 = shared
            .db
            .start_run("cache-1", "claude", "claude-opus-5-5")
            .unwrap();
        shared
            .db
            .set_run_cache_classification(r1, "expected_cold", "first run", None)
            .unwrap();
        shared.db.finish_run(r1, "success", Some(0)).unwrap();
        let r2 = shared
            .db
            .start_run("cache-1", "claude", "claude-opus-5-5")
            .unwrap();
        shared
            .db
            .set_run_cache_classification(r2, "avoidable", "idle 1h5m > 1h", Some(3900))
            .unwrap();
        shared.db.finish_run(r2, "success", Some(0)).unwrap();

        let brief = task_detail_text(&shared, "cache-1", false).unwrap();
        assert!(
            brief.contains("cache\tavoidable\tidle 1h5m > 1h"),
            "{brief}"
        );

        let verbose = task_verbose_text(&shared, "cache-1").unwrap();
        assert!(
            verbose.contains(&format!("run_cache\t{r1}\texpected_cold\tfirst run")),
            "{verbose}"
        );
        assert!(
            verbose.contains(&format!("run_cache\t{r2}\tavoidable\tidle 1h5m > 1h")),
            "{verbose}"
        );
    }

    #[test]
    fn status_finished_groups_include_elapsed_tokens_and_cost_with_null_for_missing() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        let db = &shared.db;

        // 1. Done task with two runs; latest run has 930s, 1150 tokens, $0.0123.
        db.upsert_task("done-full", "/repo", None).unwrap();
        let old_run = db.start_run("done-full", "claude", "sonnet").unwrap();
        db.finish_run(old_run, "error", Some(1)).unwrap();
        db.set_run_times(old_run, "2026-12-03T08:00:00Z", "2026-12-03T08:02:00Z")
            .unwrap();
        db.insert_usage(
            old_run,
            None,
            "claude",
            50,
            10,
            0,
            0,
            Some(0.50),
            Some("reported"),
            "{}",
        )
        .unwrap();

        let latest_run = db.start_run("done-full", "claude", "opus").unwrap();
        db.finish_run(latest_run, "success", Some(0)).unwrap();
        db.set_run_times(latest_run, "2026-12-03T09:00:00Z", "2026-12-03T09:15:30Z")
            .unwrap();
        db.insert_usage(
            latest_run,
            None,
            "claude",
            100,
            50,
            900,
            100,
            Some(0.0123),
            Some("reported"),
            "{}",
        )
        .unwrap();
        db.set_status("done-full", "done").unwrap();

        // 2. Idle task (stored `waiting`) with tokens reported and no cost_usd.
        db.upsert_task("idle-nocost", "/repo", None).unwrap();
        let r_idle = db.start_run("idle-nocost", "agy", "gemini").unwrap();
        db.finish_run(r_idle, "success", Some(0)).unwrap();
        db.set_run_times(r_idle, "2026-12-03T10:00:00Z", "2026-12-03T10:01:00Z")
            .unwrap();
        db.insert_usage(r_idle, None, "agy", 200, 30, 500, 0, None, None, "{}")
            .unwrap();
        db.set_status("idle-nocost", "waiting").unwrap();

        // 3. Failing task with usage.
        db.upsert_task("fail-metrics", "/repo", None).unwrap();
        let r_fail = db.start_run("fail-metrics", "claude", "opus").unwrap();
        db.finish_run(r_fail, "error", Some(1)).unwrap();
        db.set_run_times(r_fail, "2026-12-03T10:05:00Z", "2026-12-03T10:05:45Z")
            .unwrap();
        db.insert_usage(
            r_fail,
            None,
            "claude",
            40,
            10,
            0,
            0,
            Some(0.004),
            Some("reported"),
            "{}",
        )
        .unwrap();
        db.set_status("fail-metrics", "failed").unwrap();

        // 4. Finished task with a finished run but NO usage row: tokens/cost must be null, not 0.
        db.upsert_task("needs-nousage", "/repo", None).unwrap();
        let r_no_usage = db.start_run("needs-nousage", "claude", "opus").unwrap();
        db.finish_run(r_no_usage, "stalled", None).unwrap();
        db.set_run_times(r_no_usage, "2026-12-03T10:10:00Z", "2026-12-03T10:12:00Z")
            .unwrap();
        db.set_status("needs-nousage", "needs_attention").unwrap();

        // 5. Finished task with no run at all: all metric fields are null.
        db.upsert_task("done-norun", "/repo", None).unwrap();
        db.set_status("done-norun", "done").unwrap();

        // 6. Running and queued tasks (even with an earlier finished run): tokens/cost stay null.
        db.upsert_task("running-1", "/repo", None).unwrap();
        db.set_status("running-1", "running").unwrap();
        db.start_run("running-1", "claude", "opus").unwrap();

        db.upsert_task("queued-1", "/repo", None).unwrap();
        let r_prev = db.start_run("queued-1", "claude", "opus").unwrap();
        db.finish_run(r_prev, "error", Some(1)).unwrap();
        db.set_run_times(r_prev, "2026-12-03T07:00:00Z", "2026-12-03T07:01:00Z")
            .unwrap();
        db.insert_usage(
            r_prev,
            None,
            "claude",
            10,
            5,
            0,
            0,
            Some(0.001),
            Some("reported"),
            "{}",
        )
        .unwrap();
        db.set_status("queued-1", "queued").unwrap();

        // 7. A proof lane by its label only (#537): its key has no lane suffix.
        db.upsert_task("label-proof", "/repo", None).unwrap();
        db.set_task_labels("label-proof", "proof").unwrap();
        db.set_status("label-proof", "failed").unwrap();

        let v = shared.status_json();
        let find_group = |bucket: &str, key: &str| {
            v["groups"][bucket]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["key"] == key)
                .unwrap_or_else(|| panic!("missing {key} in {bucket}: {v}"))
                .clone()
        };

        let df = find_group("done", "done-full");
        assert_eq!(df["elapsed_s"], 930);
        assert_eq!(df["elapsed"], "15m 30s");
        assert_eq!(df["tokens"], 1150);
        assert!((df["cost_usd"].as_f64().unwrap() - 0.0123).abs() < 1e-9);

        let idle = find_group("done", "idle-nocost");
        assert_eq!(idle["elapsed_s"], 60);
        assert_eq!(idle["elapsed"], "1m");
        assert_eq!(idle["tokens"], 730);
        assert!(idle["cost_usd"].is_null(), "{idle}");

        let dnr = find_group("done", "done-norun");
        assert!(dnr["elapsed"].is_null(), "{dnr}");
        assert!(dnr["elapsed_s"].is_null(), "{dnr}");
        assert!(dnr["tokens"].is_null(), "{dnr}");
        assert!(dnr["cost_usd"].is_null(), "{dnr}");

        let fm = find_group("failing", "fail-metrics");
        assert_eq!(fm["elapsed_s"], 45);
        assert_eq!(fm["elapsed"], "45s");
        assert_eq!(fm["tokens"], 50);
        assert!((fm["cost_usd"].as_f64().unwrap() - 0.004).abs() < 1e-9);

        let nnu = find_group("failing", "needs-nousage");
        assert_eq!(nnu["elapsed_s"], 120);
        assert_eq!(nnu["elapsed"], "2m");
        assert!(nnu["tokens"].is_null(), "{nnu}");
        assert!(nnu["cost_usd"].is_null(), "{nnu}");

        let run = find_group("running", "running-1");
        assert!(run["elapsed_s"].is_number(), "{run}");
        assert!(run["tokens"].is_null(), "{run}");
        assert!(run["cost_usd"].is_null(), "{run}");

        let q = find_group("waiting", "queued-1");
        assert!(q["elapsed"].is_null(), "{q}");
        assert!(q["elapsed_s"].is_null(), "{q}");
        assert!(q["tokens"].is_null(), "{q}");
        assert!(q["cost_usd"].is_null(), "{q}");

        // `/status` keeps `tasks[]` slim (no tokens/cost_usd/elapsed_s added there).
        for t in v["tasks"].as_array().unwrap() {
            assert!(t.get("tokens").is_none(), "{t}");
            assert!(t.get("cost_usd").is_none(), "{t}");
            assert!(t.get("elapsed_s").is_none(), "{t}");
        }
        // #363: `tasks[].run_started_at` is the start of the latest run (not
        // an earlier one), null for a task that never ran.
        let row = |key: &str| {
            v["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|t| t["key"] == key)
                .cloned()
                .unwrap()
        };
        assert_eq!(row("done-full")["run_started_at"], "2026-12-03T09:00:00Z");
        assert!(row("done-norun")["run_started_at"].is_null());
        // Queued again after a run: that run's start, which the hub reads as
        // older than any lane handed over since.
        assert!(row("queued-1")["run_started_at"].is_string());
        // #537: when that run ended, null while it is open or never ran.
        assert_eq!(row("done-full")["run_ended_at"], "2026-12-03T09:15:30Z");
        assert_eq!(row("queued-1")["run_ended_at"], "2026-12-03T07:01:00Z");
        assert!(row("running-1")["run_ended_at"].is_null());
        assert!(row("done-norun")["run_ended_at"].is_null());
        assert_eq!(row("done-full")["proof"], false);
        assert_eq!(row("label-proof")["proof"], true);
        std::mem::forget(dir);
    }

    fn spawn_group_sleeper() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    fn exits_within(child: &mut std::process::Child, d: Duration) -> bool {
        let end = std::time::Instant::now() + d;
        while std::time::Instant::now() < end {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// #556 review: a DB-sourced kill whose last-moment start-token check
    /// cannot read the token (a failed `ps` or `/proc` read) signals
    /// nothing, and interrupt / force-cancel leave the run open.
    #[test]
    fn unverified_kill_leaves_the_run_open_and_the_process_alive() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("uv-1", "/r", None).unwrap();
        let mut child = spawn_group_sleeper();
        let pid = child.id();
        let run = shared.db.start_run("uv-1", "claude", "").unwrap();
        shared.db.set_run_pid(run, pid).unwrap();
        let live = LiveRun {
            run_id: run,
            provider: "claude".into(),
            pid,
            pid_started: shared.db.run_by_id(run).unwrap().unwrap().pid_started,
        };
        assert!(live.pid_started.is_some());
        let kill = live.kill_tree_with(|_, _| crate::db::RunPidState::Unknown);
        assert_eq!(kill, KillResult::Unverified);
        assert!(!exits_within(&mut child, Duration::from_millis(200)));

        assert!(shared.settle_db_interrupt("uv-1", &live, kill).is_err());
        assert!(shared.settle_db_force_cancel("uv-1", &live, kill).is_err());
        let row = shared.db.run_by_id(run).unwrap().unwrap();
        assert!(row.ended.is_none(), "run must stay open: {:?}", row.outcome);

        // A process already gone is not interrupted and its run is left for
        // reconcile; force-cancel closes it.
        let gone = live.kill_tree_with(|_, _| crate::db::RunPidState::Gone);
        assert_eq!(gone, KillResult::Gone);
        assert_eq!(
            shared.settle_db_interrupt("uv-1", &live, gone).unwrap(),
            InterruptOutcome::NotRunning
        );
        assert!(shared.db.run_by_id(run).unwrap().unwrap().ended.is_none());
        assert!(!exits_within(&mut child, Duration::from_millis(100)));

        let _ = child.kill();
        let _ = child.wait();
        std::mem::forget(dir);
    }

    /// #556 review: a cross-process interrupt kills the verified process
    /// first and closes the run as `interrupted` only after that.
    #[test]
    fn verified_db_interrupt_kills_then_closes_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("iv-1", "/r", None).unwrap();
        let mut child = spawn_group_sleeper();
        let pid = child.id();
        let run = shared.db.start_run("iv-1", "claude", "").unwrap();
        shared.db.set_run_pid(run, pid).unwrap();
        assert_eq!(
            shared.interrupt_live("iv-1").unwrap(),
            InterruptOutcome::Interrupted
        );
        assert!(exits_within(&mut child, Duration::from_secs(30)));
        let row = shared.db.run_by_id(run).unwrap().unwrap();
        assert!(row.ended.is_some());
        assert_eq!(row.outcome.as_deref(), Some("interrupted"));
        std::mem::forget(dir);
    }

    /// #556 review: reconcile backfills the start token of this process's
    /// own in-flight run that was stored without one.
    #[test]
    fn reconcile_backfills_an_inflight_runs_missing_token() {
        let dir = tempfile::tempdir().unwrap();
        let shared = test_shared(&dir);
        shared.db.upsert_task("bk-1", "/r", None).unwrap();
        let mut child = spawn_group_sleeper();
        let pid = child.id();
        let run = shared.db.start_run("bk-1", "claude", "").unwrap();
        shared.db.set_run_pid_with_token(run, pid, None).unwrap();
        crate::util::lock_or_recover(&shared.run.inflight).insert(
            "bk-1".into(),
            InFlight {
                provider: "claude".into(),
                pid,
                run_id: run,
                kill: Arc::new(Mutex::new(Some(pid))),
                shadow: false,
            },
        );
        assert_eq!(
            crate::scheduler::backfill_inflight_pid_tokens(&shared.db, &shared.run),
            1
        );
        let row = shared.db.run_by_id(run).unwrap().unwrap();
        assert_eq!(row.pid_state(), crate::db::RunPidState::Live);
        let _ = child.kill();
        let _ = child.wait();
        std::mem::forget(dir);
    }
}

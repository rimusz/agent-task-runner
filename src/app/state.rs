//! The parts [`Shared`](super::Shared) is made of (#557). The config, the
//! state db and the in-process state each live in their own group, so a
//! function that needs one of them can take it alone.

use super::{InFlight, Role, SlotWait};
use crate::config::{load_config, Config};
use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::sync::Notify;

/// The config this process runs with, and the file it was loaded from.
///
/// The lock is private: [`ConfigHandle::read`] and [`ConfigHandle::write`]
/// recover a poisoned lock the same way `util::read_or_recover` does, so no
/// caller unwraps it.
pub struct ConfigHandle {
    /// The `config.toml` this config was loaded from; [`ConfigHandle::load`]
    /// reads it again.
    pub path: PathBuf,
    current: RwLock<Config>,
}

impl ConfigHandle {
    pub fn new(path: PathBuf, config: Config) -> Self {
        Self {
            path,
            current: RwLock::new(config),
        }
    }

    /// The live config. Hold the guard briefly: a reload waits for it.
    pub fn read(&self) -> RwLockReadGuard<'_, Config> {
        crate::util::read_or_recover(&self.current)
    }

    /// The live config, to change in place (tests, `atr config set` paths).
    pub fn write(&self) -> RwLockWriteGuard<'_, Config> {
        crate::util::write_or_recover(&self.current)
    }

    /// A copy of the live config, for work that outlives a guard.
    pub fn snapshot(&self) -> Config {
        self.read().clone()
    }

    /// Read [`ConfigHandle::path`] again and make it the live config.
    /// Returns the new config; on an error the old one stays.
    pub fn load(&self) -> Result<Config> {
        let cfg = load_config(&self.path)?;
        crate::worktree::set_slot_ignore_untracked(&cfg.cache.slot_ignore_untracked);
        *self.write() = cfg.clone();
        Ok(cfg)
    }
}

/// What `atr serve` sets about this process once it starts.
#[derive(Default)]
pub struct ServeState {
    /// Set after this process binds `cfg.listen` (`serve` / `serve_background`).
    pub http_bound: AtomicBool,
    /// `atr serve --role`, set once by [`super::serve`]. Unset (tests, CLI,
    /// TUI) reads as `Both`.
    pub role: OnceLock<Role>,
}

impl ServeState {
    /// The role this process serves with (`Both` outside `atr serve`).
    pub fn role(&self) -> Role {
        self.role.get().copied().unwrap_or_default()
    }
}

/// What the dispatcher and self-heal keep about the runs of this process.
#[derive(Default)]
pub struct RunState {
    /// The live runs of this process, by task key.
    pub inflight: Mutex<HashMap<String, InFlight>>,
    /// The task each in-flight run executes in, by task key, so a stop of
    /// `atr serve` can end it (`scheduler::stop_runs`, #292).
    pub run_tasks: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Set when `atr serve` began to stop (SIGTERM, Ctrl-C, or `serve`
    /// ended for another reason). Nothing is dispatched from then on, and a
    /// run that ends because of the stop is not a failed run (#292).
    pub stopping: AtomicBool,
    /// Wakes the dispatcher.
    pub kick: Notify,
    /// Dispatch passes [`crate::scheduler::scheduler_loop`] has finished. A
    /// test that checks nothing was started waits for a pass instead of a
    /// fixed sleep (#348).
    pub scheduler_passes: AtomicU64,
    /// Self-heal ticks [`crate::selfheal::selfheal_loop`] has finished
    /// (reaper, settle, cleanup), for the same reason.
    pub selfheal_ticks: AtomicU64,
    /// Last time a task was started while `[host]` gating is on (settle gap).
    pub last_host_start: Mutex<Option<std::time::Instant>>,
    /// Last time the host gate blocked a start. Drives `gate_cooldown`.
    pub host_gate_tripped_at: Mutex<Option<std::time::Instant>>,
    /// Queued tasks the dispatcher found blocked on worktree pool slots:
    /// when to look again, and the reason already logged (#212).
    pub slot_wait: Mutex<HashMap<String, SlotWait>>,
    /// Queued tasks the dispatcher found behind a full `[host]` slot cap, and
    /// the cap already logged for each, so the wait is logged once (#249).
    pub host_slot_wait: Mutex<HashMap<String, &'static str>>,
    /// Run counters and phase timings of this process (`/status`
    /// `run_metrics`).
    pub metrics: crate::scheduler::metrics::RunMetrics,
}

impl RunState {
    /// True once `atr serve` began to stop.
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }
}

/// GitHub intake switches.
#[derive(Default)]
pub struct IntakeState {
    /// Intake is paused (`atr pause`); kept in the state db `meta` too.
    pub paused: AtomicBool,
    /// Wakes the GitHub poller when the config was reloaded or intake was
    /// paused or resumed, so it logs a start or stop at once (#245).
    pub wake: Notify,
}

impl IntakeState {
    pub fn new(paused: bool) -> Self {
        Self {
            paused: AtomicBool::new(paused),
            wake: Notify::new(),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
}

/// What this process knows of the other side of a hub and its workers.
#[derive(Default)]
pub struct FleetState {
    /// Worker -> hub reports: on a hub, the "a worker reported" signal the
    /// hub loop waits on.
    pub hub_link: crate::hub_report::Runtime,
    /// Last `/status` the hub read from each worker (hub dashboard, heartbeats).
    pub hub_view: crate::hub::dash::Cache,
    /// Shared config: this worker's pull result, and what the hub last saw of
    /// each worker's applied version.
    pub shared_cfg: crate::shared_config::Runtime,
}

/// State read by `/status` and the checks, kept off the request path.
#[derive(Default)]
pub struct Caches {
    /// Same-host swarm awareness tracker (read paths, overlap dedupe, rate limit).
    pub swarm: Arc<crate::swarm::SwarmTracker>,
    /// Worktree pool holders for `/status` `held_slots`, read off the request
    /// path (`git` per parked tree).
    pub held_slots: crate::poolslots::HeldCache,
    /// Opt-in worker checks for macOS human prompts and daily CLI login health (#510).
    pub prompt_alert: crate::prompt_alert::WorkerCache,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_run_state_is_idle_and_not_stopping() {
        let run = RunState::default();
        assert!(!run.is_stopping());
        assert!(run.inflight.lock().unwrap().is_empty());
        assert!(run.run_tasks.lock().unwrap().is_empty());
        assert_eq!(run.scheduler_passes.load(Ordering::SeqCst), 0);
        assert_eq!(run.selfheal_ticks.load(Ordering::SeqCst), 0);
        run.stopping.store(true, Ordering::SeqCst);
        assert!(run.is_stopping());
    }

    #[test]
    fn intake_state_starts_with_the_given_pause() {
        assert!(IntakeState::new(true).is_paused());
        assert!(!IntakeState::new(false).is_paused());
        assert!(!IntakeState::default().is_paused());
    }
}

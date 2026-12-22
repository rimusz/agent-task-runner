//! Stopping `atr serve` with work in flight (#292).
//!
//! A stop (SIGTERM from launchd or systemd, Ctrl-C) kills the agent CLI of
//! every running task. Before this module the task that ran the CLI saw its
//! process die and, when it got to its bookkeeping before `atr serve` had
//! exited, recorded an ordinary failed run and a `failed` task: a race the
//! stop lost about one time in five in the staging of #291.
//!
//! Now the stop does the bookkeeping itself, in this order:
//!
//! 1. [`Shared::stopping`](crate::app::Shared) is set. Nothing is dispatched
//!    from then on, and a run task that errors is not failed.
//! 2. Each in-flight task with an open run is marked first: the run ends as
//!    `restarted` (exit code [`STOP_EXIT_CODE`]) and the task is queued
//!    again, with the reason in the log. `run_claimed` reads that outcome
//!    when its CLI dies and returns without touching the task.
//! 3. The agent process trees are killed and the runner lock is released
//!    (`runnerlock::shutdown_serve`).
//! 4. The run tasks are ended and waited for, so nothing writes task state
//!    behind the stop.
//! 5. A task that was in flight without an open run (its workspace was
//!    being prepared, or the checks after its turn were running) is queued
//!    again too.
//!
//! The next `atr serve` finds the tasks `queued` and runs them: a task may
//! be stopped and resumed any number of times. A task of an `atr serve`
//! that was killed without a stop is found by `recover_restart_orphans` at
//! the next start, as before.

use super::reconcile::{requeue_restarted, STOP_EXIT_CODE};
use super::*;

/// How long a stop waits for the run tasks to end after their CLIs were
/// killed. They end at their next await, within milliseconds; this bounds a
/// task that is in a blocking call.
const RUN_TASKS_WAIT: Duration = Duration::from_secs(5);

/// One task that was in flight when `atr serve` began to stop.
#[derive(Debug, Clone)]
pub struct StoppedRun {
    pub key: String,
    pub provider: String,
    /// Its run task, when it was started by the dispatcher.
    pub task: Option<tokio::task::AbortHandle>,
    /// True when its open run was ended and the task queued again before
    /// the CLI was killed.
    pub queued: bool,
}

/// Stop every in-flight run of this `atr serve` and queue its task again.
/// See the module text for the order. Returns the number of tasks queued
/// again.
pub async fn stop_runs(shared: &Shared) -> usize {
    let runs = crate::util::blocking_here(|| stop_runs_begin(shared));
    let end = tokio::time::Instant::now() + RUN_TASKS_WAIT;
    while runs
        .iter()
        .filter_map(|r| r.task.as_ref())
        .any(|t| !t.is_finished())
    {
        if tokio::time::Instant::now() >= end {
            tracing::warn!(
                "a run task did not end {}s after the stop; going on without it",
                RUN_TASKS_WAIT.as_secs()
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    crate::util::blocking_here(|| stop_runs_finish(shared, &runs))
}

/// Steps 1 to 4 without the wait: set the flag, mark and queue the tasks
/// with an open run, kill the agent trees, release the runner lock, end the
/// run tasks. Does nothing a second time.
pub fn stop_runs_begin(shared: &Shared) -> Vec<StoppedRun> {
    if shared
        .run
        .stopping
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return Vec::new();
    }
    let inflight: Vec<(String, InFlight)> = crate::util::lock_or_recover(&shared.run.inflight)
        .iter()
        .map(|(k, i)| (k.clone(), i.clone()))
        .collect();
    let resume = crate::util::read_or_recover(&shared.config).restart.resume;
    let mut runs = Vec::new();
    for (key, info) in &inflight {
        let queued = resume
            && mark_stopped_run(shared, key, info).unwrap_or_else(|e| {
                tracing::error!(task = %key, "stop: could not queue the task again: {e:#}");
                false
            });
        runs.push(StoppedRun {
            key: key.clone(),
            provider: info.provider.clone(),
            task: None,
            queued,
        });
    }
    // Kill while the run tasks still hold their children: the tree of an
    // agent is found from its root, and a root that is already gone leaves
    // its children to init.
    crate::runnerlock::shutdown_serve(shared);
    let mut tasks = crate::util::lock_or_recover(&shared.run.run_tasks);
    for run in &mut runs {
        run.task = tasks.remove(&run.key);
    }
    // A run task that is not in `inflight` (it just ended) is left alone.
    tasks.clear();
    drop(tasks);
    for t in runs.iter().filter_map(|r| r.task.as_ref()) {
        t.abort();
    }
    runs
}

/// Step 5: queue again each stopped task that is still `running`. Those are
/// the ones that had no open run when the stop began. Returns the number of
/// tasks this stop queued again, with the ones of step 2.
pub fn stop_runs_finish(shared: &Shared, runs: &[StoppedRun]) -> usize {
    let resume = crate::util::read_or_recover(&shared.config).restart.resume;
    let mut queued = runs.iter().filter(|r| r.queued).count();
    if !resume {
        return queued;
    }
    for run in runs.iter().filter(|r| !r.queued) {
        match requeue_stopped_task(shared, run) {
            Ok(true) => queued += 1,
            Ok(false) => {}
            Err(e) => {
                tracing::error!(task = %run.key, "stop: could not queue the task again: {e:#}")
            }
        }
    }
    queued
}

/// The task this stop may queue again: one that `atr serve` dispatches and
/// that is `running`. A task that was cancelled, held or finished in the
/// same moment keeps the state it has.
fn stoppable(shared: &Shared, key: &str) -> Result<Option<crate::db::Task>> {
    if !serve_dispatches(key) {
        return Ok(None);
    }
    let Some(task) = shared.db.get_task(key)? else {
        return Ok(None);
    };
    if task.status != "running" || !task.hold_reason.is_empty() {
        return Ok(None);
    }
    Ok(Some(task))
}

/// Before the CLI is killed: end the task's open run as `restarted` and
/// queue the task again. False when there is no open run to mark.
fn mark_stopped_run(shared: &Shared, key: &str, info: &InFlight) -> Result<bool> {
    if info.run_id <= 0 {
        return Ok(false);
    }
    let Some(task) = stoppable(shared, key)? else {
        return Ok(false);
    };
    // Only a run that has no outcome yet: one that ended by itself in this
    // moment keeps its outcome, and its task goes on to step 5.
    if !shared
        .db
        .finish_run_if_open(info.run_id, "restarted", Some(STOP_EXIT_CODE))?
    {
        return Ok(false);
    }
    requeue_restarted(shared, &task, &info.provider)?;
    tracing::info!(
        task = %key,
        run = info.run_id,
        provider = %info.provider,
        reason = "atr serve is stopping",
        "task interrupted by the stop of atr serve: its turn is ended and the task is queued again; it resumes at the next start"
    );
    Ok(true)
}

/// After the run tasks ended: a stopped task that is still `running` had no
/// open run at the stop. Queue it again; a run it opened meanwhile is ended
/// as `restarted` too.
fn requeue_stopped_task(shared: &Shared, run: &StoppedRun) -> Result<bool> {
    let Some(task) = stoppable(shared, &run.key)? else {
        return Ok(false);
    };
    let open = shared.db.open_run_for_task(&run.key)?;
    if let Some(id) = open {
        shared
            .db
            .finish_run_if_open(id, "restarted", Some(STOP_EXIT_CODE))?;
    }
    requeue_restarted(shared, &task, &run.provider)?;
    tracing::info!(
        task = %run.key,
        run = ?open,
        provider = %run.provider,
        reason = "atr serve is stopping",
        "task interrupted by the stop of atr serve between two turns (workspace setup or the checks after a turn): the task is queued again; it resumes at the next start"
    );
    Ok(true)
}

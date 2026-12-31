use super::*;
use crate::app::RunState;
use crate::util::ResultLogExt;

/// Visible on the task while it waits to resume after an atr restart.
pub(super) const RESTART_RESULT: &str = "interrupted by atr restart; resuming";

/// Exit code on a run that `atr serve` ended itself while it stopped
/// (`scheduler::stop_runs`, #292). The outcome is `restarted`, as for a run
/// found dead at start, which has [`DIED_EXIT_CODE`]. The code is the only
/// difference, and what tells the two apart later: a stop is the operator's
/// or the service manager's doing and never uses up the one automatic
/// resume, a death of `atr serve` does ([`counts_as_auto_requeue`]).
pub const STOP_EXIT_CODE: i32 = -15;

/// Exit code on a run found open at start with its process gone: `atr
/// serve` was killed or the host went down.
pub const DIED_EXIT_CODE: i32 = -2;

/// True when this finished run is the one automatic re-queue of its task:
/// `[selfheal]` re-queued it (`reaped`), or it was found dead at a start of
/// `atr serve` and resumed. A run ended by a stop of `atr serve` is not:
/// a task may be stopped and resumed any number of times.
pub(crate) fn counts_as_auto_requeue(run: &crate::db::RunRow) -> bool {
    match run.outcome.as_deref() {
        Some("reaped") => true,
        Some("restarted") => run.exit_code != Some(i64::from(STOP_EXIT_CODE)),
        _ => false,
    }
}

/// Startup only: re-queue a task whose in-flight turn died only because the
/// previous `atr serve` exited without stopping it (it was killed, or the
/// host went down). One resume per task; a second such death in a row, a
/// missing worktree, or a prepare/setup failure (no open run) still fails.
/// A task that `atr serve` stopped itself was queued again by that stop
/// ([`stop_runs`](super::stop_runs)) and is not seen here.
pub fn recover_restart_orphans(shared: &Shared) -> Result<usize> {
    let cfg = shared.config.snapshot();
    if !cfg.restart.resume {
        return Ok(0);
    }
    let mut n = 0;
    for r in shared.db.open_runs()? {
        if try_resume_restart_orphan(&shared.db, &shared.run, &r)? {
            n += 1;
        }
    }
    Ok(n)
}

pub(super) fn try_resume_restart_orphan(
    db: &Db,
    run_state: &RunState,
    run: &crate::db::RunRow,
) -> Result<bool> {
    if crate::util::lock_or_recover(&run_state.inflight).contains_key(&run.task_key) {
        return Ok(false);
    }
    if !serve_dispatches(&run.task_key) {
        return Ok(false);
    }
    if run.owner_alive() {
        return Ok(false);
    }
    // Do not resume while the recorded CLI is still alive, or while its PID
    // is alive but cannot be verified (legacy row without a start token, or
    // a failed token read): reap refused to kill it, and reconcile parks the
    // task with the run open so nothing double-runs in the worktree. A
    // gone/zombie process or a reused PID (start token mismatch) counts as
    // gone (#379, #556).
    if run.pid_state().occupies() {
        return Ok(false);
    }
    let Some(task) = db.get_task(&run.task_key)? else {
        return Ok(false);
    };
    if task.status == "held" || !task.hold_reason.is_empty() {
        return Ok(false);
    }
    // The dispatcher never runs a reflect task (#605): reconcile fails it.
    if task.role == crate::lessons::REFLECT_ROLE {
        return Ok(false);
    }
    if last_finished_was_restarted(db, &run.task_key, run.id)? {
        tracing::warn!(
            task = %run.task_key,
            run = run.id,
            "restart resume already used; leaving orphan to fail"
        );
        // Drop the previous "resuming" note so reconcile's fail reason is visible.
        if task.result_text == RESTART_RESULT {
            db.set_task_result(&run.task_key, "", "", None)
                .or_log("db.set_task_result");
        }
        // A continue queued by the first resume must not requeue the task
        // after this fail (window between start_run and mark_consumed).
        drop_restart_continue(db, &run.task_key)?;
        return Ok(false);
    }
    if !worktree_present(&task) {
        tracing::warn!(
            task = %run.task_key,
            run = run.id,
            "restart resume skipped; worktree missing"
        );
        return Ok(false);
    }
    db.finish_run(run.id, "restarted", Some(DIED_EXIT_CODE))?;
    requeue_restarted(db, &task, &run.provider)?;
    tracing::info!(
        task = %run.task_key,
        run = run.id,
        worktree = %task.worktree.as_deref().unwrap_or(""),
        "resuming task interrupted by atr restart"
    );
    Ok(true)
}

/// Queue `task` again after a stop or a death of `atr serve` cut its turn:
/// a continue message when nothing else is pending, the note the operator
/// sees, status `queued`, and its pool slot kept.
pub(super) fn requeue_restarted(db: &Db, task: &crate::db::Task, provider: &str) -> Result<()> {
    if db.pending_messages(&task.key)?.is_empty() {
        db.enqueue_message(&task.key, prompt::RESTART_CONTINUE, "restart")?;
    }
    db.set_task_result(&task.key, RESTART_RESULT, "", None)
        .or_log("db.set_task_result");
    db.set_status(&task.key, "queued")?;
    reserve_restart_pool_slot(db, task, provider);
    Ok(())
}

/// Keep the pool directory this task was using so a task dispatched after
/// restart cannot check it out before the resume runs.
pub(super) fn reserve_restart_pool_slot(db: &Db, task: &crate::db::Task, provider: &str) {
    let Some(wt) = task.worktree.as_deref().filter(|w| !w.is_empty()) else {
        return;
    };
    let path = std::path::Path::new(wt);
    if !worktree::is_pool_worktree(path) {
        return;
    }
    let Some(slot) = worktree::slot_from_pool_path(path, provider) else {
        return;
    };
    match db.hold_pool_slot(&task.key, slot, path, &[]) {
        Ok(true) => tracing::info!(task = %task.key, slot, "kept pool slot across restart"),
        Ok(false) => tracing::warn!(
            task = %task.key,
            slot,
            "pool slot held by another live task; resume will take a free slot"
        ),
        Err(e) => tracing::warn!(task = %task.key, "pool slot hold: {e:#}"),
    }
}

/// True when the task's last finished run was itself resumed after a death
/// of `atr serve`: the one automatic resume is used. A run that a stop of
/// `atr serve` ended does not count ([`counts_as_auto_requeue`]).
pub(super) fn last_finished_was_restarted(db: &Db, key: &str, except_run_id: i64) -> Result<bool> {
    let last = db
        .list_runs(Some(key))?
        .into_iter()
        .rev()
        .find(|r| r.id != except_run_id && r.outcome.is_some());
    Ok(last
        .is_some_and(|r| r.outcome.as_deref() == Some("restarted") && counts_as_auto_requeue(&r)))
}

pub(super) fn worktree_present(task: &crate::db::Task) -> bool {
    match task.worktree.as_deref() {
        Some(p) if !p.is_empty() => std::path::Path::new(p).exists(),
        _ => false,
    }
}

pub(super) fn drop_restart_continue(db: &Db, key: &str) -> Result<()> {
    for m in db.pending_messages(key)? {
        if m.source == "restart" {
            db.mark_consumed(&[m.id], 0)?;
        }
    }
    Ok(())
}

/// Startup only: a run left open by a previous `atr serve` whose CLI is still
/// alive (serve was SIGKILLed; the CLI runs in its own process group) would
/// keep the task `running` forever with nobody reading its output. Kill it
/// only when its recorded PID still matches its OS start token (#556); a
/// mismatched token means the PID was reused (leave the unrelated process
/// alone), and a missing token (migrated legacy row) is never tree-killed.
pub fn reap_orphans_at_start(db: &Db, run_state: &RunState) -> Result<usize> {
    let mut n = 0;
    let mut killed: Vec<(i64, String)> = Vec::new();
    for r in db.open_runs()? {
        if crate::util::lock_or_recover(&run_state.inflight).contains_key(&r.task_key) {
            continue;
        }
        if r.owner_alive() {
            tracing::info!(
                run = r.id,
                task = %r.task_key,
                owner_pid = r.owner_pid,
                "leaving open run; owner process is still alive"
            );
            continue;
        }
        match r.pid_state() {
            crate::db::RunPidState::None => continue,
            crate::db::RunPidState::Unknown => {
                tracing::warn!(
                    run = r.id,
                    task = %r.task_key,
                    pid = r.pid.unwrap_or(0),
                    "open run PID lacks a start token; refusing to kill on bare PID match"
                );
                continue;
            }
            crate::db::RunPidState::Gone => {
                if let Some(pid) = r.pid.filter(|p| *p > 0) {
                    if !pid_exited(pid) {
                        tracing::warn!(
                            run = r.id,
                            task = %r.task_key,
                            pid,
                            "open run PID start token mismatch (PID reused); leaving unrelated process alone"
                        );
                    }
                }
                continue;
            }
            crate::db::RunPidState::Live => {
                let Some(pid) = r.pid.filter(|p| *p > 0) else {
                    continue;
                };
                let Some(token) = r.pid_started.clone().filter(|s| !s.is_empty()) else {
                    continue;
                };
                // Re-check right before the kill: the PID may have been
                // reused since `pid_state` looked (#556).
                if !crate::owner::owner_alive(pid, &token) {
                    continue;
                }
                tracing::warn!(
                    run = r.id,
                    task = %r.task_key,
                    pid,
                    "killing orphaned CLI from a previous serve"
                );
                crate::runner::terminate_tree_now(pid as u32);
                killed.push((pid, token));
                n += 1;
            }
        }
    }
    // `recover_restart_orphans` runs next and resumes only a task whose CLI
    // is gone. A killed process is gone within milliseconds, but not always
    // within a fixed 300 of them on a loaded host: wait for each, up to
    // [`ORPHAN_EXIT_WAIT`], so a slow exit does not leave the task to the
    // periodic reconcile, which fails it. Checking with the start token also
    // stops waiting immediately if the OS reuses the PID right after exit.
    let end = std::time::Instant::now() + ORPHAN_EXIT_WAIT;
    while killed
        .iter()
        .any(|(p, tok)| crate::owner::owner_alive(*p, tok))
        && std::time::Instant::now() < end
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(n)
}

/// True when `pid` is gone, or is only waiting for its parent to collect it
/// (a zombie: it runs nothing any more, and `kill -0` still finds it).
pub(super) fn pid_exited(pid: i64) -> bool {
    if !pid_alive(pid) {
        return true;
    }
    let out = crate::util::output_within(
        std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]),
        crate::util::LOCAL_CMD_TIMEOUT,
    );
    match out {
        // No such process any more, or state Z.
        Ok(o) => !o.status.success() || String::from_utf8_lossy(&o.stdout).trim().starts_with('Z'),
        Err(_) => false,
    }
}

/// How long a start of `atr serve` waits for the CLIs it just killed
/// (SIGKILL) to be gone.
pub(super) const ORPHAN_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Runs `reconcile` every minute so a task whose CLI died outside the
/// scheduler's view does not stay `running` until the next restart.
pub async fn reconcile_loop(shared: std::sync::Arc<Shared>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        shared.db.touch_owner().or_log("db.touch_owner");
        match crate::util::blocking_here(|| reconcile(&shared)) {
            Ok(n) if n > 0 => tracing::warn!(n, "reconciled orphan runs"),
            Ok(_) => {}
            Err(e) => tracing::warn!("reconcile: {e:#}"),
        }
        let cfg = shared.config.snapshot();
        // The hub service (#549: it may run its own assistant's turns) never
        // judges a runner lock (#231).
        crate::runnerlock::maintain_for(&shared.db, &shared.serve, &cfg);
    }
}

/// Fail an open run (`outcome` NULL) whose CLI is dead or never started.
/// In-flight runs owned by this process are left alone. Does not overwrite
/// a non-empty `tasks.result_text` (that may be an older success).
pub fn reclaim_dead_open_run(shared: &Shared, key: &str) -> Result<bool> {
    if crate::util::lock_or_recover(&shared.run.inflight).contains_key(key) {
        return Ok(false);
    }
    let me = crate::owner::current();
    if shared
        .db
        .task_owner(key)?
        .is_some_and(|o| o.is_alive() && o != me)
    {
        return Ok(false);
    }
    let Some(run_id) = shared.db.open_run_for_task(key)? else {
        return Ok(false);
    };
    let runs = shared.db.list_runs(Some(key))?;
    let Some(r) = runs.into_iter().rev().find(|row| row.id == run_id) else {
        return Ok(false);
    };
    if r.owner_alive() && r.owner_pid != Some(me.pid) {
        return Ok(false);
    }
    // A reflect run belongs to the `lessons::reflect` call that started it,
    // not to the dispatcher: it has no in-flight entry, and its CLI exits
    // before that call records the outcome. Reaping it in that gap re-queued
    // the hidden task and the dispatcher ran it a second time as a normal
    // task (#605). While this process owns the run, leave it to its owner.
    let reflect = shared
        .db
        .get_task(key)?
        .is_some_and(|t| t.role == crate::lessons::REFLECT_ROLE);
    if reflect && owned_by(&r, &me) {
        return Ok(false);
    }
    let pid_state = r.pid_state();
    if pid_state == crate::db::RunPidState::Live {
        return Ok(false);
    }
    if pid_state == crate::db::RunPidState::Unknown {
        // A process still sits at the recorded PID but its identity cannot be
        // checked (legacy row without a start token, or the token read
        // failed). Never kill it, and never let go of the run: the open run
        // is what keeps its worktree and slot from going to another task.
        // Park the task until the PID is gone (#556).
        park_unverified_run(&shared.db, key, &r)?;
        return Ok(false);
    }
    unpark_unverified_run(&shared.db, key)?;
    let cfg = shared.config.snapshot();
    // A reflect run left by a dead process is failed below, never re-queued.
    if cfg.selfheal.enabled && cfg.selfheal.reap && serve_dispatches(key) && !reflect {
        return crate::selfheal::reap_dead_run(shared, key, &r);
    }
    tracing::warn!(
        run = r.id,
        task = %key,
        pid = ?r.pid,
        "reclaiming dead or never-started run"
    );
    crate::runnerlock::release_for_task(&cfg, key);
    shared.db.finish_run(run_id, "failed", Some(-1))?;
    if let Ok(Some(t)) = shared.db.get_task(key) {
        if t.status == "running" {
            shared.db.set_status(key, "failed")?;
        }
        if t.result_text.is_empty() {
            shared
                .db
                .set_task_result(key, "orphaned run (process gone)", "", None)
                .or_log("db.set_task_result");
        }
    }
    Ok(true)
}

/// True when `run` was started by this very process (pid and start token).
fn owned_by(run: &crate::db::RunRow, me: &crate::owner::OwnerId) -> bool {
    run.owner_pid == Some(me.pid) && run.owner_started.as_deref() == Some(me.started.as_str())
}

/// `result_text` of a task parked by [`park_unverified_run`].
pub const UNVERIFIED_RUN_PARKED: &str =
    "waiting for the run's process to exit (no verifiable pid start token; process not killed)";

/// Park the task of an open run whose PID exists but cannot be verified in
/// `needs_attention`. The run stays open, so the worktree, slot and runner
/// lock stay held and no pending message is dispatched.
fn park_unverified_run(db: &Db, key: &str, r: &crate::db::RunRow) -> Result<()> {
    let Some(t) = db.get_task(key)? else {
        return Ok(());
    };
    if t.status == "needs_attention" || t.status == "held" {
        return Ok(());
    }
    tracing::warn!(
        run = r.id,
        task = %key,
        pid = ?r.pid,
        "open run PID alive without a verifiable start token; parking task until it exits"
    );
    db.set_task_result(key, UNVERIFIED_RUN_PARKED, "", None)?;
    db.set_status(key, "needs_attention")?;
    Ok(())
}

/// The parked run's PID is gone: put the task back to `running` so the dead
/// run is reclaimed (failed or self-heal re-queued) like any other.
fn unpark_unverified_run(db: &Db, key: &str) -> Result<()> {
    if let Some(t) = db.get_task(key)? {
        if t.status == "needs_attention" && t.result_text == UNVERIFIED_RUN_PARKED {
            tracing::info!(task = %key, "unverified run process gone; reclaiming");
            db.set_task_result(key, "", "", None)?;
            db.set_status(key, "running")?;
        }
    }
    Ok(())
}

/// After a zombie is closed, pending messages must become `queued` or
/// `runnable_keys` (status IN queued/waiting) will never see them.
pub fn requeue_if_pending(db: &Db, run_state: &RunState, key: &str) -> Result<bool> {
    if crate::util::lock_or_recover(&run_state.inflight).contains_key(key) {
        return Ok(false);
    }
    if db.open_run_for_task(key)?.is_some() {
        return Ok(false);
    }
    if db.pending_messages(key)?.is_empty() {
        return Ok(false);
    }
    // Human-needed `held` / `needs_attention` must survive serve restart
    // and self-heal. `queue_unless_running` would otherwise flip them queued.
    if db
        .get_task(key)?
        .is_some_and(|t| t.status == "held" || t.status == "needs_attention")
    {
        return Ok(false);
    }
    db.queue_unless_running(key)
}

/// Backfill the start token of this process's own in-flight runs whose read
/// failed at record time, so they are not left `Unknown` (#556).
pub(crate) fn backfill_inflight_pid_tokens(db: &Db, run_state: &RunState) -> usize {
    let own: Vec<(i64, u32)> = crate::util::lock_or_recover(&run_state.inflight)
        .values()
        .filter(|i| i.run_id > 0)
        .filter_map(|i| {
            let pid = i.kill.lock().ok().and_then(|g| *g).filter(|p| *p > 0)?;
            Some((i.run_id, pid))
        })
        .collect();
    let mut n = 0;
    for (run_id, pid) in own {
        match db.backfill_run_pid_token(run_id, pid) {
            Ok(true) => {
                tracing::info!(run = run_id, pid, "backfilled run pid start token");
                n += 1;
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(run = run_id, "backfill run pid start token: {e:#}"),
        }
    }
    n
}

/// Startup only: a resting proof lane whose last run was stored as `success`
/// or `checked` takes its outcome from its verdict (#685). Runs stored by an
/// older atr did not, and neither did one cut off between the two writes.
/// Every view reads the stored outcome, so this is the one place that needs
/// to know old rows. The verdict is read from the run's own final message;
/// the task's stored result stands in only once those events are pruned. An
/// older atr could end a proof lane with a built-in review: that run is not
/// the proof and is left alone. Changes nothing on a second pass.
pub fn backfill_lane_outcomes(shared: &Shared) -> Result<usize> {
    let cfg = shared.config.snapshot();
    let last = shared.db.latest_runs_by_task()?;
    let mut n = 0;
    for t in shared.db.list_tasks()? {
        if !matches!(t.status.as_str(), "waiting" | "done")
            || !crate::slots::is_proof_lane(&cfg, &t)
        {
            continue;
        }
        let Some(run) = last.get(&t.key).filter(|r| r.ended.is_some()) else {
            continue;
        };
        let Some(stored) = run.outcome.as_deref() else {
            continue;
        };
        let events = shared.db.events_for_run(run.id)?;
        let own = crate::handoff::last_assistant_text(&events);
        let text = own.unwrap_or_else(|| t.result_text.clone());
        // A review's structured output is in the raw event only.
        let reviewed = crate::review::is_answer(&text)
            || events.iter().any(|e| crate::review::is_answer(&e.raw));
        if reviewed && crate::lane_verdict::parse(&text).is_none() {
            continue;
        }
        let shown = crate::lane_verdict::lane_outcome(stored, &text);
        if shown != stored && shared.db.set_latest_run_outcome(run.id, shown)? {
            n += 1;
        }
    }
    Ok(n)
}

pub fn reconcile(shared: &Shared) -> Result<usize> {
    backfill_inflight_pid_tokens(&shared.db, &shared.run);
    let runs = shared.db.open_runs()?;
    let mut n = 0;
    let mut touched: Vec<String> = Vec::new();
    for r in runs {
        if reclaim_dead_open_run(shared, &r.task_key)? {
            n += 1;
            touched.push(r.task_key);
        }
    }
    for t in shared.db.list_tasks()? {
        if t.status != "running" {
            continue;
        }
        if crate::util::lock_or_recover(&shared.run.inflight).contains_key(&t.key) {
            continue;
        }
        let me = crate::owner::current();
        if shared
            .db
            .task_owner(&t.key)?
            .is_some_and(|o| o.is_alive() && o != me)
        {
            continue;
        }
        let alive = match shared.db.open_run_for_task(&t.key)? {
            Some(_) => shared
                .db
                .list_runs(Some(&t.key))?
                .into_iter()
                .rev()
                .find(|r| r.ended.is_none())
                .map(|r| {
                    let other_owner = r.owner_alive() && r.owner_pid != Some(me.pid);
                    other_owner || r.pid_state().occupies()
                })
                .unwrap_or(false),
            None => false,
        };
        if alive {
            continue;
        }
        let cfg = shared.config.snapshot();
        if cfg.selfheal.enabled
            && cfg.selfheal.reap
            && serve_dispatches(&t.key)
            && shared.db.open_run_for_task(&t.key)?.is_none()
            && crate::selfheal::reap_running_without_run(shared, &t)?
        {
            n += 1;
            touched.push(t.key);
            continue;
        }
        tracing::warn!(task = %t.key, "reconciling orphaned running task");
        crate::runnerlock::release_for_task(&cfg, &t.key);
        if let Ok(Some(run_id)) = shared.db.open_run_for_task(&t.key) {
            shared
                .db
                .finish_run(run_id, "failed", Some(-1))
                .or_log("db.finish_run");
        }
        if t.result_text.is_empty() {
            shared
                .db
                .set_task_result(
                    &t.key,
                    "orphaned running task (process gone or workspace setup failed)",
                    "",
                    None,
                )
                .or_log("db.set_task_result");
        }
        shared.db.set_status(&t.key, "failed")?;
        n += 1;
        touched.push(t.key);
    }
    for key in touched {
        requeue_if_pending(&shared.db, &shared.run, &key).or_log("scheduler.requeue_if_pending");
    }
    Ok(n)
}

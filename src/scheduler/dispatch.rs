use super::*;
use crate::app::{ConfigHandle, RunState};
use crate::util::ResultLogExt;
use jiff::Timestamp;
use std::collections::HashSet;

/// First wait after a dispatch pass fails, and the cap. A pass that keeps
/// failing (the task list cannot be read) waits this long instead of the
/// 100ms tick, doubling each time. One task's error does not use this: that
/// task is skipped on its own clock ([`DispatchPauses`]).
const DISPATCH_BACKOFF_START: Duration = Duration::from_millis(500);
const DISPATCH_BACKOFF_CAP: Duration = Duration::from_secs(30);

pub async fn scheduler_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    // A long backoff must not be followed by a burst of banked 100ms ticks.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pauses = DispatchPauses::default();
    let mut loop_wait = Duration::ZERO;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shared.run.kick.notified() => {}
        }
        if let Err(e) = dispatch_matching(&shared, None, &mut pauses).await {
            tracing::error!("dispatch: {e:#}");
            loop_wait = next_dispatch_backoff(loop_wait);
            tokio::select! {
                _ = tokio::time::sleep(loop_wait) => {}
                _ = shared.run.kick.notified() => {}
            }
        } else {
            loop_wait = Duration::ZERO;
        }
        shared
            .run
            .scheduler_passes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn next_dispatch_backoff(prev: Duration) -> Duration {
    if prev.is_zero() {
        DISPATCH_BACKOFF_START
    } else {
        prev.saturating_mul(2).min(DISPATCH_BACKOFF_CAP)
    }
}

/// Per-task skip window after a dispatch error on that task. Other tasks
/// keep going. The wait doubles up to [`DISPATCH_BACKOFF_CAP`].
#[derive(Default)]
pub(super) struct DispatchPauses {
    keys: HashMap<String, KeyPause>,
}

struct KeyPause {
    /// Active skip window, if any. Cleared by `prune` once expired while
    /// `delay` stays so the next failure doubles it.
    until: Option<std::time::Instant>,
    /// Wait used for this pause. The next error on the key waits twice this.
    delay: Duration,
}

impl DispatchPauses {
    fn prune(&mut self, now: std::time::Instant) {
        for p in self.keys.values_mut() {
            if p.until.is_some_and(|u| u <= now) {
                p.until = None;
            }
        }
    }

    fn retain_keys(&mut self, live: &[String]) {
        if !self.keys.is_empty() {
            self.keys.retain(|k, _| live.iter().any(|r| r == k));
        }
    }

    fn clear(&mut self, key: &str) {
        self.keys.remove(key);
    }

    pub(super) fn paused(&self, key: &str, now: std::time::Instant) -> bool {
        self.keys
            .get(key)
            .and_then(|p| p.until)
            .is_some_and(|u| u > now)
    }

    fn note(&mut self, key: &str, now: std::time::Instant) {
        let delay = self
            .keys
            .get(key)
            .map(|p| p.delay.saturating_mul(2).min(DISPATCH_BACKOFF_CAP))
            .unwrap_or(DISPATCH_BACKOFF_START);
        self.keys.insert(
            key.to_string(),
            KeyPause {
                until: Some(now + delay),
                delay,
            },
        );
    }
}

pub async fn dispatch_available(shared: &Arc<Shared>) -> Result<()> {
    dispatch_matching(shared, None, &mut DispatchPauses::default()).await
}

/// Dispatch at most the runnable work for one task key. Used by `atr tui`
/// / `atr ask` so an in-process turn does not start leftover queued tasks,
/// including `cli-*` sessions that serve never auto-dispatches.
pub async fn dispatch_key(shared: &Arc<Shared>, key: &str) -> Result<()> {
    // TUI / ask never run `reconcile_loop`. A dead CLI with `outcome` NULL
    // would block forever (`open_run_for_task` → skip) while messages sit
    // unconsumed. Reclaim first so this tick can start a real turn.
    reclaim_dead_open_run(shared, key).or_log("scheduler.reclaim_dead_open_run");
    requeue_if_pending(&shared.db, &shared.run, key).or_log("scheduler.requeue_if_pending");
    dispatch_matching(shared, Some(key), &mut DispatchPauses::default()).await
}

/// Serve owns daemon work. TUI sessions (`cli-*`) are started only by
/// [`dispatch_key`] in the TUI process.
pub fn serve_dispatches(key: &str) -> bool {
    !crate::tui::is_tui_key(key)
}

/// How long a task found blocked on worktree pool slots waits before the
/// dispatcher looks at its slots again. The check runs git in each held tree.
pub(super) const SLOT_RECHECK: Duration = Duration::from_secs(3);

/// Remember that `key` is waiting for a worktree slot. Logs once per reason,
/// not once per tick.
fn note_slot_wait(run_state: &RunState, key: &str, block: &crate::poolslots::SlotBlock) {
    let reason = block.reason();
    let mut map = crate::util::lock_or_recover(&run_state.slot_wait);
    if map.get(key).is_none_or(|w| w.reason != reason) {
        tracing::info!(
            task = %key,
            provider = %block.provider,
            "{reason} (`atr slots` lists them; `atr slots release <task>` frees one)"
        );
    }
    map.insert(
        key.to_string(),
        crate::app::SlotWait {
            next_check: std::time::Instant::now() + SLOT_RECHECK,
            reason,
        },
    );
}

/// Remember that `key` waits behind a full `[host]` slot cap. One INFO line
/// when the wait starts (or moves to another cap), not one per tick (#249).
fn note_host_slot_wait(run_state: &RunState, key: &str, wait: &crate::slots::SlotWait) {
    let mut map = crate::util::lock_or_recover(&run_state.host_slot_wait);
    if map.get(key).copied() == Some(wait.cap) {
        return;
    }
    tracing::info!(
        task = %key,
        "{} ({}; it starts when a slot is free, another provider does not help)",
        wait.reason(),
        wait.setting()
    );
    map.insert(key.to_string(), wait.cap);
}

/// `?` for one task. In the serve loop (`isolate`) the error is logged, that
/// task is paused, and the loop continues with the next key. A single-key
/// dispatch returns the error.
macro_rules! key_try {
    ($isolate:expr, $pauses:expr, $key:expr, $expr:expr) => {
        match $expr {
            Ok(v) => v,
            Err(e) => {
                if $isolate {
                    tracing::warn!(task = %$key, "dispatch: {e:#}");
                    $pauses.note($key, std::time::Instant::now());
                    continue;
                }
                return Err(e);
            }
        }
    };
}

/// Slot and host waits, and backoffs, of tasks no longer runnable are dropped.
fn forget_unrunnable(run_state: &RunState, pauses: &mut DispatchPauses, keys: &[String]) {
    pauses.retain_keys(keys);
    let mut waits = crate::util::lock_or_recover(&run_state.slot_wait);
    if !waits.is_empty() {
        waits.retain(|k, _| keys.iter().any(|r| r == k));
    }
    drop(waits);
    let mut host_waits = crate::util::lock_or_recover(&run_state.host_slot_wait);
    if !host_waits.is_empty() {
        host_waits.retain(|k, _| keys.iter().any(|r| r == k));
    }
}

/// A task past `task_timeout` is failed, with its PR comment and notify.
fn fail_task_timeout(shared: &Arc<Shared>, cfg: &Config, task: &crate::db::Task) -> Result<()> {
    let key = task.key.as_str();
    tracing::warn!(task = %key, "per-task wall clock exceeded");
    record_task_timeout(shared, cfg, task);
    shared.db.set_status(key, "failed")?;
    let branch = crate::target_branch::get(&shared.db, key)
        .map(|t| t.branch)
        .unwrap_or_default();
    crate::output::maybe_post_code_pr_comment(
        &shared.config,
        &shared.db,
        cfg,
        key,
        &crate::output::CodeEnding::NotDelivered {
            branch,
            reason: format!(
                "per-task wall-clock cap exceeded ({}s)",
                cfg.task_timeout.as_secs()
            ),
            model_text: crate::output::last_text(&shared.db, key),
        },
    );
    notify_run(
        shared,
        cfg,
        notify::Event::Failed,
        &format!("failed {key} (task timeout)"),
        task,
    );
    notify_held_dependents(shared, cfg, key, task.shadow);
    if task.role == crate::compare::ARM_ROLE {
        crate::compare::after_arm(shared, key);
    }
    Ok(())
}

pub(super) async fn dispatch_matching(
    shared: &Arc<Shared>,
    only: Option<&str>,
    pauses: &mut DispatchPauses,
) -> Result<()> {
    // `atr serve` is stopping: what is queued now is for the next start.
    if shared.is_stopping() {
        return Ok(());
    }
    // #549: the hub service runs no tasks; with `[hub] assistant_worker =
    // "local"` it runs its own assistant's turns, and only those.
    let hub_only = !shared.role().runs_tasks();
    if hub_only && !crate::hub_chat::assistant::runs_here(&shared.config, &shared.serve) {
        return Ok(());
    }
    // One task's error is logged and that task waits out its own backoff.
    // The rest of this pass still runs. `only` (one key, from the TUI) still
    // returns the error to its caller.
    let isolate = only.is_none();
    pauses.prune(std::time::Instant::now());
    let keys = order_runnable(&shared.config, &shared.db, pauses, only)?;
    if only.is_none() {
        forget_unrunnable(&shared.run, pauses, &keys);
    }
    let mut external_heavy: Option<u32> = None;
    for key in keys {
        if only.is_some_and(|want| want != key) {
            continue;
        }
        // Full-scheduler ticks (serve) skip TUI sessions so Telegram/GitHub
        // keep running without racing an in-process `atr tui` on `cli-*`.
        if only.is_none() && !serve_dispatches(&key) {
            continue;
        }
        if hub_only && !crate::telegram::is_assistant_key(&key) {
            continue;
        }
        if pauses.paused(&key, std::time::Instant::now()) {
            continue;
        }
        if crate::util::lock_or_recover(&shared.run.inflight).contains_key(&key) {
            continue;
        }
        if key_try!(isolate, pauses, &key, shared.db.open_run_for_task(&key)).is_some() {
            continue;
        }
        let Some(task) = key_try!(isolate, pauses, &key, shared.db.get_task(&key)) else {
            continue;
        };
        // A reflect task runs only inside `lessons::reflect`: a queued
        // reflect row, from any path, is never dispatched as a task (#605).
        if task.role == "parent"
            || task.role == "compare"
            || task.role == crate::lessons::REFLECT_ROLE
        {
            continue;
        }
        let cfg = shared.config.snapshot();
        let classes = cfg.class_labels_of(&task.labels);
        if classes.len() > 1 {
            crate::util::blocking_here(|| park_multi_class(shared, &cfg, &task, &classes));
            continue;
        }
        // Dependencies (`after:`). Separate from reaping / max_parallel.
        match key_try!(
            isolate,
            pauses,
            &key,
            crate::deps::decide(&shared.db, &task)
        ) {
            crate::deps::Decision::Ready => {}
            crate::deps::Decision::Waiting { pending } => {
                tracing::debug!(
                    task = %key,
                    pending = %pending.join(","),
                    "waiting on after"
                );
                continue;
            }
            crate::deps::Decision::Held { reason } => {
                hold_blocked(shared, &cfg, &task, &reason);
                continue;
            }
        }
        if crate::retry::waiting(&task, &Clock::system()) {
            tracing::debug!(
                task = %key,
                next = %task.retry_next_at,
                reason = %task.retry_reason,
                "waiting on transient retry"
            );
            continue;
        }
        // Host CPU/memory/pressure gate. Holds queued tasks; never fails them.
        // Separate from per-provider max_parallel. Task-type slots are not here.
        // The same sample decides `[host] adaptive` below (#508).
        let snap = crate::host::sample();
        {
            let host = &cfg.host;
            let now = std::time::Instant::now();
            let tripped = *crate::util::lock_or_recover(&shared.run.host_gate_tripped_at);
            if let Some(wait) = crate::host::gate(host, &snap, tripped, now) {
                if crate::host::decide(host, &snap).is_some() {
                    *crate::util::lock_or_recover(&shared.run.host_gate_tripped_at) = Some(now);
                }
                tracing::debug!(task = %key, reason = %wait.reason, "host gate: keeping queued");
                continue;
            }
            // A chat turn (assistant or TUI) is a short CLI answer someone
            // is waiting for: it does not wait out the settle gap after
            // another start, and does not start that gap for others (#540).
            let last = *crate::util::lock_or_recover(&shared.run.last_host_start);
            if !chat_turn(&key) && !crate::host::settle_ready(host, last, now) {
                tracing::debug!(task = %key, "host settle gap");
                continue;
            }
        }
        if strictly_pinned(&task) {
            if let Some(reason) = strict_pin_unusable(&cfg, &shared.db, &task) {
                crate::util::blocking_here(|| fail_strict(shared, &cfg, &task, None, &reason));
                continue;
            }
        }
        if key_try!(isolate, pauses, &key, task_over_cap(&shared.db, &cfg, &key)) {
            key_try!(
                isolate,
                pauses,
                &key,
                crate::util::blocking_here(|| fail_task_timeout(shared, &cfg, &task))
            );
            continue;
        }
        let inflight = crate::util::lock_or_recover(&shared.run.inflight).clone();
        let slot_holders =
            crate::slots::live_holders(&cfg, &shared.db, inflight.keys().map(String::as_str));
        let slot_counts = slot_holders.counts();
        let slot = crate::slots::classify(&cfg, &task);
        // `[host] adaptive` (#508): `max_total` may rise to
        // `max_total_adaptive` while load and memory are under its thresholds.
        let adaptive = crate::host::adaptive_total(&cfg.host, &snap);
        let caps = crate::slots::effective_host(&cfg.host, adaptive.as_ref());
        if let Some(wait) = crate::slots::slot_wait(&caps, slot, &slot_holders) {
            note_host_slot_wait(&shared.run, &key, &wait);
            continue;
        }
        crate::util::lock_or_recover(&shared.run.host_slot_wait).remove(&key);
        if matches!(
            slot,
            crate::slots::TaskSlot::Testing | crate::slots::TaskSlot::Coding
        ) {
            let last = *crate::util::lock_or_recover(&shared.run.last_host_start);
            if let Some(wait) = crate::host::adaptive_settle_wait(
                &cfg.host,
                slot_counts.total(),
                last,
                std::time::Instant::now(),
            ) {
                tracing::debug!(task = %key, reason = %wait.reason, "adaptive settle; keeping queued");
                continue;
            }
        }
        // Heavy-run cap: atr coding runs and device lanes plus live external
        // heavy-job markers.
        let heavy_start =
            slot == crate::slots::TaskSlot::Coding || crate::slots::boots_device(&cfg, &task);
        if cfg.host.max_heavy > 0 && heavy_start {
            let external = *external_heavy
                .get_or_insert_with(|| crate::compute::external_jobs(&cfg.host).count);
            if let Some(reason) = crate::compute::heavy_wait_reason(
                &cfg.host,
                heavy_start,
                slot_holders.heavy(),
                external,
            ) {
                tracing::debug!(task = %key, reason = %reason, "heavy cap; keeping queued");
                continue;
            }
        }
        if task.shadow {
            let n = inflight.values().filter(|i| i.shadow).count() as u32;
            if n >= cfg.shadow.max_parallel {
                continue;
            }
        } else if let Some(entry) = cfg.repo_for_task(&task) {
            if entry.max_parallel > 0 {
                let n = repo_inflight_count(&shared.db, &inflight, &entry);
                if n >= entry.max_parallel {
                    continue;
                }
            }
        }
        // Worktree pool slots are checked before the claim (#212): a task
        // whose slots are all owned stays `queued` with a visible reason
        // instead of being claimed and re-queued every pass.
        let slot_recheck_due = crate::util::lock_or_recover(&shared.run.slot_wait)
            .get(&key)
            .is_none_or(|w| w.next_check <= std::time::Instant::now());
        if !slot_recheck_due {
            continue;
        }
        let slot_pick = key_try!(
            isolate,
            pauses,
            &key,
            pick_with_slots(&cfg, &shared.db, &inflight, &task, &Clock::system())
        );
        let pick = slot_pick.pick;
        if let Some(reason) = pick.route_reason.as_deref() {
            if task.route_reason != reason {
                shared
                    .db
                    .set_task_route_reason(&key, reason)
                    .or_log("db.set_task_route_reason");
            }
        }
        if let Some(block) = slot_pick.blocked.as_ref() {
            note_slot_wait(&shared.run, &key, block);
            continue;
        }
        crate::util::lock_or_recover(&shared.run.slot_wait).remove(&key);
        let Some(mut provider) = pick.provider else {
            continue;
        };
        if !slot_pick.passed.is_empty() {
            tracing::info!(
                task = %key,
                provider = %provider.name,
                passed = %slot_pick.passed.join(","),
                "worktree slots held by finished tasks; using the next provider"
            );
        }
        if let Some(m) = pick.routed_model {
            if task.model_override.is_empty() && !m.is_empty() {
                provider.model = m;
            }
        }
        log_skips(
            shared,
            &cfg,
            &shared.db,
            &inflight,
            &task,
            &provider,
            &Clock::system(),
        );
        // Register in-flight before the DB claim so the periodic reconcile
        // never sees a `running` row with no in-flight entry.
        let kill = Arc::new(Mutex::new(None));
        {
            let mut map = crate::util::lock_or_recover(&shared.run.inflight);
            map.insert(
                key.clone(),
                InFlight {
                    provider: provider.name.clone(),
                    pid: 0,
                    run_id: 0,
                    kill: kill.clone(),
                    shadow: task.shadow,
                },
            );
        }
        match shared.db.claim_task_for(&task) {
            Ok(true) => {
                pauses.clear(&key);
                if (cfg.host.enabled || crate::host::adaptive_on(&cfg.host)) && !chat_turn(&key) {
                    *crate::util::lock_or_recover(&shared.run.last_host_start) =
                        Some(std::time::Instant::now());
                }
            }
            Ok(false) => {
                shared.release_inflight(&key, &kill);
                continue;
            }
            Err(e) => {
                shared.release_inflight(&key, &kill);
                if isolate {
                    tracing::warn!(task = %key, "dispatch: {e:#}");
                    pauses.note(&key, std::time::Instant::now());
                    continue;
                }
                return Err(e);
            }
        }
        let run_key = key.clone();
        let tasks = shared.clone();
        let shared = shared.clone();
        let handle = tokio::spawn(async move {
            {
                let _slot = InflightSlot {
                    shared: shared.clone(),
                    key: key.clone(),
                    kill,
                };
                if let Err(e) = run_claimed(shared.clone(), key.clone(), provider).await {
                    if shared.is_stopping() {
                        // The stop killed what this run was doing. The task
                        // is queued again by `stop_runs`, not failed (#292).
                        tracing::info!(task = %key, "run ended by the stop of atr serve: {e:#}");
                    } else {
                        fail_claimed(&shared.config, &shared.db, &key, &e);
                    }
                }
            }
            // The run is over, whatever way it ended: remove the task's own
            // worktree if nothing in it is undelivered (#282). After the
            // in-flight slot is dropped, so a follow-up or a retry is not
            // refused while git looks at the tree. gc reads the task again
            // under the tree gate, so a run that starts now keeps its tree.
            let _ = tokio::task::spawn_blocking(move || run_ended(&shared, &key)).await;
        });
        // So a stop of `atr serve` can end this run task (`stop_runs`).
        let mut map = crate::util::lock_or_recover(&tasks.run.run_tasks);
        map.retain(|_, h| !h.is_finished());
        map.insert(run_key, handle.abort_handle());
    }
    Ok(())
}

/// After a run task ended: the daily budget alerts of the roster bot the run
/// counts for (#675; nothing without a roster budget), then the task's own
/// worktree cleanup (#282).
fn run_ended(shared: &Shared, key: &str) -> crate::gc::Outcome {
    crate::telegram::budget::after_run(shared, key);
    crate::gc::on_task_end(shared, key)
}

/// In-process inflight plus open runs from every owner that is still alive.
/// TUI turns count toward the same `max_parallel` as serve. Chat assistant
/// sessions (Telegram `tg<chat>`, Slack `sl_…`) do not: chat never takes a
/// provider slot from real work (#400).
pub(crate) fn live_provider_count(
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    name: &str,
) -> u32 {
    let mut keys = HashSet::new();
    for (k, i) in inflight {
        if i.provider == name && !crate::telegram::is_assistant_key(k) {
            keys.insert(k.clone());
        }
    }
    if let Ok(runs) = db.live_open_runs(Some(name)) {
        for r in runs {
            if !crate::telegram::is_assistant_key(&r.task_key) {
                keys.insert(r.task_key);
            }
        }
    }
    keys.len() as u32
}

pub(super) fn live_ollama_same_model(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    model: &str,
) -> usize {
    let mut keys = HashSet::new();
    let same = |prov: &str| {
        cfg.provider(prov)
            .is_some_and(|o| o.is_ollama() && o.model == model)
    };
    // Chat turns never hold a provider slot (docs/OPTIONAL-FEATURES.md).
    for (k, i) in inflight {
        if same(&i.provider) && !crate::telegram::is_assistant_key(k) {
            keys.insert(k.clone());
        }
    }
    if let Ok(runs) = db.live_open_runs(None) {
        for r in runs {
            if same(&r.provider) && !crate::telegram::is_assistant_key(&r.task_key) {
                keys.insert(r.task_key);
            }
        }
    }
    keys.len()
}

pub(super) fn repo_inflight_count(
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    entry: &crate::config::RepoEntry,
) -> u32 {
    inflight
        .keys()
        .filter(|k| {
            db.get_task(k)
                .ok()
                .flatten()
                .and_then(|t| t.repo)
                .map(|p| crate::config::paths_eq(std::path::Path::new(&p), &entry.path))
                .unwrap_or(false)
        })
        .count() as u32
}

/// The provider a marker run (no CLI ran) is recorded under: the task's
/// provider, else atr's own name, never an empty one (#527).
pub(crate) fn marker_provider(provider: Option<&str>) -> String {
    provider
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(crate::providers::INTERNAL_PROVIDER)
        .to_string()
}

/// The per-task wall clock was hit: leave a durable record (a finished run
/// with outcome `task_timeout` plus a `task_timeout` event) and capture the
/// result/diff, so the failure survives log rotation and can be learned from.
pub fn record_task_timeout(shared: &Arc<Shared>, cfg: &Config, task: &crate::db::Task) {
    let key = task.key.as_str();
    // The per-task cap runs after the CLI has already exited. The lock
    // directory may already be gone; release still stops pids recorded
    // while the run was alive.
    crate::runnerlock::release_for_task(cfg, key);
    let provider = marker_provider(task.provider.as_deref());
    let first = shared.db.wall_clock_started(key).ok().flatten();
    let runs = shared.db.list_runs(Some(key)).map(|r| r.len()).unwrap_or(0);
    let run_id = match shared.db.start_run(key, &provider, "") {
        Ok(id) => id,
        Err(e) => {
            tracing::warn!(task = %key, "record task_timeout: {e:#}");
            return;
        }
    };
    let detail = serde_json::json!({
        "type": "task_timeout",
        "task_timeout_secs": cfg.task_timeout.as_secs(),
        "first_run_started": first,
        "runs": runs,
        "provider": provider,
    });
    shared
        .db
        .insert_event(run_id, "task_timeout", &detail.to_string())
        .or_log("db.insert_event");
    shared
        .db
        .finish_run(run_id, "task_timeout", None)
        .or_log("db.finish_run");
    crate::output::capture(&shared.config, &shared.db, key).or_log("output.capture");
    if cfg.lessons_enabled_for(task) {
        crate::lessons::spawn_reflect(
            shared.clone(),
            key.to_string(),
            "task_timeout",
            Some(run_id),
        );
    }
}

/// Run outcome and event kind for a model pin that cannot run.
pub const MODEL_PIN_EVENT: &str = "model_pin_unavailable";

/// Runs on one provider only: a compare arm, or a task that set a model.
pub fn strictly_pinned(task: &crate::db::Task) -> bool {
    task.pin_strict || !task.model_override.is_empty()
}

/// The only provider a strictly pinned task may run on.
pub fn strict_provider(task: &crate::db::Task) -> Option<&str> {
    let name = if task.pin_strict {
        task.provider.as_deref()?
    } else if !task.model_override.is_empty() {
        task.provider_hint.as_str()
    } else {
        return None;
    };
    Some(name).filter(|n| !n.is_empty())
}

/// Why a strictly pinned task can never run on its provider (unknown,
/// disabled, missing CLI, or lacking a needed capability), if so.
pub fn strict_pin_unusable(cfg: &Config, db: &Db, task: &crate::db::Task) -> Option<String> {
    // `atr add --compare` also probes providers on a not-yet-pinned task.
    let name = strict_provider(task).or(task.provider.as_deref().filter(|n| !n.is_empty()))?;
    let Some(p) = cfg.provider(name) else {
        return Some(format!("provider {name} is not configured"));
    };
    let enabled = db
        .enabled_override(&p.name)
        .ok()
        .flatten()
        .unwrap_or(p.enabled);
    if !enabled {
        return Some(format!("provider {name} is disabled"));
    }
    if !p.cli.exists() {
        return Some(format!("provider {name} CLI is missing"));
    }
    let needs = crate::task::task_needs(&task.needs, &task.labels);
    if !provider_has(p, &needs) {
        return Some(format!("provider {name} lacks {}", needs.join(",")));
    }
    None
}

pub(super) fn fail_strict(
    shared: &Shared,
    cfg: &Config,
    task: &crate::db::Task,
    run_id: Option<i64>,
    reason: &str,
) {
    if task.pin_strict {
        fail_strict_arm(shared, cfg, task, run_id, reason);
    } else {
        fail_model_pin(shared, cfg, task, run_id, reason);
    }
    let branch = crate::target_branch::get(&shared.db, &task.key)
        .map(|t| t.branch)
        .unwrap_or_default();
    crate::output::maybe_post_code_pr_comment(
        &shared.config,
        &shared.db,
        cfg,
        &task.key,
        &crate::output::CodeEnding::NotDelivered {
            branch,
            reason: reason.to_string(),
            model_text: crate::output::last_text(&shared.db, &task.key),
        },
    );
}

/// A task that set a model cannot continue on its named provider: fail it
/// instead of running anywhere else. Records the reason as a
/// `MODEL_PIN_EVENT` on `run_id`, or on a finished marker run when it never
/// started.
pub(super) fn fail_model_pin(
    shared: &Shared,
    cfg: &Config,
    task: &crate::db::Task,
    run_id: Option<i64>,
    reason: &str,
) {
    let key = task.key.as_str();
    let text = format!(
        "model override {} pins provider {}: {reason}",
        task.model_override, task.provider_hint
    );
    tracing::warn!(task = %key, "{text}");
    let detail = serde_json::json!({"type": MODEL_PIN_EVENT, "reason": text}).to_string();
    match run_id {
        Some(id) => {
            shared
                .db
                .insert_event(id, MODEL_PIN_EVENT, &detail)
                .or_log("db.insert_event");
        }
        None => {
            let provider = marker_provider(Some(&task.provider_hint));
            if let Ok(id) = shared.db.start_run(key, &provider, "") {
                shared
                    .db
                    .insert_event(id, MODEL_PIN_EVENT, &detail)
                    .or_log("db.insert_event");
                shared
                    .db
                    .finish_run(id, MODEL_PIN_EVENT, None)
                    .or_log("db.finish_run");
            }
        }
    }
    shared.db.set_status(key, "failed").or_log("db.set_status");
    crate::output::capture_with(&shared.config, &shared.db, key, Some(&text))
        .or_log("output.capture_with");
    notify_run(
        shared,
        cfg,
        notify::Event::Failed,
        &format!("failed {key} ({text})"),
        task,
    );
    notify_held_dependents(shared, cfg, key, task.shadow);
}

/// A compare arm cannot continue on its pinned provider: fail it instead of
/// failing over (so both arms never collapse onto one provider). Records an
/// `arm_unavailable` event on `run_id`, or on a finished marker run when the
/// arm never started.
pub fn fail_strict_arm(
    shared: &Shared,
    cfg: &Config,
    task: &crate::db::Task,
    run_id: Option<i64>,
    reason: &str,
) {
    let key = task.key.as_str();
    tracing::warn!(task = %key, reason, "compare arm unavailable; not failing over");
    let detail = serde_json::json!({"type": "arm_unavailable", "reason": reason}).to_string();
    match run_id {
        Some(id) => {
            shared
                .db
                .insert_event(id, "arm_unavailable", &detail)
                .or_log("db.insert_event");
        }
        None => {
            let provider = marker_provider(task.provider.as_deref());
            if let Ok(id) = shared.db.start_run(key, &provider, "") {
                shared
                    .db
                    .insert_event(id, "arm_unavailable", &detail)
                    .or_log("db.insert_event");
                shared
                    .db
                    .finish_run(id, "arm_unavailable", None)
                    .or_log("db.finish_run");
            }
        }
    }
    shared.db.set_status(key, "failed").or_log("db.set_status");
    crate::output::capture(&shared.config, &shared.db, key).or_log("output.capture");
    notify_run(
        shared,
        cfg,
        notify::Event::Failed,
        &format!("failed {key} (compare arm: {reason})"),
        task,
    );
    crate::compare::after_arm(shared, key);
}

/// Two class lists: never start. `needs_attention` with the intake message,
/// visible in `atr status` (`why`) and the dashboard.
pub(super) fn park_multi_class(
    shared: &Shared,
    cfg: &Config,
    task: &crate::db::Task,
    names: &[String],
) {
    let reason = crate::config::one_class_label_reason(names);
    tracing::warn!(task = %task.key, "{reason}");
    shared
        .db
        .set_task_result(&task.key, &reason, "", None)
        .or_log("db.set_task_result");
    shared
        .db
        .set_status(&task.key, "needs_attention")
        .or_log("db.set_status");
    notify_run(shared, cfg, notify::Event::NeedsAttention, &reason, task);
    notify_held_dependents(shared, cfg, &task.key, task.shadow);
    if task.role == crate::compare::ARM_ROLE {
        crate::compare::after_arm(shared, &task.key);
    }
}

pub(super) fn task_over_cap(db: &Db, cfg: &Config, key: &str) -> Result<bool> {
    // Measured from the first run since the clock was last restarted (retry
    // or a new turn), never from task creation.
    let Some(first) = db.wall_clock_started(key)? else {
        return Ok(false);
    };
    let Some(ts) = crate::rfc3339::parse(&first) else {
        return Ok(false);
    };
    let age = Timestamp::now() - ts;
    Ok(std::time::Duration::try_from(age).unwrap_or_default() > cfg.task_timeout)
}

pub(super) fn order_runnable(
    config: &ConfigHandle,
    db: &Db,
    pauses: &mut DispatchPauses,
    only: Option<&str>,
) -> Result<Vec<String>> {
    // Full pass: one task's read error is logged and that task waits out its
    // backoff. One key asked for: only that key is read, so another key's bad
    // row cannot fail it, and its own error goes back to the caller.
    let isolate = only.is_none();
    let cfg = config.snapshot();
    let keys = db.runnable_keys()?;
    let last_provider = db.latest_finished_provider().ok().flatten();
    let clock = Clock::system();
    let mut scored: Vec<(i32, u8, String, String)> = Vec::new();
    let now = std::time::Instant::now();
    for key in keys {
        if only.is_some_and(|want| want != key) {
            continue;
        }
        // A task in its backoff stays in the list (slot waits are kept) but
        // is not read again until the wait is over.
        if pauses.paused(&key, now) {
            scored.push((i32::MAX, u8::MAX, String::new(), key));
            continue;
        }
        let task = match db.get_task(&key) {
            Ok(Some(task)) => task,
            Ok(None) => continue,
            Err(e) if isolate => {
                tracing::warn!(task = %key, "dispatch: {e:#}");
                pauses.note(&key, now);
                scored.push((i32::MAX, u8::MAX, String::new(), key));
                continue;
            }
            Err(e) => return Err(e),
        };
        let pref = task.provider.clone().filter(|s| !s.is_empty());
        let in_window = pref.as_ref().is_some_and(|p| {
            cfg.provider(p)
                .is_some_and(|prov| last_run_in_window(db, &key, prov, &clock))
        });
        let batch = pref.as_ref() == last_provider.as_ref() && pref.is_some();
        let score = if in_window {
            0
        } else if batch {
            1
        } else {
            2
        };
        // Class priority (lower first) outranks cache window, batch, and age.
        // A task with no class priority counts as 0.
        let priority = cfg.label_policy(&task.labels).priority_or_zero();
        scored.push((priority, score, task.created.clone(), key));
    }
    scored.sort();
    Ok(scored.into_iter().map(|(_, _, _, k)| k).collect())
}

pub(super) fn last_run_in_window(db: &Db, key: &str, provider: &Provider, clock: &Clock) -> bool {
    let Ok(Some((name, ended))) = db.last_finished_run(key) else {
        return false;
    };
    if name != provider.name {
        return false;
    }
    let Some(ts) = crate::rfc3339::parse(&ended) else {
        return false;
    };
    let now = clock.now();
    std::time::Duration::try_from(now.duration_since(ts))
        .map(|d| d <= provider.cache_window)
        .unwrap_or(false)
}

/// A chat turn: the assistant's or the TUI's. Exempt from the host settle
/// gap (#540), as from the task-type slots (`slots::exempt`).
fn chat_turn(key: &str) -> bool {
    crate::telegram::is_assistant_key(key) || crate::tui::is_tui_key(key)
}

#[cfg(test)]
mod pause_tests {
    use super::*;

    #[test]
    fn one_key_error_pauses_only_that_key_and_the_wait_grows_across_prune() {
        let mut pauses = DispatchPauses::default();
        let mut now = std::time::Instant::now();
        let mut ran = Vec::new();
        for key in ["bad", "good", "bad"] {
            if pauses.paused(key, now) {
                continue;
            }
            if key == "bad" {
                pauses.note(key, now);
                continue;
            }
            ran.push(key);
        }
        assert_eq!(ran, ["good"]);
        assert!(pauses.paused("bad", now));
        assert!(!pauses.paused("good", now));
        let mut expected = DISPATCH_BACKOFF_START;
        assert_eq!(pauses.keys["bad"].delay, expected);
        // Still inside the first window: prune keeps the active window and the key stays paused.
        let mid = now + Duration::from_millis(100);
        pauses.prune(mid);
        assert!(pauses.paused("bad", mid));

        // Simulate dispatch_matching passes: prune once the window expires,
        // then note the next failure. The delay must double up to the cap.
        for _ in 0..10 {
            now += expected + Duration::from_millis(1);
            pauses.prune(now);
            assert!(!pauses.paused("bad", now));
            pauses.note("bad", now);
            expected = expected.saturating_mul(2).min(DISPATCH_BACKOFF_CAP);
            assert_eq!(pauses.keys["bad"].delay, expected);
            assert!(pauses.paused("bad", now));
        }
        assert_eq!(pauses.keys["bad"].delay, DISPATCH_BACKOFF_CAP);
    }

    #[test]
    fn a_pass_error_backs_off_and_caps() {
        let mut wait = Duration::ZERO;
        let mut seen = Vec::new();
        for _ in 0..20 {
            wait = next_dispatch_backoff(wait);
            seen.push(wait);
        }
        assert_eq!(seen[0], DISPATCH_BACKOFF_START);
        assert!(seen[1] > seen[0]);
        assert!(seen.iter().all(|d| *d <= DISPATCH_BACKOFF_CAP));
        assert_eq!(*seen.last().unwrap(), DISPATCH_BACKOFF_CAP);
    }

    #[test]
    fn an_expired_pause_keeps_delay_across_prune_and_resets_when_cleared() {
        let mut pauses = DispatchPauses::default();
        let now = std::time::Instant::now();
        pauses.note("bad", now);
        let after = now + DISPATCH_BACKOFF_CAP;
        pauses.prune(after);
        assert!(!pauses.paused("bad", after));
        pauses.note("bad", after);
        assert_eq!(pauses.keys["bad"].delay, DISPATCH_BACKOFF_START * 2);

        // Clearing (e.g. task claimed) or dropping via retain_keys resets the backoff.
        pauses.clear("bad");
        pauses.note("bad", after);
        assert_eq!(pauses.keys["bad"].delay, DISPATCH_BACKOFF_START);

        pauses.retain_keys(&["other".to_string()]);
        assert!(!pauses.keys.contains_key("bad"));
    }
}

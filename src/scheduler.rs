use crate::app::{InFlight, Shared};
use crate::clock::Clock;
use crate::config::{Config, Provider, ShadowVerifyMode};
use crate::db::{cooldown_rfc3339, pid_alive, Db};
use crate::notify;
use crate::prompt;
use crate::providers::{
    cache_hit_ratio, extract_usage, new_session_uuid, usage_cost_kind, ErrorClass,
};
use crate::runner;
use crate::worktree;
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn notify_run(
    shared: &Shared,
    cfg: &Config,
    event: notify::Event,
    body: &str,
    task: &crate::db::Task,
) {
    if body
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .any(|k| crate::telegram::is_assistant_key(k) || crate::tui::is_tui_key(k))
    {
        return;
    }
    // Reload so status/pr_url are post-transition. Callers often still hold
    // the pre-`set_status` row (usually `running`).
    let mut snap = shared
        .db
        .get_task(&task.key)
        .ok()
        .flatten()
        .unwrap_or_else(|| task.clone());
    if snap.key.is_empty() {
        snap.key = task.key.clone();
    }
    snap.shadow = task.shadow;
    notify::emit(cfg, event, body, snap.shadow, Some(&snap));
}

fn notify_run_key(
    shared: &Shared,
    cfg: &Config,
    event: notify::Event,
    body: &str,
    key: &str,
    shadow: bool,
) {
    let mut task = shared.db.get_task(key).ok().flatten().unwrap_or_default();
    if task.key.is_empty() {
        task.key = key.to_string();
    }
    task.shadow = shadow;
    notify_run(shared, cfg, event, body, &task);
}

/// Held for the whole `run_claimed` (including verify). Dropped on every
/// exit so a follow-up cannot start a second CLI while this one is live.
struct InflightSlot {
    shared: Arc<Shared>,
    key: String,
}

impl Drop for InflightSlot {
    fn drop(&mut self) {
        self.shared
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        self.shared.kick.notify_waiters();
    }
}

pub async fn scheduler_loop(shared: Arc<Shared>) {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shared.kick.notified() => {}
        }
        if let Err(e) = dispatch_available(&shared).await {
            tracing::error!("dispatch: {e:#}");
        }
    }
}

pub async fn dispatch_available(shared: &Arc<Shared>) -> Result<()> {
    dispatch_matching(shared, None).await
}

/// Dispatch at most the runnable work for one task key. Used by `atr tui`
/// / `atr ask` so an in-process turn does not start leftover queued tasks,
/// including `cli-*` sessions that serve never auto-dispatches.
pub async fn dispatch_key(shared: &Arc<Shared>, key: &str) -> Result<()> {
    // TUI / ask never run `reconcile_loop`. A dead CLI with `outcome` NULL
    // would block forever (`open_run_for_task` → skip) while messages sit
    // unconsumed. Reclaim first so this tick can start a real turn.
    let _ = reclaim_dead_open_run(shared, key);
    let _ = requeue_if_pending(shared, key);
    dispatch_matching(shared, Some(key)).await
}

/// Serve owns daemon work. TUI sessions (`cli-*`) are started only by
/// [`dispatch_key`] in the TUI process.
pub fn serve_dispatches(key: &str) -> bool {
    !crate::tui::is_tui_key(key)
}

async fn dispatch_matching(shared: &Arc<Shared>, only: Option<&str>) -> Result<()> {
    let keys = order_runnable(shared)?;
    for key in keys {
        if only.is_some_and(|want| want != key) {
            continue;
        }
        // Full-scheduler ticks (serve) skip TUI sessions so Telegram/GitHub
        // keep running without racing an in-process `atr tui` on `cli-*`.
        if only.is_none() && !serve_dispatches(&key) {
            continue;
        }
        if shared.inflight.lock().unwrap().contains_key(&key) {
            continue;
        }
        if shared.db.open_run_for_task(&key)?.is_some() {
            continue;
        }
        let Some(task) = shared.db.get_task(&key)? else {
            continue;
        };
        if task.role == "parent" || task.role == "compare" {
            continue;
        }
        let cfg = shared.config.read().unwrap().clone();
        let classes = cfg.class_labels_of(&task.labels);
        if classes.len() > 1 {
            park_multi_class(shared, &cfg, &task, &classes);
            continue;
        }
        // Dependencies (`after:`). Separate from reaping / max_parallel.
        match crate::deps::decide(&shared.db, &task)? {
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
        // Host CPU/memory gate. Separate from per-provider max_parallel.
        {
            let host = &cfg.host;
            let snap = crate::host::sample();
            if let Some(wait) = crate::host::decide(host, &snap) {
                tracing::debug!(task = %key, reason = %wait.reason, "host gate: keeping queued");
                continue;
            }
            let last = *shared.last_host_start.lock().unwrap();
            if !crate::host::settle_ready(host, last, std::time::Instant::now()) {
                tracing::debug!(task = %key, "host settle gap");
                continue;
            }
        }
        if strictly_pinned(&task) {
            if let Some(reason) = strict_pin_unusable(&cfg, &shared.db, &task) {
                fail_strict(shared, &cfg, &task, None, &reason);
                continue;
            }
        }
        if task_over_cap(&shared.db, &cfg, &key)? {
            tracing::warn!(task = %key, "per-task wall clock exceeded");
            record_task_timeout(shared, &cfg, &task);
            shared.db.set_status(&key, "failed")?;
            notify_run(
                shared,
                &cfg,
                notify::Event::Failed,
                &format!("failed {key} (task timeout)"),
                &task,
            );
            notify_held_dependents(shared, &cfg, &key, task.shadow);
            if task.role == crate::compare::ARM_ROLE {
                crate::compare::after_arm(shared, &key);
            }
            continue;
        }
        let inflight = shared.inflight.lock().unwrap().clone();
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
        let Some(provider) = pick_provider(&cfg, &shared.db, &inflight, &task, &Clock::system())?
        else {
            continue;
        };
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
        {
            let mut map = shared.inflight.lock().unwrap();
            map.insert(
                key.clone(),
                InFlight {
                    provider: provider.name.clone(),
                    pid: 0,
                    run_id: 0,
                    kill: Arc::new(Mutex::new(None)),
                    shadow: task.shadow,
                },
            );
        }
        match shared.db.claim_task(&key) {
            Ok(true) => {
                if cfg.host.enabled {
                    *shared.last_host_start.lock().unwrap() = Some(std::time::Instant::now());
                }
            }
            Ok(false) => {
                shared.inflight.lock().unwrap().remove(&key);
                continue;
            }
            Err(e) => {
                shared.inflight.lock().unwrap().remove(&key);
                return Err(e);
            }
        }
        let shared = shared.clone();
        tokio::spawn(async move {
            let _slot = InflightSlot {
                shared: shared.clone(),
                key: key.clone(),
            };
            if let Err(e) = run_claimed(shared.clone(), key.clone(), provider).await {
                fail_claimed(&shared, &key, &e);
            }
        });
    }
    Ok(())
}

/// In-process inflight plus open runs from every owner that is still alive.
/// TUI turns count toward the same `max_parallel` as serve.
fn live_provider_count(db: &Db, inflight: &HashMap<String, InFlight>, name: &str) -> u32 {
    let mut keys = HashSet::new();
    for (k, i) in inflight {
        if i.provider == name {
            keys.insert(k.clone());
        }
    }
    if let Ok(runs) = db.live_open_runs(Some(name)) {
        for r in runs {
            keys.insert(r.task_key);
        }
    }
    keys.len() as u32
}

fn live_ollama_same_model(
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
    for (k, i) in inflight {
        if same(&i.provider) {
            keys.insert(k.clone());
        }
    }
    if let Ok(runs) = db.live_open_runs(None) {
        for r in runs {
            if same(&r.provider) {
                keys.insert(r.task_key);
            }
        }
    }
    keys.len()
}

fn repo_inflight_count(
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

/// The per-task wall clock was hit: leave a durable record (a finished run
/// with outcome `task_timeout` plus a `task_timeout` event) and capture the
/// result/diff, so the failure survives log rotation and can be learned from.
pub fn record_task_timeout(shared: &Arc<Shared>, cfg: &Config, task: &crate::db::Task) {
    let key = task.key.as_str();
    let provider = task
        .provider
        .clone()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "atr".into());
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
    let _ = shared
        .db
        .insert_event(run_id, "task_timeout", &detail.to_string());
    let _ = shared.db.finish_run(run_id, "task_timeout", None);
    let _ = crate::output::capture(shared, key);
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

fn fail_strict(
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
}

/// A task that set a model cannot continue on its named provider: fail it
/// instead of running anywhere else. Records the reason as a
/// `MODEL_PIN_EVENT` on `run_id`, or on a finished marker run when it never
/// started.
fn fail_model_pin(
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
            let _ = shared.db.insert_event(id, MODEL_PIN_EVENT, &detail);
        }
        None => {
            if let Ok(id) = shared.db.start_run(key, &task.provider_hint, "") {
                let _ = shared.db.insert_event(id, MODEL_PIN_EVENT, &detail);
                let _ = shared.db.finish_run(id, MODEL_PIN_EVENT, None);
            }
        }
    }
    let _ = shared.db.set_status(key, "failed");
    let _ = crate::output::capture_with(shared, key, Some(&text));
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
            let _ = shared.db.insert_event(id, "arm_unavailable", &detail);
        }
        None => {
            let provider = task.provider.clone().unwrap_or_else(|| "atr".into());
            if let Ok(id) = shared.db.start_run(key, &provider, "") {
                let _ = shared.db.insert_event(id, "arm_unavailable", &detail);
                let _ = shared.db.finish_run(id, "arm_unavailable", None);
            }
        }
    }
    let _ = shared.db.set_status(key, "failed");
    let _ = crate::output::capture(shared, key);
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
fn park_multi_class(shared: &Shared, cfg: &Config, task: &crate::db::Task, names: &[String]) {
    let reason = crate::config::one_class_label_reason(names);
    tracing::warn!(task = %task.key, "{reason}");
    let _ = shared.db.set_task_result(&task.key, &reason, "", None);
    let _ = shared.db.set_status(&task.key, "needs_attention");
    notify_run(shared, cfg, notify::Event::NeedsAttention, &reason, task);
    notify_held_dependents(shared, cfg, &task.key, task.shadow);
    if task.role == crate::compare::ARM_ROLE {
        crate::compare::after_arm(shared, &task.key);
    }
}

fn task_over_cap(db: &Db, cfg: &Config, key: &str) -> Result<bool> {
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

fn order_runnable(shared: &Shared) -> Result<Vec<String>> {
    let cfg = shared.config.read().unwrap().clone();
    let keys = shared.db.runnable_keys()?;
    let last_provider = shared.db.latest_finished_provider().ok().flatten();
    let clock = Clock::system();
    let mut scored: Vec<(i32, u8, String, String)> = Vec::new();
    for key in keys {
        let Some(task) = shared.db.get_task(&key)? else {
            continue;
        };
        let pref = task.provider.clone().filter(|s| !s.is_empty());
        let in_window = pref.as_ref().is_some_and(|p| {
            cfg.provider(p)
                .is_some_and(|prov| last_run_in_window(&shared.db, &key, prov, &clock))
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

fn last_run_in_window(db: &Db, key: &str, provider: &Provider, clock: &Clock) -> bool {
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

/// Why `pick_provider` returned nothing, when a strict class list is the cause.
struct Pick {
    provider: Option<Provider>,
    /// Set only for a strict class list. Visible on a waiting task and on
    /// the failover failure line.
    strict_reason: Option<String>,
    /// Every name on the strict list has been tried, or none of them can run.
    strict_exhausted: bool,
}

pub fn pick_provider(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Result<Option<Provider>> {
    Ok(pick_detail(cfg, db, inflight, task, clock)?.provider)
}

/// Short reason when a strict class list is why this task has no provider.
/// Empty when a provider is available, or when the wait is for something else.
pub fn strict_wait_reason(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Option<String> {
    let pick = pick_detail(cfg, db, inflight, task, clock).ok()?;
    if pick.provider.is_some() {
        return None;
    }
    pick.strict_reason
}

fn pick_detail(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    clock: &Clock,
) -> Result<Pick> {
    let tried = task
        .tried
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();

    let needs = crate::task::task_needs(&task.needs, &task.labels);
    if waiting_for_desktop(cfg, &needs) {
        tracing::debug!(task = %task.key, "desktop task waiting for an unlocked graphical session");
        return Ok(Pick::none());
    }
    let capable = |p: &Provider| provider_has(p, &needs);
    let class = cfg.label_policy(&task.labels);

    // Strict pin (compare arm, or a task that set a model): only that provider,
    // ever. Busy, cooling, degraded or over quota means wait; disabled/missing
    // is failed by the dispatcher. An explicit model pin wins over a class list,
    // even when that provider is outside the list.
    if strictly_pinned(task) {
        let Some(name) = strict_provider(task) else {
            return Ok(Pick::none());
        };
        // A model pin never fails over, so `tried` can only be a leftover from
        // soft runs before the model was set.
        if task.pin_strict && tried.contains(&name) {
            return Ok(Pick::none());
        }
        let Some(p) = cfg.provider(name).filter(|p| capable(p)) else {
            return Ok(Pick::none());
        };
        // A stall retry resumes on the same provider despite the degraded
        // mark it just set, exactly like a soft-pinned task.
        let resuming = task.stall_retries > 0 || (task.pin_strict && task.session_id.is_some());
        return Ok(match unavailable(cfg, p, db, inflight, resuming, clock)? {
            None => Pick::use_provider(p.clone()),
            Some(_) => Pick::none(),
        });
    }

    // Telegram assistant with `[telegram.assistant] providers`: the first
    // listed provider that is usable right now; wait while a listed one is
    // only busy/cooling; fall through when none of them can ever run.
    // A per-chat `/assistant` pin or `@provider` hint wins over the list.
    // This list is unchanged by class labels.
    if crate::telegram::is_assistant_key(&task.key)
        && task.provider_hint.is_empty()
        && !cfg.telegram.assistant.providers.is_empty()
    {
        match list_pick(
            cfg,
            db,
            inflight,
            &tried,
            clock,
            &cfg.telegram.assistant.providers,
            |_| true,
        )? {
            ListPick::Use(p) => return Ok(Pick::use_provider(*p)),
            ListPick::Wait => return Ok(Pick::none()),
            ListPick::NoneUsable => {}
        }
    }

    let mut prefers = Vec::new();
    if crate::plan::is_driver_role(&task.role) {
        if let Some(d) = cfg.driver_name() {
            prefers.push(d);
        }
    }
    if let Some(pref) = task.provider.as_deref() {
        if !prefers.iter().any(|p| p == pref) {
            prefers.push(pref.to_string());
        }
    }
    if !task.provider_hint.is_empty() && !prefers.iter().any(|p| p == &task.provider_hint) {
        prefers.push(task.provider_hint.clone());
    }
    // A soft hint or driver role outside a strict class list would leave the
    // list, so it is skipped. One inside the list may still win. A strict
    // model pin was already handled above and always wins.
    if class.is_strict_list() {
        if let Some(names) = &class.providers {
            prefers.retain(|p| names.iter().any(|n| n == p));
        }
    }

    // TUI session list is a fallback after the class list, before the
    // global `[[provider]]` order.
    let tui_list = crate::tui::is_tui_key(&task.key) && !cfg.tui.providers.is_empty();

    for pref in &prefers {
        if tried.contains(&pref.as_str()) {
            continue;
        }
        if let Some(p) = cfg.provider(pref).filter(|p| capable(p)) {
            let is_existing = task.provider.as_deref() == Some(p.name.as_str());
            if let Some(reason) = unavailable(cfg, p, db, inflight, is_existing, clock)? {
                if reason == "full" {
                    // The preferred provider is at max_parallel. A strict class
                    // list still must not fall through to an unlisted provider.
                    if class.is_strict_list() {
                        return Ok(class_block(&class, false));
                    }
                    return Ok(Pick::none());
                }
            } else {
                return Ok(Pick::use_provider(p.clone()));
            }
        }
    }

    if let Some(names) = class.providers.as_ref().filter(|n| !n.is_empty()) {
        match list_pick(cfg, db, inflight, &tried, clock, names, |p| capable(p))? {
            ListPick::Use(p) => return Ok(Pick::use_provider(*p)),
            ListPick::Wait if class.is_strict_list() => {
                return Ok(class_block(&class, false));
            }
            ListPick::Wait => return Ok(Pick::none()),
            ListPick::NoneUsable if class.is_strict_list() => {
                return Ok(class_block(&class, true));
            }
            ListPick::NoneUsable => {}
        }
    }

    if tui_list {
        match list_pick(cfg, db, inflight, &tried, clock, &cfg.tui.providers, |_| {
            true
        })? {
            ListPick::Use(p) => return Ok(Pick::use_provider(*p)),
            ListPick::Wait => return Ok(Pick::none()),
            ListPick::NoneUsable => {}
        }
    }

    for p in &cfg.providers {
        if tried.contains(&p.name.as_str()) || !capable(p) {
            continue;
        }
        if unavailable(cfg, p, db, inflight, false, clock)?.is_some() {
            continue;
        }
        return Ok(Pick::use_provider(p.clone()));
    }
    Ok(Pick::none())
}

impl Pick {
    fn none() -> Self {
        Self {
            provider: None,
            strict_reason: None,
            strict_exhausted: false,
        }
    }

    fn use_provider(provider: Provider) -> Self {
        Self {
            provider: Some(provider),
            strict_reason: None,
            strict_exhausted: false,
        }
    }
}

fn class_block(class: &crate::config::LabelPolicy, exhausted: bool) -> Pick {
    let line = class
        .list_line()
        .unwrap_or_else(|| "class list".to_string());
    let strict_reason = Some(if exhausted {
        format!("no provider left in {line}")
    } else {
        format!("waiting on {line}")
    });
    Pick {
        provider: None,
        strict_reason,
        strict_exhausted: exhausted,
    }
}

enum ListPick {
    Use(Box<Provider>),
    Wait,
    NoneUsable,
}

/// Walk an ordered provider list, skipping `tried` ones.
/// `capable` filters the class list (`needs:`). Assistant and TUI lists pass
/// a filter that accepts every provider, which is today's behaviour.
fn list_pick<F>(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    tried: &[&str],
    clock: &Clock,
    names: &[String],
    capable: F,
) -> Result<ListPick>
where
    F: Fn(&Provider) -> bool,
{
    let mut can_wait = false;
    for name in names {
        if tried.contains(&name.as_str()) {
            continue;
        }
        let Some(p) = cfg.provider(name) else {
            continue;
        };
        if !capable(p) {
            continue;
        }
        match unavailable(cfg, p, db, inflight, false, clock)? {
            None => return Ok(ListPick::Use(Box::new(p.clone()))),
            Some("disabled") | Some("missing-cli") => {}
            Some(reason) => {
                tracing::debug!(provider = %p.name, reason, "listed provider skipped");
                can_wait = true;
            }
        }
    }
    Ok(if can_wait {
        ListPick::Wait
    } else {
        ListPick::NoneUsable
    })
}

/// First name in `names` that is usable now, or the first still-enabled one
/// when every listed provider is only busy/cooling.
pub fn listed_provider_now(shared: &Shared, names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    let cfg = shared.config.read().unwrap().clone();
    let inflight = shared.inflight.lock().unwrap().clone();
    match list_pick(
        &cfg,
        &shared.db,
        &inflight,
        &[],
        &Clock::system(),
        names,
        |_| true,
    ) {
        Ok(ListPick::Use(p)) => Some(p.name),
        Ok(ListPick::Wait) => names
            .iter()
            .find(|n| {
                cfg.provider(n).is_some_and(|p| {
                    shared
                        .db
                        .enabled_override(&p.name)
                        .ok()
                        .flatten()
                        .unwrap_or(p.enabled)
                })
            })
            .cloned(),
        _ => None,
    }
}

/// The provider a new Telegram assistant turn would use right now (for the
/// "working…" message): `providers` list, else the single `provider` pin,
/// else `None` (first available, decided at dispatch).
pub fn assistant_provider_now(shared: &Shared) -> Option<String> {
    let cfg = shared.config.read().unwrap().clone();
    let ast = &cfg.telegram.assistant;
    if !ast.providers.is_empty() {
        return listed_provider_now(shared, &ast.providers);
    }
    let pin = ast.provider.trim();
    (!pin.is_empty()).then(|| pin.to_string())
}

/// Provider lists every capability the task needs.
pub fn provider_has(p: &Provider, needs: &[String]) -> bool {
    needs.iter().all(|n| p.capabilities.iter().any(|c| c == n))
}

/// A `desktop` task must wait while no logged-in, unlocked graphical session
/// is available.
fn waiting_for_desktop(cfg: &Config, needs: &[String]) -> bool {
    needs.iter().any(|n| n == "desktop") && !crate::desktop::session_ready(&cfg.desktop_check)
}

fn log_skips(
    shared: &Shared,
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    task: &crate::db::Task,
    chosen: &Provider,
    clock: &Clock,
) {
    if task.provider.as_deref() == Some(chosen.name.as_str()) {
        return;
    }
    for p in &cfg.providers {
        if p.name == chosen.name {
            break;
        }
        let reason = match unavailable(cfg, p, db, inflight, false, clock) {
            Ok(Some(r)) => r,
            _ => continue,
        };
        if reason == "quota" || reason == "limit" || reason == "cooldown" {
            tracing::info!(
                provider = %p.name,
                reason,
                task = %task.key,
                overflow = %chosen.name,
                "skipping provider"
            );
            if reason == "quota" {
                notify_run(
                    shared,
                    cfg,
                    notify::Event::QuotaSkip,
                    &format!(
                        "quota skip {} task={} overflow={}",
                        p.name, task.key, chosen.name
                    ),
                    task,
                );
            }
        }
    }
}

/// Why `p` cannot take a new task right now (`full`, `disabled`, …).
pub fn provider_skip_reason(
    cfg: &Config,
    p: &Provider,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    existing: bool,
    clock: &Clock,
) -> Result<Option<&'static str>> {
    unavailable(cfg, p, db, inflight, existing, clock)
}

fn unavailable(
    cfg: &Config,
    p: &Provider,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    existing: bool,
    clock: &Clock,
) -> Result<Option<&'static str>> {
    let enabled = db
        .enabled_override(&p.name)
        .ok()
        .flatten()
        .unwrap_or(p.enabled);
    if !enabled {
        return Ok(Some("disabled"));
    }
    if !p.cli.exists() {
        return Ok(Some("missing-cli"));
    }
    let n = live_provider_count(db, inflight, &p.name);
    if n >= p.max_parallel {
        return Ok(Some("full"));
    }
    if p.is_ollama() {
        let same_model = live_ollama_same_model(cfg, db, inflight, &p.model);
        if same_model >= 1 {
            return Ok(Some("full"));
        }
    }
    if existing {
        return Ok(None);
    }
    let (cooling, degraded) = db.provider_blocked(&p.name)?;
    if cooling || crate::quota::limit_reset_active(db, &p.name, clock)? {
        return Ok(Some("limit"));
    }
    if degraded {
        return Ok(Some("degraded"));
    }
    if crate::quota::over_quota(db, p, clock)? {
        return Ok(Some("quota"));
    }
    Ok(None)
}

/// Use the task's model override on the provider it named. The pin keeps the
/// task there; the name check guards the id against any other provider.
pub fn apply_task_model(provider: &mut Provider, task: &crate::db::Task) {
    let model = task.model_override.as_str();
    if model.is_empty() {
        return;
    }
    if provider.name != task.provider_hint {
        tracing::info!(
            task = %task.key,
            provider = %provider.name,
            wanted = %task.provider_hint,
            "model override not applied; task is on another provider"
        );
        return;
    }
    if !crate::task::model_allowed(&provider.kind, model) {
        tracing::warn!(task = %task.key, provider = %provider.name, %model, "ignoring unusable model override");
        return;
    }
    provider.model = model.to_string();
}

fn apply_task_agent(provider: &mut Provider, agent: &str) {
    let agent = agent.trim();
    if agent.is_empty() || !crate::deny::agent_supported(&provider.kind) {
        return;
    }
    if provider
        .extra_args
        .windows(2)
        .any(|w| w[0] == "--agent" && w[1] == agent)
    {
        return;
    }
    provider.extra_args.push("--agent".into());
    provider.extra_args.push(agent.to_string());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StallFollowup {
    Done,
    Failover,
}

pub(crate) fn stall_hang_text(key: &str, provider: &str) -> String {
    format!("stalled {key} provider={provider} (CLI hang / heartbeat)")
}

pub(crate) fn cap_resume_text(
    key: &str,
    provider: &str,
    after: Duration,
    n: u32,
    max: u32,
) -> String {
    format!(
        "cap reached {key} provider={provider} after {}, resuming same session ({n}/{max})",
        crate::duration::format_duration(after)
    )
}

pub(crate) fn cap_exhausted_text(key: &str, n: u32, max: u32, next: &str) -> String {
    format!("cap reached {key}, same-session retries exhausted ({n}/{max}), {next}")
}

pub(crate) fn cap_exhausted_next_action(overflow: bool, pinned: bool, provider: &str) -> String {
    if overflow {
        "overflowing to next provider".into()
    } else if pinned {
        format!("not overflowing pinned provider={provider}; marking needs_attention")
    } else {
        "not overflowing; marking needs_attention".into()
    }
}

/// Assistant stalls fail only that chat's run. They must not mark the
/// provider degraded or retry/failover (that would stall every other task).
fn record_stall(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    provider: &Provider,
    run_id: i64,
    assistant: bool,
    shadow: bool,
) -> Result<StallFollowup> {
    if assistant {
        shared.db.set_status(key, "failed")?;
        tracing::warn!(
            task = %key,
            provider = %provider.name,
            "assistant task stalled; not degrading provider"
        );
        return Ok(StallFollowup::Done);
    }
    shared.db.unconsume_run(run_id)?;
    notify_run_key(
        shared,
        cfg,
        notify::Event::Stalled,
        &stall_hang_text(key, &provider.name),
        key,
        shadow,
    );
    let retries = shared
        .db
        .get_task(key)?
        .map(|t| t.stall_retries)
        .unwrap_or(0);
    shared.db.set_degraded_until(
        &provider.name,
        Some(&cooldown_rfc3339(provider.degraded_after_stall)),
    )?;
    if retries < i64::from(provider.health.stall_resumes) {
        shared.db.set_stall_retries(key, retries + 1)?;
        shared.db.set_status(key, "queued")?;
        tracing::info!(
            task = %key,
            retries = retries + 1,
            max = provider.health.stall_resumes,
            "retrying same session after stall"
        );
        Ok(StallFollowup::Done)
    } else {
        shared.db.set_cooldown(
            &provider.name,
            &cooldown_rfc3339(provider.health.unhealthy_cooldown),
        )?;
        Ok(StallFollowup::Failover)
    }
}

/// Run wall-clock cap (`run_timeout`): resume the same session, never a stall
/// alert, never a usage `limit` cooldown. Overflow is optional.
fn record_cap_hit(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    provider: &Provider,
    run_id: i64,
    assistant: bool,
    shadow: bool,
) -> Result<StallFollowup> {
    if assistant {
        shared.db.set_status(key, "failed")?;
        tracing::warn!(
            task = %key,
            provider = %provider.name,
            "assistant task hit run wall-clock cap; not degrading provider"
        );
        return Ok(StallFollowup::Done);
    }
    shared.db.unconsume_run(run_id)?;
    let mut task = shared.db.get_task(key)?.unwrap_or_default();
    if task.key.is_empty() {
        task.key = key.to_string();
    }
    task.shadow = shadow;
    let policy = cfg.cap_policy(&task, provider);
    let retries = task.stall_retries;
    let max = policy.stall_resumes;
    if retries < i64::from(max) {
        let n = u32::try_from(retries + 1).unwrap_or(u32::MAX);
        shared.db.set_stall_retries(key, retries + 1)?;
        shared.db.set_status(key, "queued")?;
        notify_run(
            shared,
            cfg,
            notify::Event::CapReached,
            &cap_resume_text(key, &provider.name, policy.run_timeout, n, max),
            &task,
        );
        tracing::info!(
            task = %key,
            provider = %provider.name,
            retries = n,
            max,
            reason = crate::config::WALL_CLOCK_CAP_REASON,
            "retrying same session after run wall-clock cap"
        );
        return Ok(StallFollowup::Done);
    }
    let pinned = crate::task::pinned_provider(&task);
    let overflow = policy.overflow_on_cap && !strictly_pinned(&task);
    let n = u32::try_from(retries).unwrap_or(u32::MAX);
    let next = if strictly_pinned(&task) {
        format!("strict pin on {}; marking failed", provider.name)
    } else {
        cap_exhausted_next_action(overflow, pinned, &provider.name)
    };
    notify_run(
        shared,
        cfg,
        notify::Event::CapReached,
        &cap_exhausted_text(key, n, max, &next),
        &task,
    );
    tracing::info!(
        task = %key,
        provider = %provider.name,
        retries = n,
        max,
        reason = crate::config::WALL_CLOCK_CAP_REASON,
        overflow,
        "run wall-clock cap retries exhausted"
    );
    if overflow || strictly_pinned(&task) {
        Ok(StallFollowup::Failover)
    } else {
        let msg = format!(
            "run wall-clock cap exceeded after {} (retries {n}/{max}); {next}",
            crate::duration::format_duration(policy.run_timeout)
        );
        let _ = shared.db.set_task_result(key, &msg, "", None);
        shared.db.set_status(key, "needs_attention")?;
        Ok(StallFollowup::Done)
    }
}

async fn run_claimed(shared: Arc<Shared>, key: String, mut provider: Provider) -> Result<()> {
    let cfg = shared.config.read().unwrap().clone();
    let assistant = crate::telegram::is_assistant_key(&key);
    if assistant {
        provider =
            crate::telegram::apply_assistant_timeout(&provider, cfg.telegram.assistant.timeout);
    }
    if crate::tui::is_tui_key(&key) {
        crate::tui::apply_session_model(&mut provider, &shared.db, &key);
    }
    crate::tui::sanitize_spawn_model(&mut provider);
    if crate::tui::is_tui_key(&key) {
        crate::tui::apply_session_knobs(&mut provider, &shared.db, &key);
    }
    let task = shared
        .db
        .get_task(&key)?
        .ok_or_else(|| anyhow::anyhow!("task {key} vanished"))?;
    let pending = shared.db.pending_messages(&key)?;
    if pending.is_empty() {
        shared.db.set_status(&key, "waiting")?;
        return Ok(());
    }
    apply_task_model(&mut provider, &task);
    if let Ok(agent) = shared.db.task_agent(&key) {
        apply_task_agent(&mut provider, &agent);
    }
    if !assistant {
        let policy = cfg.cap_policy(&task, &provider);
        provider.run_timeout = policy.run_timeout;
    }

    crate::reported::refresh_grok_billing(&shared.db, &provider, &Clock::system())
        .await
        .ok();
    let already_on = shared.db.task_session(&key, &provider.name)?.is_some();
    if !already_on && crate::quota::over_quota(&shared.db, &provider, &Clock::system())? {
        shared.db.set_status(&key, "queued")?;
        shared.kick.notify_waiters();
        return Ok(());
    }
    if assistant {
        let (s2, k2, p2) = (shared.clone(), key.clone(), provider.name.clone());
        let _ =
            tokio::task::spawn_blocking(move || crate::telegram::assistant_started(&s2, &k2, &p2))
                .await;
    }

    let entry = cfg.repo_for_task(&task);
    let ws_kind = crate::task::WorkspaceKind::parse(&task.workspace_kind)
        .unwrap_or_else(|_| crate::task::infer_workspace_kind(task.repo.as_deref().unwrap_or("")));
    let output_kind =
        crate::task::OutputKind::parse(&task.output_kind).unwrap_or(crate::task::OutputKind::Reply);
    let repo = if task.shadow {
        shadow_source_repo(&cfg, &task).await?
    } else {
        task.repo
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| entry.as_ref().map(|e| e.path.clone()))
            .unwrap_or_else(|| cfg.repo_path.clone())
    };
    let branch_prefix = entry
        .as_ref()
        .map(|e| {
            if e.branch_prefix.is_empty() {
                cfg.worktree_branch_prefix.clone()
            } else {
                e.branch_prefix.clone()
            }
        })
        .unwrap_or_else(|| cfg.worktree_branch_prefix.clone());
    let base_branch = crate::output::base_branch(&cfg, &task);
    let wt = match ws_kind {
        crate::task::WorkspaceKind::None => {
            worktree::ensure_none_workspace(&cfg.worktree_root, &key)?
        }
        crate::task::WorkspaceKind::Dir => {
            let path = if repo.as_os_str().is_empty() {
                anyhow::bail!("dir workspace for {key} has no path");
            } else {
                repo.clone()
            };
            worktree::ensure_dir_workspace(&path)?
        }
        crate::task::WorkspaceKind::Git => {
            if !worktree::is_git_repo(&repo) && repo.as_os_str().is_empty() {
                anyhow::bail!("git workspace for {key} has no repo path");
            }
            // Compare arms get their own worktree (never a pool slot), and a
            // promoted compare parent keeps the winner's tree.
            // Never reuse an answer-only `_none` scratch path as a git tree.
            let own_tree = task.worktree.as_deref().filter(|w| {
                !task.compare_decision.is_empty()
                    && std::path::Path::new(w).exists()
                    && !worktree::is_none_workspace(std::path::Path::new(w))
            });
            if let Some(w) = own_tree {
                std::path::PathBuf::from(w)
            } else if task.role == crate::compare::ARM_ROLE {
                worktree::ensure_worktree(
                    &repo,
                    &cfg.worktree_root,
                    &key,
                    &branch_prefix,
                    &base_branch,
                )?
            } else if cfg.cache.worktree_pool {
                let existing_wt = task.worktree.as_deref().filter(|w| {
                    !w.is_empty() && !worktree::is_none_workspace(std::path::Path::new(w))
                });
                let inflight_keys: Vec<String> =
                    shared.inflight.lock().unwrap().keys().cloned().collect();
                let Some((slot, dest)) = prepare_pool_slot(
                    &shared.db,
                    &cfg.worktree_root,
                    &repo,
                    &provider.name,
                    &key,
                    existing_wt.map(std::path::Path::new),
                    provider.max_parallel.max(1),
                    &inflight_keys,
                )?
                else {
                    tracing::info!(
                        task = %key,
                        provider = %provider.name,
                        "worktree slots full; waiting"
                    );
                    let _ = shared.db.set_status(&key, "queued");
                    return Ok(());
                };
                // Same task/session (stall retry, resume, fork, follow-up):
                // reuse the tree as-is, including detached HEAD. Reset only
                // when this slot is going to a different task.
                let keep = worktree::keep_pool_worktree(&dest, &key, &branch_prefix, existing_wt);
                worktree::acquire_pool_worktree(
                    &repo,
                    &cfg.worktree_root,
                    &provider.name,
                    slot,
                    &key,
                    &branch_prefix,
                    &base_branch,
                    !keep,
                    false,
                )?
            } else {
                worktree::ensure_worktree(
                    &repo,
                    &cfg.worktree_root,
                    &key,
                    &branch_prefix,
                    &base_branch,
                )?
            }
        }
    };
    // Compare arms are hardened like shadow runs (no push, gh wrapper), but
    // in their own worktree config: they share the user's repo.
    let hardened = task.shadow || task.role == crate::compare::ARM_ROLE;
    if task.shadow {
        worktree::ensure_shadow_no_push(&wt)?;
    } else if hardened {
        worktree::ensure_worktree_no_push(&wt)?;
    }
    shared.db.set_worktree(&key, &wt.display().to_string())?;
    if spawn_workspace_changed(task.worktree.as_deref(), &wt) {
        let _ = shared
            .db
            .set_provider_session(&key, Some(&provider.name), None);
    }
    crate::intake::materialize_attachments(&cfg.state_db, &key, &wt)?;

    if task.role == "plan" {
        crate::plan::apply_plan_args(&mut provider, cfg.planner.max_turns);
    }

    let run_id = match shared.db.try_start_run(
        &key,
        &provider.name,
        &provider.model,
        provider.max_parallel.max(1),
    )? {
        Some(id) => id,
        None => {
            tracing::info!(
                task = %key,
                provider = %provider.name,
                "provider at limit; waiting"
            );
            let _ = shared.db.release_pool_slots(&key);
            let _ = shared.db.set_status(&key, "queued");
            return Ok(());
        }
    };
    let turn_id = shared.db.start_turn(run_id, &key)?;
    let (mut session, new_session) = ensure_session(&shared.db, &key, &provider)?;
    let fork_from = grok_fork_from(
        &shared.db,
        &key,
        &provider,
        new_session,
        &pending,
        session.as_deref(),
    )?;
    if let Some(old) = &fork_from {
        let new_id = new_session_uuid();
        session = Some(new_id.clone());
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), Some(&new_id))?;
        tracing::info!(task = %key, from = %old, to = %new_id, "forked grok session");
    }
    if let Some(sid) = &session {
        shared.db.set_run_session(run_id, sid)?;
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), Some(sid))?;
    } else {
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), None)?;
    }
    let ids: Vec<i64> = pending.iter().map(|m| m.id).collect();
    shared.db.mark_consumed(&ids, run_id)?;

    let prompt_override = entry.as_ref().and_then(|e| {
        if e.system_prompt_file.as_os_str().is_empty() {
            None
        } else {
            Some(e.system_prompt_file.as_path())
        }
    });
    let mut prefix = prompt::assemble_stable_with(&cfg, &provider, &repo, prompt_override);
    if assistant {
        // telegram agent: name and persona stay in the stable prefix (no-op when off).
        crate::telegram::extend_assistant_prefix(&cfg, &mut prefix);
    }
    let prefix_hash = prompt::hash_prefix(&prefix);
    if let Some(sid) = session.as_deref() {
        if let Ok(Some(prev)) = shared.db.last_prefix_hash(sid, &provider.name, run_id) {
            if prev != prefix_hash {
                tracing::warn!(
                    task = %key,
                    provider = %provider.name,
                    session = %sid,
                    old = %prev,
                    new = %prefix_hash,
                    "cache prefix hash changed for this session; prompt cache will miss"
                );
            }
        }
    }
    let _ = shared.db.set_run_prefix_hash(run_id, &prefix_hash);
    let mut bodies: Vec<String> = pending.into_iter().map(|m| m.body).collect();
    let prior: Vec<_> = shared
        .db
        .list_runs(Some(&key))?
        .into_iter()
        .filter(|r| r.id != run_id)
        .collect();
    if let Some(preamble) = prompt::turn_preamble(prior.last().and_then(|r| r.outcome.as_deref())) {
        bodies.insert(0, preamble.to_string());
    }
    let switching = prior
        .last()
        .map(|r| r.provider != provider.name)
        .unwrap_or(false);
    let cannot_resume = !prior.is_empty() && (new_session || session.is_none());
    let pending_h = task.handoff.as_deref().filter(|s| !s.is_empty());
    let handoff_text = if crate::handoff::needs_handoff(pending_h, switching, cannot_resume) {
        if let Some(existing) = pending_h {
            Some(existing.to_string())
        } else {
            let last = prior.last();
            crate::handoff::build_for_switch(
                &cfg,
                &shared.db,
                &key,
                &task,
                &wt,
                last.map(|r| r.provider.as_str()).unwrap_or("unknown"),
                last.and_then(|r| r.outcome.as_deref()).unwrap_or("unknown"),
                None,
                last.map(|r| r.id),
            )
            .ok()
        }
    } else {
        None
    };
    if let Some(h) = &handoff_text {
        let _ = shared.db.set_run_handoff(run_id, h);
    }
    let dir_workspace = ws_kind == crate::task::WorkspaceKind::Dir;
    let files_dir = runner::runtime_files_dir(&cfg.state_db, &key, &wt, dir_workspace);
    let checklist = if cfg.checklist.enabled && !dir_workspace {
        crate::checklist::load(&wt, cfg.checklist.max_bytes)
    } else {
        None
    };
    let resume_delta = !new_session && session.is_some() && !switching && !cannot_resume;
    let repo_label = prompt::repo_label(entry.as_ref().map(|e| e.github.as_str()), &repo, &wt);
    let has_slot = provider.kind == "codex" || !provider.system_prompt_flag.is_empty();
    let mut rendered = if resume_delta {
        prompt::render_resume(&bodies, handoff_text.as_deref())
    } else if has_slot {
        prompt::render_variable(
            &key,
            &wt,
            &repo_label,
            task.issue,
            &cfg.shell_command_timeout_raw,
            handoff_text.as_deref(),
            &bodies,
            task.shadow,
            cfg.checklist.enabled && !assistant,
            checklist.as_deref(),
        )
    } else {
        prompt::render(
            &prefix,
            &key,
            &wt,
            &repo_label,
            task.issue,
            &cfg.shell_command_timeout_raw,
            handoff_text.as_deref(),
            &bodies,
            task.shadow,
            cfg.checklist.enabled && !assistant,
            checklist.as_deref(),
        )
    };
    if !resume_delta {
        if let Some(note) =
            crate::task::workspace_note(ws_kind, &wt.display().to_string(), output_kind)
        {
            rendered = crate::task::insert_before_messages(&rendered, &note);
        }
        if task.check_only && task.role != "plan" {
            rendered =
                crate::task::insert_before_messages(&rendered, crate::task::check_only_note());
        }
        if let Some(block) = crate::proof_scope::injection_for_task(&task) {
            rendered = crate::task::insert_before_messages(&rendered, &block);
        }
        // Repo lessons go in the per-task tail (never the cached prefix), on
        // first runs only, and never for plan/review/reflect or the assistant.
        if let Some((block, ids)) = crate::lessons::block_for_task(
            &cfg,
            &shared.db,
            &task,
            assistant,
            ws_kind == crate::task::WorkspaceKind::Git,
        ) {
            rendered = crate::task::insert_before_messages(&rendered, &block);
            let _ = shared.db.record_lessons_injected(run_id, &ids);
        }
    }
    // telegram agent: memory and live status go after VARIABLE_MARKER (no-op when off).
    if assistant && cfg.telegram.agent.enabled {
        let tail = crate::tgagent::variable_tail(&shared);
        if !tail.is_empty() {
            if resume_delta {
                if !rendered.ends_with('\n') {
                    rendered.push('\n');
                }
                rendered.push_str(&tail);
                rendered.push('\n');
            } else {
                rendered = crate::task::insert_before_messages(&rendered, &tail);
            }
        }
    }
    if assistant {
        rendered.push('\n');
        rendered.push_str(&crate::telegram::assistant_snapshot(&shared).await);
    }
    if task.role == "plan" {
        rendered = crate::plan::plan_prompt(&rendered);
    }
    let _ = shared.db.set_handoff(&key, None);

    let pid_slot = Arc::new(Mutex::new(None));
    {
        let mut map = shared.inflight.lock().unwrap();
        if let Some(slot) = map.get_mut(&key) {
            slot.run_id = run_id;
            slot.kill = pid_slot.clone();
            slot.provider = provider.name.clone();
            slot.shadow = task.shadow;
        } else {
            map.insert(
                key.clone(),
                InFlight {
                    provider: provider.name.clone(),
                    pid: 0,
                    run_id,
                    kill: pid_slot.clone(),
                    shadow: task.shadow,
                },
            );
        }
    }

    notify_run(
        &shared,
        &cfg,
        notify::Event::Start,
        &format!("start {key} provider={}", provider.name),
        &task,
    );

    let path_prepend = {
        let wrapper = cfg.telegram.deny.wrapper && crate::deny::applies(&cfg, &task);
        if hardened || wrapper {
            let bin = if hardened {
                let bin = wt.join(".atr").join("bin");
                crate::shadow::write_gh_wrapper(&bin).ok();
                bin
            } else {
                crate::deny::wrapper_dir(&cfg.state_db)
            };
            if wrapper {
                let _ = crate::deny::write_wrappers(&bin);
            }
            Some(bin)
        } else {
            None
        }
    };
    let sys_path = files_dir.join("system.md");
    let attach_system = !resume_delta && has_slot;
    if attach_system {
        std::fs::create_dir_all(sys_path.parent().unwrap())?;
        std::fs::write(&sys_path, &prefix)?;
    }
    // Snapshot the main checkout so a run that escapes its worktree is
    // caught, whatever the agent's own sandboxing did. A no-shell provider's
    // result is then withheld; a provider with a shell only gets a warning.
    let main_guard =
        if ws_kind == crate::task::WorkspaceKind::Git && !assistant && !task.shadow && repo != wt {
            crate::output::main_checkout_snapshot(&repo)
        } else {
            None
        };
    let result = runner::run_cli(
        &shared.db,
        &cfg,
        &provider,
        &wt,
        &rendered,
        session.as_deref(),
        new_session,
        run_id,
        turn_id,
        &key,
        pid_slot.clone(),
        path_prepend.as_deref(),
        fork_from.as_deref(),
        if attach_system {
            Some(sys_path.as_path())
        } else {
            None
        },
        dir_workspace,
        &files_dir,
    )
    .await;

    if shared.db.run_outcome(run_id)?.as_deref() == Some("interrupted") {
        let reported = result.as_ref().ok().and_then(|r| r.session_id.clone());
        if let Some(sid) = &reported {
            let _ = shared
                .db
                .set_provider_session(&key, Some(&provider.name), Some(sid));
        }
        let resumable =
            interrupted_session_resumable(reported.as_deref(), session.as_deref(), new_session);
        if !resumable {
            // Nothing to resume: forget the session and hand this run's
            // messages to the next (fresh) run together with the new ones.
            let _ = shared
                .db
                .set_provider_session(&key, Some(&provider.name), None);
            shared.db.unconsume_run(run_id)?;
        }
        let _ = shared.db.finish_turn(turn_id, "interrupted");
        let next = if shared.db.pending_messages(&key)?.is_empty() {
            "waiting"
        } else {
            "queued"
        };
        shared.db.set_status(&key, next)?;
        tracing::info!(task = %key, resumable, next, "run interrupted; no provider cooldown");
        shared.kick.notify_waiters();
        return Ok(());
    }

    if shared.db.run_outcome(run_id)?.as_deref() == Some("cancelled") {
        let _ = shared.db.finish_turn(turn_id, "cancelled");
        if let Ok(r) = &result {
            if let Some(sid) = &r.session_id {
                let _ = shared
                    .db
                    .set_provider_session(&key, Some(&provider.name), Some(sid));
            }
        }
        tracing::info!(task = %key, "run was force-cancelled; no provider cooldown");
        if assistant {
            shared
                .inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&key);
            shared.kick.notify_waiters();
            let sh = Arc::clone(&shared);
            let k = key.clone();
            let _ = tokio::task::spawn_blocking(move || {
                crate::telegram::deliver_assistant_result(&sh, &k, run_id, "cancelled");
            })
            .await;
        }
        return Ok(());
    }

    let result = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(task = %key, "cli: {e:#}");
            shared.db.finish_run(run_id, "unavailable", None)?;
            shared.db.finish_turn(turn_id, "unavailable")?;
            shared.db.unconsume_run(run_id)?;
            shared.db.set_cooldown(
                &provider.name,
                &cooldown_rfc3339(provider.health.unhealthy_cooldown),
            )?;
            notify_run(
                &shared,
                &cfg,
                notify::Event::Fallback,
                &format!("fallback {key} {} (spawn)", provider.name),
                &task,
            );
            if hardened {
                let _ = crate::shadow::record_after_run(
                    &cfg,
                    &shared.db,
                    &key,
                    &wt,
                    &provider.name,
                    run_id,
                    "unavailable",
                    &crate::providers::UsageNumbers::default(),
                );
            }
            let result = runner::RunResult {
                outcome: "unavailable".into(),
                exit_code: None,
                session_id: None,
                usage: crate::providers::UsageNumbers::default(),
                usage_raw: Vec::new(),
                snippet: format!("{e:#}"),
                classified: Some(ErrorClass::Unavailable),
                stderr: String::new(),
            };
            handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
            if assistant {
                shared
                    .inflight
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                shared.kick.notify_waiters();
                let sh = Arc::clone(&shared);
                let k = key.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    crate::telegram::deliver_assistant_result(&sh, &k, run_id, "unavailable");
                })
                .await;
            }
            shared.kick.notify_waiters();
            return Ok(());
        }
    };

    if let Some(sid) = &result.session_id {
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), Some(sid))?;
    } else {
        let own = shared.db.task_session(&key, &provider.name)?;
        shared
            .db
            .set_provider_session(&key, Some(&provider.name), own.as_deref())?;
    }

    record_run_usage(
        &shared.db,
        run_id,
        Some(turn_id),
        &provider,
        &result,
        resume_delta,
    )?;

    if should_warn_low_cache(&shared.db, &key, result.session_id.as_deref())? {
        if let Some(ratio) = cache_hit_ratio(&provider.kind, &result.usage) {
            if ratio < cfg.cache_hit_warn_threshold {
                tracing::warn!(
                    provider = %provider.name,
                    task = %key,
                    hit = format!("{:.1}%", ratio * 100.0),
                    threshold = format!("{:.0}%", cfg.cache_hit_warn_threshold * 100.0),
                    "cache-hit ratio below threshold"
                );
            }
        }
    }

    shared
        .db
        .finish_run(run_id, &result.outcome, result.exit_code)?;
    shared.db.finish_turn(turn_id, &result.outcome)?;

    // Drop scratch files the agent left (test_*.py, run_tests.py, verify_*.md
    // at the root, …) and restore tracked docs it rewrote unasked (README.md
    // in sandbox PR #32) before the no-op check, verify, and commit, so they
    // never reach the PR or get collected by the verify command.
    // Only after a successful run: a stalled or failed run's files are what
    // the next provider's handoff describes. Shadow runs only measure.
    // Scoped by `[scratch] scope` (default: no-shell providers only).
    if cfg.scratch.applies_to(Some(&provider))
        && result.outcome == "success"
        && ws_kind == crate::task::WorkspaceKind::Git
        && !assistant
        && !task.shadow
        && !task.check_only
        && repo != wt
        && crate::worktree::is_git_repo(&wt)
    {
        let title = shared
            .db
            .get_task(&key)
            .ok()
            .flatten()
            .map(|t| t.title)
            .unwrap_or_else(|| task.title.clone());
        let c = crate::scratch::clean_for_task(&cfg, &shared.db, &key, &title, &wt);
        if !c.dropped.is_empty() {
            tracing::info!(
                task = %key,
                run = run_id,
                "dropped {} scratch file(s) the task did not ask for: {}",
                c.dropped.len(),
                c.dropped.join(", ")
            );
        }
        if !c.reverted.is_empty() {
            tracing::info!(
                task = %key,
                run = run_id,
                "reverted {} tracked docs file(s) the task did not ask for: {}",
                c.reverted.len(),
                c.reverted.join(", ")
            );
        }
    }

    // A worker run that "succeeded" but changed nothing (empty diff, no
    // usable suggestion, no answer) is a no-op, never reported as success.
    // check_only is the exception: no changes is `checked` (done). That
    // classification is for the worker only; a plan-role run must still
    // spawn the worker (which inherits check_only).
    let no_deliver: Option<String> = if result.outcome == "success"
        && !assistant
        && !task.shadow
        && task.role != "plan"
        && task.role != crate::compare::ARM_ROLE
    {
        let task_now = shared.db.get_task(&key)?.unwrap_or_else(|| task.clone());
        let text = crate::output::last_text(&shared, &key);
        crate::output::noop_reason(&cfg, &task_now, &text)
            .map(|why| crate::output::noop_report(&task_now, &why, &text))
    } else {
        None
    };
    let escaped: Option<String> = main_guard.as_deref().and_then(|before| {
        let after = crate::output::main_checkout_snapshot(&repo)?;
        let changed = crate::output::main_checkout_changes(before, &after);
        if changed.is_empty() {
            None
        } else if provider.has_shell() {
            // Agents with a shell (claude, codex, cursor, grok, OpenCode with
            // allow_shell) are trusted as in v0.1.34: a human or another
            // tool may be editing the main checkout at the same time, so
            // only warn instead of withholding the result.
            tracing::warn!(
                task = %key,
                run = run_id,
                "main checkout {} changed during the run (not blocking: provider {} has a shell): {}",
                repo.display(),
                provider.name,
                changed.join(", ")
            );
            None
        } else {
            let task_now = shared
                .db
                .get_task(&key)
                .ok()
                .flatten()
                .unwrap_or_else(|| task.clone());
            Some(crate::output::main_checkout_report(
                &task_now, &repo, &changed,
            ))
        }
    });
    // Both are "stop here, deliver nothing, needs attention"; an escape from
    // the worktree wins over a plain no-op. check_only + no file changes is
    // success (`checked`), not a no-op.
    let halt_outcome = if escaped.is_some() {
        "main_checkout_edit"
    } else {
        "no_op"
    };
    let check_only_ok = task.check_only
        && task.role != "plan"
        && result.outcome == "success"
        && escaped.is_none()
        && !assistant;
    let git_changed = check_only_ok
        && crate::worktree::is_git_repo(&wt)
        && (crate::output::has_uncommitted(&wt)
            || crate::output::commits_ahead(&wt, &base_branch) > 0);
    let noop = escaped.or(no_deliver);
    if noop.is_some() && !check_only_ok {
        shared.db.set_run_outcome(run_id, halt_outcome)?;
        shared.db.finish_turn(turn_id, halt_outcome)?;
    }

    let verify = if result.outcome == "success" && !assistant && noop.is_none() && !task.check_only
    {
        let task_now = shared.db.get_task(&key)?.unwrap_or_else(|| task.clone());
        Some(
            crate::verify::run(&cfg, &shared.db, &key, &repo, &wt, run_id, &task_now)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(task = %key, "verify: {e:#}");
                    crate::verify::VerifyRun {
                        skipped: false,
                        passed: false,
                        checks: vec![crate::db::VerifyCheck {
                            command: "(verify)".into(),
                            passed: false,
                            exit_code: -1,
                            duration_ms: 0,
                            output: format!("{e:#}"),
                            recorded: crate::db::now_rfc3339(),
                        }],
                        tests_modified: Vec::new(),
                        reason: None,
                    }
                }),
        )
    } else {
        None
    };

    let mut final_outcome = result.outcome.clone();
    if check_only_ok && git_changed {
        final_outcome = "check_only_modified".into();
    } else if check_only_ok {
        final_outcome = "checked".into();
    } else if noop.is_some() {
        final_outcome = halt_outcome.into();
    } else if result.outcome == "success" {
        let v = verify.as_ref().cloned().unwrap_or_default();
        if v.reason.as_deref() == Some("tests_modified") {
            final_outcome = "tests_modified".into();
            shared.db.set_run_outcome(run_id, "tests_modified")?;
            shared.db.finish_turn(turn_id, "tests_modified")?;
        } else if !v.skipped && !v.passed {
            final_outcome = "verify_failed".into();
            shared.db.set_run_outcome(run_id, "verify_failed")?;
            shared.db.finish_turn(turn_id, "verify_failed")?;
        }
    }
    if cfg.checklist.enabled {
        if let Some(text) = crate::checklist::load(&wt, cfg.checklist.max_bytes) {
            let _ = shared.db.set_run_checklist(run_id, &text);
        }
    }

    if result.outcome == "limit" {
        let _ = crate::quota::record_limit_for_run(
            &shared.db,
            &provider.name,
            &result,
            &Clock::system(),
        );
    }

    if hardened {
        let _ = crate::shadow::record_after_run(
            &cfg,
            &shared.db,
            &key,
            &wt,
            &provider.name,
            run_id,
            &final_outcome,
            &result.usage,
        );
    }

    let match_on = if check_only_ok && git_changed {
        "check_only_modified"
    } else if check_only_ok {
        "checked"
    } else if noop.is_some() {
        "no_op"
    } else {
        result.outcome.as_str()
    };
    match match_on {
        "checked" => {
            shared.db.set_run_outcome(run_id, "checked")?;
            shared.db.finish_turn(turn_id, "checked")?;
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            let _ = shared.db.set_degraded_until(&provider.name, None);
            let text = crate::output::last_text(&shared, &key);
            let diff = shared
                .db
                .get_task(&key)?
                .map(|t| t.result_diff)
                .unwrap_or_default();
            shared.db.set_task_result(&key, &text, &diff, None)?;
            finish_waiting(&shared, &cfg, &key, &provider.name, task.shadow)?;
        }
        "check_only_modified" => {
            shared.db.set_run_outcome(run_id, "check_only_modified")?;
            shared.db.finish_turn(turn_id, "check_only_modified")?;
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            let text = crate::output::last_text(&shared, &key);
            let report = crate::output::check_only_modified_report(&text);
            let diff = shared
                .db
                .get_task(&key)?
                .map(|t| t.result_diff)
                .unwrap_or_default();
            shared.db.set_task_result(&key, &report, &diff, None)?;
            shared.db.set_status(&key, "needs_attention")?;
            tracing::warn!(task = %key, "{report}");
            notify_run(&shared, &cfg, notify::Event::NeedsAttention, &report, &task);
        }
        "no_op" => {
            let report = noop.clone().unwrap_or_default();
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            let diff = shared
                .db
                .get_task(&key)?
                .map(|t| t.result_diff)
                .unwrap_or_default();
            shared.db.set_task_result(&key, &report, &diff, None)?;
            shared.db.set_status(&key, "needs_attention")?;
            tracing::warn!(task = %key, "{report}");
            notify_run(&shared, &cfg, notify::Event::NeedsAttention, &report, &task);
        }
        "success" => {
            shared.db.set_stall_retries(&key, 0)?;
            shared.db.clear_retry(&key)?;
            shared.db.set_tried(&key, None)?;
            let _ = shared.db.set_degraded_until(&provider.name, None);
            let v = verify.unwrap_or_default();
            if v.reason.as_deref() == Some("tests_modified") {
                shared.db.set_status(&key, "needs_attention")?;
                notify_run(
                    &shared,
                    &cfg,
                    notify::Event::NeedsAttention,
                    &format!("needs_attention {key} (tests_modified)"),
                    &task,
                );
            } else if !v.skipped && !v.passed {
                let retry = !task.shadow || cfg.shadow.verify_mode == ShadowVerifyMode::Retry;
                let used = shared
                    .db
                    .get_task(&key)?
                    .map(|t| t.verify_retries)
                    .unwrap_or(0);
                if retry && used < i64::from(cfg.verify.retries_for(&provider)) {
                    shared.db.set_verify_retries(&key, used + 1)?;
                    let body = v.failure_followup(cfg.verify.max_output_bytes);
                    shared.db.enqueue_message(&key, &body, "verify")?;
                    shared.db.set_status(&key, "queued")?;
                    notify_run(
                        &shared,
                        &cfg,
                        notify::Event::VerifyRetry,
                        &format!("verify retry {key} provider={}", provider.name),
                        &task,
                    );
                    shared.kick.notify_waiters();
                } else if retry {
                    shared.db.set_status(&key, "needs_attention")?;
                    notify_run(
                        &shared,
                        &cfg,
                        notify::Event::NeedsAttention,
                        &format!("needs_attention {key} (verify failed)"),
                        &task,
                    );
                } else {
                    shared.db.set_verify_retries(&key, 0)?;
                    let more = !shared.db.pending_messages(&key)?.is_empty();
                    shared
                        .db
                        .set_status(&key, if more { "queued" } else { "waiting" })?;
                    notify_run(
                        &shared,
                        &cfg,
                        notify::Event::Finished,
                        &format!(
                            "finished {key} provider={} (verify recorded)",
                            provider.name
                        ),
                        &task,
                    );
                    if more {
                        shared.kick.notify_waiters();
                    }
                }
            } else if task.role == "plan" {
                shared.db.set_verify_retries(&key, 0)?;
                finish_plan(&shared, &cfg, &key, &task, &result, run_id)?;
            } else {
                shared.db.set_verify_retries(&key, 0)?;
                match maybe_review(&shared, &cfg, &key, &task, &wt, assistant).await? {
                    ReviewAfter::Requeue => {
                        shared.db.set_status(&key, "queued")?;
                        shared.kick.notify_waiters();
                    }
                    ReviewAfter::Attention => {
                        shared.db.set_status(&key, "needs_attention")?;
                        notify_run(
                            &shared,
                            &cfg,
                            notify::Event::NeedsAttention,
                            &format!("needs_attention {key} (review)"),
                            &task,
                        );
                    }
                    ReviewAfter::Skip | ReviewAfter::Done => {
                        finish_waiting(&shared, &cfg, &key, &provider.name, task.shadow)?;
                    }
                }
            }
        }
        "stalled" => {
            if record_stall(
                &shared,
                &cfg,
                &key,
                &provider,
                run_id,
                assistant,
                task.shadow,
            )? == StallFollowup::Failover
            {
                handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
            }
        }
        "run_timeout" => {
            if record_cap_hit(
                &shared,
                &cfg,
                &key,
                &provider,
                run_id,
                assistant,
                task.shadow,
            )? == StallFollowup::Failover
            {
                tracing::info!(
                    provider = %provider.name,
                    reason = crate::config::WALL_CLOCK_CAP_REASON,
                    task = %key,
                    "skipping provider"
                );
                handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
            }
        }
        "unavailable" => {
            shared.db.set_cooldown(
                &provider.name,
                &cooldown_rfc3339(provider.health.unhealthy_cooldown),
            )?;
            if !try_transient_retry(&shared, &cfg, &key, &task, &provider, &result, run_id)? {
                shared.db.unconsume_run(run_id)?;
                notify_run(
                    &shared,
                    &cfg,
                    notify::Event::Fallback,
                    &format!("fallback {key} {} (unavailable)", provider.name),
                    &task,
                );
                handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
            }
        }
        "limit" | "auth" => {
            if result.outcome == "limit"
                && try_transient_retry(&shared, &cfg, &key, &task, &provider, &result, run_id)?
            {
                shared.db.set_cooldown(
                    &provider.name,
                    &cooldown_rfc3339(provider.cooldown_after_limit),
                )?;
            } else {
                shared.db.set_cooldown(
                    &provider.name,
                    &cooldown_rfc3339(provider.cooldown_after_limit),
                )?;
                shared.db.unconsume_run(run_id)?;
                notify_run(
                    &shared,
                    &cfg,
                    notify::Event::Fallback,
                    &format!("fallback {key} {} ({})", provider.name, result.outcome),
                    &task,
                );
                handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
            }
        }
        "cancelled" => {
            shared.db.set_status(&key, "failed")?;
            notify_run(
                &shared,
                &cfg,
                notify::Event::Cancelled,
                &format!("cancelled {key}"),
                &task,
            );
            notify_held_dependents(&shared, &cfg, &key, task.shadow);
        }
        "needs_attention" => {
            shared.db.unconsume_run(run_id)?;
            notify_run(
                &shared,
                &cfg,
                notify::Event::Fallback,
                &format!("fallback {key} {} (blocked or unfinished)", provider.name),
                &task,
            );
            handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
        }
        _ => {
            if try_transient_retry(&shared, &cfg, &key, &task, &provider, &result, run_id)? {
                if result.classified == Some(ErrorClass::Server)
                    || result.classified == Some(ErrorClass::Unavailable)
                {
                    shared.db.set_cooldown(
                        &provider.name,
                        &cooldown_rfc3339(provider.health.unhealthy_cooldown),
                    )?;
                }
            } else if result.classified == Some(ErrorClass::Server)
                || result.classified == Some(ErrorClass::Unavailable)
            {
                shared.db.set_cooldown(
                    &provider.name,
                    &cooldown_rfc3339(provider.health.unhealthy_cooldown),
                )?;
                shared.db.unconsume_run(run_id)?;
                handle_failover(&shared, &cfg, &key, &provider, &result, run_id, &wt).await?;
            } else {
                shared.db.set_status(&key, "failed")?;
                notify_run(
                    &shared,
                    &cfg,
                    notify::Event::Failed,
                    &format!("failed {key} provider={}", provider.name),
                    &task,
                );
                notify_held_dependents(&shared, &cfg, &key, task.shadow);
            }
        }
    }
    if final_outcome != "success" && noop.is_none() && !task.check_only {
        let _ = crate::output::capture(&shared, &key);
    }
    if assistant {
        shared
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        shared.kick.notify_waiters();
        let sh = Arc::clone(&shared);
        let k = key.clone();
        let out = final_outcome.clone();
        let _ = tokio::task::spawn_blocking(move || {
            crate::telegram::deliver_assistant_result(&sh, &k, run_id, &out);
        })
        .await;
    }
    if !assistant && cfg.lessons_enabled_for(&task) {
        let status_now = shared
            .db
            .get_task(&key)
            .ok()
            .flatten()
            .map(|t| t.status)
            .unwrap_or_default();
        if let Some(signal) = crate::lessons::signal_after_run(
            &status_now,
            &final_outcome,
            task.verify_retries,
            task.review_rounds,
        ) {
            crate::lessons::spawn_reflect(shared.clone(), key.clone(), signal, Some(run_id));
        }
    }
    if task.role == crate::compare::ARM_ROLE {
        crate::compare::after_arm(&shared, &key);
    }
    shared.kick.notify_waiters();
    Ok(())
}

async fn handle_failover(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    current: &Provider,
    result: &runner::RunResult,
    run_id: i64,
    worktree: &std::path::Path,
) -> Result<()> {
    if let Some(task) = shared.db.get_task(key)?.filter(strictly_pinned) {
        fail_strict(
            shared,
            cfg,
            &task,
            Some(run_id),
            &format!("{} ended with {}", current.name, result.outcome),
        );
        return Ok(());
    }
    let mut tried = shared
        .db
        .get_task(key)?
        .and_then(|t| t.tried)
        .unwrap_or_default();
    if !tried.is_empty() {
        tried.push(',');
    }
    tried.push_str(&current.name);
    shared.db.set_tried(key, Some(&tried))?;
    shared.db.set_provider_session(key, None, None)?;

    let task = shared
        .db
        .get_task(key)?
        .ok_or_else(|| anyhow::anyhow!("task {key} vanished during failover"))?;
    let brief = crate::handoff::build_for_switch(
        cfg,
        &shared.db,
        key,
        &task,
        worktree,
        &current.name,
        &result.outcome,
        Some(result),
        Some(run_id),
    )
    .unwrap_or_else(|e| {
        format!(
            "Previous provider {} ended ({}). Continue in the same worktree. Last output: {} ({e:#})",
            current.name,
            result.outcome,
            if result.snippet.is_empty() {
                "(none)"
            } else {
                &result.snippet
            }
        )
    });
    shared.db.set_handoff(key, Some(&brief))?;
    let _ = shared.db.set_run_handoff(run_id, &brief);
    let _ = shared.db.release_pool_slots(key);
    shared.db.set_status(key, "queued")?;

    let inflight = shared.inflight.lock().unwrap().clone();
    let Some(task) = shared.db.get_task(key)? else {
        return Ok(());
    };
    let picked = pick_detail(cfg, &shared.db, &inflight, &task, &Clock::system())?;
    if picked.provider.is_none() {
        if waiting_for_desktop(cfg, &crate::task::task_needs(&task.needs, &task.labels)) {
            // stays queued until the graphical session is back
            shared.db.set_tried(key, None)?;
        } else if picked.strict_reason.is_some() && !picked.strict_exhausted {
            // A listed provider is only busy, cooling, or limited. Stay queued
            // and do not clear `tried` (the failed provider stays skipped).
        } else if settle_no_provider(cfg, &shared.db, key, &Clock::system())? == "queued" {
            // wait until a cooldown or quota window ends
        } else {
            let why = picked
                .strict_reason
                .clone()
                .unwrap_or_else(|| "no remaining provider".into());
            if picked.strict_reason.is_some() {
                let _ = shared.db.set_task_result(key, &why, "", None);
            }
            notify_run(
                shared,
                cfg,
                notify::Event::Failed,
                &format!("failed {key} ({why})"),
                &task,
            );
        }
    }
    Ok(())
}

fn settle_no_provider(cfg: &Config, db: &Db, key: &str, clock: &Clock) -> Result<&'static str> {
    let only = db.get_task(key)?.and_then(|t| strict_names(cfg, &t));
    if waiting_on_cooldown(cfg, db, clock, only.as_deref())? {
        db.set_tried(key, None)?;
        db.set_status(key, "queued")?;
        Ok("queued")
    } else {
        db.set_status(key, "failed")?;
        Ok("failed")
    }
}

/// Providers a strict class list is allowed to wait on. `None` = every provider.
fn strict_names(cfg: &Config, task: &crate::db::Task) -> Option<Vec<String>> {
    let policy = cfg.label_policy(&task.labels);
    if !policy.is_strict_list() {
        return None;
    }
    policy.providers
}

fn waiting_on_cooldown(
    cfg: &Config,
    db: &Db,
    clock: &Clock,
    only: Option<&[String]>,
) -> Result<bool> {
    for p in &cfg.providers {
        if only.is_some_and(|names| !names.iter().any(|n| n == &p.name)) {
            continue;
        }
        let enabled = db
            .enabled_override(&p.name)
            .ok()
            .flatten()
            .unwrap_or(p.enabled);
        if !enabled || !p.cli.exists() {
            continue;
        }
        let (cooling, _) = db.provider_blocked(&p.name)?;
        if cooling
            || crate::quota::limit_reset_active(db, &p.name, clock)?
            || crate::quota::over_quota(db, p, clock)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn shadow_source_repo(cfg: &Config, task: &crate::db::Task) -> Result<std::path::PathBuf> {
    if let Some(r) = task.repo.as_deref().filter(|s| !s.is_empty()) {
        let p = std::path::PathBuf::from(r);
        if p.join(".git").exists() || p.join(".git").is_file() {
            return Ok(p);
        }
    }
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || crate::shadow::ensure_shadow_repo(&cfg))
        .await
        .map_err(|e| anyhow::anyhow!("ensure shadow repo task: {e}"))?
}

enum ReviewAfter {
    Skip,
    Requeue,
    Done,
    Attention,
}

fn failover_has_next(
    shared: &Shared,
    cfg: &Config,
    task: &crate::db::Task,
    current: &Provider,
) -> Result<bool> {
    if strictly_pinned(task) {
        return Ok(false);
    }
    let mut tried: Vec<&str> = task
        .tried
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !tried.contains(&current.name.as_str()) {
        tried.push(current.name.as_str());
    }
    let mut probe = task.clone();
    probe.tried = Some(tried.join(","));
    let mut inflight = shared.inflight.lock().unwrap().clone();
    // This run is still in-flight; a real failover happens after it drops.
    inflight.remove(&task.key);
    Ok(pick_provider(cfg, &shared.db, &inflight, &probe, &Clock::system())?.is_some())
}

fn try_transient_retry(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    provider: &Provider,
    result: &runner::RunResult,
    run_id: i64,
) -> Result<bool> {
    if !cfg.retry.enabled {
        return Ok(false);
    }
    // Compare arms end instead; a model pin may retry, on its own provider
    // only (`failover_has_next` is false and `pick_provider` stays on it).
    if task.pin_strict {
        return Ok(false);
    }
    let now = Clock::system().now();
    let class = crate::retry::classify_result(result, now);
    if !class.transient {
        return Ok(false);
    }
    // Another free provider still wins (existing failover). Retry is for
    // when this task would otherwise sit failed or wait on the same CLI.
    if failover_has_next(shared, cfg, task, provider)? {
        return Ok(false);
    }
    let attempt = shared
        .db
        .get_task(key)?
        .map(|t| t.retry_attempt)
        .unwrap_or(task.retry_attempt)
        + 1;
    let Some(delay) = crate::retry::backoff_delay(&cfg.retry, attempt as u32) else {
        return Ok(false);
    };
    let next = now + SignedDuration::try_from(delay).unwrap_or_default();
    let next_at = crate::rfc3339::millis(next);
    shared
        .db
        .set_retry(key, attempt, Some(&next_at), &class.reason)?;
    let session = shared.db.task_session(key, &provider.name)?;
    let resume = crate::retry::can_resume(provider, session.as_deref());
    if resume {
        shared
            .db
            .enqueue_message(key, &crate::retry::continue_prompt(&class.reason), "retry")?;
    } else {
        shared.db.unconsume_run(run_id)?;
        shared
            .db
            .set_provider_session(key, Some(&provider.name), None)?;
    }
    shared.db.set_status(key, "queued")?;
    let wait = crate::duration::format_duration(delay);
    let how = if resume { "resume" } else { "rerun" };
    notify_run(
        shared,
        cfg,
        notify::Event::Retry,
        &format!("retry {key} in {wait} ({}, {how})", class.reason),
        task,
    );
    tracing::info!(
        task = %key,
        attempt,
        next = %next_at,
        reason = %class.reason,
        resume,
        "scheduled transient retry"
    );
    Ok(true)
}

fn hold_blocked(shared: &Shared, cfg: &Config, task: &crate::db::Task, reason: &str) {
    if let Err(e) = shared.db.set_status(&task.key, "held") {
        tracing::warn!(task = %task.key, "hold status: {e:#}");
        return;
    }
    if let Err(e) = shared.db.set_hold(&task.key, reason, task.hold_notified) {
        tracing::warn!(task = %task.key, "hold reason: {e:#}");
    }
    if task.hold_notified {
        return;
    }
    notify_run(
        shared,
        cfg,
        notify::Event::Held,
        &format!("held {} ({reason})", task.key),
        task,
    );
    let _ = shared.db.set_hold(&task.key, reason, true);
}

fn notify_held_dependents(shared: &Shared, cfg: &Config, key: &str, shadow: bool) {
    let held = match crate::deps::hold_dependents(&shared.db, key) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(task = %key, "hold dependents: {e:#}");
            return;
        }
    };
    for (child, reason) in held {
        let already = shared
            .db
            .get_task(&child)
            .ok()
            .flatten()
            .is_some_and(|t| t.hold_notified);
        if already {
            continue;
        }
        notify_run_key(
            shared,
            cfg,
            notify::Event::Held,
            &format!("held {child} ({reason})"),
            &child,
            shadow,
        );
        let _ = shared.db.set_hold(&child, &reason, true);
    }
}

fn finish_waiting(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    provider: &str,
    shadow: bool,
) -> Result<()> {
    let more = !shared.db.pending_messages(key)?.is_empty();
    shared
        .db
        .set_status(key, if more { "queued" } else { "waiting" })?;
    if more {
        shared.kick.notify_waiters();
    } else if let Err(e) = crate::output::finalize(shared, key) {
        tracing::warn!(task = %key, "output delivery: {e:#}");
    }
    // After finalize so `pr=` is set when atr opened a pull request.
    notify_run_key(
        shared,
        cfg,
        notify::Event::Finished,
        &format!("finished {key} provider={provider}"),
        key,
        shadow,
    );
    maybe_finish_parent(shared, key)?;
    Ok(())
}

fn maybe_finish_parent(shared: &Shared, child_key: &str) -> Result<()> {
    let Some(task) = shared.db.get_task(child_key)? else {
        return Ok(());
    };
    let Some(parent) = task.parent_key else {
        return Ok(());
    };
    // Compare parents are settled by the judge (`compare::after_arm`).
    if task.role == crate::compare::ARM_ROLE {
        return Ok(());
    }
    let kids = shared.db.children_of(&parent)?;
    if kids.is_empty() {
        return Ok(());
    }
    if kids
        .iter()
        .all(|k| matches!(k.status.as_str(), "waiting" | "done"))
    {
        shared.db.set_status(&parent, "waiting")?;
    }
    Ok(())
}

fn finish_plan(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    result: &runner::RunResult,
    run_id: i64,
) -> Result<()> {
    // The planner's session is read-only (Grok stays in plan mode and refuses
    // every edit), so nothing resumes it. The next run gets the original task
    // and the planner's summary through the handoff block.
    shared.db.clear_task_sessions(key)?;
    match crate::plan::parse_plan(&result.snippet).or_else(|_| {
        let events = shared.db.events_for_run(
            shared
                .db
                .list_runs(Some(key))?
                .into_iter()
                .rev()
                .find(|r| r.outcome.as_deref() == Some("success"))
                .map(|r| r.id)
                .unwrap_or(0),
        )?;
        let blob = events
            .iter()
            .map(|e| e.raw.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        crate::plan::parse_plan(&blob)
    }) {
        Ok(plan) => {
            let kids = crate::plan::apply_plan(&shared.db, task, &plan, cfg.planner.max_subtasks)?;
            if kids.len() <= 1 && kids.first().map(|k| k.as_str()) == Some(key) {
                shared.db.set_status(key, "queued")?;
            } else if kids.is_empty() {
                // No subtask prompt: the worker runs the planner's own message.
                shared.db.unconsume_run(run_id)?;
                shared.db.set_task_role(key, "worker")?;
                shared.db.set_status(key, "queued")?;
            } else {
                notify_run(
                    shared,
                    cfg,
                    notify::Event::Planned,
                    &format!("planned {key} → {} subtasks", kids.len()),
                    task,
                );
            }
            shared.kick.notify_waiters();
        }
        Err(e) => {
            tracing::warn!(task = %key, "planner parse failed: {e:#}; running as one task");
            shared.db.unconsume_run(run_id)?;
            shared.db.set_task_role(key, "worker")?;
            shared.db.set_status(key, "queued")?;
            shared.kick.notify_waiters();
        }
    }
    Ok(())
}

async fn maybe_review(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    task: &crate::db::Task,
    wt: &std::path::Path,
    assistant: bool,
) -> Result<ReviewAfter> {
    if !cfg.review.enabled
        || assistant
        || task.shadow
        || task.role == "arm"
        || crate::plan::is_driver_role(&task.role)
    {
        return Ok(ReviewAfter::Skip);
    }
    let Some(mut driver) = pick_driver_fallback(cfg, &shared.db) else {
        return Ok(ReviewAfter::Skip);
    };
    crate::review::apply_review_args(&mut driver, cfg.review.max_turns);
    let diff = git_diff(wt);
    let prompt = crate::review::review_prompt(key, &diff);
    let run_id = shared.db.start_run(key, &driver.name, &driver.model)?;
    let turn_id = shared.db.start_turn(run_id, key)?;
    let pid_slot = shared
        .inflight
        .lock()
        .unwrap()
        .get(key)
        .map(|slot| slot.kill.clone())
        .unwrap_or_else(|| Arc::new(Mutex::new(None)));
    let dir_ws = crate::task::WorkspaceKind::parse(&task.workspace_kind).ok()
        == Some(crate::task::WorkspaceKind::Dir);
    let files_dir = runner::runtime_files_dir(&cfg.state_db, key, wt, dir_ws);
    let result = runner::run_cli(
        &shared.db, cfg, &driver, wt, &prompt, None, true, run_id, turn_id, key, pid_slot, None,
        None, None, false, &files_dir,
    )
    .await;
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(task = %key, "review: {e:#}");
            let _ = shared.db.finish_run(run_id, "failed", None);
            let _ = shared.db.finish_turn(turn_id, "failed");
            return Ok(ReviewAfter::Skip);
        }
    };
    shared
        .db
        .finish_run(run_id, &result.outcome, result.exit_code)?;
    shared.db.finish_turn(turn_id, &result.outcome)?;
    if result.outcome != "success" {
        tracing::warn!(task = %key, outcome = %result.outcome, "review skipped");
        return Ok(ReviewAfter::Skip);
    }
    match crate::review::parse_verdict(&result.snippet) {
        Ok(crate::review::Verdict::Approve) => Ok(ReviewAfter::Done),
        Ok(crate::review::Verdict::RequestChanges(comments)) => {
            let used = task.review_rounds;
            if used >= i64::from(cfg.review.max_rounds) {
                return Ok(ReviewAfter::Attention);
            }
            shared.db.set_review_rounds(key, used + 1)?;
            let body = if comments.is_empty() {
                "Review requested changes. Address the review comments and continue.".into()
            } else {
                format!("Review requested changes:\n{comments}")
            };
            shared.db.enqueue_message(key, &body, "review")?;
            notify_run(
                shared,
                cfg,
                notify::Event::Review,
                &format!("review changes {key} round {}", used + 1),
                task,
            );
            Ok(ReviewAfter::Requeue)
        }
        Err(e) => {
            tracing::warn!(task = %key, "review parse: {e:#}");
            Ok(ReviewAfter::Skip)
        }
    }
}

pub(crate) fn pick_driver_fallback(cfg: &Config, db: &Db) -> Option<Provider> {
    let empty = HashMap::new();
    let dummy = crate::db::Task {
        role: "review".into(),
        ..Default::default()
    };
    pick_provider(cfg, db, &empty, &dummy, &Clock::system())
        .ok()
        .flatten()
}

fn git_diff(wt: &std::path::Path) -> String {
    let out = crate::util::git_capture()
        .args(["diff", "HEAD"])
        .current_dir(wt)
        .output();
    match out {
        Ok(o) => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            if s.len() > 80_000 {
                crate::util::truncate_utf8_in_place(&mut s, 80_000);
                s.push_str("\n…truncated…\n");
            }
            if s.trim().is_empty() {
                "(no unstaged diff; review the branch)".into()
            } else {
                s
            }
        }
        Err(_) => "(git diff unavailable)".into(),
    }
}

fn grok_fork_from(
    db: &Db,
    key: &str,
    provider: &Provider,
    new_session: bool,
    pending: &[crate::db::Message],
    session: Option<&str>,
) -> Result<Option<String>> {
    if provider.kind != "grok" || new_session {
        return Ok(None);
    }
    let retry = pending
        .iter()
        .any(|m| m.source == "verify" || m.source == "review")
        || matches!(
            db.last_run_outcome(key)?.as_deref(),
            Some("stalled" | "verify_failed")
        );
    if retry {
        Ok(session.filter(|s| !s.is_empty()).map(|s| s.to_string()))
    } else {
        Ok(None)
    }
}

fn spawn_workspace_changed(previous: Option<&str>, next: &std::path::Path) -> bool {
    match previous.map(str::trim).filter(|s| !s.is_empty()) {
        None => false,
        Some(prev) => !crate::config::paths_eq(std::path::Path::new(prev), next),
    }
}

/// After an interrupt: can the next run resume this run's session? Yes if
/// the CLI reported one, or if it was an existing session atr resumed. A
/// brand-new atr-chosen id (Grok `--session-id`) the CLI never confirmed
/// may not exist on disk yet, so start fresh instead of a failing resume.
fn interrupted_session_resumable(
    reported: Option<&str>,
    session: Option<&str>,
    new_session: bool,
) -> bool {
    reported.is_some_and(|s| !s.is_empty())
        || (!new_session && session.is_some_and(|s| !s.is_empty()))
}

fn ensure_session(db: &Db, key: &str, provider: &Provider) -> Result<(Option<String>, bool)> {
    // Never resume another provider's session. Sessions are stored per
    // (task, provider); the task-level session_id is only the current one.
    if let Some(s) = db.task_session(key, &provider.name)? {
        if !s.is_empty() {
            return Ok((Some(s), false));
        }
    }
    if provider.session_id_flag.is_empty() {
        return Ok((None, false));
    }
    let sid = new_session_uuid();
    db.set_provider_session(key, Some(&provider.name), Some(&sid))?;
    Ok((Some(sid), true))
}

/// Claim a pool slot, or `None` when the task must wait.
///
/// Ownership is a `pool_slots` row keyed by task id, taken in one transaction
/// (`Db::allocate_pool_slot`). A stored worktree path is only a preference:
/// it is never used while another live task owns that directory. `None` also
/// means the directory we would have checked out belongs to someone else; the
/// claim is dropped so the next pass can take a different slot.
fn prepare_pool_slot(
    db: &Db,
    root: &std::path::Path,
    repo: &std::path::Path,
    provider: &str,
    key: &str,
    existing: Option<&std::path::Path>,
    max_slots: u32,
    inflight: &[String],
) -> Result<Option<(u32, std::path::PathBuf)>> {
    let max_slots = max_slots.max(1);
    let paths: Vec<std::path::PathBuf> = (0..max_slots)
        .map(|slot| worktree::pool_slot_path(root, repo, provider, slot))
        .collect();
    let candidates: Vec<(u32, &std::path::Path)> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| (i as u32, path.as_path()))
        .collect();
    let Some(slot) = db.allocate_pool_slot(key, &candidates, existing, inflight)? else {
        return Ok(None);
    };
    let dest = paths
        .get(slot as usize)
        .cloned()
        .unwrap_or_else(|| worktree::pool_slot_path(root, repo, provider, slot));
    if let Some(other) = db.worktree_blocked_by(&dest, key, inflight)? {
        tracing::error!(
            task = %key,
            other = %other,
            slot,
            worktree = %dest.display(),
            "refusing to check out a worktree another live task owns"
        );
        db.release_pool_slots(key)?;
        return Ok(None);
    }
    Ok(Some((slot, dest)))
}

fn record_run_usage(
    db: &Db,
    run_id: i64,
    turn_id: Option<i64>,
    provider: &Provider,
    result: &runner::RunResult,
    is_resume: bool,
) -> Result<()> {
    let (u, raw) = if let Some(raw) = result.usage_raw.last() {
        (extract_usage(&provider.kind, raw), raw.to_string())
    } else if result.usage.input
        + result.usage.output
        + result.usage.cache_read
        + result.usage.cache_write
        > 0
        || result.usage.cost_usd.is_some()
    {
        (result.usage.clone(), "{}".into())
    } else {
        return Ok(());
    };
    db.insert_usage(
        run_id,
        turn_id,
        &provider.name,
        u.input,
        u.output,
        u.cache_read,
        u.cache_write,
        u.cost_usd,
        Some(usage_cost_kind(u.cost_usd)),
        &raw,
    )?;
    db.set_usage_resume(run_id, is_resume)
}

/// Low-cache warning is only meaningful after a session has had a successful
/// run. A stall (or a brand-new session) is a cold first run.
fn should_warn_low_cache(db: &Db, key: &str, session: Option<&str>) -> Result<bool> {
    let Some(sid) = session.filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    Ok(db.successful_session_runs(key, sid)? > 0)
}

pub(crate) fn fail_claimed(shared: &Shared, key: &str, err: &anyhow::Error) {
    let reason = format!("{err:#}");
    tracing::error!(task = %key, "run failed: {reason}");
    let _ = shared.db.release_pool_slots(key);
    if let Ok(Some(run_id)) = shared.db.open_run_for_task(key) {
        let _ = shared.db.finish_run(run_id, "failed", Some(-1));
    }
    let _ = shared.db.set_task_result(key, &reason, "", None);
    let _ = shared.db.set_status(key, "failed");
}

/// Visible on the task while it waits to resume after an atr restart.
const RESTART_RESULT: &str = "interrupted by atr restart; resuming";

/// Startup only: re-queue a task whose in-flight turn died only because the
/// previous `atr serve` exited. One resume per task; a second restart, a
/// missing worktree, or a prepare/setup failure (no open run) still fails.
pub fn recover_restart_orphans(shared: &Shared) -> Result<usize> {
    let cfg = shared.config.read().unwrap().clone();
    if !cfg.restart.resume {
        return Ok(0);
    }
    let mut n = 0;
    for r in shared.db.open_runs()? {
        if try_resume_restart_orphan(shared, &r)? {
            n += 1;
        }
    }
    Ok(n)
}

fn try_resume_restart_orphan(shared: &Shared, run: &crate::db::RunRow) -> Result<bool> {
    if shared.inflight.lock().unwrap().contains_key(&run.task_key) {
        return Ok(false);
    }
    if !serve_dispatches(&run.task_key) {
        return Ok(false);
    }
    if run.owner_alive() {
        return Ok(false);
    }
    if run.pid.filter(|p| *p > 0).is_some_and(pid_alive) {
        return Ok(false);
    }
    let Some(task) = shared.db.get_task(&run.task_key)? else {
        return Ok(false);
    };
    if task.status == "held" || !task.hold_reason.is_empty() {
        return Ok(false);
    }
    if last_finished_was_restarted(&shared.db, &run.task_key, run.id)? {
        tracing::warn!(
            task = %run.task_key,
            run = run.id,
            "restart resume already used; leaving orphan to fail"
        );
        // Drop the previous "resuming" note so reconcile's fail reason is visible.
        if task.result_text == RESTART_RESULT {
            let _ = shared.db.set_task_result(&run.task_key, "", "", None);
        }
        // A continue queued by the first resume must not requeue the task
        // after this fail (window between start_run and mark_consumed).
        drop_restart_continue(shared, &run.task_key)?;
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
    shared.db.finish_run(run.id, "restarted", Some(-2))?;
    if shared.db.pending_messages(&run.task_key)?.is_empty() {
        shared
            .db
            .enqueue_message(&run.task_key, prompt::RESTART_CONTINUE, "restart")?;
    }
    let _ = shared
        .db
        .set_task_result(&run.task_key, RESTART_RESULT, "", None);
    shared.db.set_status(&run.task_key, "queued")?;
    reserve_restart_pool_slot(shared, &task, &run.provider);
    tracing::info!(
        task = %run.task_key,
        run = run.id,
        worktree = %task.worktree.as_deref().unwrap_or(""),
        "resuming task interrupted by atr restart"
    );
    Ok(true)
}

/// Keep the pool directory this task was using so a task dispatched after
/// restart cannot check it out before the resume runs.
fn reserve_restart_pool_slot(shared: &Shared, task: &crate::db::Task, provider: &str) {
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
    match shared.db.hold_pool_slot(&task.key, slot, path, &[]) {
        Ok(true) => tracing::info!(task = %task.key, slot, "kept pool slot across restart"),
        Ok(false) => tracing::warn!(
            task = %task.key,
            slot,
            "pool slot held by another live task; resume will take a free slot"
        ),
        Err(e) => tracing::warn!(task = %task.key, "pool slot hold: {e:#}"),
    }
}

fn last_finished_was_restarted(db: &Db, key: &str, except_run_id: i64) -> Result<bool> {
    let last = db
        .list_runs(Some(key))?
        .into_iter()
        .rev()
        .find(|r| r.id != except_run_id && r.outcome.is_some());
    Ok(last.and_then(|r| r.outcome).as_deref() == Some("restarted"))
}

fn worktree_present(task: &crate::db::Task) -> bool {
    match task.worktree.as_deref() {
        Some(p) if !p.is_empty() => std::path::Path::new(p).exists(),
        _ => false,
    }
}

fn drop_restart_continue(shared: &Shared, key: &str) -> Result<()> {
    for m in shared.db.pending_messages(key)? {
        if m.source == "restart" {
            shared.db.mark_consumed(&[m.id], 0)?;
        }
    }
    Ok(())
}

/// Startup only: a run left open by a previous `atr serve` whose CLI is still
/// alive (serve was SIGKILLed; the CLI runs in its own process group) would
/// keep the task `running` forever with nobody reading its output. Kill it
/// when the PID still looks like that provider's CLI, so `reconcile` fails it.
pub fn reap_orphans_at_start(shared: &Shared) -> Result<usize> {
    let cfg = shared.config.read().unwrap().clone();
    let mut n = 0;
    for r in shared.db.open_runs()? {
        if shared.inflight.lock().unwrap().contains_key(&r.task_key) {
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
        let Some(pid) = r.pid.filter(|p| *p > 0) else {
            continue;
        };
        if !pid_alive(pid) {
            continue;
        }
        let Some(p) = cfg.provider(&r.provider) else {
            continue;
        };
        if !pid_looks_like(pid, &p.cli) {
            tracing::warn!(
                run = r.id,
                pid,
                "open run PID alive but not the provider CLI; leaving it"
            );
            continue;
        }
        tracing::warn!(run = r.id, task = %r.task_key, pid, "killing orphaned CLI from a previous serve");
        crate::runner::terminate_tree_now(pid as u32);
        n += 1;
    }
    if n > 0 {
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    Ok(n)
}

fn pid_looks_like(pid: i64, cli: &std::path::Path) -> bool {
    let want = cli
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    if want.is_empty() {
        return false;
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).contains(&want),
        _ => false,
    }
}

/// Runs `reconcile` every minute so a task whose CLI died outside the
/// scheduler's view does not stay `running` until the next restart.
pub async fn reconcile_loop(shared: std::sync::Arc<Shared>) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        let _ = shared.db.touch_owner();
        match reconcile(&shared) {
            Ok(n) if n > 0 => tracing::warn!(n, "reconciled orphan runs"),
            Ok(_) => {}
            Err(e) => tracing::warn!("reconcile: {e:#}"),
        }
    }
}

/// Fail an open run (`outcome` NULL) whose CLI is dead or never started.
/// In-flight runs owned by this process are left alone. Does not overwrite
/// a non-empty `tasks.result_text` (that may be an older success).
pub fn reclaim_dead_open_run(shared: &Shared, key: &str) -> Result<bool> {
    if shared.inflight.lock().unwrap().contains_key(key) {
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
    let alive = r.pid.filter(|p| *p > 0).is_some_and(pid_alive);
    if alive {
        return Ok(false);
    }
    let cfg = shared.config.read().unwrap().clone();
    if cfg.selfheal.enabled && cfg.selfheal.reap && serve_dispatches(key) {
        return crate::selfheal::reap_dead_run(shared, key, &r);
    }
    tracing::warn!(
        run = r.id,
        task = %key,
        pid = ?r.pid,
        "reclaiming dead or never-started run"
    );
    shared.db.finish_run(run_id, "failed", Some(-1))?;
    if let Ok(Some(t)) = shared.db.get_task(key) {
        if t.status == "running" {
            shared.db.set_status(key, "failed")?;
        }
        if t.result_text.is_empty() {
            let _ = shared
                .db
                .set_task_result(key, "orphaned run (process gone)", "", None);
        }
    }
    Ok(true)
}

/// After a zombie is closed, pending messages must become `queued` or
/// `runnable_keys` (status IN queued/waiting) will never see them.
pub fn requeue_if_pending(shared: &Shared, key: &str) -> Result<bool> {
    if shared.inflight.lock().unwrap().contains_key(key) {
        return Ok(false);
    }
    if shared.db.open_run_for_task(key)?.is_some() {
        return Ok(false);
    }
    if shared.db.pending_messages(key)?.is_empty() {
        return Ok(false);
    }
    // Human-needed `held` / `needs_attention` must survive serve restart
    // and self-heal. `queue_unless_running` would otherwise flip them queued.
    if shared
        .db
        .get_task(key)?
        .is_some_and(|t| t.status == "held" || t.status == "needs_attention")
    {
        return Ok(false);
    }
    shared.db.queue_unless_running(key)
}

pub fn reconcile(shared: &Shared) -> Result<usize> {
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
        if shared.inflight.lock().unwrap().contains_key(&t.key) {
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
                    other_owner || r.pid.filter(|p| *p > 0).is_some_and(pid_alive)
                })
                .unwrap_or(false),
            None => false,
        };
        if alive {
            continue;
        }
        let cfg = shared.config.read().unwrap().clone();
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
        if let Ok(Some(run_id)) = shared.db.open_run_for_task(&t.key) {
            let _ = shared.db.finish_run(run_id, "failed", Some(-1));
        }
        if t.result_text.is_empty() {
            let _ = shared.db.set_task_result(
                &t.key,
                "orphaned running task (process gone or workspace setup failed)",
                "",
                None,
            );
        }
        shared.db.set_status(&t.key, "failed")?;
        n += 1;
        touched.push(t.key);
    }
    for key in touched {
        let _ = requeue_if_pending(shared, &key);
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn serve_skips_tui_session_keys() {
        assert!(serve_dispatches("demo-1"));
        assert!(serve_dispatches("tg42"));
        assert!(!serve_dispatches("cli-default"));
        assert!(!serve_dispatches("cli-work"));
        assert!(serve_dispatches("cli-"));
        assert!(serve_dispatches("acme-1"));
    }

    #[test]
    fn record_run_usage_last_event_wins_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-u", "/repo", None).unwrap();
        let run = db.start_run("acme-u", "grok", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        let grok = stub_provider("grok", "--session-id");
        let result = runner::RunResult {
            outcome: "success".into(),
            exit_code: Some(0),
            session_id: Some("s".into()),
            usage: crate::providers::UsageNumbers {
                input: 30,
                output: 6,
                cache_read: 270,
                cache_write: 15,
                cost_usd: Some(0.004),
            },
            usage_raw: vec![
                serde_json::json!({"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":5}}),
                serde_json::json!({"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":5}}),
                serde_json::json!({"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":5},"total_cost_usd":0.004}),
            ],
            snippet: String::new(),
            classified: None,
            stderr: String::new(),
        };
        record_run_usage(&db, run, Some(1), &grok, &result, false).unwrap();
        record_run_usage(&db, run, Some(1), &grok, &result, false).unwrap();
        let rows = db.list_usage_for_run(run).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].input, 10);
        assert_eq!(rows[0].output, 2);
        assert_eq!(rows[0].cache_read, 90);
        assert!((rows[0].cost_usd.unwrap() - 0.004).abs() < 1e-9);
        assert_eq!(rows[0].cost_kind.as_deref(), Some("est"));
    }

    #[test]
    fn record_run_usage_plan_when_subscription_has_no_cost() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-c", "/repo", None).unwrap();
        let run = db.start_run("acme-c", "cursor", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        let cursor = stub_provider("cursor", "--resume");
        let result = runner::RunResult {
            outcome: "success".into(),
            exit_code: Some(0),
            session_id: Some("s".into()),
            usage: crate::providers::UsageNumbers {
                input: 80,
                output: 40,
                cache_read: 400,
                cache_write: 15,
                cost_usd: None,
            },
            usage_raw: vec![serde_json::json!({
                "usage":{"inputTokens":80,"outputTokens":40,"cacheReadTokens":400,"cacheWriteTokens":15}
            })],
            snippet: String::new(),
            classified: None,
            stderr: String::new(),
        };
        record_run_usage(&db, run, Some(1), &cursor, &result, false).unwrap();
        let rows = db.list_usage_for_run(run).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cost_kind.as_deref(), Some("plan"));
        assert!(rows[0].cost_usd.is_none());
    }

    #[test]
    fn low_cache_warn_skips_cold_session() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-9", "/repo", Some(9)).unwrap();
        assert!(!should_warn_low_cache(&db, "acme-9", None).unwrap());
        let stalled = db.start_run("acme-9", "grok", "m").unwrap();
        db.set_run_session(stalled, "sess-9").unwrap();
        db.finish_run(stalled, "stalled", None).unwrap();
        assert!(
            !should_warn_low_cache(&db, "acme-9", Some("sess-9")).unwrap(),
            "a stalled first run is still a cold session"
        );
        let ok = db.start_run("acme-9", "grok", "m").unwrap();
        db.set_run_session(ok, "sess-9").unwrap();
        db.finish_run(ok, "success", Some(0)).unwrap();
        assert!(should_warn_low_cache(&db, "acme-9", Some("sess-9")).unwrap());
        assert!(!should_warn_low_cache(&db, "acme-9", Some("other")).unwrap());
    }

    fn stub_provider(name: &str, session_id_flag: &str) -> Provider {
        Provider {
            name: name.into(),
            kind: name.into(),
            preset: String::new(),
            enabled: true,
            cli: std::path::PathBuf::from(name),
            legacy_expected_version: false,
            version_args: vec!["--version".into()],
            model: "m".into(),
            model_flag: "--model".into(),
            max_parallel: 1,
            cooldown_after_limit: Duration::from_secs(1),
            degraded_after_stall: Duration::from_secs(2),
            heartbeat_timeout: Duration::from_secs(1),
            run_timeout: Duration::from_secs(1),
            resume_flag: "--resume".into(),
            session_id_flag: session_id_flag.into(),
            cwd_flag: String::new(),
            permission_mode: String::new(),
            permission_mode_flag: "--permission-mode".into(),
            prompt_mode: "arg".into(),
            prompt_file_prefix: "@".into(),
            profile: String::new(),
            sandbox: String::new(),
            args: vec![],
            extra_args: vec![],
            config_overrides: vec![],
            quota: vec![],
            reported_usage: String::new(),
            skip_at: 0.9,
            reported_usage_interval: Duration::from_secs(600),
            reported_usage_timeout: Duration::from_secs(20),
            health: Default::default(),
            plugin: false,
            max_turns: 0,
            cache_window: std::time::Duration::from_secs(3600),
            keepwarm: None,
            system_prompt_flag: String::new(),
            keep_alive: String::new(),
            capabilities: Vec::new(),
            allow_shell: false,
        }
    }

    #[test]
    fn interrupted_session_resume_rules() {
        // CLI reported a session: resume it.
        assert!(interrupted_session_resumable(Some("s1"), None, false));
        assert!(interrupted_session_resumable(Some("s1"), Some("g1"), true));
        // Existing session atr resumed: still resumable.
        assert!(interrupted_session_resumable(None, Some("s0"), false));
        // Fresh atr-chosen id never confirmed, or nothing at all: start fresh.
        assert!(!interrupted_session_resumable(None, Some("g1"), true));
        assert!(!interrupted_session_resumable(None, None, false));
        assert!(!interrupted_session_resumable(Some(""), None, false));
    }

    #[test]
    fn ensure_session_is_per_provider() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-8", "/repo", Some(8)).unwrap();
        db.set_provider_session("acme-8", Some("claude"), Some("claude-sid"))
            .unwrap();
        let claude = stub_provider("claude", "");
        let grok = stub_provider("grok", "--session-id");

        let (sid, new) = ensure_session(&db, "acme-8", &claude).unwrap();
        assert_eq!(sid.as_deref(), Some("claude-sid"));
        assert!(!new, "must resume this provider's own session");

        let (sid, new) = ensure_session(&db, "acme-8", &grok).unwrap();
        assert!(new, "other provider must start a fresh session");
        let grok_sid = sid.expect("grok generates a uuid when session_id_flag is set");
        assert_ne!(grok_sid, "claude-sid");
        assert_eq!(
            db.task_session("acme-8", "claude").unwrap().as_deref(),
            Some("claude-sid")
        );
        assert_eq!(
            db.task_session("acme-8", "grok").unwrap().as_deref(),
            Some(grok_sid.as_str())
        );
    }

    fn two_provider_cfg(dir: &std::path::Path, budget: f64) -> crate::config::Config {
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[github]
poll_interval = "60s"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider.quota]]
window = "5h"
budget = {budget}
unit = "usd"
threshold = 0.85
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
            db = dir.join("s.db").display(),
            root = dir.display(),
            cli = cli,
            budget = budget,
        );
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        crate::config::Config::from_raw(raw).unwrap()
    }

    #[test]
    fn quota_skips_new_task_but_keeps_existing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = two_provider_cfg(dir.path(), 50.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("new-1", "/repo", None).unwrap();
        db.upsert_task("old-1", "/repo", None).unwrap();
        db.set_provider_session("old-1", Some("claude"), Some("sid"))
            .unwrap();
        let run = db.start_run("old-1", "claude", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);
        db.insert_usage_at(
            run,
            None,
            "claude",
            0,
            0,
            0,
            0,
            Some(45.0),
            Some("est"),
            "{}",
            &crate::rfc3339::millis(t0 - SignedDuration::from_hours(1)),
        )
        .unwrap();
        let clock = crate::clock::Clock::frozen(t0);
        let inflight = HashMap::new();
        let new_task = db.get_task("new-1").unwrap().unwrap();
        let picked = pick_provider(&cfg, &db, &inflight, &new_task, &clock)
            .unwrap()
            .expect("overflow to grok");
        assert_eq!(picked.name, "grok");
        let old = db.get_task("old-1").unwrap().unwrap();
        let picked = pick_provider(&cfg, &db, &inflight, &old, &clock)
            .unwrap()
            .expect("existing stays on claude");
        assert_eq!(picked.name, "claude");
        let later = crate::clock::Clock::frozen(t0 + SignedDuration::from_hours(5));
        let picked = pick_provider(&cfg, &db, &inflight, &new_task, &later)
            .unwrap()
            .expect("window rolled off");
        assert_eq!(picked.name, "claude");
    }

    #[test]
    fn reported_limit_skips_new_until_reset() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("new-2", "/repo", None).unwrap();
        db.upsert_task("old-2", "/repo", None).unwrap();
        db.set_provider_session("old-2", Some("claude"), Some("sid"))
            .unwrap();
        let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);
        let reset = t0 + SignedDuration::from_hours(2);
        db.record_limit(
            "claude",
            Some(&crate::rfc3339::millis(reset)),
            "429",
            "{}",
            &crate::rfc3339::millis(t0),
        )
        .unwrap();
        let clock = crate::clock::Clock::frozen(t0);
        let inflight = HashMap::new();
        let new_task = db.get_task("new-2").unwrap().unwrap();
        let picked = pick_provider(&cfg, &db, &inflight, &new_task, &clock)
            .unwrap()
            .unwrap();
        assert_eq!(picked.name, "grok");
        let old = db.get_task("old-2").unwrap().unwrap();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &old, &clock)
                .unwrap()
                .unwrap()
                .name,
            "claude"
        );
        let after = crate::clock::Clock::frozen(reset + SignedDuration::from_mins(1));
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &new_task, &after)
                .unwrap()
                .unwrap()
                .name,
            "claude"
        );
    }

    #[test]
    fn reported_usage_skips_new_task() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
        cfg.providers[0].reported_usage = "claude_stream".into();
        cfg.providers[0].skip_at = 0.9;
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("new-r", "/repo", None).unwrap();
        db.upsert_task("old-r", "/repo", None).unwrap();
        db.set_provider_session("old-r", Some("claude"), Some("sid"))
            .unwrap();
        let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);
        let reset = t0 + SignedDuration::from_hours(2);
        db.upsert_provider_usage(
            "claude",
            "five_hour",
            Some(0.95),
            None,
            None,
            Some(&crate::rfc3339::millis(reset)),
            Some("allowed"),
            &crate::rfc3339::millis(t0),
        )
        .unwrap();
        let clock = crate::clock::Clock::frozen(t0);
        let inflight = HashMap::new();
        let new_task = db.get_task("new-r").unwrap().unwrap();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &new_task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "grok"
        );
        let old = db.get_task("old-r").unwrap().unwrap();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &old, &clock)
                .unwrap()
                .unwrap()
                .name,
            "claude"
        );
    }

    #[test]
    fn all_cooling_stays_queued() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("acme-cool", "/repo", None).unwrap();
        db.set_tried("acme-cool", Some("claude,grok")).unwrap();
        db.set_status("acme-cool", "running").unwrap();
        let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
        db.set_cooldown("claude", &until).unwrap();
        db.set_cooldown("grok", &until).unwrap();
        let clock = crate::clock::Clock::system();
        assert!(waiting_on_cooldown(&cfg, &db, &clock, None).unwrap());
        assert_eq!(
            settle_no_provider(&cfg, &db, "acme-cool", &clock).unwrap(),
            "queued"
        );
        let task = db.get_task("acme-cool").unwrap().unwrap();
        assert_eq!(task.status, "queued");
        assert!(task.tried.as_deref().unwrap_or("").is_empty());
    }

    #[test]
    fn no_cooldown_and_no_provider_fails() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("acme-done", "/repo", None).unwrap();
        db.set_tried("acme-done", Some("claude,grok")).unwrap();
        assert!(!waiting_on_cooldown(&cfg, &db, &crate::clock::Clock::system(), None).unwrap());
        assert_eq!(
            settle_no_provider(&cfg, &db, "acme-done", &crate::clock::Clock::system()).unwrap(),
            "failed"
        );
    }

    #[test]
    fn repo_inflight_counts_matching_path() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("demo-1-1", "/tmp/demo-1", Some(1)).unwrap();
        db.upsert_task("demo-2-1", "/tmp/demo-2", Some(1)).unwrap();
        let mut inflight = HashMap::new();
        inflight.insert(
            "demo-1-1".into(),
            InFlight {
                provider: "claude".into(),
                pid: 1,
                run_id: 1,
                kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
                shadow: false,
            },
        );
        inflight.insert(
            "demo-2-1".into(),
            InFlight {
                provider: "claude".into(),
                pid: 2,
                run_id: 2,
                kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
                shadow: false,
            },
        );
        let entry = crate::config::RepoEntry {
            name: "demo-1".into(),
            path: std::path::PathBuf::from("/tmp/demo-1"),
            github: "owner/demo-1".into(),
            label: "for:atr".into(),
            enabled: true,
            branch_prefix: String::new(),
            base: String::new(),
            system_prompt_file: std::path::PathBuf::new(),
            max_parallel: 1,
            lessons: None,
            shorthand: false,
        };
        assert_eq!(repo_inflight_count(&db, &inflight, &entry), 1);
    }

    #[test]
    fn order_runnable_prefers_in_window_then_same_provider() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
cache_window = "1h"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            cli = cli,
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap();
        shared.db.upsert_task("warm", "/repo", None).unwrap();
        shared.db.upsert_task("batch", "/repo", None).unwrap();
        shared.db.upsert_task("other", "/repo", None).unwrap();
        shared.db.upsert_task("done-grok", "/repo", None).unwrap();
        shared.db.set_status("warm", "waiting").unwrap();
        shared.db.set_status("batch", "queued").unwrap();
        shared.db.set_status("other", "queued").unwrap();
        shared.db.set_status("done-grok", "done").unwrap();
        shared
            .db
            .set_provider_session("warm", Some("claude"), Some("sid-warm"))
            .unwrap();
        shared
            .db
            .set_provider_session("batch", Some("grok"), None)
            .unwrap();
        shared
            .db
            .set_provider_session("other", Some("claude"), None)
            .unwrap();
        shared.db.enqueue_message("warm", "follow", "test").unwrap();
        shared.db.enqueue_message("batch", "new", "test").unwrap();
        shared.db.enqueue_message("other", "new", "test").unwrap();
        let warm_run = shared.db.start_run("warm", "claude", "m").unwrap();
        shared.db.finish_run(warm_run, "success", Some(0)).unwrap();
        let grok_run = shared.db.start_run("done-grok", "grok", "m").unwrap();
        shared.db.finish_run(grok_run, "success", Some(0)).unwrap();
        let keys = order_runnable(&shared).unwrap();
        assert_eq!(keys[0], "warm", "in-window follow-up first: {keys:?}");
        assert_eq!(
            keys[1], "batch",
            "last finished provider batched next: {keys:?}"
        );
        assert_eq!(keys[2], "other", "{keys:?}");
    }

    fn class_cfg(dir: &std::path::Path, labels: &str) -> crate::config::Config {
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        crate::config::parse_config_toml(&format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
driver = "cursor"
{labels}
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
max_parallel = 1
capabilities = ["browser"]
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
max_parallel = 1
[[provider]]
name = "cursor"
kind = "cursor"
cli = "{cli}"
max_parallel = 1
capabilities = ["browser"]
"#,
            db = dir.join("s.db").display(),
            root = dir.display(),
            cli = cli,
        ))
        .unwrap()
    }

    fn labelled(db: &Db, key: &str, labels: &str) -> crate::db::Task {
        db.upsert_task(key, "/repo", None).unwrap();
        db.set_task_labels(key, labels).unwrap();
        db.get_task(key).unwrap().unwrap()
    }

    #[test]
    fn class_list_picks_the_first_usable_and_waits_when_busy() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\n",
        );
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let clock = crate::clock::Clock::system();
        let task = labelled(&db, "t", "atr:test");
        let inflight = HashMap::new();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "grok",
            "class order, not global claude-first"
        );
        let mut busy = HashMap::new();
        busy.insert(
            "other".into(),
            InFlight {
                provider: "grok".into(),
                pid: 1,
                run_id: 1,
                kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
                shadow: false,
            },
        );
        // grok is full and still on the list, so the next listed name is used.
        assert_eq!(
            pick_provider(&cfg, &db, &busy, &task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "claude"
        );
        let only = class_cfg(
            dir.path(),
            "[labels.\"atr:test\"]\nproviders = [\"grok\"]\n",
        );
        assert!(
            pick_provider(&only, &db, &busy, &task, &clock)
                .unwrap()
                .is_none(),
            "the only listed provider is full; do not use claude or cursor"
        );
        db.set_enabled_override("grok", false).unwrap();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "claude"
        );
    }

    #[test]
    fn non_strict_disabled_list_falls_through_and_strict_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let loose = class_cfg(
            dir.path(),
            "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\n",
        );
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.set_enabled_override("grok", false).unwrap();
        db.set_enabled_override("claude", false).unwrap();
        let clock = crate::clock::Clock::system();
        let task = labelled(&db, "t", "atr:test");
        let inflight = HashMap::new();
        assert_eq!(
            pick_provider(&loose, &db, &inflight, &task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "cursor"
        );
        let strict = class_cfg(
            dir.path(),
            "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\nstrict = true\n",
        );
        assert!(pick_provider(&strict, &db, &inflight, &task, &clock)
            .unwrap()
            .is_none());
        let why = strict_wait_reason(&strict, &db, &inflight, &task, &clock).unwrap();
        assert!(why.contains("atr:test"), "{why}");
        assert!(why.contains("strict"), "{why}");
        assert!(why.contains("no provider left"), "{why}");
    }

    #[test]
    fn soft_hint_outside_a_strict_list_is_skipped_and_one_inside_wins() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:code\"]\nproviders = [\"grok\", \"claude\"]\nstrict = true\n",
        );
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let clock = crate::clock::Clock::system();
        let inflight = HashMap::new();
        let mut outside = labelled(&db, "out", "atr:code");
        db.set_provider_hint("out", "cursor").unwrap();
        outside.provider_hint = "cursor".into();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &outside, &clock)
                .unwrap()
                .unwrap()
                .name,
            "grok"
        );
        let mut inside = labelled(&db, "in", "atr:code");
        db.set_provider_hint("in", "claude").unwrap();
        inside.provider_hint = "claude".into();
        assert_eq!(
            pick_provider(&cfg, &db, &inflight, &inside, &clock)
                .unwrap()
                .unwrap()
                .name,
            "claude"
        );
        // A non-strict list still lets a soft hint outside the list win.
        let loose = class_cfg(
            dir.path(),
            "[labels.\"atr:code\"]\nproviders = [\"grok\", \"claude\"]\n",
        );
        assert_eq!(
            pick_provider(&loose, &db, &inflight, &outside, &clock)
                .unwrap()
                .unwrap()
                .name,
            "cursor"
        );
    }

    #[test]
    fn driver_role_outside_a_strict_list_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
        );
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("plan-1", "/repo", None).unwrap();
        db.set_task_labels("plan-1", "atr:code").unwrap();
        db.set_task_role("plan-1", "plan").unwrap();
        let task = db.get_task("plan-1").unwrap().unwrap();
        let clock = crate::clock::Clock::system();
        assert_eq!(
            pick_provider(&cfg, &db, &HashMap::new(), &task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "grok"
        );
    }

    #[tokio::test]
    async fn two_class_labels_never_start_and_show_in_status_and_dashboard() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            r#"
[labels."atr:test"]
providers = ["claude", "grok"]
[labels."atr:code"]
providers = ["grok"]
strict = true
"#,
        );
        let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap();
        shared.db.upsert_task("both", "/repo", None).unwrap();
        shared
            .db
            .set_task_labels("both", "atr:code, atr:test")
            .unwrap();
        shared.db.set_status("both", "queued").unwrap();
        shared.db.enqueue_message("both", "do it", "test").unwrap();
        dispatch_available(&shared).await.unwrap();
        let both = shared.db.get_task("both").unwrap().unwrap();
        assert_eq!(both.status, "needs_attention");
        assert_eq!(
            both.result_text,
            "more than one class label: atr:code, atr:test (one allowed)"
        );
        assert!(shared.db.list_runs(Some("both")).unwrap().is_empty());
        let status = shared.status_json();
        let why = status["groups"]["failing"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "both")
            .unwrap()["why"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(why.contains("one allowed"), "{why}");
        let snap = crate::dashboard::snapshot(&shared);
        let row = snap["finished"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "both")
            .unwrap();
        assert_eq!(row["result"], "needs_attention");
        assert!(row["reason"]
            .as_str()
            .unwrap()
            .contains("atr:code, atr:test"));
    }

    #[test]
    fn strict_model_pin_still_wins_outside_the_class_list() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
        );
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let mut task = labelled(&db, "pin", "atr:code");
        db.set_provider_hint("pin", "cursor").unwrap();
        db.set_model_override("pin", "gpt").unwrap();
        task.provider_hint = "cursor".into();
        task.model_override = "gpt".into();
        assert_eq!(
            pick_provider(
                &cfg,
                &db,
                &HashMap::new(),
                &task,
                &crate::clock::Clock::system()
            )
            .unwrap()
            .unwrap()
            .name,
            "cursor"
        );
    }

    #[test]
    fn class_list_respects_needs_browser() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\nstrict = true\n",
        );
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let mut task = labelled(&db, "b", "atr:test");
        db.set_task_needs("b", "browser").unwrap();
        task.needs = "browser".into();
        let clock = crate::clock::Clock::system();
        assert_eq!(
            pick_provider(&cfg, &db, &HashMap::new(), &task, &clock)
                .unwrap()
                .unwrap()
                .name,
            "claude",
            "grok has no browser capability"
        );
        let only_grok = class_cfg(
            dir.path(),
            "[labels.\"atr:test\"]\nproviders = [\"grok\"]\nstrict = true\n",
        );
        assert!(
            pick_provider(&only_grok, &db, &HashMap::new(), &task, &clock)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn assistant_list_is_unchanged_by_a_class_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
        );
        cfg.telegram.assistant.providers = vec!["claude".into()];
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let mut task = labelled(&db, "tg42", "atr:code");
        task.key = "tg42".into();
        assert_eq!(
            pick_provider(
                &cfg,
                &db,
                &HashMap::new(),
                &task,
                &crate::clock::Clock::system()
            )
            .unwrap()
            .unwrap()
            .name,
            "claude"
        );
    }

    #[tokio::test]
    async fn failover_stops_at_the_end_of_a_strict_list() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\npriority = 10\n",
        );
        let shared =
            crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
        let task = labelled(&shared.db, "code-1", "atr:code");
        let grok = cfg.provider("grok").unwrap().clone();
        let result = runner::RunResult {
            outcome: "failed".into(),
            exit_code: Some(1),
            session_id: None,
            usage: Default::default(),
            usage_raw: vec![],
            snippet: String::new(),
            classified: None,
            stderr: String::new(),
        };
        handle_failover(&shared, &cfg, &task.key, &grok, &result, 1, dir.path())
            .await
            .unwrap();
        let after = shared.db.get_task("code-1").unwrap().unwrap();
        assert_eq!(after.status, "failed", "claude is outside the strict list");
        assert!(
            after.result_text.contains("atr:code") && after.result_text.contains("strict"),
            "{}",
            after.result_text
        );
        assert_eq!(after.tried.as_deref(), Some("grok"));
    }

    #[test]
    fn order_runnable_starts_a_later_test_task_before_an_earlier_code_task() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = class_cfg(
            dir.path(),
            r#"
[labels."atr:test"]
providers = ["claude", "grok"]
priority = 0
[labels."atr:code"]
providers = ["claude"]
strict = true
priority = 10
"#,
        );
        let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap();
        shared.db.upsert_task("code-old", "/repo", None).unwrap();
        shared.db.upsert_task("test-new", "/repo", None).unwrap();
        shared.db.set_task_labels("code-old", "atr:code").unwrap();
        shared.db.set_task_labels("test-new", "atr:test").unwrap();
        shared.db.set_status("code-old", "queued").unwrap();
        shared.db.set_status("test-new", "queued").unwrap();
        shared
            .db
            .set_timestamps("code-old", "2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z")
            .unwrap();
        shared
            .db
            .set_timestamps("test-new", "2026-06-01T00:00:00Z", "2026-06-01T00:00:00Z")
            .unwrap();
        shared
            .db
            .enqueue_message("code-old", "code", "test")
            .unwrap();
        shared
            .db
            .enqueue_message("test-new", "test", "test")
            .unwrap();
        let keys = order_runnable(&shared).unwrap();
        assert_eq!(
            keys[0], "test-new",
            "priority 0 before priority 10: {keys:?}"
        );
        assert_eq!(keys[1], "code-old", "{keys:?}");
    }

    #[test]
    fn ollama_same_model_is_serial() {
        let dir = tempfile::tempdir().unwrap();
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "ol-a"
kind = "opencode"
preset = "ollama"
model = "ollama/llama3.2"
cli = "{cli}"
max_parallel = 2
[[provider]]
name = "ol-b"
kind = "opencode"
preset = "ollama"
model = "ollama/llama3.2"
cli = "{cli}"
max_parallel = 2
[[provider]]
name = "ol-c"
kind = "opencode"
preset = "ollama"
model = "ollama/mistral"
cli = "{cli}"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            cli = cli,
        );
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        let a = cfg.provider("ol-a").unwrap();
        let b = cfg.provider("ol-b").unwrap();
        let c = cfg.provider("ol-c").unwrap();
        assert!(a.is_ollama() && b.is_ollama() && c.is_ollama());
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let clock = crate::clock::Clock::system();
        let mut inflight = HashMap::new();
        inflight.insert(
            "t1".into(),
            InFlight {
                provider: "ol-a".into(),
                pid: 1,
                run_id: 1,
                kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
                shadow: false,
            },
        );
        assert_eq!(
            unavailable(&cfg, a, &db, &inflight, false, &clock).unwrap(),
            Some("full")
        );
        assert_eq!(
            unavailable(&cfg, b, &db, &inflight, false, &clock).unwrap(),
            Some("full"),
            "same Ollama model must be serial even on another provider name"
        );
        assert_eq!(
            unavailable(&cfg, c, &db, &inflight, false, &clock).unwrap(),
            None,
            "a different Ollama model can run"
        );
    }

    fn existing_true_cli() -> &'static str {
        if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        }
    }

    fn shared_for_reconcile(dir: &std::path::Path) -> std::sync::Arc<Shared> {
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let cli = existing_true_cli();
        let text = format!(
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
cli = "{cli}"
"#,
            db = dir.join("s.db").display(),
            root = dir.display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        Shared::from_config(dir.join("c.toml"), cfg).unwrap()
    }

    #[test]
    fn fail_claimed_marks_running_task_failed_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.db.upsert_task("task-etc", "/etc", None).unwrap();
        shared.db.set_status("task-etc", "running").unwrap();
        fail_claimed(
            &shared,
            "task-etc",
            &anyhow::anyhow!("/etc is not a git repository"),
        );
        let t = shared.db.get_task("task-etc").unwrap().unwrap();
        assert_eq!(t.status, "failed");
        assert!(
            t.result_text.contains("not a git repository"),
            "{}",
            t.result_text
        );
    }

    fn shared_with_cli(dir: &std::path::Path, cli: &str) -> std::sync::Arc<Shared> {
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let text = format!(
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
cli = "{cli}"
"#,
            db = dir.join("s.db").display(),
            root = dir.display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        Shared::from_config(dir.join("c.toml"), cfg).unwrap()
    }

    /// A stand-in "CLI" in its own process group, so killing its group can
    /// never reach the test runner.
    fn spawn_sleeper() -> std::process::Child {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn wait_exit(child: &mut std::process::Child, ms: u64) -> bool {
        let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        while std::time::Instant::now() < end {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn reap_orphans_at_start_kills_left_over_cli_and_selfheal_requeues() {
        // Regression (#5 item 5): serve was SIGKILLed while a CLI ran in its
        // own process group; the task stayed `running` forever.
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_with_cli(dir.path(), "/bin/sleep");
        let mut child = spawn_sleeper();
        shared.db.upsert_task("task-left", "/etc", None).unwrap();
        shared.db.set_status("task-left", "running").unwrap();
        let run = shared.db.start_run("task-left", "claude", "").unwrap();
        shared.db.set_run_pid(run, child.id()).unwrap();
        // Previous serve is gone: clear the test-process owner stamp so this
        // looks like a leftover CLI after SIGKILL of serve.
        shared.db.set_run_owner(run, None).unwrap();
        shared.db.set_task_owner("task-left", None).unwrap();

        assert_eq!(reap_orphans_at_start(&shared).unwrap(), 1);
        assert!(wait_exit(&mut child, 5000), "orphaned CLI must be killed");
        assert!(reconcile(&shared).unwrap() >= 1);
        let t = shared.db.get_task("task-left").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert!(
            t.result_text.contains("re-queued once") || t.result_text.contains("orphaned"),
            "{}",
            t.result_text
        );
        assert!(shared.db.open_runs().unwrap().is_empty());
    }

    #[test]
    fn reap_orphans_at_start_leaves_unrelated_or_inflight_pids_alone() {
        // A reused PID that is not the provider's CLI must never be killed,
        // and neither may a run this serve is still tracking.
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_with_cli(dir.path(), "/bin/true");
        let mut child = spawn_sleeper();
        shared.db.upsert_task("task-reused", "/etc", None).unwrap();
        let run = shared.db.start_run("task-reused", "claude", "").unwrap();
        shared.db.set_run_pid(run, child.id()).unwrap();
        assert_eq!(reap_orphans_at_start(&shared).unwrap(), 0);
        assert!(child.try_wait().unwrap().is_none(), "unrelated PID killed");

        let dir2 = tempfile::tempdir().unwrap();
        let shared2 = shared_with_cli(dir2.path(), "/bin/sleep");
        shared2.db.upsert_task("task-live", "/etc", None).unwrap();
        let run2 = shared2.db.start_run("task-live", "claude", "").unwrap();
        shared2.db.set_run_pid(run2, child.id()).unwrap();
        shared2.inflight.lock().unwrap().insert(
            "task-live".into(),
            InFlight {
                provider: "claude".into(),
                pid: child.id(),
                run_id: run2,
                kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
                shadow: false,
            },
        );
        assert_eq!(reap_orphans_at_start(&shared2).unwrap(), 0);
        assert_eq!(reconcile(&shared2).unwrap(), 0);
        assert!(child.try_wait().unwrap().is_none(), "in-flight CLI killed");
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn reap_orphans_at_start_spares_live_tui_owner() {
        // Serve restart must not kill a CLI owned by a live TUI / ask process.
        let dir = tempfile::tempdir().unwrap();
        let tui = shared_with_cli(dir.path(), "/bin/sleep");
        let mut child = spawn_sleeper();
        tui.db.upsert_task("cli-default", "/etc", None).unwrap();
        tui.db.set_status("cli-default", "running").unwrap();
        let run = tui.db.start_run("cli-default", "claude", "").unwrap();
        tui.db.set_run_pid(run, child.id()).unwrap();
        assert!(tui.db.list_runs(Some("cli-default")).unwrap()[0].owner_alive());

        let serve = Shared::from_config(
            dir.path().join("c.toml"),
            tui.config.read().unwrap().clone(),
        )
        .unwrap();
        assert!(
            serve.inflight.lock().unwrap().is_empty(),
            "new serve process has empty inflight"
        );
        assert_eq!(reap_orphans_at_start(&serve).unwrap(), 0);
        assert!(
            child.try_wait().unwrap().is_none(),
            "live TUI CLI must not be killed"
        );
        assert_eq!(reconcile(&serve).unwrap(), 0);
        let t = serve.db.get_task("cli-default").unwrap().unwrap();
        assert_eq!(t.status, "running");
        assert!(serve.db.open_run_for_task("cli-default").unwrap().is_some());
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn reap_orphans_at_start_still_reaps_dead_owner() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_with_cli(dir.path(), "/bin/sleep");
        let mut child = spawn_sleeper();
        shared.db.upsert_task("cli-dead", "/etc", None).unwrap();
        shared.db.set_status("cli-dead", "running").unwrap();
        let run = shared.db.start_run("cli-dead", "claude", "").unwrap();
        shared.db.set_run_pid(run, child.id()).unwrap();
        shared
            .db
            .set_run_owner(
                run,
                Some(&crate::owner::OwnerId {
                    pid: 1_999_999_999,
                    started: "1".into(),
                }),
            )
            .unwrap();
        assert_eq!(reap_orphans_at_start(&shared).unwrap(), 1);
        assert!(wait_exit(&mut child, 5000), "dead-owner CLI must be killed");
    }

    fn live_owner_child(child: &std::process::Child) -> crate::owner::OwnerId {
        let pid = i64::from(child.id());
        crate::owner::OwnerId {
            pid,
            started: crate::owner::process_start_token(pid).expect("child start token"),
        }
    }

    #[test]
    fn reconcile_spares_live_tui_run_without_cli_pid() {
        // Window between start_run and set_run_pid: serve must not mark failed.
        // TUI is a different live process (a sleeper), not this test binary.
        let dir = tempfile::tempdir().unwrap();
        let mut tui_proc = spawn_sleeper();
        let tui_owner = live_owner_child(&tui_proc);
        let tui = shared_for_reconcile(dir.path());
        tui.db.upsert_task("cli-default", "/etc", None).unwrap();
        tui.db.set_status("cli-default", "running").unwrap();
        let run = tui.db.start_run("cli-default", "grok", "m").unwrap();
        tui.db.set_run_owner(run, Some(&tui_owner)).unwrap();
        tui.db
            .set_task_owner("cli-default", Some(&tui_owner))
            .unwrap();
        assert!(tui.db.list_runs(Some("cli-default")).unwrap()[0].owner_alive());

        let serve = Shared::from_config(
            dir.path().join("c.toml"),
            tui.config.read().unwrap().clone(),
        )
        .unwrap();
        assert!(!reclaim_dead_open_run(&serve, "cli-default").unwrap());
        assert_eq!(reconcile(&serve).unwrap(), 0);
        assert_eq!(
            serve.db.get_task("cli-default").unwrap().unwrap().status,
            "running"
        );
        assert!(serve.db.open_run_for_task("cli-default").unwrap().is_some());
        let _ = tui_proc.kill();
        let _ = tui_proc.wait();
    }

    #[test]
    fn reconcile_spares_running_tui_task_with_live_owner_no_run() {
        // Window between claim_task and start_run.
        let dir = tempfile::tempdir().unwrap();
        let mut tui_proc = spawn_sleeper();
        let tui_owner = live_owner_child(&tui_proc);
        let tui = shared_for_reconcile(dir.path());
        tui.db.upsert_task("cli-work", "/etc", None).unwrap();
        tui.db.set_status("cli-work", "queued").unwrap();
        assert!(tui.db.claim_task("cli-work").unwrap());
        tui.db.set_task_owner("cli-work", Some(&tui_owner)).unwrap();
        assert!(tui.db.task_owner_alive("cli-work").unwrap());
        assert!(tui.db.open_run_for_task("cli-work").unwrap().is_none());

        let serve = Shared::from_config(
            dir.path().join("c.toml"),
            tui.config.read().unwrap().clone(),
        )
        .unwrap();
        assert_eq!(reconcile(&serve).unwrap(), 0);
        assert_eq!(
            serve.db.get_task("cli-work").unwrap().unwrap().status,
            "running"
        );
        let _ = tui_proc.kill();
        let _ = tui_proc.wait();
    }

    #[test]
    fn reconcile_leaves_held_and_retry_for_live_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mut tui_proc = spawn_sleeper();
        let tui_owner = live_owner_child(&tui_proc);
        let tui = shared_for_reconcile(dir.path());

        tui.db.upsert_task("held-1", "/etc", None).unwrap();
        tui.db.set_status("held-1", "held").unwrap();
        tui.db.set_hold("held-1", "after b failed", true).unwrap();
        tui.db.enqueue_message("held-1", "go", "cli").unwrap();
        let run = tui.db.start_run("held-1", "claude", "").unwrap();
        tui.db.set_run_owner(run, Some(&tui_owner)).unwrap();
        tui.db.set_task_owner("held-1", Some(&tui_owner)).unwrap();

        tui.db.upsert_task("retry-1", "/etc", None).unwrap();
        tui.db
            .set_retry("retry-1", 1, Some("2099-01-01T00:00:00.000Z"), "overloaded")
            .unwrap();
        tui.db.enqueue_message("retry-1", "go", "cli").unwrap();
        tui.db.set_task_owner("retry-1", Some(&tui_owner)).unwrap();

        let serve = Shared::from_config(
            dir.path().join("c.toml"),
            tui.config.read().unwrap().clone(),
        )
        .unwrap();
        assert_eq!(reap_orphans_at_start(&serve).unwrap(), 0);
        assert_eq!(reconcile(&serve).unwrap(), 0);
        let held = serve.db.get_task("held-1").unwrap().unwrap();
        assert_eq!(held.status, "held");
        assert_eq!(held.hold_reason, "after b failed");
        assert!(serve.db.open_run_for_task("held-1").unwrap().is_some());
        assert!(!requeue_if_pending(&serve, "held-1").unwrap());
        assert_eq!(serve.db.get_task("held-1").unwrap().unwrap().status, "held");
        let retry = serve.db.get_task("retry-1").unwrap().unwrap();
        assert_eq!(retry.status, "queued");
        assert_eq!(retry.retry_attempt, 1);
        assert_eq!(retry.retry_reason, "overloaded");
        let _ = tui_proc.kill();
        let _ = tui_proc.wait();
    }

    #[test]
    fn reconcile_still_fails_when_tui_owner_is_dead() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.db.upsert_task("cli-gone", "/etc", None).unwrap();
        shared.db.set_status("cli-gone", "running").unwrap();
        let run = shared.db.start_run("cli-gone", "claude", "m").unwrap();
        shared
            .db
            .set_run_owner(
                run,
                Some(&crate::owner::OwnerId {
                    pid: 1_999_999_999,
                    started: "1".into(),
                }),
            )
            .unwrap();
        shared
            .db
            .set_task_owner(
                "cli-gone",
                Some(&crate::owner::OwnerId {
                    pid: 1_999_999_999,
                    started: "1".into(),
                }),
            )
            .unwrap();
        assert!(reclaim_dead_open_run(&shared, "cli-gone").unwrap());
        let t = shared.db.get_task("cli-gone").unwrap().unwrap();
        assert_eq!(t.status, "failed");
        assert!(
            t.result_text.contains("orphaned") || t.result_text.contains("process gone"),
            "{}",
            t.result_text
        );
    }

    #[test]
    fn unavailable_counts_live_foreign_owner_runs() {
        let dir = tempfile::tempdir().unwrap();
        let tui = shared_with_cli(dir.path(), existing_true_cli());
        tui.db.upsert_task("cli-default", "/etc", None).unwrap();
        tui.db.start_run("cli-default", "claude", "").unwrap();
        let serve = Shared::from_config(
            dir.path().join("c.toml"),
            tui.config.read().unwrap().clone(),
        )
        .unwrap();
        let cfg = serve.config.read().unwrap().clone();
        let p = cfg.provider("claude").unwrap();
        let clock = crate::clock::Clock::system();
        let inflight = HashMap::new();
        assert_eq!(
            unavailable(&cfg, p, &serve.db, &inflight, false, &clock).unwrap(),
            Some("full"),
            "a live TUI run must fill max_parallel=1 for serve"
        );
    }

    #[test]
    fn reconcile_fails_open_run_whose_pid_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_with_cli(dir.path(), "/bin/sleep");
        let mut child = spawn_sleeper();
        let pid = child.id();
        child.kill().unwrap();
        child.wait().unwrap();
        shared.db.upsert_task("task-gone", "/etc", None).unwrap();
        shared.db.set_status("task-gone", "running").unwrap();
        let run = shared.db.start_run("task-gone", "claude", "").unwrap();
        shared.db.set_run_pid(run, pid).unwrap();
        shared.db.set_run_owner(run, None).unwrap();
        shared.db.set_task_owner("task-gone", None).unwrap();
        assert!(reconcile(&shared).unwrap() >= 1);
        let t = shared.db.get_task("task-gone").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert!(
            t.result_text.contains("re-queued once") || t.result_text.contains("process gone"),
            "{}",
            t.result_text
        );
        let runs = shared.db.list_runs(Some("task-gone")).unwrap();
        assert_eq!(
            runs.iter()
                .find(|r| r.id == run)
                .unwrap()
                .outcome
                .as_deref(),
            Some("reaped")
        );
    }

    #[test]
    fn reconcile_reaps_orphaned_running_task_without_run() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.db.upsert_task("task-orphan", "/etc", None).unwrap();
        shared.db.set_status("task-orphan", "running").unwrap();
        shared.db.set_task_owner("task-orphan", None).unwrap();
        let n = reconcile(&shared).unwrap();
        assert!(n >= 1, "expected to reap orphaned running task");
        let t = shared.db.get_task("task-orphan").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert!(
            t.result_text.contains("re-queued once")
                || t.result_text.contains("orphaned")
                || t.result_text.contains("setup"),
            "{}",
            t.result_text
        );
    }

    fn orphaned_running_with_worktree(
        shared: &Shared,
        key: &str,
        worktree: &std::path::Path,
    ) -> i64 {
        std::fs::create_dir_all(worktree).unwrap();
        shared.db.upsert_task(key, "/etc", None).unwrap();
        shared.db.set_status(key, "running").unwrap();
        shared
            .db
            .set_worktree(key, &worktree.display().to_string())
            .unwrap();
        let run = shared.db.start_run(key, "claude", "").unwrap();
        shared.db.set_run_pid(run, 1_999_999_999).unwrap();
        shared.db.set_run_owner(run, None).unwrap();
        shared.db.set_task_owner(key, None).unwrap();
        run
    }

    #[test]
    fn recover_restart_orphans_resumes_once_with_note() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        let wt = dir.path().join("wt");
        let run = orphaned_running_with_worktree(&shared, "task-resume", &wt);

        assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
        assert_eq!(reconcile(&shared).unwrap(), 0);
        let t = shared.db.get_task("task-resume").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert!(
            t.result_text.contains("atr restart") && t.result_text.contains("resuming"),
            "{}",
            t.result_text
        );
        let pending = shared.db.pending_messages("task-resume").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].body, prompt::RESTART_CONTINUE);
        assert_eq!(pending[0].source, "restart");
        let runs = shared.db.list_runs(Some("task-resume")).unwrap();
        let finished = runs.iter().find(|r| r.id == run).unwrap();
        assert_eq!(finished.outcome.as_deref(), Some("restarted"));
        assert_eq!(
            prompt::turn_preamble(finished.outcome.as_deref()),
            Some(prompt::RESTART_PREAMBLE)
        );
        assert!(prompt::RESTART_PREAMBLE.contains("atr restart"));
        assert!(prompt::RESTART_PREAMBLE.contains("git push"));
    }

    #[test]
    fn restart_resume_keeps_its_pool_slot() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        let repo = dir.path().join("ios");
        std::fs::create_dir_all(&repo).unwrap();
        let slot0 = worktree::pool_slot_path(dir.path(), &repo, "claude", 0);
        let slot1 = worktree::pool_slot_path(dir.path(), &repo, "claude", 1);
        std::fs::create_dir_all(&slot0).unwrap();
        shared
            .db
            .upsert_task("mini-299-fa2180dd-ios", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_status("mini-299-fa2180dd-ios", "running")
            .unwrap();
        shared
            .db
            .set_worktree("mini-299-fa2180dd-ios", &slot0.display().to_string())
            .unwrap();
        let run = shared
            .db
            .start_run("mini-299-fa2180dd-ios", "claude", "")
            .unwrap();
        shared.db.set_run_pid(run, 1_999_999_999).unwrap();
        shared.db.set_run_owner(run, None).unwrap();
        shared
            .db
            .set_task_owner("mini-299-fa2180dd-ios", None)
            .unwrap();

        assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
        let resumed = shared
            .db
            .get_task("mini-299-fa2180dd-ios")
            .unwrap()
            .unwrap();
        assert_eq!(resumed.status, "queued");

        shared
            .db
            .upsert_task("mini-282-05f5f64e-ios", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_status("mini-282-05f5f64e-ios", "running")
            .unwrap();
        let other = prepare_pool_slot(
            &shared.db,
            dir.path(),
            &repo,
            "claude",
            "mini-282-05f5f64e-ios",
            None,
            2,
            &[],
        )
        .unwrap();
        let (slot, dest) = other.expect("second task gets the free slot");
        assert_eq!(slot, 1);
        assert_eq!(dest, slot1);

        let again = prepare_pool_slot(
            &shared.db,
            dir.path(),
            &repo,
            "claude",
            "mini-299-fa2180dd-ios",
            Some(&slot0),
            2,
            &[],
        )
        .unwrap();
        let (slot, dest) = again.expect("resumed task keeps claude-0");
        assert_eq!(slot, 0);
        assert_eq!(dest, slot0);
    }

    #[test]
    fn prepare_pool_slot_refuses_tree_another_live_task_owns() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        let repo = dir.path().join("ios");
        std::fs::create_dir_all(&repo).unwrap();
        let slot0 = worktree::pool_slot_path(dir.path(), &repo, "claude", 0);
        shared
            .db
            .upsert_task("mini-299-fa2180dd-ios", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_status("mini-299-fa2180dd-ios", "running")
            .unwrap();
        shared
            .db
            .set_worktree("mini-299-fa2180dd-ios", &slot0.display().to_string())
            .unwrap();
        shared
            .db
            .upsert_task("mini-282-05f5f64e-ios", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_status("mini-282-05f5f64e-ios", "running")
            .unwrap();
        shared
            .db
            .set_worktree("mini-282-05f5f64e-ios", &slot0.display().to_string())
            .unwrap();
        assert_eq!(
            prepare_pool_slot(
                &shared.db,
                dir.path(),
                &repo,
                "claude",
                "mini-282-05f5f64e-ios",
                Some(&slot0),
                2,
                &[],
            )
            .unwrap()
            .map(|(slot, _)| slot),
            Some(1),
            "B must not be handed the worktree A is running in"
        );
        let owner = shared
            .db
            .worktree_blocked_by(&slot0, "mini-282-05f5f64e-ios", &[])
            .unwrap();
        assert_eq!(owner.as_deref(), Some("mini-299-fa2180dd-ios"));
    }

    #[test]
    fn recover_restart_orphans_second_restart_or_missing_worktree_or_prepare_fails() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        let wt = dir.path().join("wt");
        orphaned_running_with_worktree(&shared, "task-again", &wt);
        assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);

        // The resumed turn is now in flight and serve dies again.
        shared.db.set_status("task-again", "running").unwrap();
        let run2 = shared.db.start_run("task-again", "claude", "").unwrap();
        let ids: Vec<i64> = shared
            .db
            .pending_messages("task-again")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        shared.db.mark_consumed(&ids, run2).unwrap();
        shared.db.set_run_pid(run2, 1_999_999_998).unwrap();
        shared.db.set_run_owner(run2, None).unwrap();
        shared.db.set_task_owner("task-again", None).unwrap();
        assert_eq!(recover_restart_orphans(&shared).unwrap(), 0);
        assert!(reconcile(&shared).unwrap() >= 1);
        let t = shared.db.get_task("task-again").unwrap().unwrap();
        assert_eq!(t.status, "needs_attention");
        assert!(
            t.result_text.contains("after one automatic re-queue")
                || t.result_text.contains("orphaned")
                || t.result_text.contains("process gone"),
            "{}",
            t.result_text
        );

        let miss_dir = dir.path().join("miss");
        std::fs::create_dir_all(&miss_dir).unwrap();
        let missing = shared_for_reconcile(&miss_dir);
        missing
            .db
            .upsert_task("task-gone-wt", "/etc", None)
            .unwrap();
        missing.db.set_status("task-gone-wt", "running").unwrap();
        missing
            .db
            .set_worktree("task-gone-wt", "/no/such/worktree")
            .unwrap();
        let run = missing.db.start_run("task-gone-wt", "claude", "").unwrap();
        missing.db.set_run_pid(run, 1_999_999_997).unwrap();
        missing.db.set_run_owner(run, None).unwrap();
        missing.db.set_task_owner("task-gone-wt", None).unwrap();
        assert_eq!(recover_restart_orphans(&missing).unwrap(), 0);
        assert!(reconcile(&missing).unwrap() >= 1);
        let t = missing.db.get_task("task-gone-wt").unwrap().unwrap();
        assert_eq!(t.status, "needs_attention");
        assert!(
            t.result_text.contains("worktree missing") || t.result_text.contains("orphaned"),
            "{}",
            t.result_text
        );

        let prep_dir = dir.path().join("prep");
        std::fs::create_dir_all(&prep_dir).unwrap();
        let prep = shared_for_reconcile(&prep_dir);
        let prep_wt = dir.path().join("prep-wt");
        std::fs::create_dir_all(&prep_wt).unwrap();
        prep.db.upsert_task("task-prep", "/etc", None).unwrap();
        prep.db.set_status("task-prep", "running").unwrap();
        prep.db
            .set_worktree("task-prep", &prep_wt.display().to_string())
            .unwrap();
        prep.db.set_task_owner("task-prep", None).unwrap();
        assert_eq!(recover_restart_orphans(&prep).unwrap(), 0);
        assert!(reconcile(&prep).unwrap() >= 1);
        let t = prep.db.get_task("task-prep").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert!(
            t.result_text.contains("re-queued once")
                || t.result_text.contains("orphaned")
                || t.result_text.contains("setup"),
            "{}",
            t.result_text
        );
    }

    #[test]
    fn recover_restart_orphans_respects_config_off_and_held() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.config.write().unwrap().restart.resume = false;
        let wt = dir.path().join("wt");
        orphaned_running_with_worktree(&shared, "task-off", &wt);
        assert_eq!(recover_restart_orphans(&shared).unwrap(), 0);
        assert!(reconcile(&shared).unwrap() >= 1);
        assert_eq!(
            shared.db.get_task("task-off").unwrap().unwrap().status,
            "queued",
            "selfheal still re-queues once when [restart] resume is off"
        );

        let held_dir = dir.path().join("held");
        std::fs::create_dir_all(&held_dir).unwrap();
        let held = shared_for_reconcile(&held_dir);
        let held_wt = dir.path().join("held-wt");
        orphaned_running_with_worktree(&held, "held-1", &held_wt);
        held.db.set_status("held-1", "held").unwrap();
        held.db.set_hold("held-1", "after b failed", true).unwrap();
        assert_eq!(held.db.get_task("held-1").unwrap().unwrap().status, "held");
        assert_eq!(recover_restart_orphans(&held).unwrap(), 0);
        let _ = reconcile(&held).unwrap();
        let t = held.db.get_task("held-1").unwrap().unwrap();
        assert_eq!(t.status, "held");
        assert_eq!(t.hold_reason, "after b failed");
    }

    #[test]
    fn selfheal_reap_off_still_fails_dead_open_run() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.config.write().unwrap().selfheal.reap = false;
        let wt = dir.path().join("wt");
        orphaned_running_with_worktree(&shared, "task-off-heal", &wt);
        assert!(reconcile(&shared).unwrap() >= 1);
        let t = shared.db.get_task("task-off-heal").unwrap().unwrap();
        assert_eq!(t.status, "failed");
        assert!(
            t.result_text.contains("orphaned") || t.result_text.contains("process gone"),
            "{}",
            t.result_text
        );
    }

    #[test]
    fn reclaim_dead_open_run_reclaims_this_process_leftover_without_cli() {
        // A stale open run stamped with this process (crash after start_run,
        // or a test fixture) must not block the next TUI turn.
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.db.upsert_task("cli-default", "", None).unwrap();
        shared.db.set_status("cli-default", "running").unwrap();
        let run = shared.db.start_run("cli-default", "grok", "m").unwrap();
        shared.db.set_run_pid(run, 1_999_999_999).unwrap();
        assert!(reclaim_dead_open_run(&shared, "cli-default").unwrap());
        assert!(shared
            .db
            .open_run_for_task("cli-default")
            .unwrap()
            .is_none());
    }

    #[test]
    fn reclaim_dead_open_run_requeues_pending_without_clobbering_result_text() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        shared.db.upsert_task("cli-default", "", None).unwrap();
        shared.db.set_status("cli-default", "failed").unwrap();
        shared
            .db
            .set_task_result(
                "cli-default",
                "That looks like a stray keystroke — nothing for me to act on. What did you want to do?",
                "",
                None,
            )
            .unwrap();
        let run = shared
            .db
            .start_run("cli-default", "grok", "Available")
            .unwrap();
        shared.db.set_run_pid(run, 1_999_999_999).unwrap();
        shared.db.set_run_owner(run, None).unwrap();
        shared.db.set_task_owner("cli-default", None).unwrap();
        shared
            .db
            .enqueue_message("cli-default", "what can you do for me?", "cli")
            .unwrap();
        assert!(shared
            .db
            .open_run_for_task("cli-default")
            .unwrap()
            .is_some());
        assert!(reclaim_dead_open_run(&shared, "cli-default").unwrap());
        assert!(shared
            .db
            .open_run_for_task("cli-default")
            .unwrap()
            .is_none());
        let t = shared.db.get_task("cli-default").unwrap().unwrap();
        assert!(
            t.result_text.contains("stray keystroke"),
            "do not clobber older success: {}",
            t.result_text
        );
        assert!(requeue_if_pending(&shared, "cli-default").unwrap());
        assert_eq!(
            shared.db.get_task("cli-default").unwrap().unwrap().status,
            "queued"
        );
        assert_eq!(shared.db.pending_messages("cli-default").unwrap().len(), 1);
    }

    #[test]
    fn provider_hint_wins_over_config_order() {
        // Regression: `atr add --provider grok` must go to grok even though
        // claude is first in the order and idle.
        let dir = tempfile::tempdir().unwrap();
        let cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("hint-1", "/repo", None).unwrap();
        db.set_provider_hint("hint-1", "grok").unwrap();
        let clock = crate::clock::Clock::system();
        let inflight = HashMap::new();
        let t = db.get_task("hint-1").unwrap().unwrap();
        let picked = pick_provider(&cfg, &db, &inflight, &t, &clock)
            .unwrap()
            .expect("grok");
        assert_eq!(picked.name, "grok");
        // Already tried: falls back to the normal order.
        db.set_tried("hint-1", Some("grok")).unwrap();
        let t = db.get_task("hint-1").unwrap().unwrap();
        let picked = pick_provider(&cfg, &db, &inflight, &t, &clock)
            .unwrap()
            .expect("claude");
        assert_eq!(picked.name, "claude");
        // Unknown hint is ignored rather than stalling the task.
        db.upsert_task("hint-2", "/repo", None).unwrap();
        db.set_provider_hint("hint-2", "nope").unwrap();
        let t = db.get_task("hint-2").unwrap().unwrap();
        let picked = pick_provider(&cfg, &db, &inflight, &t, &clock)
            .unwrap()
            .expect("claude");
        assert_eq!(picked.name, "claude");
    }

    fn fake_cli(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn needs_cfg(dir: &std::path::Path, desktop_check: &str) -> crate::config::Config {
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
desktop_check = "{check}"
[github]
poll_interval = "60s"
[[provider]]
name = "claude"
kind = "claude"
cli = "{a}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{b}"
capabilities = "browser"
[[provider]]
name = "desk"
kind = "codex"
cli = "{c}"
capabilities = ["browser", "desktop"]
"#,
            db = dir.join("s.db").display(),
            root = dir.display(),
            check = desktop_check,
            a = fake_cli(dir, "fake-claude").display(),
            b = fake_cli(dir, "fake-grok").display(),
            c = fake_cli(dir, "fake-codex").display(),
        );
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        crate::config::Config::from_raw(raw).unwrap()
    }

    fn pick_name(cfg: &crate::config::Config, db: &Db, key: &str) -> Option<String> {
        let t = db.get_task(key).unwrap().unwrap();
        pick_provider(cfg, db, &HashMap::new(), &t, &crate::clock::Clock::system())
            .unwrap()
            .map(|p| p.name)
    }

    #[test]
    fn needs_route_to_capable_providers() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = needs_cfg(dir.path(), "true");
        assert_eq!(cfg.provider("grok").unwrap().capabilities, vec!["browser"]);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("plain", "/repo", None).unwrap();
        assert_eq!(pick_name(&cfg, &db, "plain").as_deref(), Some("claude"));

        db.upsert_task("web", "/repo", None).unwrap();
        db.set_task_needs("web", "browser").unwrap();
        assert_eq!(pick_name(&cfg, &db, "web").as_deref(), Some("grok"));

        // A hint for an incapable provider is ignored.
        db.set_provider_hint("web", "claude").unwrap();
        assert_eq!(pick_name(&cfg, &db, "web").as_deref(), Some("grok"));

        // GitHub `needs:browser` label works without stored needs.
        db.upsert_task("gh", "/repo", None).unwrap();
        db.set_task_labels("gh", "for:atr,needs:browser").unwrap();
        assert_eq!(pick_name(&cfg, &db, "gh").as_deref(), Some("grok"));

        db.upsert_task("gui", "/repo", None).unwrap();
        db.set_task_needs("gui", "desktop").unwrap();
        assert_eq!(pick_name(&cfg, &db, "gui").as_deref(), Some("desk"));

        // No capable provider left: wait instead of using an incapable one.
        db.set_tried("web", Some("grok,desk")).unwrap();
        assert_eq!(pick_name(&cfg, &db, "web"), None);
    }

    #[test]
    fn desktop_tasks_wait_for_unlocked_session() {
        let dir = tempfile::tempdir().unwrap();
        let flag = dir.path().join("session-unlocked");
        // Fake session probe: ready only while the flag file exists.
        let probe = dir.path().join("fake-session");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&probe, format!("#!/bin/sh\ntest -e '{}'\n", flag.display())).unwrap();
            std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let locked = needs_cfg(dir.path(), &probe.display().to_string());
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("gui", "/repo", None).unwrap();
        db.set_task_needs("gui", "desktop").unwrap();
        db.upsert_task("web", "/repo", None).unwrap();
        db.set_task_needs("web", "browser").unwrap();
        assert_eq!(pick_name(&locked, &db, "gui"), None, "locked: wait");
        // Browser tasks don't need the graphical session.
        assert_eq!(pick_name(&locked, &db, "web").as_deref(), Some("grok"));

        std::fs::write(&flag, "").unwrap();
        // Different command string so the short probe cache is bypassed.
        let unlocked = needs_cfg(dir.path(), &format!("sh {}", probe.display()));
        assert_eq!(pick_name(&unlocked, &db, "gui").as_deref(), Some("desk"));
    }

    fn model_pin_task(db: &Db, key: &str) -> crate::db::Task {
        db.upsert_task(key, "/repo", None).unwrap();
        db.set_provider_hint(key, "grok").unwrap();
        db.set_model_override(key, "grok-override-9").unwrap();
        db.get_task(key).unwrap().unwrap()
    }

    fn pick(
        cfg: &Config,
        db: &Db,
        inflight: &HashMap<String, InFlight>,
        t: &crate::db::Task,
    ) -> Option<String> {
        pick_provider(cfg, db, inflight, t, &crate::clock::Clock::system())
            .unwrap()
            .map(|p| p.name)
    }

    #[test]
    fn model_pin_runs_on_its_provider_ignoring_order_and_stale_state() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let t = model_pin_task(&db, "pin-1");
        let none = HashMap::new();
        assert_eq!(pick(&cfg, &db, &none, &t).as_deref(), Some("grok"));
        assert_eq!(strict_provider(&t), Some("grok"));
        // An older soft run on claude, or a `tried` left by it, changes nothing.
        db.set_provider_session("pin-1", Some("claude"), Some("sid"))
            .unwrap();
        db.set_tried("pin-1", Some("grok")).unwrap();
        let t = db.get_task("pin-1").unwrap().unwrap();
        assert_eq!(pick(&cfg, &db, &none, &t).as_deref(), Some("grok"));
    }

    #[test]
    fn model_pin_waits_while_its_provider_is_busy_cooling_or_degraded() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
        cfg.providers[1].max_parallel = 1;
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let t = model_pin_task(&db, "pin-2");

        let mut busy = HashMap::new();
        busy.insert(
            "other".to_string(),
            InFlight {
                provider: "grok".into(),
                pid: 0,
                run_id: 0,
                kill: Arc::new(Mutex::new(None)),
                shadow: false,
            },
        );
        assert_eq!(
            pick(&cfg, &db, &busy, &t),
            None,
            "claude is free but not allowed"
        );

        let none = HashMap::new();
        let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
        db.set_cooldown("grok", &until).unwrap();
        assert_eq!(pick(&cfg, &db, &none, &t), None);
        // A session on it does not skip the wait.
        db.set_provider_session("pin-2", Some("grok"), Some("sid"))
            .unwrap();
        let t = db.get_task("pin-2").unwrap().unwrap();
        assert_eq!(pick(&cfg, &db, &none, &t), None);
        db.set_cooldown("grok", "2000-01-01T00:00:00Z").unwrap();

        db.set_degraded_until("grok", Some(&until)).unwrap();
        assert_eq!(pick(&cfg, &db, &none, &t), None);
    }

    #[test]
    fn model_pin_reports_why_its_provider_cannot_run() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        let t = model_pin_task(&db, "pin-3");
        assert_eq!(strict_pin_unusable(&cfg, &db, &t), None);
        cfg.providers[1].enabled = false;
        assert_eq!(
            strict_pin_unusable(&cfg, &db, &t).as_deref(),
            Some("provider grok is disabled")
        );
        assert_eq!(pick(&cfg, &db, &HashMap::new(), &t), None);
    }

    #[test]
    fn provider_hint_without_a_model_is_not_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("soft-1", "/repo", None).unwrap();
        db.set_provider_hint("soft-1", "grok").unwrap();
        let t = db.get_task("soft-1").unwrap().unwrap();
        assert!(!strictly_pinned(&t));
        assert_eq!(strict_provider(&t), None);
        cfg.providers[1].enabled = false;
        assert_eq!(
            pick(&cfg, &db, &HashMap::new(), &t).as_deref(),
            Some("claude")
        );
    }

    #[test]
    fn assistant_stall_leaves_provider_health_untouched() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            cli = cli,
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        let shared =
            crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
        shared.db.upsert_task("tg42", "/repo", None).unwrap();
        shared.db.set_status("tg42", "running").unwrap();
        let run = shared.db.start_run("tg42", "grok", "").unwrap();
        shared.db.enqueue_message("tg42", "hi", "telegram").unwrap();
        let ids: Vec<i64> = shared
            .db
            .pending_messages("tg42")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        shared.db.mark_consumed(&ids, run).unwrap();

        let provider = cfg
            .providers
            .iter()
            .find(|p| p.name == "grok")
            .unwrap()
            .clone();
        assert_eq!(
            record_stall(&shared, &cfg, "tg42", &provider, run, true, false).unwrap(),
            StallFollowup::Done
        );
        let (cooling, degraded) = shared.db.provider_blocked("grok").unwrap();
        assert!(
            !cooling && !degraded,
            "assistant stall must not cool or degrade grok"
        );
        let t = shared.db.get_task("tg42").unwrap().unwrap();
        assert_eq!(t.status, "failed");
        assert_eq!(t.stall_retries, 0);

        shared.db.upsert_task("work-1", "/repo", None).unwrap();
        shared.db.set_status("work-1", "running").unwrap();
        let run2 = shared.db.start_run("work-1", "grok", "").unwrap();
        shared.db.enqueue_message("work-1", "do it", "cli").unwrap();
        let ids: Vec<i64> = shared
            .db
            .pending_messages("work-1")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        shared.db.mark_consumed(&ids, run2).unwrap();
        assert_eq!(
            record_stall(&shared, &cfg, "work-1", &provider, run2, false, false).unwrap(),
            StallFollowup::Done
        );
        let (_, degraded) = shared.db.provider_blocked("grok").unwrap();
        assert!(degraded, "normal stall still degrades the provider");
        let t = shared.db.get_task("work-1").unwrap().unwrap();
        assert_eq!(t.status, "queued");
    }

    #[test]
    fn cap_messages_are_not_stall_or_hang() {
        let resume = cap_resume_text(
            "mini-9674b0fc-proof",
            "claude",
            Duration::from_secs(90 * 60),
            1,
            1,
        );
        assert_eq!(
            resume,
            "cap reached mini-9674b0fc-proof provider=claude after 90m, resuming same session (1/1)"
        );
        assert!(!resume.contains("stalled"));
        assert!(!resume.contains("hang"));
        assert!(!resume.contains("heartbeat"));
        let hang = stall_hang_text("mini-9674b0fc-proof", "claude");
        assert_eq!(
            hang,
            "stalled mini-9674b0fc-proof provider=claude (CLI hang / heartbeat)"
        );
        let next = cap_exhausted_next_action(false, true, "claude");
        let exhausted = cap_exhausted_text("mini-9674b0fc-proof", 1, 1, &next);
        assert_eq!(
            exhausted,
            "cap reached mini-9674b0fc-proof, same-session retries exhausted (1/1), not overflowing pinned provider=claude; marking needs_attention"
        );
        assert!(!exhausted.contains("stalled"));
        assert!(!exhausted.contains("hang"));
        assert_eq!(
            cap_exhausted_next_action(true, false, "claude"),
            "overflowing to next provider"
        );
    }

    #[test]
    fn cap_exhaust_is_not_a_usage_limit_and_does_not_overflow_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            cli = cli,
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        let shared =
            crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
        shared
            .db
            .upsert_task("mini-9674b0fc-proof", "/repo", None)
            .unwrap();
        shared
            .db
            .set_provider_hint("mini-9674b0fc-proof", "claude")
            .unwrap();
        shared
            .db
            .set_status("mini-9674b0fc-proof", "running")
            .unwrap();
        let run = shared
            .db
            .start_run("mini-9674b0fc-proof", "claude", "")
            .unwrap();
        shared
            .db
            .enqueue_message("mini-9674b0fc-proof", "prove it", "cli")
            .unwrap();
        let ids: Vec<i64> = shared
            .db
            .pending_messages("mini-9674b0fc-proof")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        shared.db.mark_consumed(&ids, run).unwrap();
        let provider = cfg
            .providers
            .iter()
            .find(|p| p.name == "claude")
            .unwrap()
            .clone();

        assert_eq!(
            record_cap_hit(
                &shared,
                &cfg,
                "mini-9674b0fc-proof",
                &provider,
                run,
                false,
                false
            )
            .unwrap(),
            StallFollowup::Done
        );
        let t = shared.db.get_task("mini-9674b0fc-proof").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert_eq!(t.stall_retries, 1);
        let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
        assert!(!cooling && !degraded, "cap resume must not cool or degrade");

        let run2 = shared
            .db
            .start_run("mini-9674b0fc-proof", "claude", "")
            .unwrap();
        assert_eq!(
            record_cap_hit(
                &shared,
                &cfg,
                "mini-9674b0fc-proof",
                &provider,
                run2,
                false,
                false
            )
            .unwrap(),
            StallFollowup::Done
        );
        let t = shared.db.get_task("mini-9674b0fc-proof").unwrap().unwrap();
        assert_eq!(t.status, "needs_attention");
        let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
        assert!(
            !cooling && !degraded,
            "cap exhaust must not look like a usage limit"
        );
        assert_ne!(
            unavailable(
                &cfg,
                &provider,
                &shared.db,
                &HashMap::new(),
                false,
                &Clock::system()
            )
            .unwrap(),
            Some("limit")
        );
        assert_eq!(
            crate::config::WALL_CLOCK_CAP_REASON,
            "wall_clock_cap",
            "cap skip reason is distinct from limit"
        );
    }

    #[test]
    fn cap_exhaust_overflows_unpinned_without_limit_reason() {
        let dir = tempfile::tempdir().unwrap();
        let cli = if std::path::Path::new("/bin/true").exists() {
            "/bin/true"
        } else {
            "/usr/bin/true"
        };
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            cli = cli,
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        let shared =
            crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
        shared.db.upsert_task("free-1", "/repo", None).unwrap();
        shared.db.set_stall_retries("free-1", 1).unwrap();
        shared.db.set_status("free-1", "running").unwrap();
        let run = shared.db.start_run("free-1", "claude", "").unwrap();
        shared.db.enqueue_message("free-1", "go", "cli").unwrap();
        let ids: Vec<i64> = shared
            .db
            .pending_messages("free-1")
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        shared.db.mark_consumed(&ids, run).unwrap();
        let provider = cfg
            .providers
            .iter()
            .find(|p| p.name == "claude")
            .unwrap()
            .clone();
        assert_eq!(
            record_cap_hit(&shared, &cfg, "free-1", &provider, run, false, false).unwrap(),
            StallFollowup::Failover
        );
        let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
        assert!(!cooling && !degraded);
        assert_ne!(
            unavailable(
                &cfg,
                &provider,
                &shared.db,
                &HashMap::new(),
                false,
                &Clock::system()
            )
            .unwrap(),
            Some("limit"),
            "cap overflow must not classify claude as limit"
        );
    }
}

use crate::util::ResultLogExt;
mod dispatch;
mod execute;
mod failover;
pub mod metrics;
mod pick;
mod reconcile;
mod review;
mod stop;

#[cfg(test)]
mod host_slot_tests;
#[cfg(test)]
mod metrics_tests;
#[cfg(test)]
mod proof_lane_tests;
#[cfg(test)]
mod proof_target_tests;
#[cfg(test)]
mod stop_tests;
#[cfg(test)]
mod swarm_tests;
#[cfg(test)]
mod tests;

use crate::app::{ConfigHandle, InFlight, Shared};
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
use jiff::SignedDuration;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use dispatch::{
    dispatch_available, dispatch_key, fail_strict_arm, record_task_timeout, scheduler_loop,
    serve_dispatches, strict_pin_unusable, strict_provider, strictly_pinned, MODEL_PIN_EVENT,
};
pub(crate) use pick::pick_driver_fallback;
pub use pick::soft_model_key;
pub use pick::{
    apply_soft_model, apply_task_model, assistant_provider_now, cooldown_wait_reason,
    listed_provider_now, pick_provider, provider_has, provider_skip_reason, slot_wait_reason,
    strict_wait_reason,
};
#[cfg(test)]
pub(crate) use reconcile::backfill_inflight_pid_tokens;
pub(crate) use reconcile::counts_as_auto_requeue;
pub use reconcile::{
    reap_orphans_at_start, reclaim_dead_open_run, reconcile, reconcile_loop,
    recover_restart_orphans, requeue_if_pending, DIED_EXIT_CODE, STOP_EXIT_CODE,
};
pub use stop::{stop_runs, stop_runs_begin, stop_runs_finish, StoppedRun};

pub(crate) use dispatch::live_provider_count;
use dispatch::{fail_strict, live_ollama_same_model};
use execute::{git_diff, run_claimed};
use failover::{failover_has_next, handle_failover, try_transient_retry};
use pick::{apply_task_agent, log_skips, pick_detail, pick_with_slots, waiting_for_desktop};
use review::{maybe_review, ReviewAfter};

#[cfg(test)]
use dispatch::{order_runnable, repo_inflight_count, DispatchPauses};
#[cfg(test)]
use execute::{
    ensure_session, interrupted_session_resumable, is_cap_same_session_retry, low_cache_hit,
    prepare_pool_slot, record_run_usage, run_claimed_with_proof_timings, should_warn_low_cache,
};
#[cfg(test)]
use failover::{settle_no_provider, waiting_on_cooldown};
#[cfg(test)]
use pick::unavailable;

pub(crate) fn notify_run(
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
    // #402 items: off, a no-op; on, never fails or delays this path.
    crate::items::on_task_event(shared, cfg, event, body, &snap);
    // #402 automations: "tell me when task … ends" waits; same rules.
    crate::automations::on_task_event(shared, cfg, event, body, &snap);
    if notify::is_attention(event, body) {
        // #424 (a cap park too): the views that read this task later name the same class.
        notify::record_class(&shared.db, &snap, body);
    }
    // #424: left to the hub: no card, no Slack thread report either.
    if notify::left_to_hub(cfg, event, body, Some(&snap)) {
        // Held in the state db until the hub has it (or sent from here). If
        // it cannot be held, it goes the usual way now.
        match crate::hub_report::hold_for_hub(&shared.db, &snap.key, event, body) {
            Ok(()) => return,
            Err(e) => tracing::warn!(
                task = %snap.key,
                "needs_attention for the hub not held, sending it from here: {e:#}"
            ),
        }
    }
    // #402 watch: while the assistant supervises, it speaks for this event
    // (one message per incident) instead of atr's own chat alert.
    if crate::telegram::watch::on_event(shared, cfg, event, body, &snap).handled() {
        if !crate::hub_report::defer_tincan_to_hub(cfg, event, Some(&snap)) {
            crate::tincan::notify(cfg, event, body, snap.shadow, Some(&snap));
        }
        // The chat or thread that started the task still gets its line.
        let card = crate::telegram::alert::build_task_alert(&shared.db, cfg, event, body, &snap);
        let watch_to = crate::telegram::watch::target(&shared.db, cfg);
        crate::telegram::report_back_watched(
            &shared.db,
            &shared.fleet,
            cfg,
            event,
            &card,
            &snap,
            watch_to.as_ref(),
        );
        return;
    }
    let card = crate::telegram::alert::build_task_alert(&shared.db, cfg, event, body, &snap);
    // #447: here, or through the hub's chat bot; Tincan goes via hub_handles_tincan.
    crate::hub_report::emit_task_alert(&shared.db, cfg, event, body, &card, &snap);
    crate::telegram::report_back(&shared.db, &shared.fleet, cfg, event, &card, &snap);
}

pub(super) fn notify_run_key(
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
/// It removes only its own entry (`kill` is that entry's cell): a chat turn
/// frees its key before the slot drops, and the next turn may hold it by
/// then (#486).
pub(super) struct InflightSlot {
    pub(super) shared: Arc<Shared>,
    pub(super) key: String,
    pub(super) kill: Arc<Mutex<Option<u32>>>,
}

impl Drop for InflightSlot {
    fn drop(&mut self) {
        self.shared.release_inflight(&self.key, &self.kill);
        self.shared
            .caches
            .swarm
            .prune_if_settled(&self.shared.db, &self.key);
        self.shared.run.kick.notify_waiters();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StallFollowup {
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
pub(super) fn record_stall(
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
pub(super) fn record_cap_hit(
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
        notify_run(
            shared,
            cfg,
            notify::Event::CapReached,
            &cap_exhausted_text(key, n, max, &next),
            &task,
        );
        Ok(StallFollowup::Failover)
    } else {
        let msg = format!(
            "run wall-clock cap exceeded after {} (retries {n}/{max}); {next}",
            crate::duration::format_duration(policy.run_timeout)
        );
        let model_text = crate::output::last_text(&shared.db, key);
        shared
            .db
            .set_task_result(key, &msg, "", None)
            .or_log("db.set_task_result");
        shared.db.set_status(key, "needs_attention")?;
        notify_run(
            shared,
            cfg,
            notify::Event::CapReached,
            &cap_exhausted_text(key, n, max, &next),
            &task,
        );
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
                reason: msg,
                model_text,
            },
        );
        Ok(StallFollowup::Done)
    }
}

pub(super) fn hold_blocked(shared: &Shared, cfg: &Config, task: &crate::db::Task, reason: &str) {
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
    shared
        .db
        .set_hold(&task.key, reason, true)
        .or_log("db.set_hold");
}

pub(super) fn notify_held_dependents(shared: &Shared, cfg: &Config, key: &str, shadow: bool) {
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
        shared
            .db
            .set_hold(&child, &reason, true)
            .or_log("db.set_hold");
    }
}

pub(super) fn finish_waiting(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    provider: &str,
    shadow: bool,
) -> Result<()> {
    let more = !shared.db.pending_messages(key)?.is_empty();
    // A `pr` or `branch` task is delivered before its status says it rests
    // (#299): the hub and the reporter read `waiting` as "passed", so the
    // task must not show it while the commit, the push and the pull request
    // are still to come, or when they did not happen at all.
    let checked = !more
        && shared
            .db
            .get_task(key)?
            .is_some_and(|t| crate::output::delivery_checked(&t));
    if checked {
        let pr_target = crate::target_branch::get(&shared.db, key).filter(|t| t.is_existing_pr());
        // #512: if the agent itself declared `VERDICT: FAIL` on an existing-PR
        // code lane, do not push broken commits to the PR branch; park in
        // `needs_attention` and post the PR comment with that verdict.
        if let Some(t) = pr_target.as_ref() {
            let text = crate::output::last_text(&shared.db, key);
            if matches!(
                crate::lane_verdict::parse(&text),
                Some((crate::lane_verdict::Verdict::Fail, _))
            ) {
                let task = shared.db.get_task(key)?.unwrap_or_default();
                shared
                    .db
                    .set_task_result(key, &text, &task.result_diff, None)?;
                shared.db.set_status(key, "needs_attention")?;
                tracing::warn!(task = %key, provider, "code lane reported VERDICT: FAIL; not pushing");
                notify_run_key(
                    shared,
                    cfg,
                    notify::Event::NeedsAttention,
                    &format!("needs_attention {key} (code lane VERDICT: FAIL)"),
                    key,
                    shadow,
                );
                crate::output::maybe_post_code_pr_comment(
                    &shared.config,
                    &shared.db,
                    cfg,
                    key,
                    &crate::output::CodeEnding::NotDelivered {
                        branch: t.branch.clone(),
                        reason: "agent reported VERDICT: FAIL; changes were not pushed".into(),
                        model_text: text,
                    },
                );
                return Ok(());
            }
        }
        let delivery_error = crate::output::finalize(shared, key).err().map(|e| {
            tracing::warn!(task = %key, "output delivery: {e:#}");
            format!("{e:#}")
        });
        let task = shared.db.get_task(key)?.unwrap_or_default();
        if let Some(gap) = crate::output::delivery_gap(cfg, &task) {
            let text = crate::output::last_text(&shared.db, key);
            let report =
                crate::output::undelivered_report(&task, &gap, delivery_error.as_deref(), &text);
            shared
                .db
                .set_task_result(key, &report, &task.result_diff, None)?;
            shared.db.set_status(key, "needs_attention")?;
            tracing::warn!(task = %key, provider, "{report}");
            notify_run_key(
                shared,
                cfg,
                notify::Event::NeedsAttention,
                &format!(
                    "needs_attention {key} ({}: {gap})",
                    crate::hub::NOTHING_DELIVERED
                ),
                key,
                shadow,
            );
            if let Some(t) = pr_target.as_ref() {
                let ending = code_ending_for_delivery_gap(&t.branch, &gap, delivery_error, text);
                crate::output::maybe_post_code_pr_comment(
                    &shared.config,
                    &shared.db,
                    cfg,
                    key,
                    &ending,
                );
            }
            return Ok(());
        }
        crate::output::note_undelivered(&shared.db, key);
        if let Some(t) = pr_target.as_ref() {
            let text = crate::output::last_text(&shared.db, key);
            let head_sha = task
                .worktree
                .as_deref()
                .filter(|w| !w.is_empty())
                .and_then(|w| worktree::resolve_commit(std::path::Path::new(w), "HEAD"));
            crate::output::maybe_post_code_pr_comment(
                &shared.config,
                &shared.db,
                cfg,
                key,
                &crate::output::CodeEnding::Delivered {
                    branch: t.branch.clone(),
                    head_sha,
                    model_text: text,
                },
            );
        }
        // A follow-up that arrived while the work was being delivered.
        let more = !shared.db.pending_messages(key)?.is_empty();
        shared
            .db
            .set_status(key, if more { "queued" } else { "waiting" })?;
        if more {
            shared.run.kick.notify_waiters();
        }
    } else {
        // What the turn left in the worktree is on record before the task
        // shows `waiting`: a hub that reads `/status` in between must not
        // see a resting coding task with nothing said about its tree.
        if !more {
            crate::output::note_undelivered(&shared.db, key);
            // The turn's final message too (#362): a proof lane's verdict is
            // read from it the moment the task shows `waiting`, and
            // `finalize` below stores it only after a `git diff`. The diff
            // stays the previous one until `finalize` replaces it.
            store_final_text(&shared.db, key)?;
        }
        if more {
            shared.db.set_status(key, "queued")?;
            shared.run.kick.notify_waiters();
        } else {
            let is_patch = shared.db.get_task(key)?.is_some_and(|t| {
                crate::task::OutputKind::parse(&t.output_kind).ok()
                    == Some(crate::task::OutputKind::Patch)
            });
            if is_patch {
                if let Err(e) = crate::output::finalize(shared, key) {
                    tracing::warn!(task = %key, "output delivery: {e:#}");
                    let task = shared.db.get_task(key)?.unwrap_or_default();
                    let text = crate::output::last_text(&shared.db, key);
                    let report = if text.trim().is_empty() {
                        format!("Delivery failed: {e:#}")
                    } else {
                        format!("Delivery failed: {e:#}\n\n{text}")
                    };
                    shared
                        .db
                        .set_task_result(key, &report, &task.result_diff, None)?;
                    shared.db.set_status(key, "needs_attention")?;
                    notify_run_key(
                        shared,
                        cfg,
                        notify::Event::NeedsAttention,
                        &format!("needs_attention {key} (delivery failed: {e:#})"),
                        key,
                        shadow,
                    );
                    return Ok(());
                }
                let more = !shared.db.pending_messages(key)?.is_empty();
                shared
                    .db
                    .set_status(key, if more { "queued" } else { "waiting" })?;
                if more {
                    shared.run.kick.notify_waiters();
                }
            } else {
                shared.db.set_status(key, "waiting")?;
                if let Err(e) = crate::output::finalize(shared, key) {
                    tracing::warn!(task = %key, "output delivery: {e:#}");
                }
            }
        }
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
    maybe_finish_parent(&shared.db, key)?;
    Ok(())
}

/// Choose the code-lane PR comment ending when `delivery_gap` finds undelivered
/// work after `output::finalize`. Only actual push/rebase/fork failures become
/// `PushRefused`; uncommitted files or "no commit past ..." (where nothing was
/// pushed) become `NotDelivered` naming the real delivery gap.
pub(super) fn code_ending_for_delivery_gap(
    branch: &str,
    gap: &str,
    delivery_error: Option<String>,
    model_text: String,
) -> crate::output::CodeEnding {
    match delivery_error {
        Some(why)
            if !why.contains("nothing to open a PR for") && !why.contains("no commits past") =>
        {
            crate::output::CodeEnding::PushRefused {
                branch: branch.to_string(),
                reason: why,
                model_text,
            }
        }
        Some(why) => crate::output::CodeEnding::NotDelivered {
            branch: branch.to_string(),
            reason: format!("{gap} ({why})"),
            model_text,
        },
        None => crate::output::CodeEnding::NotDelivered {
            branch: branch.to_string(),
            reason: gap.to_string(),
            model_text,
        },
    }
}

/// Store the task's last agent message as its result, keeping its diff and
/// pull request as they are (#362).
fn store_final_text(db: &Db, key: &str) -> Result<()> {
    let Some(task) = db.get_task(key)? else {
        return Ok(());
    };
    let text = crate::output::last_text(db, key);
    db.set_task_result(key, &text, &task.result_diff, None)
}

pub(super) fn maybe_finish_parent(db: &Db, child_key: &str) -> Result<()> {
    let Some(task) = db.get_task(child_key)? else {
        return Ok(());
    };
    let Some(parent) = task.parent_key else {
        return Ok(());
    };
    // Compare parents are settled by the judge (`compare::after_arm`).
    if task.role == crate::compare::ARM_ROLE {
        return Ok(());
    }
    let kids = db.children_of(&parent)?;
    if kids.is_empty() {
        return Ok(());
    }
    if kids
        .iter()
        .all(|k| matches!(k.status.as_str(), "waiting" | "done"))
    {
        db.set_status(&parent, "waiting")?;
    }
    Ok(())
}

pub(super) fn finish_plan(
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
            shared.run.kick.notify_waiters();
        }
        Err(e) => {
            tracing::warn!(task = %key, "planner parse failed: {e:#}; running as one task");
            shared.db.unconsume_run(run_id)?;
            shared.db.set_task_role(key, "worker")?;
            shared.db.set_status(key, "queued")?;
            shared.run.kick.notify_waiters();
        }
    }
    Ok(())
}

pub(crate) fn fail_claimed(config: &ConfigHandle, db: &Db, key: &str, err: &anyhow::Error) {
    let reason = format!("{err:#}");
    tracing::error!(task = %key, "run failed: {reason}");
    let cfg = config.snapshot();
    crate::runnerlock::release_for_task(&cfg, key);
    db.release_pool_slots(key).or_log("db.release_pool_slots");
    if let Ok(Some(run_id)) = db.open_run_for_task(key) {
        db.finish_run(run_id, "failed", Some(-1))
            .or_log("db.finish_run");
    }
    db.set_task_result(key, &reason, "", None)
        .or_log("db.set_task_result");
    db.set_status(key, "failed").or_log("db.set_status");
    let branch = crate::target_branch::get(db, key)
        .map(|t| t.branch)
        .unwrap_or_default();
    crate::output::maybe_post_code_pr_comment(
        config,
        db,
        &cfg,
        key,
        &crate::output::CodeEnding::NotDelivered {
            branch,
            reason,
            model_text: crate::output::last_text(db, key),
        },
    );
}

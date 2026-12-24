use super::*;
use crate::app::RunState;
use crate::util::ResultLogExt;

pub(super) async fn handle_failover(
    shared: &Shared,
    cfg: &Config,
    key: &str,
    current: &Provider,
    result: &runner::RunResult,
    run_id: i64,
    worktree: &std::path::Path,
) -> Result<()> {
    if let Some(task) = shared.db.get_task(key)?.filter(strictly_pinned) {
        crate::util::blocking_here(|| {
            fail_strict(
                shared,
                cfg,
                &task,
                Some(run_id),
                &format!("{} ended with {}", current.name, result.outcome),
            )
        });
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
    let brief = crate::util::blocking_here(|| crate::handoff::build_for_switch(
        cfg,
        &shared.db,
        key,
        &task,
        worktree,
        &current.name,
        &result.outcome,
        Some(result),
        Some(run_id),
    ))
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
    shared
        .db
        .set_run_handoff(run_id, &brief)
        .or_log("db.set_run_handoff");
    shared
        .db
        .release_pool_slots(key)
        .or_log("db.release_pool_slots");
    shared.db.set_status(key, "queued")?;

    let inflight = crate::util::lock_or_recover(&shared.run.inflight).clone();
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
                shared
                    .db
                    .set_task_result(key, &why, "", None)
                    .or_log("db.set_task_result");
            }
            notify_run(
                shared,
                cfg,
                notify::Event::Failed,
                &format!("failed {key} ({why})"),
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
                    reason: why,
                    model_text: crate::output::last_text(&shared.db, key),
                },
            );
        }
    }
    Ok(())
}

pub(super) fn settle_no_provider(
    cfg: &Config,
    db: &Db,
    key: &str,
    clock: &Clock,
) -> Result<&'static str> {
    let only = db.get_task(key)?.and_then(|t| strict_names(cfg, &t));
    if waiting_on_cooldown(cfg, db, clock, only.as_deref())? {
        db.set_tried(key, None)?;
        db.set_status(key, "queued")?;
        Ok("queued")
    } else {
        // A chat turn that ends here starts the next question from the top
        // of the provider order (#400); cleared before `failed` is visible.
        if crate::telegram::is_assistant_key(key) {
            db.set_tried(key, None)?;
        }
        db.set_status(key, "failed")?;
        Ok("failed")
    }
}

/// Providers a strict class list is allowed to wait on. `None` = every provider.
pub(super) fn strict_names(cfg: &Config, task: &crate::db::Task) -> Option<Vec<String>> {
    let policy = cfg.label_policy(&task.labels);
    if !policy.is_strict_list() {
        return None;
    }
    policy.providers
}

pub(super) fn waiting_on_cooldown(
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

pub(super) fn failover_has_next(
    db: &Db,
    run_state: &RunState,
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
    let mut inflight = crate::util::lock_or_recover(&run_state.inflight).clone();
    // This run is still in-flight; a real failover happens after it drops.
    inflight.remove(&task.key);
    Ok(pick_provider(cfg, db, &inflight, &probe, &Clock::system())?.is_some())
}

pub(super) fn try_transient_retry(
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
    if failover_has_next(&shared.db, &shared.run, cfg, task, provider)? {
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

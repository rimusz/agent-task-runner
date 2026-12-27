//! The scheduler side of the per-task kill-switch (#665): the check before a
//! start, the mid-run guard handed to the runner, the check after a run, and
//! how a stopped task is settled.

use super::*;
use crate::kill_switch::{self, Limits, RunGuard, Stop};
use crate::util::ResultLogExt;

/// Classified runs read back for the loop cutoff (a streak longer than any
/// sensible `max_repeated_failures` stops long before this).
const PAST_RUNS: usize = 64;

/// The limits for `task` on `provider`, or `None` when the kill-switch does
/// not apply (chat and TUI sessions, nothing configured).
pub(super) fn limits_for(
    cfg: &Config,
    task: &crate::db::Task,
    provider: &Provider,
) -> Option<Limits> {
    if kill_switch::exempt(&task.key) {
        return None;
    }
    let limits = cfg.kill_switch(task, provider);
    (!limits.is_off()).then_some(limits)
}

/// Before any start (a first run, a resume, a retry or a failover): a task
/// whose budget is used up, or whose newest runs already repeat the same
/// failure `max_repeated_failures` times, does not start again.
pub(super) fn before_start(db: &Db, key: &str, limits: &Limits) -> Result<Option<Stop>> {
    if limits.has_budget() {
        let spent = db.task_spend(key)?;
        if let Some(stop) = kill_switch::over_budget(limits, &spent) {
            return Ok(Some(stop));
        }
    }
    if let Some(max) = limits.max_repeated_failures {
        let past = db.past_failures(key, None, PAST_RUNS)?;
        if let Some(stop) = kill_switch::loop_before_start(max, &past) {
            return Ok(Some(stop));
        }
    }
    Ok(None)
}

/// The mid-run guard: the limits plus what the task spent before this run.
pub(super) fn run_guard(db: &Db, key: &str, limits: &Limits) -> Option<RunGuard> {
    if !limits.has_budget() {
        return None;
    }
    // The run being started has no usage yet and 0 turns.
    let prior = spent(db, key);
    Some(RunGuard {
        limits: *limits,
        prior,
    })
}

fn spent(db: &Db, key: &str) -> kill_switch::Totals {
    db.task_spend(key).unwrap_or_else(|e| {
        tracing::warn!(task = %key, "db.task_spend: {e:#}");
        kill_switch::Totals::default()
    })
}

/// A Grok Build run's `--max-turns` capped to the turns the task has left
/// (a second line of defence; atr still counts and stops by itself). Other
/// kinds get no budget flag: their CLIs have none atr can rely on.
pub(super) fn cap_provider_turns(db: &Db, key: &str, limits: &Limits, provider: &mut Provider) {
    if provider.kind != "grok" || limits.max_turns_total.is_none() {
        return;
    }
    if let Some(left) = limits.turns_left(&spent(db, key)) {
        let per_run = u64::from(Config::worker_max_turns(provider));
        if left < per_run {
            provider.max_turns = u32::try_from(left.max(1)).unwrap_or(1);
        }
    }
}

/// A fingerprint of the work tree (HEAD plus the uncommitted diff), so a
/// resume that changed nothing can be told from one that made progress.
pub(super) fn progress_mark(wt: &std::path::Path) -> Option<String> {
    use crate::util::GitRun;
    use std::hash::{Hash, Hasher};
    let head = crate::util::git_capture()
        .args(["rev-parse", "HEAD"])
        .current_dir(wt)
        .git_output()
        .ok()
        .filter(|o| o.status.success())?;
    let status = crate::util::git_capture()
        .args(["status", "--porcelain"])
        .current_dir(wt)
        .git_output()
        .ok()
        .filter(|o| o.status.success())?;
    let diff = crate::util::git_capture()
        .args(["diff", "HEAD"])
        .current_dir(wt)
        .git_output()
        .ok()
        .filter(|o| o.status.success())?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    head.stdout.hash(&mut h);
    status.stdout.hash(&mut h);
    diff.stdout.hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

/// What the check after a run sees of it.
pub(super) struct Ended<'a> {
    pub run_id: i64,
    /// The outcome the scheduler settles on (`match_on`).
    pub outcome: &'a str,
    pub snippet: &'a str,
    pub stderr: &'a str,
    /// The run resumed a session it already had.
    pub resumed: bool,
    pub worktree: Option<&'a std::path::Path>,
}

/// After a run: record its failure signature, then stop the task when the
/// runner already did (streamed usage), when its spend now reaches a limit,
/// or when the loop cutoff trips. A run that delivered (`success`,
/// `checked`, ...) is always settled as usual: a limit then only refuses the
/// next start.
pub(super) fn after_run(
    db: &Db,
    key: &str,
    limits: Option<&Limits>,
    run: &Ended,
) -> Result<Option<Stop>> {
    let failed = kill_switch::is_failure_outcome(run.outcome);
    let signature = if failed {
        kill_switch::failure_signature(run.outcome, run.snippet, run.stderr)
    } else {
        String::new()
    };
    if run.outcome == kill_switch::BUDGET_OUTCOME {
        // The runner stopped it mid-run; its line names the limit.
        let spent = db.task_spend(key)?;
        let stop = limits
            .and_then(|l| kill_switch::over_budget(l, &spent))
            .unwrap_or_else(|| Stop::Budget {
                limit: "budget",
                max: "set".into(),
                reached: run.snippet.to_string(),
            });
        return Ok(Some(stop));
    }
    let Some(limits) = limits else {
        db.set_run_failure(run.run_id, &signature, None)
            .or_log("db.set_run_failure");
        return Ok(None);
    };
    let progress = match (failed, limits.max_repeated_failures, run.worktree) {
        (true, Some(_), Some(wt)) => {
            let wt = wt.to_path_buf();
            crate::util::blocking_here(|| progress_mark(&wt))
        }
        _ => None,
    };
    let earlier = db.past_failures(key, Some(run.run_id), PAST_RUNS)?;
    db.set_run_failure(run.run_id, &signature, progress.as_deref())?;
    if !failed {
        return Ok(None);
    }
    if limits.has_budget() {
        let spent = db.task_spend(key)?;
        if let Some(stop) = kill_switch::over_budget(limits, &spent) {
            return Ok(Some(stop));
        }
    }
    if let Some(max) = limits.max_repeated_failures {
        return Ok(kill_switch::loop_stop(
            max,
            &signature,
            progress.as_deref(),
            run.resumed,
            &earlier,
        ));
    }
    Ok(None)
}

/// End a task the kill-switch stopped: the run (or a marker run when none
/// started) carries the distinct outcome, the task is `failed` with the
/// reason as its result, a PR or task comment and a `failed` notification
/// name the limit, the value reached and the provider. Nothing resumes,
/// retries or overflows it.
pub(super) fn settle(
    shared: &Arc<Shared>,
    cfg: &Config,
    task: &crate::db::Task,
    provider: &str,
    run_id: Option<i64>,
    stop: &Stop,
) -> Result<()> {
    let key = task.key.as_str();
    let outcome = stop.outcome();
    let line = stop.describe(provider);
    tracing::warn!(task = %key, provider, "{line}");
    let before_any_run = run_id.is_none();
    let run_id = match run_id {
        Some(id) => {
            shared.db.set_run_outcome(id, outcome)?;
            Some(id)
        }
        None => match shared.db.start_run(key, provider, "") {
            Ok(id) => {
                shared
                    .db
                    .finish_run(id, outcome, None)
                    .or_log("db.finish_run");
                Some(id)
            }
            Err(e) => {
                tracing::warn!(task = %key, "record {outcome}: {e:#}");
                None
            }
        },
    };
    if let Some(id) = run_id {
        let detail = serde_json::json!({
            "type": outcome,
            "reason": line,
            "provider": provider,
        });
        shared
            .db
            .insert_event(id, outcome, &detail.to_string())
            .or_log("db.insert_event");
    }
    shared.db.set_stall_retries(key, 0)?;
    shared.db.clear_retry(key)?;
    shared.db.set_tried(key, None)?;
    let deliver = matches!(
        crate::task::OutputKind::parse(&task.output_kind).unwrap_or(crate::task::OutputKind::Reply),
        crate::task::OutputKind::Reply
            | crate::task::OutputKind::Text
            | crate::task::OutputKind::Webhook
            | crate::task::OutputKind::IssueComment
    );
    let model_text = crate::output::last_text(&shared.db, key);
    crate::util::blocking_here(|| {
        if deliver {
            if let Err(e) = crate::output::finalize_with_text(shared, key, Some(&line)) {
                tracing::warn!("{outcome} report delivery: {e:#}");
                crate::output::capture_with(&shared.config, &shared.db, key, Some(&line))
                    .or_log("output.capture_with");
            }
        } else {
            crate::output::capture_with(&shared.config, &shared.db, key, Some(&line))
                .or_log("output.capture_with");
        }
    });
    shared.db.set_status(key, "failed")?;
    let branch = crate::target_branch::get(&shared.db, key)
        .map(|t| t.branch)
        .unwrap_or_default();
    crate::util::blocking_here(|| {
        crate::output::maybe_post_code_pr_comment(
            &shared.config,
            &shared.db,
            cfg,
            key,
            &crate::output::CodeEnding::NotDelivered {
                branch,
                reason: line.clone(),
                model_text,
            },
        )
    });
    notify_run(
        shared,
        cfg,
        notify::Event::Failed,
        &format!("failed {key} provider={provider} ({line})"),
        task,
    );
    notify_held_dependents(shared, cfg, key, task.shadow);
    // After a run, `finalize_after_outcome` tells a compare parent.
    if before_any_run && task.role == crate::compare::ARM_ROLE {
        crate::compare::after_arm(shared, key);
    }
    Ok(())
}

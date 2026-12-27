use super::*;
use crate::util::ResultLogExt;
use tracing::Instrument;

pub(super) enum ReviewAfter {
    Skip,
    Requeue,
    Done,
    Attention,
}

pub(super) async fn maybe_review(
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
    // #665: the review is another start of the task. With its budget or
    // loop limit used up it does not start (the worker's result stands);
    // otherwise it runs under the same guard and turn cap as a worker run.
    let limits = super::kill::limits_for(cfg, task, &driver);
    if let Some(limits) = limits.as_ref() {
        if let Some(stop) = super::kill::before_start(&shared.db, key, limits)? {
            tracing::warn!(task = %key, "review skipped: {}", stop.describe(&driver.name));
            return Ok(ReviewAfter::Skip);
        }
        super::kill::cap_provider_turns(&shared.db, key, limits, &mut driver);
    }
    let guard = limits
        .as_ref()
        .and_then(|l| super::kill::run_guard(&shared.db, key, l));
    let diff = git_diff(wt);
    let prompt = crate::review::review_prompt(key, &diff);
    let run_id = shared.db.start_run(key, &driver.name, &driver.model)?;
    let turn_id = shared.db.start_turn(run_id, key)?;
    let pid_slot = crate::util::lock_or_recover(&shared.run.inflight)
        .get(key)
        .map(|slot| slot.kill.clone())
        .unwrap_or_else(|| Arc::new(Mutex::new(None)));
    let dir_ws = crate::task::WorkspaceKind::parse(&task.workspace_kind).ok()
        == Some(crate::task::WorkspaceKind::Dir);
    let files_dir = runner::runtime_files_dir(&cfg.state_db, key, wt, dir_ws);
    let result = runner::run_cli_with_options(
        &shared.db,
        cfg,
        &driver,
        wt,
        &prompt,
        None,
        true,
        run_id,
        turn_id,
        key,
        pid_slot,
        None,
        None,
        None,
        false,
        &files_dir,
        &[],
        runner::WAKEUP_GRACE,
        crate::proof_evidence::DEFAULT_STOP_GRACE,
        crate::proof_evidence::DEFAULT_POLL_INTERVAL,
        None,
        guard,
    )
    .instrument(runner::cli_span(key, &driver))
    .await;
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("review: {e:#}");
            shared
                .db
                .finish_run(run_id, "failed", None)
                .or_log("db.finish_run");
            shared
                .db
                .finish_turn(turn_id, "failed")
                .or_log("db.finish_turn");
            return Ok(ReviewAfter::Skip);
        }
    };
    shared
        .db
        .finish_run(run_id, &result.outcome, result.exit_code)?;
    shared.db.finish_turn(turn_id, &result.outcome)?;
    if limits.is_some() {
        // Its tokens and turns count toward the task's kill-switch totals.
        super::execute::record_run_usage(
            &shared.db,
            run_id,
            Some(turn_id),
            &driver,
            &result,
            false,
            false,
        )
        .or_log("review usage");
        shared
            .db
            .ensure_run_turn(run_id)
            .or_log("db.ensure_run_turn");
    }
    if result.outcome != "success" {
        tracing::warn!(outcome = %result.outcome, "review skipped");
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
            tracing::warn!("review parse: {e:#}");
            Ok(ReviewAfter::Skip)
        }
    }
}

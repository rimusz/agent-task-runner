use super::*;
use crate::util::ResultLogExt;
use anyhow::Context;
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
    worker: &Provider,
    wt: &std::path::Path,
    assistant: bool,
) -> Result<ReviewAfter> {
    if !cfg.review.enabled
        || assistant
        || task.shadow
        || task.role == "arm"
        || crate::plan::is_driver_role(&task.role)
        // A proof lane has no change to review, and the review would become
        // its last run: its JSON would replace the lane's `VERDICT:` answer
        // and its `success` the lane's outcome (#685).
        || crate::slots::is_proof_lane(cfg, task)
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
    // The limits are the worker's (task, label, the worker's provider), so
    // a limit set only on the worker's `[[provider]]` covers it too (#667).
    // A spend that cannot be read does not start it either.
    let limits = super::kill::review_limits(cfg, task, worker, &driver);
    let mut guard = None;
    if let Some(limits) = limits.as_ref() {
        let ready = match super::kill::before_start(&shared.db, key, limits) {
            Ok(Some(stop)) => Err(stop.describe(&driver.name)),
            Ok(None) => super::kill::prepare_run(&shared.db, key, limits, &mut driver)
                .map_err(|e| format!("kill-switch: {e:#}")),
            Err(e) => Err(format!("kill-switch: {e:#}")),
        };
        match ready {
            Ok(g) => guard = g,
            Err(why) => {
                tracing::warn!(task = %key, "review skipped: {why}");
                return Ok(ReviewAfter::Skip);
            }
        }
    }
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
    // #667: charged before it starts, like a worker run; a charge that
    // cannot be stored starts no review.
    if let Some(l) = limits.as_ref() {
        let stdio = runner::uses_grok_stdio(cfg, &driver, true, None);
        if let Err(e) = super::kill::charge_grok_turns(&shared.db, run_id, l, &driver, stdio) {
            tracing::warn!(task = %key, "review skipped: kill-switch: {e:#}");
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
    }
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
            super::kill::uncharge_unspawned(&shared.db, run_id, &e);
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
    // Its usage is stored whatever the limits (#667): its tokens and turns
    // count toward the task's kill-switch totals. A write that fails is an
    // error, as on a worker run, not a review that cost nothing.
    super::execute::record_run_usage(
        &shared.db,
        run_id,
        Some(turn_id),
        &driver,
        &result,
        false,
        false,
    )
    .context("store the review's usage")?;
    shared
        .db
        .ensure_run_turn(run_id)
        .or_log("db.ensure_run_turn");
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

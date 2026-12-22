use super::*;
use crate::util::ResultLogExt;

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
    let result = runner::run_cli(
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
    )
    .await;
    let result = match result {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(task = %key, "review: {e:#}");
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

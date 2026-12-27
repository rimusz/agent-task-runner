//! The scheduler side of the per-task kill-switch (#665): the check before a
//! start, the mid-run guard handed to the runner, the check after a run, and
//! how a stopped task is settled.

use super::*;
use crate::kill_switch::{self, Limits, RunGuard, Stop};
use crate::util::ResultLogExt;

/// Classified runs read back for the loop cutoff: enough for a streak of
/// `max` identical failures, and never fewer than this.
const PAST_RUNS: usize = 64;

fn history_for(max: u32) -> usize {
    PAST_RUNS.max(usize::try_from(max).unwrap_or(usize::MAX))
}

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
        let past = db.past_failures(key, None, history_for(max))?;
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

/// The second line of defence on turns (#665): a `--max-turns` the run
/// already passes (a plan or review run, `args`) is lowered to the turns the
/// task has left, and a Grok Build run, which always gets one (the stdio
/// path builds it from `max_turns` alone, ignoring `args`), gets at most
/// that many. Other CLIs get no budget flag added: atr does not rely on one
/// and still counts and stops by itself.
pub(super) fn cap_provider_turns(db: &Db, key: &str, limits: &Limits, provider: &mut Provider) {
    if limits.max_turns_total.is_none() {
        return;
    }
    let Some(left) = limits.turns_left(&spent(db, key)) else {
        return;
    };
    let left = left.max(1);
    lower_max_turns(&mut provider.args, left);
    lower_max_turns(&mut provider.extra_args, left);
    if provider.kind == "grok" {
        let per_run = u64::from(Config::worker_max_turns(provider));
        if left < per_run {
            provider.max_turns = u32::try_from(left).unwrap_or(u32::MAX);
        }
    }
}

/// Every `--max-turns N` / `--max-turns=N` in `args` set to at most `left`.
/// True when `args` has the flag.
fn lower_max_turns(args: &mut [String], left: u64) -> bool {
    let mut found = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--max-turns" {
            found = true;
            if let Some(v) = args.get_mut(i + 1) {
                if v.parse::<u64>().map_or(true, |n| n > left) {
                    *v = left.to_string();
                }
            }
            i += 2;
            continue;
        }
        if let Some(v) = args[i].strip_prefix("--max-turns=") {
            found = true;
            if v.parse::<u64>().map_or(true, |n| n > left) {
                args[i] = format!("--max-turns={left}");
            }
        }
        i += 1;
    }
    found
}

/// A fingerprint of the work tree, so a resume that changed nothing can be
/// told from one that made progress: HEAD, `git status`, the diff against
/// HEAD, and the size and modification time of every untracked file (an
/// edit to an untracked file is progress too). SHA-256, so it stays the
/// same across atr builds.
pub(super) fn progress_mark(wt: &std::path::Path) -> Option<String> {
    use crate::util::GitRun;
    let git = |args: &[&str]| {
        crate::util::git_capture()
            .args(args)
            .current_dir(wt)
            .git_output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in [
        git(&["rev-parse", "HEAD"])?,
        git(&["status", "--porcelain"])?,
        git(&["diff", "HEAD"])?,
    ] {
        ctx.update(&part);
        ctx.update(b"\0");
    }
    let untracked = git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    for path in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        ctx.update(path);
        let rel = String::from_utf8_lossy(path);
        if let Ok(meta) = std::fs::metadata(wt.join(rel.as_ref())) {
            ctx.update(&meta.len().to_le_bytes());
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            ctx.update(&mtime.to_le_bytes());
        }
    }
    Some(
        ctx.finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

/// What the check after a run sees of it.
pub(super) struct Ended<'a> {
    pub run_id: i64,
    /// The outcome the scheduler settles on (`match_on`).
    pub outcome: &'a str,
    pub snippet: &'a str,
    pub stderr: &'a str,
    /// The session the run resumed (`provider/session`), `None` for a
    /// fresh one.
    pub resumed: Option<String>,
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
    let history = history_for(limits.max_repeated_failures.unwrap_or(0));
    let earlier = db.past_failures(key, Some(run.run_id), history)?;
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
            run.resumed.as_deref(),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn an_existing_max_turns_is_lowered_to_the_turns_left() {
        // A plan run passes its own `--max-turns` in extra_args.
        let mut args = strings(&["--max-turns", "8", "--output-format", "json"]);
        assert!(lower_max_turns(&mut args, 3));
        assert_eq!(
            args,
            strings(&["--max-turns", "3", "--output-format", "json"])
        );
        // Already lower: kept.
        let mut low = strings(&["--max-turns=2"]);
        assert!(lower_max_turns(&mut low, 3));
        assert_eq!(low, strings(&["--max-turns=2"]));
        let mut eq = strings(&["--max-turns=9"]);
        assert!(lower_max_turns(&mut eq, 4));
        assert_eq!(eq, strings(&["--max-turns=4"]));
        let mut none = strings(&["-p"]);
        assert!(!lower_max_turns(&mut none, 3));
    }

    #[test]
    fn grok_and_plan_runs_get_at_most_the_turns_left() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("k", "/tmp/r", None).unwrap();
        let run = db.start_run("k", "grok", "m").unwrap();
        db.set_run_turns(run, 26).unwrap();
        let limits = Limits {
            max_turns_total: Some(30),
            ..Limits::default()
        };
        let mut grok = Provider::test_stub("grok");
        cap_provider_turns(&db, "k", &limits, &mut grok);
        assert_eq!(grok.max_turns, 4);
        // Grok stdio builds its flag from `max_turns` alone: an existing
        // `--max-turns` in `args` is lowered and `max_turns` too.
        let mut stdio = Provider::test_stub("grok");
        stdio.args = strings(&["--max-turns", "8"]);
        stdio.max_turns = 30;
        cap_provider_turns(&db, "k", &limits, &mut stdio);
        assert_eq!(stdio.args, strings(&["--max-turns", "4"]));
        assert_eq!(stdio.max_turns, 4);
        // A plan run on claude: its own flag is lowered, nothing added.
        let mut plan = Provider::test_stub("claude");
        plan.extra_args = strings(&["--max-turns", "8"]);
        cap_provider_turns(&db, "k", &limits, &mut plan);
        assert_eq!(plan.extra_args, strings(&["--max-turns", "4"]));
        let mut claude = Provider::test_stub("claude");
        cap_provider_turns(&db, "k", &limits, &mut claude);
        assert!(!claude.args.iter().any(|a| a.contains("max-turns")));
    }

    #[test]
    fn progress_mark_sees_edits_to_untracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let before = progress_mark(&repo).unwrap();
        assert_eq!(progress_mark(&repo).unwrap(), before, "stable");
        std::fs::write(repo.join("scratch.txt"), "a").unwrap();
        let untracked = progress_mark(&repo).unwrap();
        assert_ne!(untracked, before);
        std::fs::write(repo.join("scratch.txt"), "a longer edit").unwrap();
        assert_ne!(progress_mark(&repo).unwrap(), untracked);
    }
}

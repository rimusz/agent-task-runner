//! Per-task worktrees when a task ends (#282).
//!
//! A task's own tree (`<worktree_root>/<repo>/<key>`) used to stay until
//! `worktree_retention`. Now it goes as soon as the task is at rest and
//! nothing in it is undelivered: no uncommitted file, no commit that only
//! the task's own branch has. Everything else stays where it is. A
//! `needs_attention` or `held` task keeps its tree whatever is in it.
//!
//! Pool slots are not handled here: they are reused, and [`super::pool`]
//! looks at the idle ones.

use super::{under_root, GcReport};
use crate::app::Shared;
use crate::config::{Config, TaskEndGc};
use crate::db::{Db, Task};
use crate::util::GitRun;
use crate::worktree;
use jiff::{SignedDuration, Timestamp};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How far back the once-a-minute pass looks for tasks that ended outside a
/// run (cancel, task timeout, reconcile after a restart).
pub(super) const RECENT: Duration = Duration::from_secs(15 * 60);

/// What gc does with the per-task worktree of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Nothing to judge: no per-task tree on disk, a pool slot, a folder
    /// workspace, or a task that is not at rest.
    Nothing,
    /// The tree stays, and why.
    Keep { dest: PathBuf, why: String },
    /// Clean, and all of its work is delivered.
    Remove { dest: PathBuf },
    /// `on_task_end = "save"`: a failed or cancelled task's leftovers are
    /// saved under `refs/atr/leftover/...`, then the tree goes.
    SaveRemove { dest: PathBuf },
}

/// What happened to the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    Kept { dest: PathBuf, why: String },
    Removed { dest: PathBuf },
    Saved { dest: PathBuf, leftover: String },
}

/// The per-task tree gc may judge for `task`, if it has one on disk.
///
/// Every test here must pass before anything is removed: a linked git
/// worktree (never a main checkout or a plain folder), named after the task,
/// under `worktree_root`, not a pool slot, not an answer-only scratch folder,
/// not a compare arm or a promoted compare parent (compare cleans up after
/// its own judge), and not a TUI or assistant session.
fn task_tree(cfg: &Config, task: &Task) -> Option<PathBuf> {
    let wt = task.worktree.as_deref().filter(|s| !s.is_empty())?;
    let dest = PathBuf::from(wt);
    if !dest.join(".git").is_file()
        || worktree::is_pool_worktree(&dest)
        || worktree::is_none_workspace(&dest)
        || dest.file_name().and_then(|n| n.to_str()) != Some(task.key.as_str())
        || !under_root(&dest, &cfg.worktree_root)
    {
        return None;
    }
    let kind = crate::task::WorkspaceKind::parse(&task.workspace_kind)
        .unwrap_or_else(|_| crate::task::infer_workspace_kind(task.repo.as_deref().unwrap_or("")));
    if kind != crate::task::WorkspaceKind::Git
        || task.role == crate::compare::ARM_ROLE
        || task.role == crate::compare::PARENT_ROLE
        || !task.compare_decision.is_empty()
        || crate::tui::is_tui_key(&task.key)
        || crate::telegram::is_assistant_key(&task.key)
    {
        return None;
    }
    Some(dest)
}

/// Decide, without changing anything.
pub fn plan(cfg: &Config, db: &Db, task: &Task) -> Plan {
    let mode = cfg.gc.on_task_end;
    if mode == TaskEndGc::Off {
        return Plan::Nothing;
    }
    let Some(dest) = task_tree(cfg, task) else {
        return Plan::Nothing;
    };
    let keep = |why: String| Plan::Keep {
        dest: dest.clone(),
        why,
    };
    match task.status.as_str() {
        "needs_attention" => {
            return keep("needs_attention: it stays until someone has looked".into())
        }
        "held" => return keep("held: it stays until the task is released".into()),
        "waiting" | "done" | "failed" | "cancelled" => {}
        // Queued or running: the tree is in use.
        _ => return Plan::Nothing,
    }
    // A queued follow-up or a run that is still open means the task is not
    // over. An unreadable state db means the same: do nothing.
    if db.has_open_run(&task.key).unwrap_or(true)
        || !db.pending_messages(&task.key).is_ok_and(|m| m.is_empty())
    {
        return Plan::Nothing;
    }
    if task.shadow {
        return keep("shadow task: kept for [gc] shadow_min_age".into());
    }
    let facts = match worktree::tree_facts(&dest, &task.key) {
        Ok(f) => f,
        Err(e) => return keep(format!("git could not read it: {e:#}")),
    };
    if facts.delivered() {
        return Plan::Remove { dest };
    }
    if mode == TaskEndGc::Save && matches!(task.status.as_str(), "failed" | "cancelled") {
        return Plan::SaveRemove { dest };
    }
    keep(facts.describe())
}

/// Remove a tree that `check` still accepts, read again right before.
///
/// A plain `git worktree remove` first: git refuses a tree it finds unclean,
/// which is a second look. It also refuses a clean tree with submodules or
/// with untracked tool caches, so after a refusal the tree is read once more
/// and forced only when `check` still holds.
pub(super) fn remove_checked(
    dest: &Path,
    key: &str,
    check: impl Fn(&worktree::TreeFacts) -> bool,
) -> anyhow::Result<()> {
    let facts = worktree::tree_facts(dest, key)?;
    if !check(&facts) {
        anyhow::bail!(
            "{} changed while gc looked: {}",
            dest.display(),
            facts.describe()
        );
    }
    if facts.cache_paths == 0 && worktree::remove_linked(dest, false).is_ok() {
        return Ok(());
    }
    let facts = worktree::tree_facts(dest, key)?;
    if !check(&facts) {
        anyhow::bail!(
            "{} changed while gc looked: {}",
            dest.display(),
            facts.describe()
        );
    }
    worktree::remove_linked(dest, true)
}

/// Judge and act on one task. With `dry_run` nothing changes and the answer
/// says what would happen.
pub(super) fn settle(cfg: &Config, db: &Db, key: &str, dry_run: bool) -> Outcome {
    let read = || db.get_task(key).ok().flatten();
    let Some(task) = read() else {
        return Outcome::Nothing;
    };
    let first = plan(cfg, db, &task);
    match &first {
        Plan::Nothing => return Outcome::Nothing,
        Plan::Keep { dest, why } => {
            return Outcome::Kept {
                dest: dest.clone(),
                why: why.clone(),
            }
        }
        Plan::Remove { dest } if dry_run => return Outcome::Removed { dest: dest.clone() },
        Plan::SaveRemove { dest } if dry_run => {
            return Outcome::Saved {
                dest: dest.clone(),
                leftover: format!("refs/atr/leftover/{key}-<unix-ts>"),
            }
        }
        Plan::Remove { .. } | Plan::SaveRemove { .. } => {}
    }
    // From this look at the state db until the tree is gone, the scheduler
    // cannot hand the tree to a run (see `worktree::tree_gate_shared`).
    let _gate = worktree::tree_gate_exclusive(&cfg.state_db);
    let Some(task) = read() else {
        return Outcome::Nothing;
    };
    // The path as the row names it now: cleared only while it still does.
    let path = task.worktree.as_deref().unwrap_or_default();
    match plan(cfg, db, &task) {
        Plan::Nothing => Outcome::Nothing,
        Plan::Keep { dest, why } => Outcome::Kept { dest, why },
        Plan::Remove { dest } => match remove_checked(&dest, key, worktree::TreeFacts::delivered) {
            Ok(()) => {
                super::clear_removed_worktree(db, key, path, &dest);
                Outcome::Removed { dest }
            }
            Err(e) => Outcome::Kept {
                dest,
                why: format!("could not remove it: {e:#}"),
            },
        },
        Plan::SaveRemove { dest } => match save_then_remove(&dest, key) {
            Ok(leftover) => {
                super::clear_removed_worktree(db, key, path, &dest);
                Outcome::Saved { dest, leftover }
            }
            Err(e) => Outcome::Kept {
                dest,
                why: format!("could not save its leftovers: {e:#}"),
            },
        },
    }
}

/// Save everything the tree holds under `refs/atr/leftover/<task>-<unix-ts>`,
/// make sure the repository can read that ref, and only then remove the tree.
fn save_then_remove(dest: &Path, key: &str) -> anyhow::Result<String> {
    let common = worktree::linked_common_dir(dest)
        .ok_or_else(|| anyhow::anyhow!("{} is not a linked git worktree", dest.display()))?;
    let saved = worktree::save_slot_work(dest, key)?
        .ok_or_else(|| anyhow::anyhow!("nothing was saved, so nothing is removed"))?;
    let tip = worktree::resolve_commit(&common, &saved)
        .ok_or_else(|| anyhow::anyhow!("{saved} is not readable in {}", common.display()))?;
    // Every commit of the tree must be reachable from the saved ref.
    let head = worktree::resolve_commit(dest, "HEAD")
        .ok_or_else(|| anyhow::anyhow!("no HEAD in {}", dest.display()))?;
    let contains = crate::util::git_command()
        .args(["merge-base", "--is-ancestor", &head, &tip])
        .current_dir(&common)
        .git_status()
        .is_ok_and(|s| s.success());
    if !contains {
        anyhow::bail!("{saved} does not contain HEAD of {}", dest.display());
    }
    worktree::remove_linked(dest, true)?;
    Ok(saved)
}

fn log_outcome(key: &str, outcome: &Outcome, quiet: bool) {
    match outcome {
        Outcome::Nothing => {}
        Outcome::Removed { dest } => tracing::info!(
            task = %key,
            worktree = %dest.display(),
            "task ended: worktree removed (clean, work delivered)"
        ),
        Outcome::Saved { dest, leftover } => tracing::info!(
            task = %key,
            worktree = %dest.display(),
            leftover_ref = %leftover,
            "task ended: leftovers saved, worktree removed (git show {leftover})"
        ),
        Outcome::Kept { dest, why } if quiet => tracing::debug!(
            task = %key,
            worktree = %dest.display(),
            "task ended: worktree kept ({why})"
        ),
        Outcome::Kept { dest, why } => tracing::info!(
            task = %key,
            worktree = %dest.display(),
            "task ended: worktree kept ({why})"
        ),
    }
}

/// A run of `key` is over (success, failure, cancel or timeout): remove its
/// per-task worktree when nothing in it is undelivered. Safe to call for any
/// task at any time; it does nothing unless every rule in [`plan`] holds.
pub fn on_task_end(shared: &Shared, key: &str) -> Outcome {
    if !shared.role().runs_tasks() {
        return Outcome::Nothing;
    }
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let outcome = settle(&cfg, &shared.db, key, false);
    log_outcome(key, &outcome, false);
    outcome
}

/// [`on_task_end`] for `key` with the config and db given, for a caller that
/// has no `Shared` (a task about to take the branch another finished task's
/// tree is still on). Does nothing unless every rule in [`plan`] holds.
pub fn settle_ended(cfg: &Config, db: &Db, key: &str) -> Outcome {
    let outcome = settle(cfg, db, key, false);
    log_outcome(key, &outcome, false);
    outcome
}

/// Tasks that came to rest in the last `window` without a run ending (a
/// cancel from another process, the task timeout, a reconcile).
pub(super) fn sweep_recent(shared: &Shared, window: Duration) {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if cfg.gc.on_task_end == TaskEndGc::Off {
        return;
    }
    let since = Timestamp::now()
        - SignedDuration::try_from(window).unwrap_or(SignedDuration::from_mins(15));
    let Ok(tasks) = shared.db.list_tasks() else {
        return;
    };
    for t in tasks {
        if t.worktree.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        let recent = t
            .finished_time()
            .and_then(crate::rfc3339::parse)
            .is_some_and(|at| at >= since);
        if !recent {
            continue;
        }
        let outcome = settle(&cfg, &shared.db, &t.key, false);
        log_outcome(&t.key, &outcome, true);
    }
}

/// The gc run's own pass over every task at rest, whenever it ended.
pub(super) fn prune(cfg: &Config, db: &Db, dry_run: bool, report: &mut GcReport) {
    if cfg.gc.on_task_end == TaskEndGc::Off {
        return;
    }
    let Ok(tasks) = db.list_tasks() else {
        return;
    };
    for t in tasks {
        if t.worktree.as_deref().is_none_or(str::is_empty) {
            continue;
        }
        match settle(cfg, db, &t.key, dry_run) {
            Outcome::Nothing => {}
            Outcome::Removed { dest } => report.ended.push(dest.display().to_string()),
            Outcome::Saved { dest, leftover } => report
                .ended_saved
                .push((dest.display().to_string(), leftover)),
            Outcome::Kept { dest, why } => {
                report.ended_kept.push((dest.display().to_string(), why))
            }
        }
    }
}

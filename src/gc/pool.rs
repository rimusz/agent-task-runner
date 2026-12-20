//! Idle worktree pool slots (#282).
//!
//! A pool slot (`<worktree_root>/<repo>/.atr/wt/<provider>-<n>`) is reused by
//! the next task, so it is never removed when a task ends, and it keeps its
//! build output between tasks. Over time the slots of a host hold most of the
//! disk atr uses. This pass looks at every slot directory and:
//!
//! - leaves a slot alone when a task holds it (undelivered work, #183), a
//!   task is queued, running or `needs_attention` on it, or this state db
//!   does not know it;
//! - removes a slot nothing has used for `[gc] pool_idle_days` when its tree
//!   is clean and every commit in it is on some ref (the next task that
//!   needs the slot creates it again);
//! - in an idle slot that is not clean, removes only the git-ignored files
//!   under the `[gc] pool_clean` directories (build output such as
//!   `target/`), never a tracked or an untracked file;
//! - when free disk space is below `[gc] min_free_gb`, removes that build
//!   output from every slot that is not held or in use, idle or not.

use super::{disk, GcReport};
use crate::config::Config;
use crate::db::{Db, SlotHolder, Task};
use crate::util::GitRun;
use crate::worktree;
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// `git gc --auto` normally returns at once. A repository that does need a
/// repack gets this long.
const GIT_GC_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Time spent adding up one build directory before it is cleaned.
const SIZE_BUDGET: Duration = Duration::from_secs(10);

/// Every pool slot directory under `root`: `<root>/<repo>/.atr/wt/<name>`,
/// excluding `<slot>.broken-<ts>` quarantine folders.
pub(crate) fn slot_dirs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for repo in real_dirs(root) {
        out.extend(
            real_dirs(&repo.join(".atr").join("wt"))
                .into_iter()
                .filter(|p| worktree::broken_quarantine_ts(p).is_none()),
        );
    }
    out.sort();
    out
}

/// Remove `<name>.broken-<unix-ts>` quarantine entries older than
/// `[gc] worktree_retention` (0 means already expired, matching task-tree gc).
fn prune_broken_quarantines(cfg: &Config, dry_run: bool, now: Timestamp, report: &mut GcReport) {
    let retention = cfg.gc.worktree_retention.as_secs() as i64;
    for (path, ts) in worktree::broken_quarantine_entries(&cfg.worktree_root) {
        if now.as_second().saturating_sub(ts) < retention {
            continue;
        }
        let shown = path.display().to_string();
        if dry_run {
            report.worktrees.push(shown);
            continue;
        }
        let removed = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => Err(e),
        };
        match removed {
            Ok(()) => {
                tracing::info!(
                    path = %shown,
                    "gc removed expired broken worktree quarantine"
                );
                report.worktrees.push(shown);
            }
            Err(e) => {
                tracing::warn!(
                    path = %shown,
                    "gc could not remove broken worktree quarantine: {e:#}"
                );
            }
        }
    }
}

/// Sub-directories of `dir`, symlinks left out.
pub(crate) fn real_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// What the state db says about the slots, read in one go.
struct View {
    tasks: Vec<Task>,
    rows: Vec<(String, String)>,
    held: Vec<SlotHolder>,
}

impl View {
    fn load(db: &Db) -> Result<Self> {
        Ok(Self {
            tasks: db.list_all_tasks()?,
            rows: db.list_pool_slots()?,
            held: db.held_pool_slots()?,
        })
    }

    fn tasks_on<'a>(&'a self, slot: &'a Path) -> impl Iterator<Item = &'a Task> {
        self.tasks.iter().filter(move |t| {
            t.worktree
                .as_deref()
                .is_some_and(|w| !w.is_empty() && crate::config::paths_eq(Path::new(w), slot))
        })
    }
}

/// Where one slot stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlotState {
    /// No task and no slot row of this state db names the path. It may
    /// belong to another atr on the same `worktree_root`: never touched.
    Unknown,
    /// A task owns it: a live one, or a finished one with undelivered work.
    Held(String),
    /// A task is queued, running, `held` or `needs_attention` on it.
    InUse(String),
    /// Free, and used within `pool_idle_days`.
    Recent,
    /// Free, and unused for at least `pool_idle_days`.
    Idle,
}

fn classify(cfg: &Config, db: &Db, view: &View, slot: &Path, now: Timestamp) -> SlotState {
    let on: Vec<&Task> = view.tasks_on(slot).collect();
    let has_row = view
        .rows
        .iter()
        .any(|(p, _)| crate::config::paths_eq(Path::new(p), slot));
    if on.is_empty() && !has_row {
        return SlotState::Unknown;
    }
    if let Some(h) = view
        .held
        .iter()
        .find(|h| crate::config::paths_eq(Path::new(&h.path), slot))
    {
        return SlotState::Held(format!(
            "held by {} ({})",
            h.task,
            crate::poolslots::holder_why(h)
        ));
    }
    // Bounded (#479): a branch that does not answer is unknown, which keeps
    // a `needs_attention` tree as if it were still its own.
    let branch = worktree::current_branch_bounded(slot);
    for t in &on {
        let live = matches!(t.status.as_str(), "queued" | "running" | "held")
            || db.has_open_run(&t.key).unwrap_or(true);
        // A `needs_attention` task keeps the slot while the tree is still
        // its own (on its branch, or detached), whatever is in it.
        let attention = t.status == "needs_attention"
            && branch
                .as_deref()
                .is_none_or(|b| b == t.key || b.ends_with(&format!("/{}", t.key)));
        if live || attention {
            return SlotState::InUse(format!(
                "{} is {}",
                t.key,
                crate::status::display_status(&t.status)
            ));
        }
    }
    let Some(idle) = cfg.gc.pool_idle() else {
        return SlotState::Recent;
    };
    let idle = SignedDuration::try_from(idle).unwrap_or(SignedDuration::from_hours(24 * 7));
    match last_used(slot, &on) {
        Some(at) if now.duration_since(at) >= idle => SlotState::Idle,
        // Used lately, or no evidence either way: keep.
        _ => SlotState::Recent,
    }
}

/// The latest sign of use: a write to a task row that names the slot, a
/// checkout, commit or reset in it (its `HEAD` and reflog), or a change of
/// its top-level entries or of atr's own `.atr/` files.
fn last_used(slot: &Path, on: &[&Task]) -> Option<Timestamp> {
    let mut latest: Option<Timestamp> = None;
    let mut see = |t: Option<Timestamp>| {
        if let Some(t) = t {
            latest = Some(latest.map_or(t, |cur| cur.max(t)));
        }
    };
    for t in on {
        see(crate::rfc3339::parse(&t.updated));
    }
    let mtime = |p: PathBuf| -> Option<Timestamp> {
        let m = std::fs::metadata(p).ok()?.modified().ok()?;
        Timestamp::try_from(m).ok()
    };
    see(mtime(slot.to_path_buf()));
    see(mtime(slot.join(".atr")));
    if let Some(admin) = admin_dir(slot) {
        see(mtime(admin.join("HEAD")));
        see(mtime(admin.join("logs").join("HEAD")));
    }
    latest
}

/// The slot's own git directory (`<repo>/.git/worktrees/<name>`), from its
/// `.git` file.
pub(crate) fn admin_dir(slot: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(slot.join(".git")).ok()?;
    let dir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let p = PathBuf::from(dir);
    Some(if p.is_absolute() { p } else { slot.join(p) })
}

pub(super) fn prune(
    cfg: &Config,
    db: &Db,
    dry_run: bool,
    pressure: bool,
    report: &mut GcReport,
) -> Result<()> {
    let now = Timestamp::now();
    prune_broken_quarantines(cfg, dry_run, now, report);
    let slots = slot_dirs(&cfg.worktree_root);
    if slots.is_empty() {
        return Ok(());
    }
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    for slot in slots {
        let shown = slot.display().to_string();
        if !slot.join(".git").is_file() {
            // Not a linked worktree (an empty folder, a half-made slot).
            continue;
        }
        let view = View::load(db)?;
        match classify(cfg, db, &view, &slot, now) {
            SlotState::Unknown => {
                report
                    .pool_kept
                    .push((shown, "not known to this state db".into()));
            }
            SlotState::Held(why) | SlotState::InUse(why) => report.pool_kept.push((shown, why)),
            SlotState::Recent => {
                report.pool_recent += 1;
                if pressure {
                    clean(cfg, db, &slot, dry_run, false, now, report, &mut repos);
                }
            }
            SlotState::Idle => {
                let facts = match worktree::tree_facts(&slot, "") {
                    Ok(f) => f,
                    Err(e) => {
                        report
                            .pool_kept
                            .push((shown, format!("git could not read it: {e:#}")));
                        continue;
                    }
                };
                if !facts.nothing_lost() {
                    report
                        .pool_kept
                        .push((shown, format!("not clean: {}", facts.describe())));
                    clean(cfg, db, &slot, dry_run, true, now, report, &mut repos);
                    continue;
                }
                if dry_run {
                    report.pool_removed.push(shown);
                    continue;
                }
                let common = worktree::linked_common_dir(&slot);
                match remove(cfg, db, &slot, now) {
                    Ok(true) => {
                        tracing::info!(slot = %shown, "gc removed idle pool slot");
                        report.pool_removed.push(shown);
                        repos.extend(common);
                    }
                    Ok(false) => report
                        .pool_kept
                        .push((shown, "taken while gc looked".into())),
                    Err(e) => report
                        .pool_kept
                        .push((shown, format!("could not remove it: {e:#}"))),
                }
            }
        }
    }
    if cfg.gc.pool_git_gc && !dry_run {
        for repo in repos {
            if git_gc(&repo) {
                report.git_gc.push(repo.display().to_string());
            }
        }
    }
    Ok(())
}

/// Remove an idle slot. The state db is read again under the tree gate, so
/// a task that took the slot a moment ago keeps it.
fn remove(cfg: &Config, db: &Db, slot: &Path, now: Timestamp) -> Result<bool> {
    let _gate = worktree::tree_gate_exclusive(&cfg.state_db);
    let view = View::load(db)?;
    if classify(cfg, db, &view, slot, now) != SlotState::Idle {
        return Ok(false);
    }
    super::task_end::remove_checked(slot, "", worktree::TreeFacts::nothing_lost)?;
    Ok(true)
}

/// Remove the git-ignored files under the `pool_clean` directories of a
/// slot. `git clean -X` never removes a tracked file or an untracked file
/// git does not ignore, so work in the slot is not touched.
#[allow(clippy::too_many_arguments)]
fn clean(
    cfg: &Config,
    db: &Db,
    slot: &Path,
    dry_run: bool,
    idle: bool,
    now: Timestamp,
    report: &mut GcReport,
    repos: &mut BTreeSet<PathBuf>,
) {
    for rel in &cfg.gc.pool_clean {
        let dir = slot.join(rel);
        let is_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
        if !is_dir || !would_clean(slot, rel) {
            continue;
        }
        let before = disk::dir_bytes(&dir, SIZE_BUDGET);
        let label = |bytes: u64| format!("{} ({})", dir.display(), disk::human(bytes));
        if dry_run {
            report.pool_cleaned.push(label(before.bytes));
            continue;
        }
        let done = {
            let _gate = worktree::tree_gate_exclusive(&cfg.state_db);
            let free = View::load(db).is_ok_and(|view| {
                let state = classify(cfg, db, &view, slot, now);
                state == SlotState::Idle || (!idle && state == SlotState::Recent)
            });
            free && crate::util::git_command()
                .args(["clean", "-fdXq", "--", rel])
                .current_dir(slot)
                .git_status()
                .is_ok_and(|s| s.success())
        };
        if !done {
            continue;
        }
        let after = disk::dir_bytes(&dir, SIZE_BUDGET);
        let freed = before.bytes.saturating_sub(after.bytes);
        tracing::info!(dir = %dir.display(), freed = %disk::human(freed), "gc cleaned build output of a pool slot");
        report.pool_cleaned.push(label(freed));
        repos.extend(worktree::linked_common_dir(slot));
    }
}

/// True when `git clean -X` would remove something under `rel`.
fn would_clean(slot: &Path, rel: &str) -> bool {
    crate::util::git_capture()
        .args(["clean", "-ndX", "--", rel])
        .current_dir(slot)
        .git_output()
        .is_ok_and(|o| o.status.success() && !o.stdout.iter().all(u8::is_ascii_whitespace))
}

/// `git gc --auto` in the repository gc just worked on. It repacks only
/// when git's own thresholds say so, keeps every ref (the leftover refs
/// too) and keeps recent unreachable objects.
fn git_gc(common: &Path) -> bool {
    let mut cmd = crate::util::git_capture();
    // In the foreground, so the time limit below covers the whole repack.
    cmd.args(["-c", "gc.autoDetach=false", "gc", "--auto", "--quiet"])
        .current_dir(common);
    match crate::util::output_with_timeout(&mut cmd, GIT_GC_TIMEOUT) {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            tracing::warn!(
                repo = %common.display(),
                "git gc --auto: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
            false
        }
        Err(e) => {
            tracing::warn!(repo = %common.display(), "git gc --auto: {e:#}");
            false
        }
    }
}

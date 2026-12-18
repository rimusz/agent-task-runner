use crate::app::Shared;
use crate::config::Config;
use crate::db::Db;
use crate::util::GitRun;
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

mod disk;
mod pool;
mod task_end;

pub use disk::{below_min, free_mb, human, usage, Usage};
pub use task_end::{on_task_end, settle_ended, Outcome};

#[derive(Debug, Default, Clone)]
pub struct GcReport {
    pub worktrees: Vec<String>,
    pub skipped_dirty: Vec<String>,
    pub skipped_shadow: Vec<String>,
    pub events: u64,
    pub runs: u64,
    pub sessions: u64,
    pub session_files: bool,
    /// `--older-than 1d` or `[gc] worktree_retention=14d`
    pub worktree_how: String,
    /// `--history-older-than 7d` or `[gc] event_retention=30d`
    pub event_how: String,
    /// `--history-older-than 7d` or `[gc] run_retention=30d`
    pub run_how: String,
    /// Set when `atr gc --tasks` ran.
    pub task_gc: bool,
    pub tasks: Vec<String>,
    pub skipped_live: Vec<String>,
    /// `[gc] on_task_end`; empty when the pass did not run.
    pub ended_how: String,
    /// Per-task worktrees of finished tasks: clean, work delivered.
    pub ended: Vec<String>,
    /// The same after their leftovers were saved: (worktree, leftover ref).
    pub ended_saved: Vec<(String, String)>,
    /// Per-task worktrees that stay: (worktree, reason).
    pub ended_kept: Vec<(String, String)>,
    /// `[gc] pool_idle_days=7`; empty when the pass did not run.
    pub pool_how: String,
    /// Idle pool slots removed.
    pub pool_removed: Vec<String>,
    /// Build output removed from pool slots: `<dir> (<size>)`.
    pub pool_cleaned: Vec<String>,
    /// Pool slots that stay although gc looked: (slot, reason).
    pub pool_kept: Vec<(String, String)>,
    /// Free pool slots used within `pool_idle_days`.
    pub pool_recent: usize,
    /// Repositories where `git gc --auto` ran.
    pub git_gc: Vec<String>,
    /// Set when free disk space was below `[gc] min_free_gb`.
    pub low_disk: Option<String>,
}

impl GcReport {
    /// True when this run removed (or, in a dry run, would remove) nothing.
    pub fn nothing_removed(&self) -> bool {
        self.worktrees.is_empty()
            && self.ended.is_empty()
            && self.ended_saved.is_empty()
            && self.pool_removed.is_empty()
            && self.pool_cleaned.is_empty()
            && self.events == 0
            && self.runs == 0
            && self.sessions == 0
            && self.tasks.is_empty()
    }

    /// What stays, in a few words: `2 worktrees, 3 pool slots`.
    pub fn kept_summary(&self) -> String {
        let trees = self.ended_kept.len()
            + self
                .skipped_dirty
                .iter()
                .chain(&self.skipped_shadow)
                .filter(|p| !self.ended_kept.iter().any(|(k, _)| &k == p))
                .count();
        let slots = self.pool_kept.len() + self.pool_recent;
        format!(
            "{trees} worktree{}, {slots} pool slot{}",
            if trees == 1 { "" } else { "s" },
            if slots == 1 { "" } else { "s" }
        )
    }

    pub fn text(&self, dry_run: bool) -> String {
        let verb = if dry_run { "would delete" } else { "deleted" };
        let mut out = if dry_run {
            String::from("gc dry-run\n")
        } else {
            String::from("gc\n")
        };
        if let Some(low) = &self.low_disk {
            out.push_str(&format!("{low}\n"));
        }
        if !self.ended_how.is_empty() {
            out.push_str(&format!(
                "{} {verb} worktrees of finished tasks: {}\n",
                self.ended_how,
                self.ended.len() + self.ended_saved.len()
            ));
            for p in &self.ended {
                out.push_str(&format!("  worktree\t{p}\n"));
            }
            for (p, r) in &self.ended_saved {
                out.push_str(&format!("  worktree\t{p}\tleftovers saved as {r}\n"));
            }
            for (p, why) in &self.ended_kept {
                out.push_str(&format!("  keep\t{p}\t{why}\n"));
            }
        }
        out.push_str(&format!(
            "{} {verb} worktrees: {}\n",
            self.worktree_how,
            self.worktrees.len()
        ));
        for p in &self.worktrees {
            out.push_str(&format!("  worktree\t{p}\n"));
        }
        for p in &self.skipped_dirty {
            out.push_str(&format!("  skip dirty\t{p}\n"));
        }
        for p in &self.skipped_shadow {
            out.push_str(&format!("  skip shadow-young\t{p}\n"));
        }
        if !self.pool_how.is_empty() {
            out.push_str(&format!(
                "{} {verb} idle pool slots: {}\n",
                self.pool_how,
                self.pool_removed.len()
            ));
            for p in &self.pool_removed {
                out.push_str(&format!("  slot\t{p}\n"));
            }
            for p in &self.pool_cleaned {
                out.push_str(&format!("  build output\t{p}\n"));
            }
            for (p, why) in &self.pool_kept {
                out.push_str(&format!("  keep\t{p}\t{why}\n"));
            }
            if self.pool_recent > 0 {
                out.push_str(&format!("  in use lately\t{} slot(s)\n", self.pool_recent));
            }
            for p in &self.git_gc {
                out.push_str(&format!("  git gc --auto\t{p}\n"));
            }
        }
        out.push_str(&format!(
            "{} {verb} events: {}\n",
            self.event_how, self.events
        ));
        out.push_str(&format!("{} {verb} runs: {}\n", self.run_how, self.runs));
        if self.session_files {
            out.push_str(&format!(
                "session_files=true {verb} sessions: {}\n",
                self.sessions
            ));
        } else {
            out.push_str("session_files=false (no CLI session files)\n");
        }
        if self.task_gc {
            out.push_str(&format!("{verb} tasks: {}\n", self.tasks.len()));
            for k in &self.tasks {
                out.push_str(&format!("  task\t{k}\n"));
            }
            for k in &self.skipped_live {
                out.push_str(&format!("  skip live\t{k}\n"));
            }
        }
        out
    }
}

/// `atr gc --tasks [--repo PATH] [--status failed|done]`
#[derive(Debug, Clone, Default)]
pub struct TaskGc {
    pub repo: Option<String>,
    pub status: Option<String>,
}

impl TaskGc {
    fn matches(&self, t: &crate::db::Task) -> bool {
        if let Some(repo) = self.repo.as_deref() {
            let Some(have) = t.repo.as_deref().filter(|s| !s.is_empty()) else {
                return false;
            };
            if have != repo && Path::new(have) != Path::new(repo) {
                return false;
            }
        }
        match self.status.as_deref() {
            Some("failed") => matches!(t.status.as_str(), "failed" | "cancelled" | "held"),
            Some("done") => matches!(t.status.as_str(), "waiting" | "done"),
            Some(_) => false,
            None => crate::db::Db::removable_status(&t.status),
        }
    }
}

pub fn run(
    shared: &Shared,
    dry_run: bool,
    force: bool,
    older_than: Option<Duration>,
    history_older_than: Option<Duration>,
    tasks: Option<&TaskGc>,
) -> Result<GcReport> {
    run_opts(
        shared,
        &Opts {
            dry_run,
            force,
            older_than,
            history_older_than,
            tasks,
            free_mb: None,
        },
    )
}

/// One gc run.
#[derive(Debug, Clone, Default)]
pub struct Opts<'a> {
    pub dry_run: bool,
    /// Remove dirty per-task worktrees past their retention too. Never
    /// applies to pool slots or to held work.
    pub force: bool,
    pub older_than: Option<Duration>,
    pub history_older_than: Option<Duration>,
    pub tasks: Option<&'a TaskGc>,
    /// Free space on the `worktree_root` volume in MB, when the caller
    /// already knows it. `None` asks the filesystem.
    pub free_mb: Option<u64>,
}

pub fn run_opts(shared: &Shared, opts: &Opts) -> Result<GcReport> {
    let mut cfg = crate::util::read_or_recover(&shared.config).clone();
    let worktree_how = retention_how(
        "--older-than",
        opts.older_than,
        "worktree_retention",
        cfg.gc.worktree_retention,
    );
    let event_how = retention_how(
        "--history-older-than",
        opts.history_older_than,
        "event_retention",
        cfg.gc.event_retention,
    );
    let run_how = retention_how(
        "--history-older-than",
        opts.history_older_than,
        "run_retention",
        cfg.gc.run_retention,
    );
    if let Some(d) = opts.older_than {
        cfg.gc.worktree_retention = d;
    }
    if let Some(d) = opts.history_older_than {
        cfg.gc.event_retention = d;
        cfg.gc.run_retention = d;
    }
    let free = opts.free_mb.or_else(|| disk::free_mb(&cfg));
    let low = disk::below_min(&cfg, free);
    let mut report = run_with(
        &cfg,
        &shared.db,
        opts.dry_run,
        opts.force,
        &crate::service::home_dir(),
        opts.tasks,
        // A hub-only process runs no tasks and owns no worktree.
        shared.role().runs_tasks(),
        low.is_some(),
    )?;
    report.worktree_how = worktree_how;
    report.event_how = event_how;
    report.run_how = run_how;
    report.session_files = cfg.gc.session_files;
    report.low_disk = low.map(|free| {
        format!(
            "free space {} is below [gc] min_free_gb={}: build output of every free pool slot goes too",
            disk::human(free.saturating_mul(1024 * 1024)),
            cfg.gc.min_free_gb
        )
    });
    if !opts.dry_run && shared.role().runs_tasks() {
        // The stored size of worktree_root is out of date now: the next
        // `atr doctor` counts again.
        disk::forget(&shared.db);
    }
    Ok(report)
}

fn retention_how(
    flag: &str,
    override_d: Option<Duration>,
    key: &str,
    configured: Duration,
) -> String {
    match override_d {
        Some(d) => format!("{flag} {}", crate::duration::format_duration(d)),
        None => format!(
            "[gc] {key}={}",
            crate::duration::format_duration(configured)
        ),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_with(
    cfg: &Config,
    db: &Db,
    dry_run: bool,
    force: bool,
    home: &Path,
    tasks: Option<&TaskGc>,
    trees: bool,
    low_disk: bool,
) -> Result<GcReport> {
    let mut report = GcReport::default();
    if trees {
        if cfg.gc.on_task_end != crate::config::TaskEndGc::Off {
            report.ended_how = format!("[gc] on_task_end={}", cfg.gc.on_task_end.as_str());
            task_end::prune(cfg, db, dry_run, &mut report);
        }
        prune_worktrees(cfg, db, dry_run, force, &mut report)?;
        report.pool_how = format!("[gc] pool_idle_days={}", cfg.gc.pool_idle_days);
        pool::prune(cfg, db, dry_run, low_disk, &mut report)?;
    }
    report.events = db.prune_events(&cutoff(cfg.gc.event_retention), dry_run)?;
    report.runs = db.prune_runs(&cutoff(cfg.gc.run_retention), dry_run)?;
    if !dry_run {
        if let Err(e) = db.expire_lessons(&cutoff(cfg.lessons.ttl)) {
            tracing::warn!("gc could not expire old lessons: {e:#}");
        }
    }
    if cfg.gc.session_files {
        report.sessions = prune_session_files(cfg, db, home, dry_run)?;
    }
    if let Some(filter) = tasks {
        if let Some(s) = filter.status.as_deref() {
            if !matches!(s, "failed" | "done") {
                anyhow::bail!("--status must be failed or done");
            }
        }
        prune_tasks(db, &cfg.state_db, dry_run, filter, &mut report)?;
    }
    Ok(report)
}

fn prune_tasks(
    db: &Db,
    state_db: &Path,
    dry_run: bool,
    filter: &TaskGc,
    report: &mut GcReport,
) -> Result<()> {
    report.task_gc = true;
    for t in db.list_all_tasks()? {
        if !filter.matches(&t) {
            continue;
        }
        if db.delete_refuse_reason(&t.key)?.is_some() {
            report.skipped_live.push(t.key);
            continue;
        }
        report.tasks.push(t.key.clone());
        if !dry_run {
            db.delete_task(&t.key)?;
            crate::intake::remove_attachments(state_db, &t.key);
        }
    }
    Ok(())
}

fn cutoff(d: Duration) -> String {
    let ts = Timestamp::now()
        - SignedDuration::try_from(d).unwrap_or(SignedDuration::from_hours(24 * 30));
    crate::rfc3339::millis(ts)
}

/// What the retention pass does with one task's worktree.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Not a tree this pass handles, or not old enough yet.
    Skip,
    /// The row names a per-task tree that is gone from disk.
    Missing(PathBuf),
    /// A shadow task's tree younger than `shadow_min_age`.
    Shadow(PathBuf),
    /// Uncommitted files or undelivered work, and no `--force`.
    Dirty(PathBuf),
    Remove(PathBuf),
}

/// The two cutoffs of one retention pass.
struct Retention {
    keep_after: Timestamp,
    shadow_min: Timestamp,
}

impl Retention {
    fn new(cfg: &Config) -> Self {
        let ago = |d: Duration, fallback_days: i64| {
            Timestamp::now()
                - SignedDuration::try_from(d)
                    .unwrap_or(SignedDuration::from_hours(24 * fallback_days))
        };
        Self {
            keep_after: ago(cfg.gc.worktree_retention, 14),
            shadow_min: ago(cfg.gc.shadow_min_age, 7),
        }
    }
}

/// Judge one task row, without changing anything.
fn judge(cfg: &Config, db: &Db, t: &crate::db::Task, force: bool, age: &Retention) -> Verdict {
    if !is_done_or_cancelled(&t.status) {
        return Verdict::Skip;
    }
    // Same keep reasons as `gc::task_end::plan` (#296): a held or
    // `needs_attention` task keeps its tree whatever age and content.
    if matches!(t.status.as_str(), "held" | "needs_attention") {
        return Verdict::Skip;
    }
    let Some(wt) = t.worktree.as_deref().filter(|s| !s.is_empty()) else {
        return Verdict::Skip;
    };
    let dest = PathBuf::from(wt);
    // Pool slots are pruned by `gc::pool` without clearing `tasks.worktree`:
    // the scheduler uses that stored path (`own_slot_gone`) to resume on
    // the task's branch on the next follow-up. Never touch pool rows here.
    if crate::worktree::is_pool_worktree(&dest) {
        return Verdict::Skip;
    }
    match std::fs::symlink_metadata(&dest) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // The tree is gone but the row still names it, e.g. an earlier
            // pass removed it and its clear of `tasks.worktree` failed
            // (#349). Only per-task paths under `worktree_root` are healed,
            // never pool slots or outside paths.
            if under_root(&dest, &cfg.worktree_root) {
                return Verdict::Missing(dest);
            }
            return Verdict::Skip;
        }
        Err(e) => {
            // Do not treat transient stat, permission, or mount errors as missing.
            tracing::warn!(
                key = %t.key,
                path = %dest.display(),
                "gc could not stat worktree (leaving tasks.worktree intact): {e:#}"
            );
            return Verdict::Skip;
        }
    }
    if !under_root(&dest, &cfg.worktree_root) {
        log_skip_outside(&dest);
        return Verdict::Skip;
    }
    let updated = parse_ts(&t.updated).unwrap_or_else(Timestamp::now);
    if updated > age.keep_after {
        return Verdict::Skip;
    }
    // A run that is still open or a follow-up not yet picked up means the
    // task is not over, whatever its status says. An unreadable state db
    // means the same (as in `gc::task_end::plan`).
    if db.has_open_run(&t.key).unwrap_or(true)
        || !db.pending_messages(&t.key).is_ok_and(|m| m.is_empty())
    {
        return Verdict::Skip;
    }
    if t.shadow && updated > age.shadow_min {
        return Verdict::Shadow(dest);
    }
    // An unreadable state db keeps the tree.
    if !force && (is_dirty(&dest) || db.pool_slot_holds_work(&t.key, &dest).unwrap_or(true)) {
        return Verdict::Dirty(dest);
    }
    Verdict::Remove(dest)
}

pub(crate) fn prune_worktrees(
    cfg: &Config,
    db: &Db,
    dry_run: bool,
    force: bool,
    report: &mut GcReport,
) -> Result<()> {
    let age = Retention::new(cfg);
    for t in db.list_tasks()? {
        prune_worktree(cfg, db, &t, dry_run, force, &age, report);
    }
    Ok(())
}

/// Act on one row of the pass's `list_tasks` snapshot.
///
/// The snapshot can be old by the time its row comes up: a follow-up may
/// have queued the task, or the scheduler may have claimed it and handed
/// its tree to a new run (#554). So `seen` only says which trees are worth a
/// closer look. Before a tree is removed, the task is read and judged again
/// under the exclusive tree gate, as `gc::task_end::settle` does; the
/// scheduler cannot prepare a tree while the gate is held, and a task it
/// claimed before that is `running` in the row read here.
fn prune_worktree(
    cfg: &Config,
    db: &Db,
    seen: &crate::db::Task,
    dry_run: bool,
    force: bool,
    age: &Retention,
    report: &mut GcReport,
) {
    let key = seen.key.as_str();
    let dest = match judge(cfg, db, seen, force, age) {
        Verdict::Skip => return,
        Verdict::Missing(dest) => {
            if !dry_run {
                let path = seen.worktree.as_deref().unwrap_or_default();
                heal_missing_worktree(cfg, db, key, path, &dest);
            }
            return;
        }
        Verdict::Shadow(dest) => {
            report.skipped_shadow.push(dest.display().to_string());
            return;
        }
        Verdict::Dirty(dest) => {
            report.skipped_dirty.push(dest.display().to_string());
            return;
        }
        Verdict::Remove(dest) => dest,
    };
    if report.ended.iter().any(|p| Path::new(p) == dest) {
        // A dry run already listed it as a finished task's clean tree.
        return;
    }
    if dry_run {
        report.worktrees.push(dest.display().to_string());
        return;
    }
    let _gate = crate::worktree::tree_gate_exclusive(&cfg.state_db);
    let now = match db.get_task(key) {
        Ok(Some(t)) => t,
        // Deleted while gc looked: nothing names the tree any more.
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(
                key = %key,
                path = %dest.display(),
                "gc kept a worktree: could not read its task again: {e:#}"
            );
            return;
        }
    };
    match judge(cfg, db, &now, force, age) {
        Verdict::Remove(d) if d == dest => {}
        Verdict::Dirty(d) => {
            report.skipped_dirty.push(d.display().to_string());
            return;
        }
        Verdict::Shadow(d) => {
            report.skipped_shadow.push(d.display().to_string());
            return;
        }
        // Queued, claimed, on another tree, or gone: not ours to remove.
        _ => {
            tracing::debug!(
                key = %key,
                path = %dest.display(),
                "gc left a worktree alone: its task changed while gc looked"
            );
            return;
        }
    }
    let repo = now
        .repo
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| cfg.repo_path.clone());
    if let Err(e) = crate::worktree::remove_worktree(&repo, &dest, force) {
        tracing::warn!(path = %dest.display(), "gc worktree remove: {e:#}");
        return;
    }
    // Reported only now: a tree that could not be removed is not cleaned up.
    report.worktrees.push(dest.display().to_string());
    let path = now.worktree.as_deref().unwrap_or_default();
    clear_removed_worktree(db, key, path, &dest);
}

/// Clear `tasks.worktree` after gc removed the tree at `dest`, which the row
/// read under the tree gate named as `path`.
///
/// The path is cleared only while the row still names it and the task still
/// rests. A task claimed by another process that could not take the gate's
/// lock file keeps its path; the missing-tree heal clears it later if the
/// task comes to rest without a tree. A DB error is logged so it is visible
/// and the next gc pass can heal the row (#349).
pub(super) fn clear_removed_worktree(db: &Db, key: &str, path: &str, dest: &Path) {
    match db.clear_missing_worktree(key, path) {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            key = %key,
            path = %dest.display(),
            "gc removed the worktree, but its task changed in the meantime; tasks.worktree is left as it is"
        ),
        Err(e) => tracing::warn!(
            key = %key,
            path = %dest.display(),
            "gc removed the worktree but could not clear tasks.worktree (the next gc pass retries): {e:#}"
        ),
    }
}

/// Clear `tasks.worktree` of a resting task whose per-task tree is confirmed
/// missing (`ErrorKind::NotFound`). Re-checks under `tree_gate_exclusive` so
/// a task claimed and recreated at `dest` in the meantime cannot have its path
/// cleared (#349).
fn heal_missing_worktree(cfg: &Config, db: &Db, key: &str, path: &str, dest: &Path) {
    let _gate = crate::worktree::tree_gate_exclusive(&cfg.state_db);
    if !matches!(
        std::fs::symlink_metadata(dest),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    ) {
        return;
    }
    match db.clear_missing_worktree(key, path) {
        Ok(true) => {
            tracing::info!(key = %key, path = %path, "gc cleared tasks.worktree of a worktree that is gone");
        }
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(key = %key, path = %path, "gc could not clear tasks.worktree of a worktree that is gone: {e:#}");
        }
    }
}

fn is_done_or_cancelled(status: &str) -> bool {
    crate::db::Db::removable_status(status)
}

/// Paths already WARNed as outside `worktree_root` in this process.
static SEEN_OUTSIDE_ROOT: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn seen_outside_root() -> &'static Mutex<HashSet<PathBuf>> {
    SEEN_OUTSIDE_ROOT.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Never touch worktrees outside `worktree_root`. WARN the first time a path is
/// skipped in this process; later passes log at debug so the ~30s gc tick stays quiet.
fn log_skip_outside(dest: &Path) {
    let first = seen_outside_root()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(dest.to_path_buf());
    if first {
        tracing::warn!(path = %dest.display(), "gc skip worktree outside worktree_root");
    } else {
        tracing::debug!(path = %dest.display(), "gc skip worktree outside worktree_root");
    }
}

fn under_root(path: &Path, root: &Path) -> bool {
    let Ok(p) = path.canonicalize() else {
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }
        if let Ok(r) = root.canonicalize() {
            // Resolve the nearest existing ancestor so symlinked roots (e.g.
            // macOS `/var` -> `/private/var`) and symlinks under `worktree_root`
            // are judged consistently even when `path` is gone.
            let mut cur = path;
            let mut tail = Vec::new();
            while let Some(parent) = cur.parent() {
                if let Some(name) = cur.file_name() {
                    tail.push(name);
                }
                if let Ok(mut resolved) = parent.canonicalize() {
                    for seg in tail.into_iter().rev() {
                        resolved.push(seg);
                    }
                    return resolved.starts_with(&r);
                }
                cur = parent;
            }
        }
        return path.starts_with(root);
    };
    let Ok(r) = root.canonicalize() else {
        return false;
    };
    p.starts_with(r)
}

fn is_dirty(worktree: &Path) -> bool {
    let out = std::process::Command::new("git")
        .current_dir(worktree)
        .args(["status", "--porcelain"])
        .git_output();
    match out {
        Ok(o) if o.status.success() => !String::from_utf8_lossy(&o.stdout).trim().is_empty(),
        _ => true,
    }
}

fn parse_ts(s: &str) -> Option<Timestamp> {
    crate::rfc3339::parse(s)
}

/// Known per-CLI session directories under `home`.
pub fn known_session_dirs(kind: &str, home: &Path) -> Vec<PathBuf> {
    match kind {
        "claude" => vec![
            home.join(".claude").join("projects"),
            home.join(".claude").join("sessions"),
        ],
        "grok" => vec![
            home.join(".grok").join("sessions"),
            home.join(".grok").join("projects"),
        ],
        "cursor" => vec![
            home.join(".cursor").join("chats"),
            home.join(".cursor").join("projects"),
        ],
        "codex" => vec![home.join(".codex").join("sessions")],
        _ => Vec::new(),
    }
}

fn prune_session_files(cfg: &Config, db: &Db, home: &Path, dry_run: bool) -> Result<u64> {
    let run_cut = cutoff(cfg.gc.run_retention);
    let mut n = 0u64;
    for t in db.list_tasks()? {
        let runs = db.list_runs(Some(&t.key))?;
        for r in runs {
            if r.ended.is_none() {
                continue;
            }
            if r.ended.as_deref().unwrap_or("") > run_cut.as_str() {
                continue;
            }
            let Some(sid) = r.session_id.as_deref().filter(|s| s.len() >= 8) else {
                continue;
            };
            let kind = cfg
                .provider(&r.provider)
                .map(|p| p.kind.as_str())
                .unwrap_or(r.provider.as_str());
            for dir in known_session_dirs(kind, home) {
                n += delete_session_matches(&dir, sid, dry_run)?;
            }
        }
    }
    Ok(n)
}

fn delete_session_matches(dir: &Path, session_id: &str, dry_run: bool) -> Result<u64> {
    if !dir.is_dir() {
        return Ok(0);
    }
    let mut n = 0u64;
    let walk = walk_files(dir, 4);
    for path in walk {
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if !name.contains(session_id) {
            continue;
        }
        n += 1;
        if !dry_run {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(n)
}

fn walk_files(dir: &Path, depth: u8) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if depth == 0 {
        return out;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let p = e.path();
        if ft.is_dir() {
            out.extend(walk_files(&p, depth - 1));
        } else if ft.is_file() {
            out.push(p);
        }
    }
    out
}

pub async fn daily_loop(shared: Arc<Shared>) {
    loop {
        {
            let cfg = crate::util::read_or_recover(&shared.config).clone();
            crate::runnerlock::maintain_for(&shared, &cfg);
        }
        // git and the filesystem: off the async threads.
        let s = shared.clone();
        let _ = tokio::task::spawn_blocking(move || tick(&s)).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Once a minute: tasks that ended without a run, held pool slots past
/// `[worktree] held_slot_release_after` (#364), the disk threshold, and the
/// daily run.
fn tick(shared: &Shared) {
    if shared.role().runs_tasks() {
        task_end::sweep_recent(shared, task_end::RECENT);
        crate::poolslots::auto_release(shared, Timestamp::now());
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        if maybe_low_disk(shared, disk::free_mb(&cfg), Timestamp::now()) {
            return;
        }
    }
    maybe_daily(shared);
}

/// Run gc at once when free space is below `[gc] min_free_gb`, with or
/// without `daily`. At most one such run per [`disk::PRESSURE_EVERY`].
/// Returns true when gc ran.
fn maybe_low_disk(shared: &Shared, free_mb: Option<u64>, now: Timestamp) -> bool {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if !disk::pressure_due(&cfg, &shared.db, free_mb, now) {
        return false;
    }
    disk::note_pressure_run(&shared.db, now);
    let free = free_mb.unwrap_or(0);
    tracing::warn!(
        "gc: free space {} is below [gc] min_free_gb={}; running gc now",
        disk::human(free.saturating_mul(1024 * 1024)),
        cfg.gc.min_free_gb
    );
    let opts = Opts {
        free_mb,
        ..Opts::default()
    };
    match run_opts(shared, &opts) {
        Ok(r) => {
            log_run("gc (low disk)", &r);
            let after = disk::free_mb(&cfg);
            if disk::below_min(&cfg, after).is_some() {
                tracing::warn!(
                    "gc: free space is still below [gc] min_free_gb={} after gc; `atr doctor` line `worktrees` shows what holds the disk, `atr slots` what is held",
                    cfg.gc.min_free_gb
                );
            }
        }
        Err(e) => tracing::warn!("low-disk gc failed: {e:#}"),
    }
    true
}

fn maybe_daily(shared: &Shared) {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let Some((h, m)) = cfg.gc.daily_time() else {
        return;
    };
    let (ch, cm) = cfg.display_timezone.now_local_hm();
    if (ch, cm) < (h, m) {
        return;
    }
    let today = cfg.display_timezone.today();
    if shared.db.meta_get("gc_daily").ok().flatten().as_deref() == Some(today.as_str()) {
        return;
    }
    if let Err(e) = shared.db.meta_set("gc_daily", &today) {
        tracing::warn!(day = %today, "gc could not record daily run marker: {e:#}");
    }
    match run(shared, false, false, None, None, None) {
        Ok(r) => log_run("gc daily", &r),
        Err(e) => tracing::warn!("daily gc failed: {e:#}"),
    }
}

/// The log line of an automatic run. A run that removed nothing still says
/// so, with what a dry run would list as kept, so the log shows that gc ran
/// and why the disk did not change.
fn log_run(what: &str, report: &GcReport) {
    if report.nothing_removed() {
        tracing::info!(
            "{what}: nothing to remove (kept {}; `atr gc --dry-run` lists them)",
            report.kept_summary()
        );
    } else {
        tracing::info!("{what}: {}", report.text(false).trim());
    }
}

#[cfg(test)]
mod tree_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Shared;
    use crate::worktree;

    fn harness() -> (tempfile::TempDir, Arc<Shared>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let dbp = dir.path().join("s.db");
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}/work"
repo_path = "{root}/repo"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[gc]
# These tests are about the retention rules. `on_task_end` (tree_tests.rs)
# would remove a finished task's clean tree before retention is asked.
on_task_end = "off"
worktree_retention = "1d"
shadow_min_age = "7d"
event_retention = "2d"
run_retention = "2d"
session_files = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dbp.display(),
            root = dir.path().display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        let shared = Shared::from_config(dir.path().join("c.toml"), parsed).unwrap();
        (dir, shared)
    }

    fn old(days: i64) -> String {
        crate::rfc3339::millis(Timestamp::now() - SignedDuration::from_hours(24 * days))
    }

    #[test]
    fn prunes_old_clean_worktree_keeps_dirty_and_young_shadow() {
        let (dir, shared) = harness();
        let repo = dir.path().join("repo");
        worktree::init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let clean = worktree::ensure_worktree(&repo, &root, "demo-old", "atr", "main").unwrap();
        let dirty = worktree::ensure_worktree(&repo, &root, "demo-dirty", "atr", "main").unwrap();
        std::fs::write(dirty.join("extra.md"), "dirty\n").unwrap();
        let shadow = worktree::ensure_worktree(&repo, &root, "demo-sh", "atr", "main").unwrap();

        shared
            .db
            .upsert_task("demo-old", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_worktree("demo-old", &clean.display().to_string())
            .unwrap();
        shared.db.set_status("demo-old", "waiting").unwrap();
        shared
            .db
            .set_timestamps("demo-old", &old(20), &old(20))
            .unwrap();

        shared
            .db
            .upsert_task("demo-dirty", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_worktree("demo-dirty", &dirty.display().to_string())
            .unwrap();
        shared.db.set_status("demo-dirty", "failed").unwrap();
        shared
            .db
            .set_timestamps("demo-dirty", &old(20), &old(20))
            .unwrap();

        shared
            .db
            .upsert_task("demo-sh", &repo.display().to_string(), None)
            .unwrap();
        shared.db.mark_shadow("demo-sh").unwrap();
        shared
            .db
            .set_worktree("demo-sh", &shadow.display().to_string())
            .unwrap();
        shared.db.set_status("demo-sh", "waiting").unwrap();
        shared
            .db
            .set_timestamps("demo-sh", &old(3), &old(3))
            .unwrap();

        let report = run(&shared, false, false, None, None, None).unwrap();
        assert!(
            report.worktrees.iter().any(|p| p.contains("demo-old")),
            "{report:?}"
        );
        assert!(!clean.exists(), "clean old worktree must be removed");
        assert!(dirty.exists(), "dirty worktree must stay without --force");
        assert!(
            report
                .skipped_dirty
                .iter()
                .any(|p| p.contains("demo-dirty")),
            "{report:?}"
        );
        assert!(shadow.exists(), "young shadow worktree must stay");
        assert!(
            report.skipped_shadow.iter().any(|p| p.contains("demo-sh")),
            "{report:?}"
        );
        std::mem::forget(dir);
    }

    #[test]
    fn prunes_events_and_runs_keeps_usage() {
        let (dir, shared) = harness();
        shared.db.upsert_task("demo-1", "/repo", None).unwrap();
        let rid = shared.db.start_run("demo-1", "claude", "m").unwrap();
        shared.db.finish_run(rid, "success", Some(0)).unwrap();
        shared.db.set_run_times(rid, &old(10), &old(10)).unwrap();
        shared
            .db
            .insert_event_at(rid, "assistant", "{}", &old(10))
            .unwrap();
        shared
            .db
            .insert_usage_at(
                rid,
                None,
                "claude",
                10,
                2,
                0,
                0,
                Some(1.0),
                Some("est"),
                "{}",
                &old(10),
            )
            .unwrap();
        let report = run(&shared, false, false, None, None, None).unwrap();
        assert!(report.events >= 1, "{report:?}");
        assert!(report.runs >= 1, "{report:?}");
        let days = shared
            .db
            .usage_by_day_tz(40, &crate::tz::DisplayTz::parse("UTC").unwrap())
            .unwrap();
        assert!(
            days.iter().any(|d| d.provider == "claude" && d.input == 10),
            "usage must survive run prune: {days:?}"
        );
        assert!(shared.db.list_runs(Some("demo-1")).unwrap().is_empty());
        std::mem::forget(dir);
    }

    #[test]
    fn session_files_only_when_opt_in_and_known_path() {
        let (dir, shared) = harness();
        let home = dir.path().join("home");
        let sess = "sess-abc-123";
        let known = home.join(".claude").join("sessions");
        std::fs::create_dir_all(&known).unwrap();
        let file = known.join(format!("{sess}.jsonl"));
        std::fs::write(&file, "{}\n").unwrap();
        let unknown = dir.path().join("not-home").join(format!("{sess}.jsonl"));
        std::fs::create_dir_all(unknown.parent().unwrap()).unwrap();
        std::fs::write(&unknown, "{}\n").unwrap();

        shared.db.upsert_task("demo-1", "/repo", None).unwrap();
        let run = shared.db.start_run("demo-1", "claude", "m").unwrap();
        shared.db.set_run_session(run, sess).unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        shared.db.set_run_times(run, &old(10), &old(10)).unwrap();

        let n =
            prune_session_files(&shared.config.read().unwrap(), &shared.db, &home, false).unwrap();
        assert!(n >= 1);
        assert!(!file.exists(), "known session file must be removed");
        assert!(unknown.exists(), "must not touch unknown paths");
        std::mem::forget(dir);
    }

    #[test]
    fn dry_run_does_not_delete() {
        let (dir, shared) = harness();
        shared.db.upsert_task("demo-1", "/repo", None).unwrap();
        let rid = shared.db.start_run("demo-1", "claude", "m").unwrap();
        shared.db.finish_run(rid, "success", Some(0)).unwrap();
        shared.db.set_run_times(rid, &old(10), &old(10)).unwrap();
        shared
            .db
            .insert_event_at(rid, "assistant", "{}", &old(10))
            .unwrap();
        let report = run(&shared, true, false, None, None, None).unwrap();
        assert!(report.events >= 1);
        assert_eq!(shared.db.events_for_run(rid).unwrap().len(), 1);
        assert_eq!(shared.db.list_runs(Some("demo-1")).unwrap().len(), 1);
        std::mem::forget(dir);
    }

    #[test]
    fn older_than_overrides_retention_for_one_run() {
        let (dir, shared) = harness();
        {
            let mut cfg = shared.config.write().unwrap();
            cfg.gc.worktree_retention = Duration::from_secs(30 * 86400);
            cfg.gc.event_retention = Duration::from_secs(30 * 86400);
            cfg.gc.run_retention = Duration::from_secs(30 * 86400);
            cfg.gc.shadow_min_age = Duration::from_secs(7 * 86400);
        }
        let repo = dir.path().join("repo");
        worktree::init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let clean = worktree::ensure_worktree(&repo, &root, "demo-old", "atr", "main").unwrap();
        let shadow = worktree::ensure_worktree(&repo, &root, "demo-sh", "atr", "main").unwrap();

        shared
            .db
            .upsert_task("demo-old", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_worktree("demo-old", &clean.display().to_string())
            .unwrap();
        shared.db.set_status("demo-old", "waiting").unwrap();
        shared
            .db
            .set_timestamps("demo-old", &old(10), &old(10))
            .unwrap();
        let rid = shared.db.start_run("demo-old", "claude", "m").unwrap();
        shared.db.finish_run(rid, "success", Some(0)).unwrap();
        shared.db.set_run_times(rid, &old(10), &old(10)).unwrap();
        shared
            .db
            .insert_event_at(rid, "assistant", "{}", &old(10))
            .unwrap();

        shared
            .db
            .upsert_task("demo-sh", &repo.display().to_string(), None)
            .unwrap();
        shared.db.mark_shadow("demo-sh").unwrap();
        shared
            .db
            .set_worktree("demo-sh", &shadow.display().to_string())
            .unwrap();
        shared.db.set_status("demo-sh", "waiting").unwrap();
        shared
            .db
            .set_timestamps("demo-sh", &old(3), &old(3))
            .unwrap();

        let kept = run(&shared, false, false, None, None, None).unwrap();
        assert!(clean.exists(), "config retention is 30d");
        assert_eq!(kept.events, 0);
        assert_eq!(kept.runs, 0);
        assert_eq!(shared.db.list_runs(Some("demo-old")).unwrap().len(), 1);

        let dry = run(
            &shared,
            true,
            false,
            Some(Duration::from_secs(86400)),
            Some(Duration::from_secs(2 * 86400)),
            None,
        )
        .unwrap();
        let dry_text = dry.text(true);
        assert!(
            dry_text.contains("--older-than 1d would delete worktrees"),
            "{dry_text}"
        );
        assert!(
            dry_text.contains("--history-older-than 2d would delete events"),
            "{dry_text}"
        );
        assert!(
            dry_text.contains("--history-older-than 2d would delete runs"),
            "{dry_text}"
        );
        assert!(
            !dry_text.contains("event_retention") && !dry_text.contains("worktree_retention"),
            "dry-run should name the flags, not only config keys: {dry_text}"
        );
        assert!(clean.exists(), "dry-run must not delete");
        assert_eq!(shared.db.list_runs(Some("demo-old")).unwrap().len(), 1);

        let trees = run(
            &shared,
            false,
            false,
            Some(Duration::from_secs(86400)),
            None,
            None,
        )
        .unwrap();
        assert!(
            trees.worktrees.iter().any(|p| p.contains("demo-old")),
            "{trees:?}"
        );
        assert!(!clean.exists(), "older-than 1d must prune the 10d worktree");
        assert_eq!(trees.events, 0, "older-than must not prune events");
        assert_eq!(trees.runs, 0, "older-than must not prune runs");
        assert_eq!(shared.db.list_runs(Some("demo-old")).unwrap().len(), 1);
        assert!(shadow.exists(), "shadow_min_age is not lowered");
        assert!(
            trees.skipped_shadow.iter().any(|p| p.contains("demo-sh")),
            "{trees:?}"
        );

        let hist = run(
            &shared,
            false,
            false,
            None,
            Some(Duration::from_secs(86400)),
            None,
        )
        .unwrap();
        assert!(hist.events >= 1, "{hist:?}");
        assert!(hist.runs >= 1, "{hist:?}");
        assert!(shared.db.list_runs(Some("demo-old")).unwrap().is_empty());
        std::mem::forget(dir);
    }

    #[test]
    fn gc_tasks_filters_dry_run_and_skips_running() {
        let (dir, shared) = harness();
        shared.db.upsert_task("done-a", "/repo-a", None).unwrap();
        shared.db.set_status("done-a", "waiting").unwrap();
        shared.db.upsert_task("fail-a", "/repo-a", None).unwrap();
        shared.db.set_status("fail-a", "failed").unwrap();
        shared.db.upsert_task("fail-b", "/repo-b", None).unwrap();
        shared.db.set_status("fail-b", "failed").unwrap();
        shared.db.upsert_task("live-a", "/repo-a", None).unwrap();
        shared.db.set_status("live-a", "running").unwrap();
        shared.db.upsert_task("queued-a", "/repo-a", None).unwrap();

        let dry = run(
            &shared,
            true,
            false,
            None,
            None,
            Some(&TaskGc {
                repo: None,
                status: None,
            }),
        )
        .unwrap();
        let dry_text = dry.text(true);
        assert!(dry_text.contains("would delete tasks: 3"), "{dry_text}");
        assert!(dry.tasks.contains(&"done-a".into()), "{dry:?}");
        assert!(dry.tasks.contains(&"fail-a".into()), "{dry:?}");
        assert!(dry.tasks.contains(&"fail-b".into()), "{dry:?}");
        assert!(!dry.tasks.contains(&"live-a".into()), "{dry:?}");
        assert!(shared.db.get_task("done-a").unwrap().is_some());

        let failed = run(
            &shared,
            false,
            false,
            None,
            None,
            Some(&TaskGc {
                repo: Some("/repo-a".into()),
                status: Some("failed".into()),
            }),
        )
        .unwrap();
        assert_eq!(failed.tasks, vec!["fail-a".to_string()], "{failed:?}");
        assert!(shared.db.get_task("fail-a").unwrap().is_none());
        assert!(shared.db.get_task("fail-b").unwrap().is_some());
        assert!(shared.db.get_task("done-a").unwrap().is_some());
        assert!(shared.db.get_task("live-a").unwrap().is_some());
        assert!(shared.db.get_task("queued-a").unwrap().is_some());

        let done = run(
            &shared,
            false,
            false,
            None,
            None,
            Some(&TaskGc {
                repo: None,
                status: Some("done".into()),
            }),
        )
        .unwrap();
        assert!(done.tasks.contains(&"done-a".into()), "{done:?}");
        assert!(shared.db.get_task("done-a").unwrap().is_none());
        assert!(shared.db.get_task("fail-b").unwrap().is_some());
        std::mem::forget(dir);
    }

    fn capture_logs(f: impl FnOnce()) -> String {
        use std::io::Write;
        use tracing_subscriber::fmt::MakeWriter;

        #[derive(Clone)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Buf(buf.clone()))
            .with_max_level(tracing::Level::WARN)
            .with_target(false)
            .compact()
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buf.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    fn skip_warn_count(logs: &str, path: &Path) -> usize {
        let needle = path.display().to_string();
        logs.lines()
            .filter(|line| {
                line.contains("WARN")
                    && line.contains("gc skip worktree outside worktree_root")
                    && line.contains(&needle)
            })
            .count()
    }

    fn register_outside(shared: &Shared, key: &str, dest: &Path) {
        shared.db.upsert_task(key, "/repo", None).unwrap();
        shared
            .db
            .set_worktree(key, &dest.display().to_string())
            .unwrap();
        shared.db.set_status(key, "waiting").unwrap();
        shared.db.set_timestamps(key, &old(20), &old(20)).unwrap();
    }

    #[test]
    fn skips_outside_root_worktree_and_warns_once_per_path() {
        let (dir, shared) = harness();
        let outside_a = dir.path().join("outside-a").join("tree");
        let outside_b = dir.path().join("outside-b").join("tree");
        std::fs::create_dir_all(&outside_a).unwrap();
        std::fs::create_dir_all(&outside_b).unwrap();
        std::fs::write(outside_a.join("keep.txt"), "a\n").unwrap();
        std::fs::write(outside_b.join("keep.txt"), "b\n").unwrap();
        register_outside(&shared, "out-a", &outside_a);
        register_outside(&shared, "out-b", &outside_b);

        let logs1 = capture_logs(|| {
            let report = run(&shared, false, true, None, None, None).unwrap();
            assert!(
                !report
                    .worktrees
                    .iter()
                    .any(|p| p.contains("outside-a") || p.contains("outside-b")),
                "{report:?}"
            );
        });
        assert!(
            outside_a.join("keep.txt").exists(),
            "outside-root worktree must not be removed"
        );
        assert!(
            outside_b.join("keep.txt").exists(),
            "outside-root worktree must not be removed"
        );
        assert_eq!(skip_warn_count(&logs1, &outside_a), 1, "{logs1}");
        assert_eq!(skip_warn_count(&logs1, &outside_b), 1, "{logs1}");

        let logs2 = capture_logs(|| {
            let _ = run(&shared, false, true, None, None, None).unwrap();
        });
        assert_eq!(skip_warn_count(&logs2, &outside_a), 0, "{logs2}");
        assert_eq!(skip_warn_count(&logs2, &outside_b), 0, "{logs2}");
        assert!(outside_a.join("keep.txt").exists());
        assert!(outside_b.join("keep.txt").exists());

        let outside_c = dir.path().join("outside-c").join("tree");
        std::fs::create_dir_all(&outside_c).unwrap();
        std::fs::write(outside_c.join("keep.txt"), "c\n").unwrap();
        register_outside(&shared, "out-c", &outside_c);

        let logs3 = capture_logs(|| {
            let _ = run(&shared, false, true, None, None, None).unwrap();
        });
        assert_eq!(skip_warn_count(&logs3, &outside_a), 0, "{logs3}");
        assert_eq!(skip_warn_count(&logs3, &outside_b), 0, "{logs3}");
        assert_eq!(skip_warn_count(&logs3, &outside_c), 1, "{logs3}");
        assert!(
            outside_c.join("keep.txt").exists(),
            "new outside-root path must still be skipped"
        );
        std::mem::forget(dir);
    }

    #[test]
    fn heals_missing_worktree_path_and_skips_running_and_held_tasks() {
        let (dir, shared) = harness();
        let repo = dir.path().join("repo").display().to_string();
        let missing = |name: &str| {
            dir.path()
                .join("work")
                .join("repo")
                .join(name)
                .display()
                .to_string()
        };

        for (key, status) in [
            ("gone-done", "done"),
            ("gone-waiting", "waiting"),
            ("gone-failed", "failed"),
            ("gone-cancelled", "cancelled"),
            ("gone-running", "running"),
            ("gone-queued", "queued"),
            ("gone-held", "held"),
            ("gone-attn", "needs_attention"),
        ] {
            shared.db.upsert_task(key, &repo, None).unwrap();
            shared.db.set_worktree(key, &missing(key)).unwrap();
            shared.db.set_status(key, status).unwrap();
            shared.db.set_timestamps(key, &old(20), &old(20)).unwrap();
        }

        // Dry run leaves every tasks.worktree intact.
        run(&shared, true, false, None, None, None).unwrap();
        for key in ["gone-done", "gone-waiting", "gone-running", "gone-held"] {
            assert!(
                shared.db.get_task(key).unwrap().unwrap().worktree.is_some(),
                "dry run must not clear {key}"
            );
        }

        // Real run heals resting removable tasks and leaves live/kept ones alone.
        run(&shared, false, false, None, None, None).unwrap();
        for key in ["gone-done", "gone-waiting", "gone-failed", "gone-cancelled"] {
            assert_eq!(
                shared.db.get_task(key).unwrap().unwrap().worktree,
                None,
                "missing worktree on {key} should be cleared"
            );
        }
        for key in ["gone-running", "gone-queued", "gone-held", "gone-attn"] {
            assert_eq!(
                shared
                    .db
                    .get_task(key)
                    .unwrap()
                    .unwrap()
                    .worktree
                    .as_deref(),
                Some(missing(key).as_str()),
                "{key} must keep its worktree"
            );
        }
    }

    #[test]
    fn clear_missing_worktree_is_race_safe_against_claim_and_path_change() {
        let (dir, shared) = harness();
        let repo = dir.path().join("repo").display().to_string();
        let old_wt = dir.path().join("work/repo/race-1").display().to_string();
        let new_wt = dir
            .path()
            .join("work/repo/race-1-new")
            .display()
            .to_string();

        // Claimed concurrently -> status is running, so clear_missing_worktree refuses.
        shared.db.upsert_task("race-claimed", &repo, None).unwrap();
        shared.db.set_worktree("race-claimed", &old_wt).unwrap();
        shared.db.set_status("race-claimed", "waiting").unwrap();
        assert!(shared.db.claim_task("race-claimed").unwrap());
        assert!(!shared
            .db
            .clear_missing_worktree("race-claimed", &old_wt)
            .unwrap());
        assert_eq!(
            shared
                .db
                .get_task("race-claimed")
                .unwrap()
                .unwrap()
                .worktree
                .as_deref(),
            Some(old_wt.as_str())
        );

        // Path updated concurrently -> stale path does not clobber the new path.
        shared.db.upsert_task("race-moved", &repo, None).unwrap();
        shared.db.set_worktree("race-moved", &new_wt).unwrap();
        shared.db.set_status("race-moved", "waiting").unwrap();
        assert!(!shared
            .db
            .clear_missing_worktree("race-moved", &old_wt)
            .unwrap());
        assert_eq!(
            shared
                .db
                .get_task("race-moved")
                .unwrap()
                .unwrap()
                .worktree
                .as_deref(),
            Some(new_wt.as_str())
        );

        // Resting row with matching path clears cleanly.
        assert!(shared
            .db
            .clear_missing_worktree("race-moved", &new_wt)
            .unwrap());
        assert_eq!(
            shared.db.get_task("race-moved").unwrap().unwrap().worktree,
            None
        );
    }

    #[test]
    fn logs_warning_when_clear_worktree_fails_and_heals_on_next_pass() {
        let (dir, shared) = harness();
        let repo = dir.path().join("repo");
        worktree::init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let clean = worktree::ensure_worktree(&repo, &root, "demo-heal", "atr", "main").unwrap();

        shared
            .db
            .upsert_task("demo-heal", &repo.display().to_string(), None)
            .unwrap();
        shared
            .db
            .set_worktree("demo-heal", &clean.display().to_string())
            .unwrap();
        shared.db.set_status("demo-heal", "waiting").unwrap();
        shared
            .db
            .set_timestamps("demo-heal", &old(20), &old(20))
            .unwrap();

        let db_path = dir.path().join("s.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_clear_wt
             BEFORE UPDATE OF worktree ON tasks
             WHEN NEW.worktree IS NULL
             BEGIN
               SELECT RAISE(ABORT, 'injected clear_worktree failure');
             END;",
        )
        .unwrap();

        // First gc removes the tree from disk, fails clear_worktree, and logs WARN.
        let (res, logs) =
            crate::util::warn_logs_of(|| run(&shared, false, false, None, None, None));
        res.unwrap();
        assert!(!clean.exists(), "worktree should be removed from disk");
        assert_eq!(
            shared
                .db
                .get_task("demo-heal")
                .unwrap()
                .unwrap()
                .worktree
                .as_deref(),
            Some(clean.to_str().unwrap()),
            "stale worktree path remains while trigger blocks the clear"
        );
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("demo-heal"), "{logs}");
        assert!(logs.contains("injected clear_worktree failure"), "{logs}");

        // Second gc with trigger still active hits !dest.exists() and logs WARN on heal failure.
        let (res2, logs2) =
            crate::util::warn_logs_of(|| run(&shared, false, false, None, None, None));
        res2.unwrap();
        assert!(logs2.contains("WARN"), "{logs2}");
        assert!(logs2.contains("demo-heal"), "{logs2}");
        assert!(logs2.contains("injected clear_worktree failure"), "{logs2}");

        // Once DB writes succeed again, the next gc pass heals tasks.worktree.
        conn.execute_batch("DROP TRIGGER fail_clear_wt;").unwrap();
        drop(conn);
        let (res3, logs3) =
            crate::util::warn_logs_of(|| run(&shared, false, false, None, None, None));
        res3.unwrap();
        assert_eq!(
            shared.db.get_task("demo-heal").unwrap().unwrap().worktree,
            None,
            "next gc pass should heal missing worktree path"
        );
        assert!(
            !logs3.contains("injected clear_worktree failure"),
            "{logs3}"
        );
    }

    #[test]
    fn missing_pool_slot_and_outside_root_paths_are_not_cleared() {
        let (dir, shared) = harness();
        std::fs::create_dir_all(dir.path().join("work/repo")).unwrap();
        let repo = dir.path().join("repo").display().to_string();

        let pool_waiting = dir
            .path()
            .join("work/repo/.atr/wt/claude-1")
            .display()
            .to_string();
        let pool_done = dir
            .path()
            .join("work/repo/.atr/wt/claude-2")
            .display()
            .to_string();
        let outside = dir
            .path()
            .join("outside/repo/outside-waiting")
            .display()
            .to_string();
        let traversal = dir
            .path()
            .join("work/../outside/traversal-done")
            .display()
            .to_string();
        let per_task = dir
            .path()
            .join("work/repo/per-task-done")
            .display()
            .to_string();

        // Pool slot with a fresh waiting task (reproduces the #355 review case)
        // and an old done task.
        shared.db.upsert_task("pool-waiting", &repo, None).unwrap();
        shared
            .db
            .set_worktree("pool-waiting", &pool_waiting)
            .unwrap();
        shared.db.set_status("pool-waiting", "waiting").unwrap();

        shared.db.upsert_task("pool-done", &repo, None).unwrap();
        shared.db.set_worktree("pool-done", &pool_done).unwrap();
        shared.db.set_status("pool-done", "done").unwrap();
        shared
            .db
            .set_timestamps("pool-done", &old(20), &old(20))
            .unwrap();

        // Missing paths outside worktree_root (plain and `..` traversal).
        shared
            .db
            .upsert_task("outside-waiting", &repo, None)
            .unwrap();
        shared.db.set_worktree("outside-waiting", &outside).unwrap();
        shared.db.set_status("outside-waiting", "waiting").unwrap();
        shared
            .db
            .set_timestamps("outside-waiting", &old(20), &old(20))
            .unwrap();

        shared
            .db
            .upsert_task("traversal-done", &repo, None)
            .unwrap();
        shared
            .db
            .set_worktree("traversal-done", &traversal)
            .unwrap();
        shared.db.set_status("traversal-done", "done").unwrap();
        shared
            .db
            .set_timestamps("traversal-done", &old(20), &old(20))
            .unwrap();

        // Eligible per-task worktree under worktree_root still heals.
        shared.db.upsert_task("per-task-done", &repo, None).unwrap();
        shared.db.set_worktree("per-task-done", &per_task).unwrap();
        shared.db.set_status("per-task-done", "done").unwrap();
        shared
            .db
            .set_timestamps("per-task-done", &old(20), &old(20))
            .unwrap();

        let (res, logs) =
            crate::util::warn_logs_of(|| run(&shared, false, false, None, None, None));
        res.unwrap();
        assert!(
            !logs.contains("gc skip worktree outside worktree_root"),
            "missing outside path should not emit outside-root warn: {logs}"
        );

        for (key, expected) in [
            ("pool-waiting", pool_waiting.as_str()),
            ("pool-done", pool_done.as_str()),
            ("outside-waiting", outside.as_str()),
            ("traversal-done", traversal.as_str()),
        ] {
            assert_eq!(
                shared
                    .db
                    .get_task(key)
                    .unwrap()
                    .unwrap()
                    .worktree
                    .as_deref(),
                Some(expected),
                "{key} must keep its worktree path"
            );
        }
        assert_eq!(
            shared
                .db
                .get_task("per-task-done")
                .unwrap()
                .unwrap()
                .worktree,
            None,
            "missing per-task worktree under worktree_root should heal"
        );
    }

    /// An old, clean per-task tree at rest: one the retention pass removes.
    fn prunable(dir: &Path, shared: &Shared, key: &str) -> PathBuf {
        let repo = dir.join("repo");
        if !repo.exists() {
            worktree::init_sample_repo(&repo).unwrap();
        }
        let wt = worktree::ensure_worktree(&repo, &dir.join("work"), key, "atr", "main").unwrap();
        let db = &shared.db;
        db.upsert_task(key, &repo.display().to_string(), None)
            .unwrap();
        db.set_worktree(key, &wt.display().to_string()).unwrap();
        db.set_status(key, "waiting").unwrap();
        db.set_timestamps(key, &old(20), &old(20)).unwrap();
        wt
    }

    /// The retention pass acting on `seen`, a row read earlier.
    fn prune_seen(shared: &Shared, seen: &crate::db::Task, force: bool) -> GcReport {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        let mut report = GcReport::default();
        prune_worktree(
            &cfg,
            &shared.db,
            seen,
            false,
            force,
            &Retention::new(&cfg),
            &mut report,
        );
        report
    }

    fn snapshot_row(shared: &Shared, key: &str) -> crate::db::Task {
        shared
            .db
            .list_tasks()
            .unwrap()
            .into_iter()
            .find(|t| t.key == key)
            .unwrap()
    }

    fn worktree_of(shared: &Shared, key: &str) -> Option<String> {
        shared.db.get_task(key).unwrap().unwrap().worktree
    }

    // #554: the pass works from a `list_tasks` snapshot. A task that got a
    // follow-up and was claimed after the snapshot keeps its tree and its
    // `tasks.worktree`, with and without `--force`.
    #[test]
    fn task_claimed_after_the_snapshot_keeps_tree_and_worktree_column() {
        let (dir, shared) = harness();
        let wt = prunable(dir.path(), &shared, "demo-claimed");
        let path = wt.display().to_string();
        let seen = snapshot_row(&shared, "demo-claimed");
        assert_eq!(seen.status, "waiting");

        // A follow-up arrives and the scheduler claims the task.
        assert!(shared.db.queue_unless_running("demo-claimed").unwrap());
        assert!(shared.db.claim_task("demo-claimed").unwrap());
        // Even a row that still looks old is kept: `running` is what counts.
        shared
            .db
            .set_timestamps("demo-claimed", &old(20), &old(20))
            .unwrap();

        for force in [false, true] {
            let report = prune_seen(&shared, &seen, force);
            assert!(report.worktrees.is_empty(), "force={force}: {report:?}");
            assert!(wt.join(".git").is_file(), "force={force}: tree removed");
            assert_eq!(
                worktree_of(&shared, "demo-claimed").as_deref(),
                Some(path.as_str()),
                "force={force}"
            );
        }
        assert_eq!(
            shared.db.get_task("demo-claimed").unwrap().unwrap().status,
            "running"
        );

        // Back at rest and old again, the same tree is removed and forgotten.
        shared.db.set_status("demo-claimed", "done").unwrap();
        shared
            .db
            .set_timestamps("demo-claimed", &old(20), &old(20))
            .unwrap();
        let report = prune_seen(&shared, &seen, false);
        assert_eq!(report.worktrees, vec![path]);
        assert!(!wt.exists());
        assert_eq!(worktree_of(&shared, "demo-claimed"), None);
    }

    // #554: a follow-up that is only queued (not claimed yet), a run that is
    // still open, and a row that moved to another tree all keep the tree.
    #[test]
    fn task_changed_after_the_snapshot_keeps_its_tree() {
        let (dir, shared) = harness();
        let db = &shared.db;

        let queued = prunable(dir.path(), &shared, "demo-queued");
        let seen_queued = snapshot_row(&shared, "demo-queued");
        db.enqueue_message("demo-queued", "one more thing", "test")
            .unwrap();
        assert!(db.queue_unless_running("demo-queued").unwrap());
        db.set_timestamps("demo-queued", &old(20), &old(20))
            .unwrap();

        let open = prunable(dir.path(), &shared, "demo-open-run");
        let seen_open = snapshot_row(&shared, "demo-open-run");
        db.start_run("demo-open-run", "claude", "m").unwrap();

        let pending = prunable(dir.path(), &shared, "demo-pending");
        let seen_pending = snapshot_row(&shared, "demo-pending");
        db.enqueue_message("demo-pending", "one more thing", "test")
            .unwrap();

        let moved = prunable(dir.path(), &shared, "demo-moved");
        let seen_moved = snapshot_row(&shared, "demo-moved");
        let other = prunable(dir.path(), &shared, "demo-other");
        db.set_worktree("demo-moved", &other.display().to_string())
            .unwrap();
        db.set_timestamps("demo-moved", &old(20), &old(20)).unwrap();

        for (seen, wt) in [
            (&seen_queued, &queued),
            (&seen_open, &open),
            (&seen_pending, &pending),
            (&seen_moved, &moved),
        ] {
            let before = worktree_of(&shared, &seen.key);
            let report = prune_seen(&shared, seen, true);
            assert!(report.worktrees.is_empty(), "{}: {report:?}", seen.key);
            assert!(wt.join(".git").is_file(), "{}: tree removed", seen.key);
            assert_eq!(worktree_of(&shared, &seen.key), before, "{}", seen.key);
        }
        assert!(other.join(".git").is_file());
    }

    // #554: the tree gate also locks a file beside the state db, so another
    // atr process on the same state db waits for it.
    #[test]
    fn tree_gate_holds_a_lock_file_beside_the_state_db() {
        let dir = tempfile::tempdir().unwrap();
        let state_db = dir.path().join("s.db");
        let lock = worktree::tree_gate_lock_path(&state_db);
        assert_eq!(
            lock,
            dir.path().canonicalize().unwrap().join("s.db.tree-lock")
        );
        // What another process sees: its own open file on the same path.
        let other = || {
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock)
                .unwrap()
        };

        let gate = worktree::tree_gate_exclusive(&state_db);
        assert!(other().try_lock_shared().is_err(), "exclusive gate held");
        drop(gate);

        let gate = worktree::tree_gate_shared(&state_db);
        let f = other();
        assert!(f.try_lock_shared().is_ok(), "shared gates do not exclude");
        drop(f);
        assert!(other().try_lock().is_err(), "shared gate held");
        drop(gate);
        let f = other();
        assert!(soon(|| f.try_lock().is_ok()), "released with the gate");
    }

    /// True once `check` holds, tried for a few seconds. A child process that
    /// another test forks holds a copy of an open lock file until it execs,
    /// so a lock can outlive its gate by a moment.
    fn soon(check: impl Fn() -> bool) -> bool {
        for _ in 0..200 {
            if check() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        check()
    }

    // The lock file is the owner's only, whatever the umask allows.
    #[cfg(unix)]
    #[test]
    fn tree_gate_lock_file_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let state_db = dir.path().join("s.db");
        drop(worktree::tree_gate_exclusive(&state_db));
        let lock = worktree::tree_gate_lock_path(&state_db);
        let mode = std::fs::metadata(&lock).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
    }

    // Two spellings of one state db (through `.` and `..`, through a
    // symlinked folder, before and after the db file exists) name one lock
    // file, so processes that were given different spellings still wait for
    // each other.
    #[test]
    fn tree_gate_lock_path_is_the_same_for_every_spelling_of_the_state_db() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("state");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        let state_db = real.join("s.db");
        let want = real.canonicalize().unwrap().join("s.db.tree-lock");

        let mut spellings = vec![
            state_db.clone(),
            real.join(".").join("s.db"),
            real.join("sub").join("..").join("s.db"),
        ];
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            spellings.push(link.join("s.db"));
        }
        for exists in [false, true] {
            if exists {
                std::fs::write(&state_db, b"").unwrap();
            }
            for s in &spellings {
                assert_eq!(
                    worktree::tree_gate_lock_path(s),
                    want,
                    "exists={exists}: {}",
                    s.display()
                );
            }
        }

        // A gate taken through one spelling holds the file of the other.
        let gate = worktree::tree_gate_exclusive(spellings.last().unwrap());
        let other = std::fs::OpenOptions::new()
            .write(true)
            .open(worktree::tree_gate_lock_path(&state_db))
            .unwrap();
        assert!(other.try_lock_shared().is_err(), "exclusive gate held");
        drop(gate);
        assert!(
            soon(|| other.try_lock_shared().is_ok()),
            "released with the gate"
        );
    }

    // A tree that could not be removed is not reported as removed, and its
    // task keeps its path.
    #[test]
    fn failed_remove_is_not_reported_and_keeps_the_worktree_column() {
        let (dir, shared) = harness();
        let wt = prunable(dir.path(), &shared, "demo-stuck");
        let path = wt.display().to_string();
        let seen = snapshot_row(&shared, "demo-stuck");

        // The row names a folder that is no repository, so git refuses.
        let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
        let not_a_repo = dir.path().join("not-a-repo");
        std::fs::create_dir_all(&not_a_repo).unwrap();
        conn.execute(
            "UPDATE tasks SET repo = ?1 WHERE key = 'demo-stuck'",
            [not_a_repo.display().to_string()],
        )
        .unwrap();
        drop(conn);

        let (report, logs) = crate::util::warn_logs_of(|| prune_seen(&shared, &seen, false));
        assert!(logs.contains("gc worktree remove"), "{logs}");
        assert!(report.worktrees.is_empty(), "{report:?}");
        assert!(wt.join(".git").is_file(), "tree removed");
        assert_eq!(
            worktree_of(&shared, "demo-stuck").as_deref(),
            Some(path.as_str())
        );

        // With the repository back, the same tree is removed and reported.
        let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
        conn.execute(
            "UPDATE tasks SET repo = ?1 WHERE key = 'demo-stuck'",
            [dir.path().join("repo").display().to_string()],
        )
        .unwrap();
        drop(conn);
        let report = prune_seen(&shared, &seen, false);
        assert_eq!(report.worktrees, vec![path]);
        assert!(!wt.exists());
        assert_eq!(worktree_of(&shared, "demo-stuck"), None);
    }

    // A state db folder that cannot hold the lock file leaves the gate
    // working inside the process.
    #[test]
    fn tree_gate_works_without_a_usable_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let state_db = dir.path().join("no-such-folder").join("s.db");
        drop(worktree::tree_gate_exclusive(&state_db));
        drop(worktree::tree_gate_shared(&state_db));
        assert!(!worktree::tree_gate_lock_path(&state_db).exists());
    }

    #[test]
    fn heal_missing_worktree_skips_when_dir_exists_at_recheck() {
        let (dir, shared) = harness();
        let repo = dir.path().join("repo").display().to_string();
        let existing = dir.path().join("work/repo/reappeared");
        std::fs::create_dir_all(&existing).unwrap();
        let wt = existing.display().to_string();

        shared.db.upsert_task("reappeared", &repo, None).unwrap();
        shared.db.set_worktree("reappeared", &wt).unwrap();
        shared.db.set_status("reappeared", "waiting").unwrap();

        let cfg = crate::util::read_or_recover(&shared.config).clone();
        heal_missing_worktree(&cfg, &shared.db, "reappeared", &wt, &existing);
        assert_eq!(
            shared
                .db
                .get_task("reappeared")
                .unwrap()
                .unwrap()
                .worktree
                .as_deref(),
            Some(wt.as_str()),
            "existing directory must not be cleared on recheck"
        );
    }

    #[cfg(unix)]
    #[test]
    fn stat_error_other_than_not_found_does_not_clear_worktree() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, shared) = harness();
        let repo = dir.path().join("repo").display().to_string();
        let locked = dir.path().join("work/locked");
        let wt = locked.join("repo/task-eacces");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.display().to_string();

        shared.db.upsert_task("task-eacces", &repo, None).unwrap();
        shared.db.set_worktree("task-eacces", &wt_str).unwrap();
        shared.db.set_status("task-eacces", "waiting").unwrap();
        shared
            .db
            .set_timestamps("task-eacces", &old(20), &old(20))
            .unwrap();

        // Remove search permission on parent dir so symlink_metadata fails with EACCES.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let is_perm_err = matches!(
            std::fs::symlink_metadata(&wt),
            Err(ref e) if e.kind() != std::io::ErrorKind::NotFound
        );
        if is_perm_err {
            let (res, logs) =
                crate::util::warn_logs_of(|| run(&shared, false, false, None, None, None));
            res.unwrap();
            assert_eq!(
                shared
                    .db
                    .get_task("task-eacces")
                    .unwrap()
                    .unwrap()
                    .worktree
                    .as_deref(),
                Some(wt_str.as_str()),
                "EACCES stat error must not clear tasks.worktree"
            );
            assert!(logs.contains("WARN"), "{logs}");
            assert!(logs.contains("task-eacces"), "{logs}");
            assert!(logs.contains("leaving tasks.worktree intact"), "{logs}");
        }
        // Restore permissions so TempDir cleanup succeeds cleanly.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

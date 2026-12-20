//! Disk space for gc (#282): the `[gc] min_free_gb` threshold, and how much
//! `worktree_root` holds (`atr doctor` line `worktrees`).

use super::pool;
use crate::config::Config;
use crate::db::Db;
use crate::util::GitRun;
use crate::util::ResultLogExt;
use crate::worktree;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// While free space stays below the threshold, gc runs again this often.
pub(super) const PRESSURE_EVERY: Duration = Duration::from_secs(60 * 60);
/// `atr doctor` uses a stored measure this long before it counts again.
pub const USAGE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// Time one measure may spend walking `worktree_root`.
pub const MEASURE_BUDGET: Duration = Duration::from_secs(20);

const META_PRESSURE: &str = "gc_disk_last";
const META_USAGE: &str = "gc_usage";

/// Bytes a directory holds on disk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Size {
    pub bytes: u64,
    /// The time budget ran out: `bytes` is a lower bound.
    pub partial: bool,
}

/// Disk blocks under `dir`, symlinks not followed. Stops at `budget`.
pub fn dir_bytes(dir: &Path, budget: Duration) -> Size {
    walk_bytes(dir, Instant::now() + budget)
}

fn walk_bytes(dir: &Path, deadline: Instant) -> Size {
    use std::os::unix::fs::MetadataExt;
    let mut size = Size::default();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if Instant::now() >= deadline {
            size.partial = true;
            break;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(meta) = e.metadata() else {
                continue;
            };
            size.bytes = size.bytes.saturating_add(meta.blocks().saturating_mul(512));
            if meta.is_dir() {
                stack.push(e.path());
            }
        }
    }
    size
}

/// `812 MB`, `12.4 GB`.
pub fn human(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.0} MB")
    }
}

/// Free space on the `worktree_root` volume, in MB.
pub fn free_mb(cfg: &Config) -> Option<u64> {
    crate::compute::free_disk_mb(&cfg.worktree_root)
}

/// `Some(free MB)` when `[gc] min_free_gb` is set and `free` is below it.
pub fn below_min(cfg: &Config, free: Option<u64>) -> Option<u64> {
    let min = cfg.gc.min_free_gb.saturating_mul(1024);
    free.filter(|f| min > 0 && *f < min)
}

/// True when a low-disk gc run is due: free space is below the threshold
/// and the last such run is at least [`PRESSURE_EVERY`] old.
pub(super) fn pressure_due(cfg: &Config, db: &Db, free: Option<u64>, now: Timestamp) -> bool {
    if below_min(cfg, free).is_none() {
        return false;
    }
    let every = SignedDuration::try_from(PRESSURE_EVERY).unwrap_or(SignedDuration::from_hours(1));
    db.meta_get(META_PRESSURE)
        .ok()
        .flatten()
        .and_then(|s| crate::rfc3339::parse(&s))
        .is_none_or(|last| now.duration_since(last) >= every)
}

pub(super) fn note_pressure_run(db: &Db, now: Timestamp) {
    db.meta_set(META_PRESSURE, &crate::rfc3339::millis(now))
        .or_log("db.meta_set");
}

/// What `worktree_root` holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// RFC 3339, when it was measured.
    pub at: String,
    /// Everything under `worktree_root`.
    pub total_bytes: u64,
    pub pool_slots: u64,
    pub pool_bytes: u64,
    /// Per-task worktrees (`<worktree_root>/<repo>/<key>`).
    pub task_trees: u64,
    pub task_bytes: u64,
    /// Per-task worktrees whose task is finished, or has no task row any
    /// more: the leftovers gc has not removed.
    pub leftover_trees: u64,
    /// `refs/atr/leftover/*` in the repositories those trees belong to.
    pub leftover_refs: u64,
    /// The walk ran out of time: the byte counts are lower bounds.
    pub partial: bool,
}

impl Usage {
    pub fn age(&self, now: Timestamp) -> Option<SignedDuration> {
        crate::rfc3339::parse(&self.at).map(|at| now.duration_since(at))
    }
}

/// Walk `worktree_root` once and count. Read-only.
pub fn measure(cfg: &Config, db: &Db, budget: Duration) -> Usage {
    let deadline = Instant::now() + budget;
    let root = &cfg.worktree_root;
    let mut u = Usage {
        at: crate::rfc3339::millis(Timestamp::now()),
        ..Usage::default()
    };
    let tasks = db.list_all_tasks().unwrap_or_default();
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    let mut other = 0u64;
    for repo_dir in pool::real_dirs(root) {
        for child in pool::real_dirs(&repo_dir) {
            if child.file_name().is_some_and(|n| n == ".atr") {
                for slot in pool::real_dirs(&child.join("wt")) {
                    if worktree::broken_quarantine_ts(&slot).is_some() {
                        let size = walk_bytes(&slot, deadline);
                        other = other.saturating_add(size.bytes);
                        u.partial |= size.partial;
                        continue;
                    }
                    let size = walk_bytes(&slot, deadline);
                    u.pool_slots += 1;
                    u.pool_bytes = u.pool_bytes.saturating_add(size.bytes);
                    u.partial |= size.partial;
                    repos.extend(worktree::linked_common_dir(&slot));
                }
                let broken = child.join("broken");
                if broken.is_dir() {
                    let size = walk_bytes(&broken, deadline);
                    other = other.saturating_add(size.bytes);
                    u.partial |= size.partial;
                }
                continue;
            }
            let size = walk_bytes(&child, deadline);
            u.partial |= size.partial;
            if !child.join(".git").is_file() {
                // Answer-only scratch folders and anything else kept here.
                other = other.saturating_add(size.bytes);
                continue;
            }
            u.task_trees += 1;
            u.task_bytes = u.task_bytes.saturating_add(size.bytes);
            repos.extend(worktree::linked_common_dir(&child));
            let owner = tasks.iter().find(|t| {
                t.worktree
                    .as_deref()
                    .is_some_and(|w| crate::config::paths_eq(Path::new(w), &child))
                    || child.file_name().and_then(|n| n.to_str()) == Some(t.key.as_str())
            });
            if owner.is_none_or(|t| Db::removable_status(&t.status)) {
                u.leftover_trees += 1;
            }
        }
    }
    u.total_bytes = u
        .pool_bytes
        .saturating_add(u.task_bytes)
        .saturating_add(other);
    for repo in repos {
        u.leftover_refs += leftover_refs(&repo);
    }
    u
}

/// How many `refs/atr/leftover/*` the repository has.
pub fn leftover_refs(common: &Path) -> u64 {
    crate::util::git_capture()
        .args(["for-each-ref", "--format=%(refname)", "refs/atr/leftover"])
        .current_dir(common)
        .git_output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count() as u64
        })
        .unwrap_or(0)
}

pub fn store(db: &Db, usage: &Usage) {
    if let Ok(text) = serde_json::to_string(usage) {
        db.meta_set(META_USAGE, &text).or_log("db.meta_set");
    }
}

/// Drop the stored measure (gc just changed what the disk holds).
pub fn forget(db: &Db) {
    db.meta_set(META_USAGE, "").or_log("db.meta_set");
}

pub fn load(db: &Db) -> Option<Usage> {
    let text = db.meta_get(META_USAGE).ok().flatten()?;
    serde_json::from_str(&text).ok()
}

/// The stored measure when it is younger than [`USAGE_MAX_AGE`], else a new
/// one (stored for the next caller).
pub fn usage(cfg: &Config, db: &Db) -> Usage {
    let now = Timestamp::now();
    let max = SignedDuration::try_from(USAGE_MAX_AGE).unwrap_or(SignedDuration::from_hours(24));
    if let Some(u) = load(db) {
        if u.age(now)
            .is_some_and(|age| age < max && !age.is_negative())
        {
            return u;
        }
    }
    let u = measure(cfg, db, MEASURE_BUDGET);
    store(db, &u);
    u
}

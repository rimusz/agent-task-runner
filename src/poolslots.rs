//! Worktree pool slots an operator can see and release (#212).
//!
//! A finished task whose pool tree still has undelivered work keeps its slot
//! (#183). This module names who holds what and why ([`pool_block`], used by
//! the scheduler, `atr status` and `atr tasks`), lists the owned slots
//! (`atr slots`), and releases one safely (`atr slots release`).

use crate::app::Shared;
use crate::config::{Config, Provider};
use crate::db::{Db, SlotHolder, Task};
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

/// Every pool slot `provider` has for a task's repo is owned by another task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotBlock {
    pub provider: String,
    pub holders: Vec<SlotHolder>,
    /// One [`holder_why`] per holder, in the same order.
    pub whys: Vec<String>,
}

impl SlotBlock {
    /// A finished task with undelivered work holds a slot: it does not free
    /// itself, so waiting may never end and another provider is the way on.
    pub fn held(&self) -> bool {
        self.holders.iter().any(|h| h.parked)
    }

    /// `waiting for a worktree slot: held by <task> (<reason>), …`
    pub fn reason(&self) -> String {
        let list: Vec<String> = self
            .holders
            .iter()
            .zip(&self.whys)
            .map(|(h, why)| format!("{} ({why})", h.task))
            .collect();
        format!("waiting for a worktree slot: held by {}", list.join(", "))
    }
}

/// `needs_attention, 27 uncommitted files` for a parked holder; the status
/// alone (`running`, `queued`) for a live one.
pub fn holder_why(h: &SlotHolder) -> String {
    let status = crate::status::display_status(&h.status);
    if !h.parked {
        return status.to_string();
    }
    match crate::worktree::undelivered(Path::new(&h.path), &h.task) {
        Some(u) => format!("{status}, {}", u.describe()),
        None => status.to_string(),
    }
}

/// The repo whose pool a task would use, when it uses one at all.
fn pool_repo(cfg: &Config, task: &Task) -> Option<PathBuf> {
    // Shadow source repos are resolved (and may be cloned) at spawn; compare
    // arms get their own worktree, and a promoted parent keeps the winner's.
    if !cfg.cache.worktree_pool || task.shadow || task.role == crate::compare::ARM_ROLE {
        return None;
    }
    let kind = crate::task::WorkspaceKind::parse(&task.workspace_kind)
        .unwrap_or_else(|_| crate::task::infer_workspace_kind(task.repo.as_deref().unwrap_or("")));
    if kind != crate::task::WorkspaceKind::Git {
        return None;
    }
    let own_tree = task.worktree.as_deref().is_some_and(|w| {
        !task.compare_decision.is_empty()
            && Path::new(w).exists()
            && !crate::worktree::is_none_workspace(Path::new(w))
    });
    if own_tree {
        return None;
    }
    let repo = task
        .repo
        .as_deref()
        .map(PathBuf::from)
        .or_else(|| cfg.repo_for_task(task).map(|e| e.path.clone()))
        .unwrap_or_else(|| cfg.repo_path.clone());
    (!repo.as_os_str().is_empty()).then_some(repo)
}

/// Why `task` cannot get a pool worktree on `provider` right now, if so.
/// `None` when a slot is free, or when the task does not use the pool.
/// Read-only: nothing is claimed.
pub fn pool_block(
    cfg: &Config,
    db: &Db,
    task: &Task,
    provider: &Provider,
    inflight: &[String],
) -> Result<Option<SlotBlock>> {
    let Some(repo) = pool_repo(cfg, task) else {
        return Ok(None);
    };
    let width = cfg.provider_pool_width(provider.max_parallel).max(1);
    let paths: Vec<PathBuf> = (0..width)
        .map(|slot| {
            crate::worktree::pool_slot_path(&cfg.worktree_root, &repo, &provider.name, slot)
        })
        .collect();
    let candidates: Vec<(u32, &Path)> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| (i as u32, p.as_path()))
        .collect();
    let Some(holders) = db.pool_slot_holders(&task.key, &candidates, inflight)? else {
        return Ok(None);
    };
    let whys = holders.iter().map(holder_why).collect();
    Ok(Some(SlotBlock {
        provider: provider.name.clone(),
        holders,
        whys,
    }))
}

/// One owned pool slot, as `atr slots` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotView {
    /// `<provider>-<n>`, the slot directory name.
    pub name: String,
    /// The repo directory the slot belongs to.
    pub repo: String,
    pub holder: SlotHolder,
    pub why: String,
}

fn view(holder: SlotHolder) -> SlotView {
    let path = Path::new(&holder.path);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // `<root>/<repo>/.atr/wt/<provider>-<n>`
    let repo = path
        .ancestors()
        .nth(3)
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let why = holder_why(&holder);
    SlotView {
        name,
        repo,
        holder,
        why,
    }
}

/// Every pool slot owned right now: in use by a live task, or held by a
/// finished one with undelivered work.
pub fn list(db: &Db) -> Result<Vec<SlotView>> {
    Ok(db.held_pool_slots()?.into_iter().map(view).collect())
}

pub fn list_json(views: &[SlotView]) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = views
        .iter()
        .map(|v| {
            serde_json::json!({
                "slot": v.name,
                "repo": v.repo,
                "path": v.holder.path,
                "task": v.holder.task,
                "status": v.holder.status,
                "held": v.holder.parked,
                "reason": v.why,
                "since": v.holder.acquired,
            })
        })
        .collect();
    serde_json::json!({ "slots": rows })
}

pub fn list_text(views: &[SlotView], tz: &crate::tz::DisplayTz) -> String {
    if views.is_empty() {
        return "no worktree slots in use\n".to_string();
    }
    let mut out = String::new();
    for v in views {
        let state = if v.holder.parked {
            "held by"
        } else {
            "in use by"
        };
        let since = if v.holder.acquired.is_empty() {
            String::new()
        } else {
            format!(" since {}", tz.format_str(&v.holder.acquired))
        };
        out.push_str(&format!(
            "{}\t{}\t{state} {} ({}){since}\t{}\n",
            v.name, v.repo, v.holder.task, v.why, v.holder.path
        ));
    }
    if views.iter().any(|v| v.holder.parked) {
        out.push_str(
            "\nA held slot stays with its finished task until the work is delivered.\n\
             Free one without losing it: atr slots release <task>\n\
             (the work is saved under refs/atr/leftover/<slot>-<unix-ts> first)\n",
        );
    }
    out
}

/// What `atr slots release` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Released {
    pub slot: String,
    pub path: String,
    pub task: String,
    /// `refs/atr/leftover/...` holding the saved work, when there was any.
    pub saved: Option<String>,
}

impl Released {
    pub fn text(&self) -> String {
        let mut out = format!("released {} (was held by {})\n", self.slot, self.task);
        match &self.saved {
            Some(r) => out.push_str(&format!(
                "saved its work as {r}\n  inspect: git -C {path} show --stat {r}\n  restore: git -C {path} branch rescue/{task} {r}\n",
                path = self.path,
                task = self.task,
            )),
            None => out.push_str("nothing to save: the tree had no undelivered work\n"),
        }
        out
    }
}

/// Release the pool slot a finished task holds (`target` is the task key, the
/// slot path, or a `<provider>-<n>` name when only one repo has it).
///
/// Safe by construction: only a `waiting` / `needs_attention` holder with no
/// live run is released, and its work is saved under `refs/atr/leftover/...`
/// before the tree is cleaned. The task keeps its status and history; it just
/// no longer points at the tree.
pub fn release(shared: &Shared, target: &str) -> Result<Released> {
    let views = list(&shared.db)?;
    let matches: Vec<&SlotView> = views
        .iter()
        .filter(|v| v.holder.task == target || v.holder.path == target || v.name == target)
        .collect();
    let v = match matches.as_slice() {
        [one] => *one,
        [] => {
            if shared.db.get_task(target)?.is_some() {
                bail!("task {target} holds no worktree slot (see `atr slots`)");
            }
            bail!("no held worktree slot matches {target} (see `atr slots`)");
        }
        many => bail!(
            "{target} matches {} slots; name the task instead: {}",
            many.len(),
            many.iter()
                .map(|v| v.holder.task.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    let task = v.holder.task.as_str();
    if !v.holder.parked {
        bail!(
            "slot {} is in use by {task} ({}); it frees itself when that task finishes (`atr cancel {task}` stops it)",
            v.name,
            v.why
        );
    }
    let path = Path::new(&v.holder.path);
    // Save first (changes nothing in the tree), then make sure the holder is
    // still parked before the tree is cleaned: a follow-up may have queued it.
    let saved = crate::worktree::save_slot_work(path, task)?;
    let moved_on = |saved: &Option<String>| {
        let kept = saved
            .as_deref()
            .map(|r| format!(" A copy of its work was saved as {r}."))
            .unwrap_or_default();
        anyhow::anyhow!(
            "task {task} started again while its slot was being released; it keeps the slot.{kept}"
        )
    };
    let still_parked = shared
        .db
        .get_task(task)?
        .is_some_and(|t| matches!(t.status.as_str(), "waiting" | "needs_attention"));
    if !still_parked {
        return Err(moved_on(&saved));
    }
    crate::worktree::clean_slot_tree(path)?;
    if !shared.db.release_parked_slot(task)? {
        return Err(moved_on(&saved));
    }
    tracing::info!(
        task = %task,
        slot = %v.holder.path,
        saved = saved.as_deref().unwrap_or("-"),
        "released held worktree slot"
    );
    shared.kick.notify_waiters();
    Ok(Released {
        slot: v.name.clone(),
        path: v.holder.path.clone(),
        task: task.to_string(),
        saved,
    })
}

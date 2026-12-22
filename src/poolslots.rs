//! Worktree pool slots an operator can see and release (#212).
//!
//! A finished task whose pool tree still has undelivered work keeps its slot
//! (#183). This module names who holds what and why ([`pool_block`], used by
//! the scheduler, `atr status` and `atr tasks`), lists the owned slots
//! (`atr slots`), and releases one safely (`atr slots release`). A slot held
//! longer than `[worktree] held_slot_release_after` is released the same way
//! by itself (#364, [`auto_release`], from the once-a-minute gc tick).

use crate::app::Shared;
use crate::config::{Config, Provider};
use crate::db::{Db, SlotHolder, Task};
use anyhow::{bail, Result};
use jiff::{SignedDuration, Timestamp};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// `(<provider>-<n>, <repo dir name>)` of a pool slot path
/// `<root>/<repo>/.atr/wt/<provider>-<n>`.
fn slot_name_repo(path: &str) -> (String, String) {
    let path = Path::new(path);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let repo = path
        .ancestors()
        .nth(3)
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (name, repo)
}

fn view(holder: SlotHolder) -> SlotView {
    let (name, repo) = slot_name_repo(&holder.path);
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
        out.push_str(
            "the files stay in the tree until the next task takes the slot (it saves leftovers before its reset)\n",
        );
        out
    }
}

/// Release the pool slot a finished task holds (`target` is the task key, the
/// slot path, or a `<provider>-<n>` name when only one repo has it).
///
/// Safe by construction: only a `waiting` / `needs_attention` holder with no
/// live run is released, its work is saved under `refs/atr/leftover/...`,
/// and its files are left in the tree (the next task on the slot saves and
/// resets it as usual). The task keeps its status, history and stored tree
/// (the directory its next turn prefers); it just no longer holds the slot.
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
    release_holder(shared, &v.holder, &v.name)
}

/// Save the work of a parked `holder` and free its slot, files untouched:
/// the one release path of `atr slots release` and the automatic release.
fn release_holder(shared: &Shared, holder: &SlotHolder, name: &str) -> Result<Released> {
    let task = holder.task.as_str();
    let path = Path::new(&holder.path);
    // Not at the same time as the scheduler preparing a pool tree (git in
    // the same tree).
    let state_db = crate::util::read_or_recover(&shared.config)
        .state_db
        .clone();
    let _gate = crate::worktree::tree_gate_exclusive(&state_db);
    // Save a copy of the work, then give up the slot in the state db. The
    // tree itself is never touched here (#364): a follow-up that claims the
    // task at any moment finds its files as they were, and the next task
    // that takes the slot saves leftovers and resets it the normal way.
    let saved = crate::worktree::save_slot_work(path, task)?;
    let in_flight = crate::util::lock_or_recover(&shared.run.inflight).contains_key(task);
    if in_flight || !shared.db.release_parked_slot(task, path)? {
        let kept = saved
            .as_deref()
            .map(|r| format!(" A copy of its work was saved as {r}."))
            .unwrap_or_default();
        bail!(
            "task {task} started again while its slot was being released; it keeps the slot.{kept}"
        );
    }
    tracing::info!(
        task = %task,
        slot = %holder.path,
        saved = saved.as_deref().unwrap_or("-"),
        "released held worktree slot"
    );
    shared.caches.held_slots.clear();
    shared.run.kick.notify_waiters();
    Ok(Released {
        slot: name.to_string(),
        path: holder.path.clone(),
        task: task.to_string(),
        saved,
    })
}

/// When a held slot is released by itself (#364).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoRelease {
    /// The holder is not a finished task (running, queued, a live session
    /// turn), or it is a TUI or chat assistant session and `[worktree]
    /// held_slot_idle_release` is off: never.
    Never,
    /// `[worktree] held_slot_release_after` is off.
    Off,
    /// At this time.
    At(Timestamp),
    /// Now.
    Due,
}

/// A TUI or chat assistant session key (Telegram `tg…` or Slack `sl_…`):
/// its slot follows `[worktree] held_slot_idle_release`, not
/// `held_slot_release_after`.
pub fn is_session_key(key: &str) -> bool {
    crate::tui::is_tui_key(key) || crate::telegram::is_assistant_key(key)
}

/// The age rule of the automatic release, pure. `parked` is
/// [`SlotHolder::parked`] (finished with undelivered work, no live run);
/// `rested_since` is when the task came to rest (`Task::finished_time`, for
/// a session the end of its last turn). `after` is `[worktree]
/// held_slot_release_after` and applies to tasks; `idle_after` is
/// `[worktree] held_slot_idle_release` and applies to TUI and assistant
/// sessions only (off by default: `Never`).
pub fn auto_release_decision(
    parked: bool,
    status: &str,
    key: &str,
    rested_since: Option<Timestamp>,
    after: Option<Duration>,
    idle_after: Option<Duration>,
    now: Timestamp,
) -> AutoRelease {
    if !parked || !matches!(status, "waiting" | "needs_attention") {
        return AutoRelease::Never;
    }
    let after = if is_session_key(key) {
        let Some(idle) = idle_after else {
            return AutoRelease::Never;
        };
        idle
    } else {
        let Some(after) = after else {
            return AutoRelease::Off;
        };
        after
    };
    // A rest time atr cannot read starts the clock now: never release early.
    let since = rested_since.unwrap_or(now);
    let at = SignedDuration::try_from(after)
        .ok()
        .and_then(|d| since.checked_add(d).ok())
        .unwrap_or(Timestamp::MAX);
    if at <= now {
        AutoRelease::Due
    } else {
        AutoRelease::At(at)
    }
}

/// One slot a finished task holds, with its age and its automatic release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSlot {
    /// `<provider>-<n>`.
    pub name: String,
    pub repo: String,
    pub holder: SlotHolder,
    /// When the holder came to rest.
    pub since: Option<Timestamp>,
    pub release: AutoRelease,
}

impl HeldSlot {
    /// How long the slot has been held at `now`.
    pub fn held_for(&self, now: Timestamp) -> Option<Duration> {
        let since = self.since?;
        Duration::try_from(now - since).ok()
    }
}

/// The slots finished tasks hold (`parked` holders only), oldest first.
pub fn held(cfg: &Config, db: &Db, now: Timestamp) -> Result<Vec<HeldSlot>> {
    held_from(cfg, db, db.held_pool_slots()?, now)
}

/// [`held`] over a holder list read earlier ([`HeldCache`]). A holder whose
/// task no longer rests (it started again, or is gone) is left out, so a
/// cached list never shows a slot that a new turn has taken back.
fn held_from(
    cfg: &Config,
    db: &Db,
    holders: Vec<SlotHolder>,
    now: Timestamp,
) -> Result<Vec<HeldSlot>> {
    let after = cfg.worktree.held_slot_release_after;
    let idle_after = cfg.worktree.held_slot_idle_release;
    let mut out = Vec::new();
    for mut holder in holders.into_iter().filter(|h| h.parked) {
        let task = db.get_task(&holder.task)?;
        match task.as_ref() {
            Some(t) if matches!(t.status.as_str(), "waiting" | "needs_attention") => {
                holder.status = t.status.clone();
            }
            _ => continue,
        }
        let since = task
            .as_ref()
            .and_then(|t| t.finished_time())
            .and_then(crate::rfc3339::parse);
        let status = task.as_ref().map(|t| t.status.as_str()).unwrap_or("");
        let release =
            auto_release_decision(true, status, &holder.task, since, after, idle_after, now);
        let (name, repo) = slot_name_repo(&holder.path);
        out.push(HeldSlot {
            name,
            repo,
            holder,
            since,
            release,
        });
    }
    out.sort_by_key(|h| h.since.unwrap_or(now));
    Ok(out)
}

/// `3d 4h`, `5h 12m`, `7m`: a held age or a wait, to the minute.
pub fn human_age(d: Duration) -> String {
    let mins = d.as_secs() / 60;
    let (days, hours, mins) = (mins / 1440, (mins / 60) % 24, mins % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// `held 26h 3m; auto-release in 2h` (or `due now`, `off`): the age and the
/// release of one held slot for `atr status`.
pub fn held_note(h: &HeldSlot, now: Timestamp) -> String {
    let age = h
        .held_for(now)
        .map(|d| format!("held {}", human_age(d)))
        .unwrap_or_else(|| "held".to_string());
    let release = match h.release {
        AutoRelease::Never if is_session_key(&h.holder.task) => {
            "no auto-release (session; [worktree] held_slot_idle_release is off)".to_string()
        }
        AutoRelease::Never => "no auto-release (live)".to_string(),
        AutoRelease::Off => "auto-release off ([worktree] held_slot_release_after)".to_string(),
        AutoRelease::Due => "auto-release due now".to_string(),
        AutoRelease::At(at) => match Duration::try_from(at - now) {
            Ok(d) => format!("auto-release in {}", human_age(d)),
            Err(_) => "auto-release due now".to_string(),
        },
    };
    format!("{age}; {release}")
}

/// `/status` `held_slots` (#364): each slot a finished task holds, how long,
/// and when it is released by itself. The holder list comes from
/// [`Shared::held_slots`] instead of a `git` call per parked tree on every
/// read. It is read again here when the db side changed (a task came to
/// rest or started, or a slot was released: [`Db::pool_hold_fingerprint`])
/// or the list is older than [`HELD_MAX_STALE`];
/// [`refresh_held_in_background`] keeps it fresh between reads.
pub fn held_json_cached(shared: &Shared, cfg: &Config, now: Timestamp) -> serde_json::Value {
    let print = shared.db.pool_hold_fingerprint().ok();
    let cached = print.and_then(|p| shared.caches.held_slots.get(HELD_MAX_STALE, p));
    let holders = match cached {
        Some(h) => h,
        None => read_holders(shared, print).unwrap_or_default(),
    };
    held_rows(
        cfg,
        &held_from(cfg, &shared.db, holders, now).unwrap_or_default(),
        now,
    )
}

/// A cached holder list younger than this is used as is.
pub const HELD_FRESH: Duration = Duration::from_secs(15);
/// A cached holder list older than this is read again on the request path.
pub const HELD_MAX_STALE: Duration = Duration::from_secs(120);

/// The worktree pool holders of [`Db::held_pool_slots`] for `/status`, read
/// off the request path. That read runs `git` in every parked pool tree,
/// which took seconds on a busy host and made a hub give up on this
/// worker's `/status` (#448).
#[derive(Default)]
pub struct HeldCache {
    /// When it was read, the db fingerprint it was read at, the list.
    slot: std::sync::Mutex<Option<(std::time::Instant, u64, Vec<SlotHolder>)>>,
    busy: std::sync::atomic::AtomicBool,
}

impl HeldCache {
    /// The cached list when it is younger than `max_age` and was read at
    /// the db fingerprint `print`.
    pub fn get(&self, max_age: Duration, print: u64) -> Option<Vec<SlotHolder>> {
        crate::util::lock_or_recover(&self.slot)
            .as_ref()
            .filter(|(at, p, _)| at.elapsed() < max_age && *p == print)
            .map(|(_, _, h)| h.clone())
    }

    /// True when a list (at any fingerprint) is younger than `max_age`.
    pub fn is_fresh(&self, max_age: Duration) -> bool {
        crate::util::lock_or_recover(&self.slot)
            .as_ref()
            .is_some_and(|(at, _, _)| at.elapsed() < max_age)
    }

    pub fn put(&self, print: u64, holders: Vec<SlotHolder>) {
        *crate::util::lock_or_recover(&self.slot) =
            Some((std::time::Instant::now(), print, holders));
    }

    /// Forget the list (a slot was released), so the next read is fresh.
    pub fn clear(&self) {
        *crate::util::lock_or_recover(&self.slot) = None;
    }
}

/// Read the pool holders again in the background when the cached list is
/// older than [`HELD_FRESH`], and return at once. `/status` and the
/// dashboards call this, so the `git` calls stay off the request path. At
/// most one read runs at a time; nothing without the worktree pool.
pub fn refresh_held_in_background(shared: std::sync::Arc<Shared>) {
    use std::sync::atomic::Ordering;
    let pool = crate::util::read_or_recover(&shared.config)
        .cache
        .worktree_pool;
    if !pool || shared.caches.held_slots.is_fresh(HELD_FRESH) {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if shared.caches.held_slots.busy.swap(true, Ordering::SeqCst) {
        return;
    }
    rt.spawn_blocking(move || {
        // Cleared even if the read panics, so later refreshes still start.
        struct Done<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _done = Done(&shared.caches.held_slots.busy);
        let print = shared.db.pool_hold_fingerprint().ok();
        let _ = read_holders(&shared, print);
    });
}

/// Read the holders (`git` per parked tree) and keep them under `print`,
/// the db fingerprint taken before the read.
fn read_holders(shared: &Shared, print: Option<u64>) -> Result<Vec<SlotHolder>> {
    let h = shared.db.held_pool_slots()?;
    if let Some(p) = print {
        shared.caches.held_slots.put(p, h.clone());
    }
    Ok(h)
}

fn held_rows(cfg: &Config, held: &[HeldSlot], now: Timestamp) -> serde_json::Value {
    let rows: Vec<serde_json::Value> = held
        .iter()
        .map(|h| {
            let (auto, at) = match h.release {
                AutoRelease::Never => ("never", None),
                AutoRelease::Off => ("off", None),
                AutoRelease::Due => ("due", None),
                AutoRelease::At(t) => ("at", Some(t)),
            };
            serde_json::json!({
                "slot": h.name,
                "repo": h.repo,
                "path": h.holder.path,
                "task": h.holder.task,
                "status": h.holder.status,
                "held_since": h.since.map(|t| cfg.display_timezone.format(t)),
                "held_for_s": h.held_for(now).map(|d| d.as_secs()),
                "auto_release": auto,
                "auto_release_at": at.map(|t| cfg.display_timezone.format(t)),
                "note": held_note(h, now),
            })
        })
        .collect();
    serde_json::Value::Array(rows)
}

/// `held slot claude-0 (app): gh-1 needs_attention; held 26h 3m;
/// auto-release in 2h` per row of [`held_json_cached`], for `atr status`.
pub fn held_status_lines(v: &serde_json::Value) -> Vec<String> {
    let text = |r: &serde_json::Value, k: &str| r[k].as_str().unwrap_or("-").to_string();
    v.as_array()
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    format!(
                        "held slot {} ({}): {} {}; {}",
                        text(r, "slot"),
                        text(r, "repo"),
                        text(r, "task"),
                        crate::status::display_status(&text(r, "status")),
                        text(r, "note"),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One automatic release (#364).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoReleased {
    pub released: Released,
    /// `needs_attention for 26h 3m (held_slot_release_after 24h)`.
    pub reason: String,
}

/// Release every slot whose holder has rested longer than `[worktree]
/// held_slot_release_after`, through the same path as `atr slots release`
/// (work saved under `refs/atr/leftover/...` first, the task keeps its
/// status). Nothing when the setting is off. A slot whose release fails
/// stays held and is tried again on the next tick.
pub fn auto_release(shared: &Shared, now: Timestamp) -> Vec<AutoReleased> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if cfg.worktree.held_slot_release_after.is_none()
        && cfg.worktree.held_slot_idle_release.is_none()
    {
        return Vec::new();
    }
    let held = match held(&cfg, &shared.db, now) {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("held slot auto-release: {e:#}");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for h in held.into_iter().filter(|h| h.release == AutoRelease::Due) {
        let age = h.held_for(now).map(human_age).unwrap_or_else(|| "?".into());
        let (key, limit) = if is_session_key(&h.holder.task) {
            (
                "held_slot_idle_release",
                cfg.worktree.held_slot_idle_release,
            )
        } else {
            (
                "held_slot_release_after",
                cfg.worktree.held_slot_release_after,
            )
        };
        let reason = format!(
            "{} for {age} ({key} {})",
            crate::status::display_status(&h.holder.status),
            limit
                .map(crate::duration::format_duration)
                .unwrap_or_else(|| "off".into())
        );
        match release_holder(shared, &h.holder, &h.name) {
            Ok(released) => {
                tracing::info!(
                    task = %released.task,
                    slot = %released.slot,
                    path = %released.path,
                    reason = %reason,
                    leftover = released.saved.as_deref().unwrap_or("-"),
                    "auto-released held worktree slot"
                );
                notify_released(&cfg, &shared.db, &released, &reason);
                out.push(AutoReleased { released, reason });
            }
            Err(e) => tracing::warn!(
                task = %h.holder.task,
                slot = %h.name,
                "held slot auto-release skipped: {e:#}"
            ),
        }
    }
    out
}

/// The one notification of an automatic release: `released idle slot
/// claude-0 (held by tg42, needs_attention for 1d 1h (...)); work saved at
/// refs/atr/leftover/claude-0-1700000000`. Sent once, because the slot is
/// no longer held afterwards. A shadow task sends nothing, and the Tincan
/// line names the task.
fn notify_released(cfg: &Config, db: &Db, released: &Released, reason: &str) {
    let task = db.get_task(&released.task).ok().flatten();
    let saved = released
        .saved
        .as_deref()
        .map(|r| format!("work saved at {r}"))
        .unwrap_or_else(|| "no uncommitted or unpushed work to save".to_string());
    let body = crate::public_text::scrub(&format!(
        "released idle slot {} (held by {}, {reason}); {saved}",
        released.slot, released.task
    ));
    let shadow = task.as_ref().is_some_and(|t| t.shadow);
    crate::notify::emit(
        cfg,
        crate::notify::Event::Held,
        &body,
        shadow,
        task.as_ref(),
    );
}

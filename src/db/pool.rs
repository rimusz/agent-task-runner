use super::*;

impl Db {
    /// Claim one pool slot for `task_key`, or `None` when every candidate is
    /// already owned by a live task.
    ///
    /// The choice and the insert happen in one write-locked transaction so
    /// two serves (or two tasks spawned in one tick) cannot both take slot 0.
    /// A row is kept while its task is running, listed in `inflight`, has a
    /// live open run, is queued to continue on this same path, or is
    /// `waiting` / `needs_attention` with undelivered git work still in that
    /// tree (#183). Other idle finished tasks are dropped here. When
    /// `candidates` is empty the pool has no room.
    pub fn allocate_pool_slot(
        &self,
        task_key: &str,
        candidates: &[(u32, &Path)],
        preferred: Option<&Path>,
        inflight: &[String],
    ) -> Result<Option<u32>> {
        if candidates.is_empty() {
            return Ok(None);
        }
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        reconcile_pool_slots(&tx, candidates, inflight, task_key)?;
        let rows = load_pool_slots(&tx)?;
        if let Some(slot) = owned_candidate(&rows, task_key, candidates) {
            tx.commit()?;
            return Ok(Some(slot));
        }
        let taken = |path: &Path| {
            rows.iter().any(|r| {
                r.task_key != task_key && crate::config::paths_eq(Path::new(&r.path), path)
            })
        };
        if let Some(pref) = preferred {
            if let Some((slot, path)) = candidates
                .iter()
                .find(|(_, path)| crate::config::paths_eq(path, pref))
            {
                if !taken(path) {
                    claim_pool_slot(&tx, task_key, *slot, path)?;
                    tx.commit()?;
                    return Ok(Some(*slot));
                }
            }
        }
        for (slot, path) in candidates {
            if !taken(path) {
                claim_pool_slot(&tx, task_key, *slot, path)?;
                tx.commit()?;
                return Ok(Some(*slot));
            }
        }
        tx.commit()?;
        Ok(None)
    }

    /// Reserve `path` for a task that will resume on it (serve restart).
    /// Does not steal a slot another live task already holds.
    pub fn hold_pool_slot(
        &self,
        task_key: &str,
        slot: u32,
        path: &Path,
        inflight: &[String],
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = load_pool_slots(&tx)?;
        for r in &rows {
            if r.task_key == task_key && crate::config::paths_eq(Path::new(&r.path), path) {
                tx.commit()?;
                return Ok(true);
            }
        }
        for r in &rows {
            if r.task_key != task_key
                && crate::config::paths_eq(Path::new(&r.path), path)
                && pool_slot_held(&tx, &r.task_key, path, inflight)?
            {
                tx.commit()?;
                return Ok(false);
            }
        }
        let mut live = live_worktrees(&tx, inflight)?;
        live.extend(undelivered_holders(&tx, &[path])?);
        if live
            .iter()
            .any(|(key, wt)| key != task_key && crate::config::paths_eq(Path::new(wt), path))
        {
            tx.commit()?;
            return Ok(false);
        }
        claim_pool_slot(&tx, task_key, slot, path)?;
        tx.commit()?;
        Ok(true)
    }

    /// Another live task that owns `path`, or whose worktree is `path`.
    pub fn worktree_blocked_by(
        &self,
        path: &Path,
        task_key: &str,
        inflight: &[String],
    ) -> Result<Option<String>> {
        let conn = self.lock();
        let rows = load_pool_slots(&conn)?;
        for r in &rows {
            if r.task_key != task_key
                && crate::config::paths_eq(Path::new(&r.path), path)
                && pool_slot_held(&conn, &r.task_key, path, inflight)?
            {
                return Ok(Some(r.task_key.clone()));
            }
        }
        let mut live = live_worktrees(&conn, inflight)?;
        live.extend(undelivered_holders(&conn, &[path])?);
        for (key, wt) in live {
            if key != task_key && crate::config::paths_eq(Path::new(&wt), path) {
                return Ok(Some(key));
            }
        }
        Ok(None)
    }

    /// Another task whose worktree is `path`, whatever its status: a named
    /// branch checked out there is that task's (#302).
    pub fn task_on_worktree(&self, path: &Path, task_key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT key, worktree FROM tasks
               WHERE key != ?1 AND worktree IS NOT NULL AND worktree != ''"#,
        )?;
        let rows = stmt
            .query_map(params![task_key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .find(|(_, wt)| crate::config::paths_eq(Path::new(wt), path))
            .map(|(key, _)| key))
    }

    /// True while `task_key` must keep `path` because its tree there still
    /// has undelivered work (self-heal and gc ask before dropping a slot).
    pub fn pool_slot_holds_work(&self, task_key: &str, path: &Path) -> Result<bool> {
        let conn = self.lock();
        let row = conn
            .query_row(
                &format!(
                    "SELECT t.status, {HELD_WORKTREE}, t.check_only,
                        (SELECT r.outcome FROM runs r WHERE r.task_key = t.key ORDER BY r.id DESC LIMIT 1)
                 FROM tasks t WHERE t.key = ?1"
                ),
                params![task_key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0,
                        r.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .optional()?;
        drop(conn);
        Ok(row.is_some_and(|(status, wt, check_only, last_outcome)| {
            holds_undelivered(
                &status,
                wt.as_deref(),
                check_only,
                last_outcome.as_deref(),
                task_key,
                path,
            )
        }))
    }

    /// Who holds each of `candidates`, when none of them is free for
    /// `task_key` (#212). `None` means a slot is free and allocation would
    /// succeed. Read-only: the same rules as [`Db::allocate_pool_slot`] and
    /// [`Db::worktree_blocked_by`], with no row written.
    pub fn pool_slot_holders(
        &self,
        task_key: &str,
        candidates: &[(u32, &Path)],
        inflight: &[String],
    ) -> Result<Option<Vec<SlotHolder>>> {
        if candidates.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let conn = self.lock();
        let rows = load_pool_slots(&conn)?;
        let mut out: Vec<Option<SlotHolder>> = Vec::with_capacity(candidates.len());
        for (slot, path) in candidates {
            let mut found = None;
            for r in &rows {
                if r.task_key == task_key || !crate::config::paths_eq(Path::new(&r.path), path) {
                    continue;
                }
                let (hold, status) = pool_slot_hold(&conn, &r.task_key, path, inflight)?;
                if hold != Hold::No {
                    found = Some(SlotHolder {
                        slot: *slot,
                        path: path.to_string_lossy().into_owned(),
                        task: r.task_key.clone(),
                        status,
                        parked: hold == Hold::Parked,
                        acquired: r.acquired.clone(),
                    });
                    break;
                }
            }
            out.push(found);
        }
        // Paths with no holding row: a live or parked task may still be on
        // them (upgrade, or a crash before the row was written).
        let open: Vec<&Path> = candidates
            .iter()
            .zip(&out)
            .filter(|(_, h)| h.is_none())
            .map(|((_, p), _)| *p)
            .collect();
        if !open.is_empty() {
            let live = live_worktrees(&conn, inflight)?;
            let parked = undelivered_holders(&conn, &open)?;
            for ((slot, path), holder) in candidates.iter().zip(out.iter_mut()) {
                if holder.is_some() {
                    continue;
                }
                let on_path = |list: &[(String, String)]| {
                    list.iter()
                        .find(|(key, wt)| {
                            key != task_key && crate::config::paths_eq(Path::new(wt), path)
                        })
                        .map(|(key, _)| key.clone())
                };
                let (task, is_parked) = match on_path(&live) {
                    Some(k) => (k, false),
                    None => match on_path(&parked) {
                        Some(k) => (k, true),
                        None => return Ok(None),
                    },
                };
                *holder = Some(SlotHolder {
                    slot: *slot,
                    path: path.to_string_lossy().into_owned(),
                    status: task_status(&conn, &task)?,
                    task,
                    parked: is_parked,
                    acquired: String::new(),
                });
            }
        }
        Ok(Some(out.into_iter().flatten().collect()))
    }

    /// Every pool slot that is owned right now: live tasks, and parked tasks
    /// whose tree still has undelivered work (`atr slots`).
    pub fn held_pool_slots(&self) -> Result<Vec<SlotHolder>> {
        let conn = self.lock();
        let mut out: Vec<SlotHolder> = Vec::new();
        for r in load_pool_slots(&conn)? {
            let path = Path::new(&r.path);
            let (hold, status) = pool_slot_hold(&conn, &r.task_key, path, &[])?;
            if hold == Hold::No {
                continue;
            }
            out.push(SlotHolder {
                slot: r.slot,
                path: r.path.clone(),
                task: r.task_key.clone(),
                status,
                parked: hold == Hold::Parked,
                acquired: r.acquired.clone(),
            });
        }
        // Parked tasks on a pool path that has no row yet.
        let mut stmt = conn.prepare(&format!(
            "SELECT t.key, t.status, t.worktree, t.check_only,
                    (SELECT r.outcome FROM runs r WHERE r.task_key = t.key ORDER BY r.id DESC LIMIT 1)
             FROM tasks t
             WHERE t.status IN ('waiting', 'needs_attention')
               AND t.worktree IS NOT NULL AND t.worktree != ''
               AND NOT {RELEASED}"
        ))?;
        let parked = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        // One `git` call per tree, not per finished task that once used it:
        // a tree on another task's branch is not held for this one.
        let mut branches: HashMap<String, Option<String>> = HashMap::new();
        for (key, status, wt, check_only, last_outcome) in parked {
            let path = Path::new(&wt);
            if !crate::worktree::is_pool_worktree(path)
                || out
                    .iter()
                    .any(|h| crate::config::paths_eq(Path::new(&h.path), path))
            {
                continue;
            }
            let branch = branches
                .entry(wt.clone())
                .or_insert_with(|| crate::worktree::current_branch(path));
            if branch
                .as_deref()
                .is_some_and(|b| b != key && !b.ends_with(&format!("/{key}")))
                || !holds_undelivered(
                    &status,
                    Some(&wt),
                    check_only,
                    last_outcome.as_deref(),
                    &key,
                    path,
                )
            {
                continue;
            }
            let slot = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.rsplit('-').next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            out.push(SlotHolder {
                slot,
                path: wt,
                task: key,
                status,
                parked: true,
                acquired: String::new(),
            });
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// A cheap fingerprint of every db row [`Db::held_pool_slots`] reads:
    /// the slot rows (in path order), and each task that is on a tree or may
    /// hold one (its status, tree, latest run, that run's outcome, whether a
    /// run is open, and a release mark). Equal fingerprints mean the db side of the answer is the same;
    /// only the trees themselves (`git`) can differ. No `git` here.
    pub fn pool_hold_fingerprint(&self) -> Result<u64> {
        use std::hash::{Hash, Hasher};
        let conn = self.lock();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let mut slots = load_pool_slots(&conn)?;
        slots.sort_by(|a, b| a.path.cmp(&b.path));
        for r in slots {
            (r.path, r.task_key, r.slot, r.acquired).hash(&mut h);
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT t.key, t.status, IFNULL(t.worktree, ''), IFNULL(t.check_only, 0),
                    (SELECT MAX(r.id) FROM runs r WHERE r.task_key = t.key),
                    (SELECT COUNT(*) FROM runs r WHERE r.task_key = t.key AND r.ended IS NULL),
                    (SELECT r.outcome FROM runs r WHERE r.task_key = t.key ORDER BY r.id DESC LIMIT 1),
                    {RELEASED}
             FROM tasks t
             WHERE t.status IN ('waiting', 'needs_attention', 'running', 'queued')
                OR t.key IN (SELECT task_key FROM pool_slots)
             ORDER BY t.key"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, bool>(7)?,
            ))
        })?;
        for row in rows {
            row?.hash(&mut h);
        }
        Ok(h.finish())
    }

    /// Operator and automatic release (#212, #364): a parked task gives up
    /// the pool tree at `path`. Drops its slot rows and marks the tree
    /// released (`tasks.worktree` stays, as the directory its next turn
    /// prefers) in one transaction, only while it is still `waiting` /
    /// `needs_attention` on that tree with no live run. Returns false when
    /// the task moved on meanwhile. The tree's files are left alone.
    pub fn release_parked_slot(&self, task_key: &str, path: &Path) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row = tx
            .query_row(
                "SELECT status, worktree FROM tasks WHERE key = ?1",
                params![task_key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        // The stored text itself goes into the marker: the hold rules match
        // it against `tasks.worktree` with `=`.
        let stored = row.and_then(|(status, wt)| {
            wt.filter(|w| {
                status_may_hold_work(&status) && crate::config::paths_eq(Path::new(w), path)
            })
        });
        let Some(stored) = stored else {
            tx.commit()?;
            return Ok(false);
        };
        if task_open_run_live(&tx, task_key)? {
            tx.commit()?;
            return Ok(false);
        }
        // `tasks.worktree` stays: the task's next turn prefers that directory
        // and takes it back as it is when it is still free. The marker makes
        // the hold rules ignore it until then.
        tx.execute(
            r#"INSERT INTO meta (key, value) VALUES (?1, ?2)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
            params![slot_released_key(task_key), stored],
        )?;
        tx.execute(
            "DELETE FROM pool_slots WHERE task_key = ?1",
            params![task_key],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Pool slot rows (path, task_key) for cleanup.
    pub fn list_pool_slots(&self) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let rows = load_pool_slots(&conn)?;
        Ok(rows.into_iter().map(|r| (r.path, r.task_key)).collect())
    }

    /// Drop every pool slot owned by `task_key`.
    pub fn release_pool_slots(&self, task_key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM pool_slots WHERE task_key = ?1",
            params![task_key],
        )?;
        Ok(())
    }
}

/// One owned pool slot and the task that owns it (#212).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotHolder {
    pub slot: u32,
    pub path: String,
    pub task: String,
    pub status: String,
    /// Finished (`waiting` / `needs_attention`) with undelivered work in the
    /// tree. False for a live owner: running, in flight, or queued to
    /// continue on this path.
    pub parked: bool,
    /// When the slot row was written. Empty when there is no row yet.
    pub acquired: String,
}

struct PoolSlotRow {
    path: String,
    task_key: String,
    slot: u32,
    acquired: String,
}

fn load_pool_slots(conn: &Connection) -> Result<Vec<PoolSlotRow>> {
    let mut stmt = conn.prepare("SELECT path, task_key, slot, acquired FROM pool_slots")?;
    let rows = stmt
        .query_map([], |r| {
            Ok(PoolSlotRow {
                path: r.get(0)?,
                task_key: r.get(1)?,
                slot: r.get(2)?,
                acquired: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn owned_candidate(
    rows: &[PoolSlotRow],
    task_key: &str,
    candidates: &[(u32, &Path)],
) -> Option<u32> {
    for (slot, path) in candidates {
        if rows
            .iter()
            .any(|r| r.task_key == task_key && crate::config::paths_eq(Path::new(&r.path), path))
        {
            return Some(*slot);
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    No,
    /// Running, in flight, a live open run, or queued to continue here.
    Live,
    /// `waiting` / `needs_attention` with undelivered work in the tree.
    Parked,
}

/// True when this task must keep the slot: running, in this process's
/// inflight set, a live open run, queued to continue on this exact path, or
/// parked (`waiting` / `needs_attention`) with undelivered work in it.
fn pool_slot_held(
    conn: &Connection,
    task_key: &str,
    path: &Path,
    inflight: &[String],
) -> Result<bool> {
    Ok(pool_slot_hold(conn, task_key, path, inflight)?.0 != Hold::No)
}

/// How `task_key` holds `path`, and its status (empty when the task is gone).
fn pool_slot_hold(
    conn: &Connection,
    task_key: &str,
    path: &Path,
    inflight: &[String],
) -> Result<(Hold, String)> {
    let row = conn
        .query_row(
            &format!(
                "SELECT t.status, {HELD_WORKTREE}, t.check_only,
                    (SELECT r.outcome FROM runs r WHERE r.task_key = t.key ORDER BY r.id DESC LIMIT 1)
             FROM tasks t WHERE t.key = ?1"
            ),
            params![task_key],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((status, worktree, check_only, last_outcome)) = row else {
        return Ok((Hold::No, String::new()));
    };
    if status == "running" || inflight.iter().any(|k| k == task_key) {
        return Ok((Hold::Live, status));
    }
    if task_open_run_live(conn, task_key)? {
        return Ok((Hold::Live, status));
    }
    if status == "queued" {
        if let Some(wt) = worktree.as_deref().filter(|w| !w.is_empty()) {
            if crate::config::paths_eq(Path::new(wt), path) {
                return Ok((Hold::Live, status));
            }
        }
    }
    let hold = if holds_undelivered(
        &status,
        worktree.as_deref(),
        check_only,
        last_outcome.as_deref(),
        task_key,
        path,
    ) {
        Hold::Parked
    } else {
        Hold::No
    };
    Ok((hold, status))
}

fn task_status(conn: &Connection, task_key: &str) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT status FROM tasks WHERE key = ?1",
            params![task_key],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// Statuses whose tree may still hold work atr has not delivered.
fn status_may_hold_work(status: &str) -> bool {
    matches!(status, "waiting" | "needs_attention")
}

/// `meta` key that marks a task's stored tree as released (#364): the task
/// keeps `tasks.worktree` as the directory its next turn prefers, but no
/// longer holds the slot. The value is that path; a later claim drops it.
pub(crate) fn slot_released_key(task_key: &str) -> String {
    format!("slot_released:{task_key}")
}

/// SQL: the task's stored tree was released (its marker names that tree).
const RELEASED: &str = "EXISTS (SELECT 1 FROM meta m
     WHERE m.key = 'slot_released:' || t.key AND m.value = t.worktree)";

/// SQL: the tree a task holds: its stored tree unless that was released.
const HELD_WORKTREE: &str = "CASE WHEN EXISTS (SELECT 1 FROM meta m
     WHERE m.key = 'slot_released:' || t.key AND m.value = t.worktree)
     THEN NULL ELSE t.worktree END";

/// A finished (`waiting`) or `needs_attention` task keeps `path` while its
/// tree there still has undelivered git work (#183): uncommitted edits or
/// unpushed commits. Delivered, done, cancelled, failed, clean trees, and
/// passed (`waiting` with latest run outcome `checked`) check-only tasks do not.
fn holds_undelivered(
    status: &str,
    worktree: Option<&str>,
    check_only: bool,
    last_outcome: Option<&str>,
    task_key: &str,
    path: &Path,
) -> bool {
    if check_only && status == "waiting" && last_outcome == Some("checked") {
        return false;
    }
    status_may_hold_work(status)
        && worktree
            .filter(|w| !w.is_empty())
            .is_some_and(|w| crate::config::paths_eq(Path::new(w), path))
        && crate::worktree::undelivered_work(path, task_key)
}

/// Tasks parked on one of `paths` with undelivered work there (#183).
fn undelivered_holders(conn: &Connection, paths: &[&Path]) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT t.key, t.status, t.worktree, t.check_only,
                (SELECT r.outcome FROM runs r WHERE r.task_key = t.key ORDER BY r.id DESC LIMIT 1)
         FROM tasks t
         WHERE t.status IN ('waiting', 'needs_attention')
           AND t.worktree IS NOT NULL AND t.worktree != ''
           AND NOT {RELEASED}"
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (key, status, wt, check_only, last_outcome) in rows {
        let Some(path) = paths
            .iter()
            .find(|p| crate::config::paths_eq(Path::new(&wt), p))
        else {
            continue;
        };
        if holds_undelivered(
            &status,
            Some(&wt),
            check_only,
            last_outcome.as_deref(),
            &key,
            path,
        ) {
            out.push((key, wt));
        }
    }
    Ok(out)
}

/// Tasks that are running, in `inflight`, or have a live open run, with a worktree.
fn live_worktrees(conn: &Connection, inflight: &[String]) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        r#"SELECT t.key, t.status, t.worktree, r.owner_pid, r.owner_started, r.pid
           FROM tasks t
           LEFT JOIN runs r ON r.task_key = t.key AND r.ended IS NULL
           WHERE t.worktree IS NOT NULL AND t.worktree != ''
             AND (t.status = 'running' OR r.id IS NOT NULL)"#,
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (key, status, wt, owner_pid, owner_started, pid) in rows {
        if seen.contains(&key) {
            continue;
        }
        let open_live = owner_pid.is_some()
            && crate::owner::owner_alive(
                owner_pid.unwrap_or(0),
                owner_started.as_deref().unwrap_or(""),
            )
            || pid.is_some_and(pid_alive);
        if status == "running" || inflight.iter().any(|k| k == &key) || open_live {
            seen.insert(key.clone());
            out.push((key, wt));
        }
    }
    for key in inflight {
        if seen.contains(key) {
            continue;
        }
        if let Some(wt) = conn
            .query_row(
                "SELECT worktree FROM tasks WHERE key = ?1 AND worktree IS NOT NULL AND worktree != ''",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            seen.insert(key.clone());
            out.push((key.clone(), wt));
        }
    }
    Ok(out)
}

fn claim_pool_slot(conn: &Connection, task_key: &str, slot: u32, path: &Path) -> Result<()> {
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![slot_released_key(task_key)],
    )?;
    // Another task released this tree earlier and kept it as its preferred
    // directory (#364). Once a different task takes it, that tree is no
    // longer the one the release left: the earlier task forgets it, so its
    // next turn is allocated and reset the normal way (its work is in the
    // leftover ref).
    let mut stmt = conn.prepare(
        "SELECT substr(key, length('slot_released:') + 1), value FROM meta
         WHERE key LIKE 'slot_released:%'",
    )?;
    let released = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for (key, wt) in released {
        if key != task_key && crate::config::paths_eq(Path::new(&wt), path) {
            conn.execute(
                "UPDATE tasks SET worktree = NULL WHERE key = ?1 AND worktree = ?2",
                params![key, wt],
            )?;
            conn.execute(
                "DELETE FROM meta WHERE key = ?1",
                params![slot_released_key(&key)],
            )?;
        }
    }
    let rows = load_pool_slots(conn)?;
    conn.execute(
        "DELETE FROM pool_slots WHERE task_key = ?1",
        params![task_key],
    )?;
    for r in rows {
        if crate::config::paths_eq(Path::new(&r.path), path) {
            conn.execute("DELETE FROM pool_slots WHERE path = ?1", params![r.path])?;
        }
    }
    conn.execute(
        "INSERT INTO pool_slots (path, slot, task_key, acquired) VALUES (?1, ?2, ?3, ?4)",
        params![
            path.to_string_lossy().to_string(),
            slot,
            task_key,
            now_rfc3339()
        ],
    )?;
    Ok(())
}

/// Drop stale owners and record a row for a live task that is already on a
/// candidate path but has none (upgrade, or a crash before this table existed).
fn reconcile_pool_slots(
    conn: &Connection,
    candidates: &[(u32, &Path)],
    inflight: &[String],
    caller: &str,
) -> Result<()> {
    let rows = load_pool_slots(conn)?;
    for r in &rows {
        if !pool_slot_held(conn, &r.task_key, Path::new(&r.path), inflight)? {
            conn.execute("DELETE FROM pool_slots WHERE path = ?1", params![r.path])?;
        }
    }
    let mut live = live_worktrees(conn, inflight)?;
    let paths: Vec<&Path> = candidates.iter().map(|(_, p)| *p).collect();
    live.extend(undelivered_holders(conn, &paths)?);
    let rows = load_pool_slots(conn)?;
    for (slot, path) in candidates {
        if rows
            .iter()
            .any(|r| crate::config::paths_eq(Path::new(&r.path), path))
        {
            continue;
        }
        let owner = live
            .iter()
            .find(|(key, wt)| key != caller && crate::config::paths_eq(Path::new(wt), path))
            .or_else(|| {
                live.iter()
                    .find(|(key, wt)| key == caller && crate::config::paths_eq(Path::new(wt), path))
            });
        if let Some((key, _)) = owner {
            claim_pool_slot(conn, key, *slot, path)?;
        }
    }
    Ok(())
}

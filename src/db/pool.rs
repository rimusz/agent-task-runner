use super::*;

impl Db {
    /// Claim one pool slot for `task_key`, or `None` when every candidate is
    /// already owned by a live task.
    ///
    /// The choice and the insert happen in one write-locked transaction so
    /// two serves (or two tasks spawned in one tick) cannot both take slot 0.
    /// A row is kept while its task is running, listed in `inflight`, has a
    /// live open run, or is queued to continue on this same path. Idle
    /// finished tasks (`waiting` and the other removable statuses) are dropped
    /// here. When `candidates` is empty the pool has no room.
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
        let live = live_worktrees(&tx, inflight)?;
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
        for (key, wt) in live_worktrees(&conn, inflight)? {
            if key != task_key && crate::config::paths_eq(Path::new(&wt), path) {
                return Ok(Some(key));
            }
        }
        Ok(None)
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

struct PoolSlotRow {
    path: String,
    task_key: String,
}

fn load_pool_slots(conn: &Connection) -> Result<Vec<PoolSlotRow>> {
    let mut stmt = conn.prepare("SELECT path, task_key FROM pool_slots")?;
    let rows = stmt
        .query_map([], |r| {
            Ok(PoolSlotRow {
                path: r.get(0)?,
                task_key: r.get(1)?,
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

/// True when this task must keep the slot: running, in this process's
/// inflight set, a live open run, or queued to continue on this exact path.
fn pool_slot_held(
    conn: &Connection,
    task_key: &str,
    path: &Path,
    inflight: &[String],
) -> Result<bool> {
    let row = conn
        .query_row(
            "SELECT status, worktree FROM tasks WHERE key = ?1",
            params![task_key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((status, worktree)) = row else {
        return Ok(false);
    };
    if status == "running" || inflight.iter().any(|k| k == task_key) {
        return Ok(true);
    }
    if task_open_run_live(conn, task_key)? {
        return Ok(true);
    }
    if status == "queued" {
        if let Some(wt) = worktree.as_deref().filter(|w| !w.is_empty()) {
            if crate::config::paths_eq(Path::new(wt), path) {
                return Ok(true);
            }
        }
    }
    Ok(false)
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
    let live = live_worktrees(conn, inflight)?;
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

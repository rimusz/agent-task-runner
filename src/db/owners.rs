use super::*;

impl Db {
    pub fn set_run_owner(&self, run_id: i64, owner: Option<&crate::owner::OwnerId>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET owner_pid = ?1, owner_started = ?2 WHERE id = ?3",
            params![
                owner.map(|o| o.pid),
                owner.map(|o| o.started.as_str()),
                run_id
            ],
        )?;
        Ok(())
    }

    pub fn set_task_owner(&self, key: &str, owner: Option<&crate::owner::OwnerId>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET owner_pid = ?1, owner_started = ?2, updated = ?3 WHERE key = ?4",
            params![
                owner.map(|o| o.pid),
                owner.map(|o| o.started.as_str()),
                now_rfc3339(),
                key
            ],
        )?;
        Ok(())
    }

    pub fn task_owner(&self, key: &str) -> Result<Option<crate::owner::OwnerId>> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT owner_pid, owner_started FROM tasks WHERE key = ?1",
                params![key],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(pid, started)| match (pid, started) {
            (Some(pid), Some(started)) if pid > 0 && !started.is_empty() => {
                Some(crate::owner::OwnerId { pid, started })
            }
            _ => None,
        }))
    }

    pub fn task_owner_alive(&self, key: &str) -> Result<bool> {
        Ok(self.task_owner(key)?.is_some_and(|o| o.is_alive()))
    }

    /// Register or refresh this process as `kind` (`serve` or `tui`).
    pub fn register_owner(&self, kind: &str) -> Result<crate::owner::OwnerId> {
        let owner = crate::owner::current();
        let now = now_rfc3339();
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO owners (pid, started, kind, heartbeat)
               VALUES (?1, ?2, ?3, ?4)
               ON CONFLICT(pid, started) DO UPDATE SET
                 kind = excluded.kind,
                 heartbeat = excluded.heartbeat"#,
            params![owner.pid, owner.started, kind, now],
        )?;
        Ok(owner)
    }

    pub fn touch_owner(&self) -> Result<()> {
        let owner = crate::owner::current();
        let conn = self.lock();
        conn.execute(
            "UPDATE owners SET heartbeat = ?1 WHERE pid = ?2 AND started = ?3",
            params![now_rfc3339(), owner.pid, owner.started],
        )?;
        Ok(())
    }

    /// True when any registered `kind` owner is still the same live process.
    pub fn live_owner_kind(&self, kind: &str) -> Result<bool> {
        let rows = {
            let conn = self.lock();
            let mut stmt = conn.prepare("SELECT pid, started FROM owners WHERE kind = ?1")?;
            let rows = stmt
                .query_map(params![kind], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        // The process check runs `ps` on macOS: not under the db lock (#479).
        Ok(rows
            .iter()
            .any(|(pid, started)| crate::owner::owner_alive(*pid, started)))
    }

    /// Open runs whose owner process is still alive (any provider, or `provider`).
    pub fn live_open_runs(&self, provider: Option<&str>) -> Result<Vec<RunRow>> {
        Ok(self
            .open_runs()?
            .into_iter()
            .filter(|r| r.owner_alive() && provider.is_none_or(|p| r.provider == p))
            .collect())
    }

    pub fn live_provider_run_count(&self, provider: &str) -> Result<u32> {
        Ok(self.live_open_runs(Some(provider))?.len() as u32)
    }
}

pub(super) fn task_open_run_live(conn: &Connection, task_key: &str) -> Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT owner_pid, owner_started, pid, pid_started FROM runs WHERE task_key = ?1 AND ended IS NULL",
    )?;
    let rows = stmt
        .query_map(params![task_key], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for (owner_pid, owner_started, pid, pid_started) in rows {
        if crate::owner::owner_alive(
            owner_pid.unwrap_or(0),
            owner_started.as_deref().unwrap_or(""),
        ) {
            return Ok(true);
        }
        if crate::owner::owner_alive(pid.unwrap_or(0), pid_started.as_deref().unwrap_or("")) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn has_open_run_conn(conn: &Connection, key: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE task_key = ?1 AND ended IS NULL",
        params![key],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

pub(super) fn count_live_provider_runs_locked(conn: &Connection, provider: &str) -> Result<u32> {
    let mut stmt = conn.prepare(
        "SELECT owner_pid, owner_started, task_key FROM runs WHERE ended IS NULL AND provider = ?1",
    )?;
    let rows = stmt.query_map(params![provider], |r| {
        Ok((
            r.get::<_, Option<i64>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut n = 0u32;
    for row in rows {
        let (pid, started, key) = row?;
        // Chat assistant sessions never count toward `max_parallel` (#400).
        if crate::telegram::is_assistant_key(&key) {
            continue;
        }
        if crate::owner::owner_alive(pid.unwrap_or(0), started.as_deref().unwrap_or("")) {
            n += 1;
        }
    }
    Ok(n)
}

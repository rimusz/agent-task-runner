use super::*;

const LESSON_COLS: &str =
    "id, repo, text, task_key, run_id, signal, created, last_hit, hits, pinned, shadow";

fn lesson_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Lesson> {
    Ok(Lesson {
        id: r.get(0)?,
        repo: r.get(1)?,
        text: r.get(2)?,
        task_key: r.get(3)?,
        run_id: r.get(4)?,
        signal: r.get(5)?,
        created: r.get(6)?,
        last_hit: r.get(7)?,
        hits: r.get(8)?,
        pinned: r.get::<_, i64>(9)? != 0,
        shadow: r.get::<_, i64>(10)? != 0,
    })
}

impl Db {
    /// Insert a lesson, then prune the repo to `max_entries` (oldest unpinned
    /// by `max(created, last_hit)` first). Returns the new id.
    pub fn add_lesson(&self, l: &NewLesson<'_>, max_entries: usize) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO lessons (repo, text, task_key, run_id, signal, created, shadow)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
            params![
                l.repo,
                l.text,
                l.task_key,
                l.run_id,
                l.signal,
                now_rfc3339(),
                l.shadow as i64
            ],
        )?;
        let id = conn.last_insert_rowid();
        prune_lessons_locked(&conn, l.repo, max_entries, Some(id))?;
        Ok(id)
    }

    /// Lessons for one repo (or all), pinned first, then newest first.
    pub fn list_lessons(&self, repo: Option<&str>) -> Result<Vec<Lesson>> {
        let conn = self.lock();
        let order =
            "ORDER BY repo, pinned DESC, MAX(created, COALESCE(last_hit, '')) DESC, id DESC";
        let rows = match repo {
            Some(r) => {
                let mut st = conn.prepare(&format!(
                    "SELECT {LESSON_COLS} FROM lessons WHERE repo = ?1 {order}"
                ))?;
                let v = st
                    .query_map(params![r], lesson_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                v
            }
            None => {
                let mut st = conn.prepare(&format!("SELECT {LESSON_COLS} FROM lessons {order}"))?;
                let v = st
                    .query_map([], lesson_from_row)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                v
            }
        };
        Ok(rows)
    }

    pub fn get_lesson(&self, id: i64) -> Result<Option<Lesson>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!("SELECT {LESSON_COLS} FROM lessons WHERE id = ?1"))?;
        let mut rows = st.query_map(params![id], lesson_from_row)?;
        Ok(rows.next().transpose()?)
    }

    /// Delete one lesson (`id`) or every lesson of `repo`. Returns rows removed.
    pub fn clear_lessons(&self, repo: &str, id: Option<i64>) -> Result<usize> {
        let conn = self.lock();
        let n = match id {
            Some(id) => conn.execute(
                "DELETE FROM lessons WHERE repo = ?1 AND id = ?2",
                params![repo, id],
            )?,
            None => conn.execute("DELETE FROM lessons WHERE repo = ?1", params![repo])?,
        };
        Ok(n)
    }

    /// Pin or unpin. Returns false when the id does not exist.
    pub fn set_lesson_pinned(&self, id: i64, pinned: bool) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE lessons SET pinned = ?1 WHERE id = ?2",
            params![pinned as i64, id],
        )?;
        Ok(n > 0)
    }

    /// Mark lessons as injected into a run: bump hits/last_hit and record the
    /// ids on the run (`runs.lessons`, comma-separated).
    pub fn record_lessons_injected(&self, run_id: i64, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let conn = self.lock();
        let now = now_rfc3339();
        for id in ids {
            conn.execute(
                "UPDATE lessons SET hits = hits + 1, last_hit = ?1 WHERE id = ?2",
                params![now, id],
            )?;
        }
        let list = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        conn.execute(
            "UPDATE runs SET lessons = ?1 WHERE id = ?2",
            params![list, run_id],
        )?;
        Ok(())
    }

    /// Lesson ids injected into a run.
    pub fn run_lessons(&self, run_id: i64) -> Result<Vec<i64>> {
        let conn = self.lock();
        let v: Option<String> = conn
            .query_row(
                "SELECT lessons FROM runs WHERE id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(v.unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
            .collect())
    }

    /// A near-duplicate lesson came up again: count it as a hit (refreshes ttl).
    pub fn bump_lesson(&self, id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE lessons SET hits = hits + 1, last_hit = ?1 WHERE id = ?2",
            params![now_rfc3339(), id],
        )?;
        Ok(())
    }

    /// Drop unpinned lessons whose last activity (`max(created, last_hit)`)
    /// is before `cutoff` (RFC3339). Returns rows removed.
    pub fn expire_lessons(&self, cutoff: &str) -> Result<usize> {
        let conn = self.lock();
        let n = conn.execute(
            "DELETE FROM lessons WHERE pinned = 0 AND MAX(created, COALESCE(last_hit, '')) < ?1",
            params![cutoff],
        )?;
        Ok(n)
    }

    /// Per-repo lesson counts (for status/dashboard; never the text).
    pub fn lesson_counts(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.lock();
        let mut st =
            conn.prepare("SELECT repo, COUNT(*) FROM lessons GROUP BY repo ORDER BY repo")?;
        let v = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(v)
    }
}

fn prune_lessons_locked(
    conn: &Connection,
    repo: &str,
    max_entries: usize,
    keep: Option<i64>,
) -> Result<()> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM lessons WHERE repo = ?1",
        params![repo],
        |r| r.get(0),
    )?;
    let over = total - max_entries.max(1) as i64;
    if over <= 0 {
        return Ok(());
    }
    conn.execute(
        r#"DELETE FROM lessons WHERE id IN (
               SELECT id FROM lessons
               WHERE repo = ?1 AND pinned = 0 AND id != ?3
               ORDER BY MAX(created, COALESCE(last_hit, '')) ASC, id ASC
               LIMIT ?2)"#,
        params![repo, over, keep.unwrap_or(-1)],
    )?;
    Ok(())
}

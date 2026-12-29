use super::*;
use crate::lessons::REFLECT_ROLE;

fn alloc_claim_key(key: &str) -> String {
    format!("alloc:{key}")
}

/// An `alloc:<key>` claim with no task row that is older than this is taken
/// as left over from a crash between the claim and the task insert, and the
/// key is handed out again. A create finishes well inside this window.
pub const ALLOC_CLAIM_GRACE: jiff::SignedDuration = jiff::SignedDuration::from_mins(10);

/// True when a claim value (the time it was taken) is older than the grace
/// period. A value that is not a time (`1`, written by older builds) counts as
/// stale too.
fn alloc_claim_is_stale(value: &str, now: Timestamp) -> bool {
    match value.parse::<Timestamp>() {
        Ok(at) => now.duration_since(at) > ALLOC_CLAIM_GRACE,
        Err(_) => true,
    }
}

fn is_key_conflict(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(code, msg) => {
            matches!(
                code.extended_code.get(),
                rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                    | rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
            ) && msg.as_deref().is_none_or(|m| m.contains("meta.key"))
        }
        _ => false,
    }
}

/// Drops an `alloc:<key>` claim if this scope exits before the task row is
/// committed. Uses [`Db::release_allocated_key`], so a committed task row is
/// never disturbed.
pub struct KeyClaimGuard<'a> {
    db: &'a Db,
    key: Option<String>,
}

impl<'a> KeyClaimGuard<'a> {
    pub fn new(db: &'a Db, key: impl Into<String>) -> Self {
        Self {
            db,
            key: Some(key.into()),
        }
    }

    /// Release now (for example, when an idempotency replay picks another key).
    pub fn release(&mut self) {
        if let Some(key) = self.key.take() {
            use crate::util::ResultLogExt;
            self.db
                .release_allocated_key(&key)
                .or_log("db.release_allocated_key");
        }
    }

    /// Disarm the guard once the task row has been committed.
    pub fn keep(&mut self) {
        self.key = None;
    }
}

impl Drop for KeyClaimGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

impl Db {
    /// Reserve a task key that no task and no other claim has, in one
    /// immediate transaction. The claim is a `meta` row (`alloc:<key>`), so
    /// the task itself is still written by the create that follows. Two
    /// creators that pick the same slug cannot both take it: the unique meta
    /// key is inserted here, and a constraint conflict tries the next
    /// candidate, unless that claim is older than [`ALLOC_CLAIM_GRACE`]: a
    /// claim with no task row that old is left over from a crash, and it is
    /// taken over.
    pub fn claim_allocated_key(&self, candidates: &[String]) -> Result<Option<String>> {
        self.claim_allocated_key_at(candidates, Timestamp::now())
    }

    fn claim_allocated_key_at(
        &self,
        candidates: &[String],
        now: Timestamp,
    ) -> Result<Option<String>> {
        let stamp = crate::rfc3339::millis(now);
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut chosen = None;
        for k in candidates {
            let taken: i64 = tx.query_row(
                "SELECT COUNT(*) FROM tasks WHERE key = ?1",
                [k.as_str()],
                |r| r.get(0),
            )?;
            if taken != 0 {
                continue;
            }
            let claim = alloc_claim_key(k);
            match tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![claim, stamp],
            ) {
                Ok(_) => {
                    chosen = Some(k.clone());
                    break;
                }
                Err(e) if is_key_conflict(&e) => {
                    let held: Option<String> = tx
                        .query_row("SELECT value FROM meta WHERE key = ?1", [&claim], |r| {
                            r.get(0)
                        })
                        .optional()?;
                    if held.is_some_and(|v| alloc_claim_is_stale(&v, now)) {
                        tx.execute(
                            "UPDATE meta SET value = ?2 WHERE key = ?1",
                            params![claim, stamp],
                        )?;
                        chosen = Some(k.clone());
                        break;
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        tx.commit()?;
        Ok(chosen)
    }

    /// Release an `alloc:<key>` claim when no task row exists for `key`.
    /// Safe to call on a failed create: if the task row is already present,
    /// the claim is left alone (or was already removed on commit).
    pub fn release_allocated_key(&self, key: &str) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM meta WHERE key = ?1 AND NOT EXISTS (SELECT 1 FROM tasks WHERE key = ?2)",
            params![alloc_claim_key(key), key],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_task(&self, key: &str, repo: &str, issue: Option<i64>) -> Result<Task> {
        self.upsert_task_spec(key, repo, issue, None, None, None, None)
    }

    /// Insert a task, or update the one that has this key.
    ///
    /// For a row that exists, `None` (or an empty value) for `output_kind`,
    /// `output_spec` or `source_kind` means "leave it as it is" (#299): the
    /// defaults (`reply`, and `github` for a task with an issue) are for a
    /// new row only. A follow-up (a GitHub comment, a retry, a plain
    /// `atr add --key`) carries no output of its own and must not turn a
    /// stored `pr` into `reply`.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_task_spec(
        &self,
        key: &str,
        repo: &str,
        issue: Option<i64>,
        workspace_kind: Option<&str>,
        output_kind: Option<&str>,
        output_spec: Option<&str>,
        source_kind: Option<&str>,
    ) -> Result<Task> {
        let now = now_rfc3339();
        let ws = workspace_kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if repo.trim().is_empty() {
                    "none"
                } else {
                    "git"
                }
            });
        // What the caller gave ('' = nothing: an existing row keeps its own).
        let out_given = output_kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        let src_given = source_kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("");
        // What a new row gets when the caller gave nothing.
        let out = if out_given.is_empty() {
            "reply"
        } else {
            out_given
        };
        let spec = output_spec.unwrap_or("").trim();
        let src = if !src_given.is_empty() {
            src_given
        } else if issue.is_some() {
            "github"
        } else {
            ""
        };
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            r#"
            INSERT INTO tasks (
                key, repo, issue, status, created, updated,
                workspace_kind, output_kind, output_spec, source_kind
            )
            VALUES (?1, ?2, ?3, 'queued', ?4, ?4, ?5, ?6, ?7, ?8)
            ON CONFLICT(key) DO UPDATE SET
                repo = CASE
                    WHEN excluded.repo IS NULL OR excluded.repo = '' THEN tasks.repo
                    ELSE excluded.repo
                END,
                issue = COALESCE(excluded.issue, tasks.issue),
                workspace_kind = CASE
                    WHEN excluded.workspace_kind = '' THEN tasks.workspace_kind
                    ELSE excluded.workspace_kind
                END,
                output_kind = CASE
                    WHEN ?9 = '' THEN tasks.output_kind
                    ELSE ?9
                END,
                output_spec = CASE
                    WHEN excluded.output_spec = '' THEN tasks.output_spec
                    ELSE excluded.output_spec
                END,
                source_kind = CASE
                    WHEN ?10 = '' THEN tasks.source_kind
                    ELSE ?10
                END,
                updated = excluded.updated
            "#,
            params![key, repo, issue, now, ws, out, spec, src, out_given, src_given],
        )?;
        tx.execute(
            "DELETE FROM meta WHERE key = ?1",
            params![alloc_claim_key(key)],
        )?;
        tx.commit()?;
        drop(conn);
        self.get_task(key)?
            .ok_or_else(|| anyhow::anyhow!("task {key} missing after upsert"))
    }

    pub fn get_task(&self, key: &str) -> Result<Option<Task>> {
        let conn = self.lock();
        let t = conn
            .query_row(
                &format!("SELECT {TASK_SELECT} FROM tasks WHERE key = ?1"),
                params![key],
                row_to_task,
            )
            .optional()?;
        Ok(t)
    }

    /// Tasks for display and scheduling. Internal reflect tasks
    /// (`role = 'reflect'`, `<key>-reflect`) are hidden; see [`Db::list_all_tasks`].
    pub fn list_tasks(&self) -> Result<Vec<Task>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TASK_SELECT} FROM tasks WHERE role != '{REFLECT_ROLE}' ORDER BY updated DESC"
        ))?;
        let rows = stmt.query_map([], row_to_task)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Tasks (reflect tasks hidden) whose status is one of `statuses`.
    pub fn list_tasks_with_status(&self, statuses: &[&str]) -> Result<Vec<Task>> {
        if statuses.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock();
        let marks = vec!["?"; statuses.len()].join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT {TASK_SELECT} FROM tasks WHERE role != '{REFLECT_ROLE}' AND status IN ({marks}) ORDER BY updated DESC"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(statuses.iter()), row_to_task)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Every task row, including internal reflect tasks (for gc).
    pub fn list_all_tasks(&self) -> Result<Vec<Task>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TASK_SELECT} FROM tasks ORDER BY updated DESC"
        ))?;
        let rows = stmt.query_map([], row_to_task)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Set the status. A resting status (`is_resting_status`) stamps
    /// `finished_at` when the task arrives at it and leaves the stamp alone
    /// when it is set again; any other status clears it (#246).
    pub fn set_status(&self, key: &str, status: &str) -> Result<()> {
        set_status_on(&self.lock(), key, status)
    }

    /// #525: a chat turn the hub moves off this worker: messages `ids` taken
    /// by `mark` (a sentinel, not a run) and the task back to `waiting`, in
    /// one transaction, so a failure never leaves them taken with the task
    /// still `queued` (#538).
    pub fn release_messages(&self, key: &str, ids: &[i64], mark: i64) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE messages SET consumed_by_run = ?1 WHERE id = ?2",
                params![mark, id],
            )?;
        }
        set_status_on(&tx, key, "waiting")?;
        tx.commit()?;
        Ok(())
    }

    /// #538: undo [`Self::release_messages`]: `key`'s messages taken by
    /// `mark` are pending again and the task is queued (unless a run of it
    /// is live; that run's end picks them up). Idempotent: asked again, it
    /// finds none. The number of messages put back.
    pub fn restore_marked(&self, key: &str, mark: i64) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE messages SET consumed_by_run = NULL WHERE task_key = ?1 AND consumed_by_run = ?2",
            params![key, mark],
        )?;
        if n > 0 {
            tx.execute(
                "UPDATE tasks SET status = 'queued', updated = ?1, finished_at = '' WHERE key = ?2 AND status != 'running'",
                params![now_rfc3339(), key],
            )?;
        }
        tx.commit()?;
        Ok(n)
    }
}

fn set_status_on(conn: &Connection, key: &str, status: &str) -> Result<()> {
    {
        if status == "running" {
            let owner = crate::owner::current();
            conn.execute(
                r#"UPDATE tasks SET status = ?1, updated = ?2, finished_at = '',
                       owner_pid = ?3, owner_started = ?4 WHERE key = ?5"#,
                params![status, now_rfc3339(), owner.pid, owner.started, key],
            )?;
        } else if is_resting_status(status) {
            conn.execute(
                r#"UPDATE tasks SET
                       finished_at = CASE
                           WHEN status = ?1 AND finished_at != '' THEN finished_at
                           ELSE ?2
                       END,
                       status = ?1, updated = ?2,
                       owner_pid = NULL, owner_started = NULL WHERE key = ?3"#,
                params![status, now_rfc3339(), key],
            )?;
        } else {
            conn.execute(
                r#"UPDATE tasks SET status = ?1, updated = ?2, finished_at = '',
                       owner_pid = NULL, owner_started = NULL WHERE key = ?3"#,
                params![status, now_rfc3339(), key],
            )?;
        }
    }
    Ok(())
}

impl Db {
    /// Queue a task unless it is running, in one statement. A separate read
    /// then `set_status` races the scheduler's `claim_task` and can flip a
    /// task it just claimed back to `queued` while its run is live.
    pub fn queue_unless_running(&self, key: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE tasks SET status = 'queued', updated = ?1, finished_at = '' WHERE key = ?2 AND status != 'running'",
            params![now_rfc3339(), key],
        )?;
        Ok(n == 1)
    }

    pub fn set_parent_key(&self, key: &str, parent: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET parent_key = ?1, updated = ?2 WHERE key = ?3",
            params![parent, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Proof/verification: success with no file changes is terminal `checked`.
    pub fn set_check_only(&self, key: &str, check_only: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET check_only = ?1, updated = ?2 WHERE key = ?3",
            params![check_only as i64, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// `atr repair output` (#301), in one write transaction: store
    /// `output_kind`, and give the task `body` as its next turn when it needs
    /// one to deliver. Either all of it is written or nothing is, so a repair
    /// that fails leaves the old output (and `atr doctor` keeps naming the
    /// task), and running it again does the whole repair.
    ///
    /// A turn is queued for a task that rests in `waiting`, `needs_attention`
    /// or `failed` and for a `held` one, unless `body` is already pending. A
    /// `queued` or `running` task delivers at the end of its turn. A rested task goes
    /// back to `queued`; a `held` task stays `held` with its `after:` list, so
    /// the turn runs when its dependency is released. `None` for an unknown
    /// task.
    pub fn repair_output(
        &self,
        key: &str,
        output_kind: &str,
        body: &str,
        source: &str,
    ) -> Result<Option<OutputRepair>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT status, output_kind FROM tasks WHERE key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((status, before)) = row else {
            return Ok(None);
        };
        let queue = matches!(
            status.as_str(),
            "waiting" | "needs_attention" | "failed" | "held"
        ) && tx.query_row(
            "SELECT COUNT(*) FROM messages
             WHERE task_key = ?1 AND consumed_by_run IS NULL AND body = ?2",
            params![key, body],
            |r| r.get::<_, i64>(0),
        )? == 0;
        let now = now_rfc3339();
        if before != output_kind {
            tx.execute(
                "UPDATE tasks SET output_kind = ?1, updated = ?2 WHERE key = ?3",
                params![output_kind, now, key],
            )?;
        }
        if queue {
            tx.execute(
                "INSERT INTO messages (task_key, body, source, received) VALUES (?1, ?2, ?3, ?4)",
                params![key, body, source, now],
            )?;
            // A new turn restarts the task's wall clock, as `App::submit` does.
            tx.execute(
                "UPDATE tasks SET clock_started = ?1, updated = ?1 WHERE key = ?2",
                params![now, key],
            )?;
            if status != "held" {
                tx.execute(
                    "UPDATE tasks SET status = 'queued', updated = ?1, finished_at = ''
                     WHERE key = ?2 AND status != 'running'",
                    params![now, key],
                )?;
            }
        }
        tx.commit()?;
        Ok(Some(OutputRepair {
            before,
            status,
            queued: queue,
        }))
    }

    pub fn set_run_timeout(&self, key: &str, timeout: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET run_timeout = ?1, updated = ?2 WHERE key = ?3",
            params![timeout, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// The task's own kill-switch limits (#665). All unset = inherit.
    pub fn set_task_kill_switch(
        &self,
        key: &str,
        limits: &crate::kill_switch::Limits,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET kill_switch = ?1, updated = ?2 WHERE key = ?3",
            params![limits.normalized().to_column(), now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// A follow-up's kill-switch keys (#665): the keys it names replace the
    /// task's, the rest stay. Read, merge and write happen in one
    /// transaction so two follow-ups at once never drop each other's keys.
    pub fn merge_task_kill_switch(
        &self,
        key: &str,
        limits: &crate::kill_switch::Limits,
    ) -> Result<()> {
        let limits = limits.normalized();
        self.update_task_kill_switch(key, |current| limits.or(current))
    }

    /// The keys the task does not set itself taken from `fallback` (#667: a
    /// plan's subtasks inherit the planning task's limits). Keys the task
    /// already has stay.
    pub fn inherit_task_kill_switch(
        &self,
        key: &str,
        fallback: &crate::kill_switch::Limits,
    ) -> Result<()> {
        let fallback = fallback.normalized();
        self.update_task_kill_switch(key, |current| current.or(fallback))
    }

    fn update_task_kill_switch(
        &self,
        key: &str,
        merge: impl FnOnce(crate::kill_switch::Limits) -> crate::kill_switch::Limits,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT kill_switch FROM tasks WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        let Some(current) = current else {
            return Ok(());
        };
        let merged = merge(crate::kill_switch::Limits::from_column(&current));
        tx.execute(
            "UPDATE tasks SET kill_switch = ?1, updated = ?2 WHERE key = ?3",
            params![merged.normalized().to_column(), now_rfc3339(), key],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_task_stall_resumes(&self, key: &str, n: Option<u32>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET stall_resumes = ?1, updated = ?2 WHERE key = ?3",
            params![n.map(i64::from), now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Touched-flow list for an app proof lane, plus the reason it was chosen.
    pub fn set_loop_flows(&self, key: &str, flows: &str, note: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET loop_flows = ?1, loop_flows_note = ?2, updated = ?3 WHERE key = ?4",
            params![flows, note, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_overflow_on_cap(&self, key: &str, v: Option<bool>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET overflow_on_cap = ?1, updated = ?2 WHERE key = ?3",
            params![v.map(|b| if b { 1 } else { 0 }), now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_liveness_paths(&self, key: &str, paths: Option<&[String]>) -> Result<()> {
        let raw = paths.map(serde_json::to_string).transpose()?;
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET liveness_paths = ?1, updated = ?2 WHERE key = ?3",
            params![raw, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Pin a task strictly to its provider (compare arms): no failover.
    pub fn set_pin_strict(&self, key: &str, strict: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET pin_strict = ?1, updated = ?2 WHERE key = ?3",
            params![strict as i64, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Claim the right to judge compare parent `key`: true for exactly one
    /// caller while its decision is still empty.
    pub fn claim_compare_decision(&self, key: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            r#"UPDATE tasks SET compare_decision = '{"judging":true}', updated = ?1
               WHERE key = ?2 AND compare_decision = ''"#,
            params![now_rfc3339(), key],
        )?;
        Ok(n == 1)
    }

    pub fn set_compare_decision(&self, key: &str, json: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET compare_decision = ?1, updated = ?2 WHERE key = ?3",
            params![json, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// The roster bot (#673) a chat session row belongs to; `''` is the
    /// default assistant. On any other task row: the bot whose chat started
    /// it, which its daily budget counts it for (#675). Does not touch
    /// `updated`.
    pub fn set_task_bot(&self, key: &str, bot: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET bot = ?1 WHERE key = ?2",
            params![bot, key],
        )?;
        Ok(())
    }

    /// The chat sessions of roster bot `bot` (#673): key, status and last
    /// change of each.
    pub fn bot_sessions(&self, bot: &str) -> Result<Vec<(String, String, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT key, status, updated FROM tasks WHERE bot = ?1")?;
        let rows = stmt.query_map(params![bot], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        let mut out: Vec<(String, String, String)> = rows.collect::<rusqlite::Result<_>>()?;
        out.retain(|(key, _, _)| crate::telegram::is_assistant_key(key));
        Ok(out)
    }

    /// The tasks started from the chats of roster bot `bot` (#673), newest
    /// change first, at most `limit`. Its chat sessions are not tasks.
    pub fn bot_recent_tasks(&self, bot: &str, limit: usize) -> Result<Vec<Task>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TASK_SELECT} FROM tasks WHERE bot = ?1 AND role != '{REFLECT_ROLE}'
             ORDER BY updated DESC"
        ))?;
        let mut out = Vec::new();
        for t in stmt.query_map(params![bot], row_to_task)? {
            let t = t?;
            if crate::telegram::is_assistant_key(&t.key) {
                continue;
            }
            out.push(t);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// A task's source repo / workspace path. Does not touch `updated`.
    pub fn set_task_repo(&self, key: &str, repo: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET repo = ?1 WHERE key = ?2",
            params![repo, key],
        )?;
        Ok(())
    }

    /// The roster bot a run ran as (`None` when there is no such run).
    pub fn run_bot(&self, run_id: i64) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row("SELECT bot FROM runs WHERE id = ?1", [run_id], |r| r.get(0))
            .optional()?)
    }

    /// The roster bot of a task row (`None` when there is no such row).
    pub fn task_bot(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row("SELECT bot FROM tasks WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_task_role(&self, key: &str, role: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET role = ?1, updated = ?2 WHERE key = ?3",
            params![role, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_task_deps(&self, key: &str, deps: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET deps = ?1, updated = ?2 WHERE key = ?3",
            params![deps, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_review_rounds(&self, key: &str, n: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET review_rounds = ?1, updated = ?2 WHERE key = ?3",
            params![n, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// A model override belongs to the provider it was validated against, so
    /// naming a different provider drops it.
    pub fn set_provider_hint(&self, key: &str, hint: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"UPDATE tasks SET provider_hint = ?1, updated = ?2,
                   model_override = CASE WHEN provider_hint = ?1 THEN model_override ELSE '' END
               WHERE key = ?3"#,
            params![hint, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Store a provider pin and its model, and drop the last runner, session
    /// and failover history of the old provider, in one write, unless the task is
    /// running (a `None` model clears the old one: it belonged to the old
    /// provider). False when the task is running or gone.
    pub fn set_provider_pin(&self, key: &str, hint: &str, model: Option<&str>) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "UPDATE tasks SET provider_hint = ?1, model_override = ?2, provider = NULL, session_id = NULL,
                    tried = NULL, stall_retries = 0, updated = ?3
               WHERE key = ?4 AND status != 'running'",
            params![hint, model.unwrap_or(""), now_rfc3339(), key],
        )?;
        if n == 1 {
            tx.execute(
                "DELETE FROM task_sessions WHERE task_key = ?1",
                params![key],
            )?;
        }
        tx.commit()?;
        Ok(n == 1)
    }

    pub fn set_model_override(&self, key: &str, model: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET model_override = ?1, updated = ?2 WHERE key = ?3",
            params![model, now_rfc3339(), key],
        )?;
        Ok(())
    }

    fn agent_meta_key(key: &str) -> String {
        format!("task.agent.{key}")
    }

    pub fn set_task_agent(&self, key: &str, agent: &str) -> Result<()> {
        self.meta_set(&Self::agent_meta_key(key), agent.trim())
    }

    pub fn task_agent(&self, key: &str) -> Result<String> {
        Ok(self
            .meta_get(&Self::agent_meta_key(key))?
            .unwrap_or_default())
    }

    pub fn set_task_needs(&self, key: &str, needs: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET needs = ?1, updated = ?2 WHERE key = ?3",
            params![needs, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_task_title(&self, key: &str, title: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET title = ?1, updated = ?2 WHERE key = ?3",
            params![title, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_task_result(
        &self,
        key: &str,
        text: &str,
        diff: &str,
        pr_url: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"UPDATE tasks SET result_text = ?1, result_diff = ?2,
                   result_pr_url = CASE WHEN ?3 IS NULL OR ?3 = '' THEN result_pr_url ELSE ?3 END,
                   updated = ?4
               WHERE key = ?5"#,
            params![text, diff, pr_url.unwrap_or(""), now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn children_of(&self, parent: &str) -> Result<Vec<Task>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {TASK_SELECT} FROM tasks WHERE parent_key = ?1 AND role != '{REFLECT_ROLE}' ORDER BY updated DESC"
        ))?;
        let rows = stmt.query_map(params![parent], row_to_task)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn last_run_outcome(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT outcome FROM runs WHERE task_key = ?1 AND ended IS NOT NULL ORDER BY id DESC LIMIT 1",
                params![key],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn last_finished_run(&self, key: &str) -> Result<Option<(String, String)>> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT provider, ended FROM runs WHERE task_key = ?1 AND ended IS NOT NULL ORDER BY id DESC LIMIT 1",
                params![key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(p, e)| e.map(|ended| (p, ended))))
    }

    /// Latest finished run id for `key`, if any. Used by user-facing retry
    /// to unconsume that run's messages so `runnable_keys` can dispatch.
    pub fn last_finished_run_id(&self, key: &str) -> Result<Option<i64>> {
        let conn = self.lock();
        let id = conn
            .query_row(
                "SELECT id FROM runs WHERE task_key = ?1 AND ended IS NOT NULL ORDER BY id DESC LIMIT 1",
                params![key],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(id)
    }

    pub fn latest_finished_provider(&self) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT provider FROM runs WHERE ended IS NOT NULL ORDER BY ended DESC, id DESC LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(v)
    }

    /// Finished (`waiting`/`done`), failed, or cancelled. Running and queued stay.
    pub fn removable_status(status: &str) -> bool {
        matches!(
            status,
            "waiting" | "failed" | "done" | "cancelled" | "held" | "needs_attention"
        )
    }

    pub fn has_open_run(&self, key: &str) -> Result<bool> {
        let conn = self.lock();
        has_open_run_conn(&conn, key)
    }

    /// `None` if this key can be deleted. Running and unfinished rows are refused.
    pub fn delete_refuse_reason(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        delete_refuse_reason_conn(&conn, key)
    }

    /// Delete a finished/failed/cancelled/needs_attention task and its sessions, runs, turns, events, usage, messages.
    pub fn delete_task(&self, key: &str) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(reason) = delete_refuse_reason_conn(&tx, key)? {
            anyhow::bail!("{reason}");
        }
        delete_task_rows_conn(&tx, key)?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_idempotency(&self, id_key: &str) -> Result<Option<IdempotencyRow>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT id_key, request_hash, task_key, outcome FROM idempotency WHERE id_key = ?1",
            params![id_key],
            row_to_idempotency,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Insert a reservation. `Ok(None)` means this caller owns the key.
    /// `Ok(Some(row))` is the existing row (compare `request_hash`).
    pub fn insert_idempotency(
        &self,
        id_key: &str,
        request_hash: &str,
        task_key: &str,
    ) -> Result<Option<IdempotencyRow>> {
        let conn = self.lock();
        let n = conn.execute(
            "INSERT OR IGNORE INTO idempotency (id_key, request_hash, task_key, outcome, created) VALUES (?1, ?2, ?3, '', ?4)",
            params![id_key, request_hash, task_key, now_rfc3339()],
        )?;
        if n == 1 {
            return Ok(None);
        }
        conn.query_row(
            "SELECT id_key, request_hash, task_key, outcome FROM idempotency WHERE id_key = ?1",
            params![id_key],
            row_to_idempotency,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn complete_idempotency(&self, id_key: &str, outcome: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE idempotency SET outcome = ?1 WHERE id_key = ?2",
            params![outcome, id_key],
        )?;
        Ok(())
    }

    pub fn delete_idempotency(&self, id_key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM idempotency WHERE id_key = ?1", params![id_key])?;
        Ok(())
    }

    pub fn claim_task(&self, key: &str) -> Result<bool> {
        let owner = crate::owner::current();
        let conn = self.lock();
        let n = conn.execute(
            r#"UPDATE tasks SET status = 'running', updated = ?1, finished_at = '',
                   owner_pid = ?2, owner_started = ?3
               WHERE key = ?4 AND status IN ('queued', 'waiting')"#,
            params![now_rfc3339(), owner.pid, owner.started, key],
        )?;
        Ok(n == 1)
    }

    /// `claim_task`, but only while the task still carries the provider pin and
    /// model the scheduler picked its provider from. A pin changed after the pick
    /// refuses the claim, so the next pass picks again instead of running the
    /// old provider.
    pub fn claim_task_pinned(&self, key: &str, hint: &str, model: &str) -> Result<bool> {
        let owner = crate::owner::current();
        let conn = self.lock();
        let n = conn.execute(
            r#"UPDATE tasks SET status = 'running', updated = ?1, finished_at = '',
                   owner_pid = ?2, owner_started = ?3
               WHERE key = ?4 AND status IN ('queued', 'waiting')
                 AND provider_hint = ?5 AND model_override = ?6"#,
            params![now_rfc3339(), owner.pid, owner.started, key, hint, model],
        )?;
        Ok(n == 1)
    }

    /// Claim conditional on the pin the pick used: a changed label refuses it.
    pub fn claim_task_for(&self, t: &Task) -> Result<bool> {
        self.claim_task_pinned(&t.key, &t.provider_hint, &t.model_override)
    }

    pub fn mark_shadow(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET shadow = 1, updated = ?1 WHERE key = ?2",
            params![now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn is_shadow(&self, key: &str) -> Result<bool> {
        Ok(self.get_task(key)?.map(|t| t.shadow).unwrap_or(false))
    }

    pub fn set_worktree(&self, key: &str, path: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET worktree = ?1, updated = ?2 WHERE key = ?3",
            params![path, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn clear_worktree(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET worktree = NULL, updated = ?1 WHERE key = ?2",
            params![now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Forget a worktree path that no longer exists on disk (#349) or that gc
    /// just removed (#554), only while the row still names `path` and the
    /// task rests in a status gc may clean up (`waiting`, `failed`, `done`,
    /// `cancelled`). A task that got a follow-up (`queued`) or that the
    /// scheduler claimed (`running`) in the meantime keeps its path.
    /// Returns whether the row was changed.
    pub fn clear_missing_worktree(&self, key: &str, path: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE tasks SET worktree = NULL, updated = ?1
             WHERE key = ?2 AND worktree = ?3
               AND status IN ('waiting', 'failed', 'done', 'cancelled')",
            params![now_rfc3339(), key, path],
        )?;
        Ok(n > 0)
    }

    /// Backdate a task (tests). A resting task's finish time moves with
    /// `updated`, so the row reads as one that finished then.
    pub fn set_timestamps(&self, key: &str, created: &str, updated: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"UPDATE tasks SET created = ?1, updated = ?2,
                   finished_at = CASE WHEN finished_at = '' THEN '' ELSE ?2 END
               WHERE key = ?3"#,
            params![created, updated, key],
        )?;
        Ok(())
    }

    /// Set the finish time alone (tests).
    pub fn set_finished_at(&self, key: &str, at: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET finished_at = ?1 WHERE key = ?2",
            params![at, key],
        )?;
        Ok(())
    }

    pub fn set_provider_session(
        &self,
        key: &str,
        provider: Option<&str>,
        session: Option<&str>,
    ) -> Result<()> {
        let now = now_rfc3339();
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET provider = ?1, session_id = ?2, updated = ?3 WHERE key = ?4",
            params![provider, session, now, key],
        )?;
        if let (Some(p), Some(s)) = (provider, session) {
            if !p.is_empty() && !s.is_empty() {
                conn.execute(
                    r#"INSERT INTO task_sessions (task_key, provider, session_id, updated)
                       VALUES (?1, ?2, ?3, ?4)
                       ON CONFLICT(task_key, provider) DO UPDATE SET
                         session_id = excluded.session_id,
                         updated = excluded.updated"#,
                    params![key, p, s, now],
                )?;
            }
        } else if let (Some(p), None) = (provider, session) {
            // Forget this provider's session only. Failover passes (None, None)
            // so other providers' ids stay available if we return later.
            if !p.is_empty() {
                conn.execute(
                    "DELETE FROM task_sessions WHERE task_key = ?1 AND provider = ?2",
                    params![key, p],
                )?;
            }
        }
        Ok(())
    }

    /// Session previously recorded for this task on this provider only.
    /// Forget every provider session for `key` so the next run starts fresh
    /// (`atr retry`: resuming made models answer "already done" and stop).
    pub fn clear_task_sessions(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM task_sessions WHERE task_key = ?1",
            params![key],
        )?;
        conn.execute(
            "UPDATE tasks SET session_id = NULL, updated = ?1 WHERE key = ?2",
            params![now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn task_session(&self, key: &str, provider: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT session_id FROM task_sessions WHERE task_key = ?1 AND provider = ?2",
                params![key, provider],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(v)
    }

    pub fn set_handoff(&self, key: &str, handoff: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET handoff = ?1, updated = ?2 WHERE key = ?3",
            params![handoff, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_tried(&self, key: &str, tried: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET tried = ?1, updated = ?2 WHERE key = ?3",
            params![tried, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_stall_retries(&self, key: &str, n: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET stall_retries = ?1, updated = ?2 WHERE key = ?3",
            params![n, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_retry(
        &self,
        key: &str,
        attempt: i64,
        next_at: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET retry_attempt = ?1, retry_next_at = ?2, retry_reason = ?3, updated = ?4 WHERE key = ?5",
            params![
                attempt,
                next_at.unwrap_or(""),
                reason,
                now_rfc3339(),
                key
            ],
        )?;
        Ok(())
    }

    pub fn clear_retry(&self, key: &str) -> Result<()> {
        self.set_retry(key, 0, None, "")
    }

    pub fn set_hold(&self, key: &str, reason: &str, notified: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET hold_reason = ?1, hold_notified = ?2, updated = ?3 WHERE key = ?4",
            params![reason, if notified { 1 } else { 0 }, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn clear_hold(&self, key: &str) -> Result<()> {
        self.set_hold(key, "", false)
    }

    pub fn set_verify_retries(&self, key: &str, n: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET verify_retries = ?1, updated = ?2 WHERE key = ?3",
            params![n, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_protect_tests_skip(&self, key: &str, skip: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET protect_tests_skip = ?1, updated = ?2 WHERE key = ?3",
            params![if skip { 1 } else { 0 }, now_rfc3339(), key],
        )?;
        Ok(())
    }

    /// Store the labels of the task's issue. The pollers call this for every
    /// labelled issue on every pass, so the row is written only when the
    /// labels differ: an unchanged row keeps its `updated` (#246).
    pub fn set_task_labels(&self, key: &str, labels: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"UPDATE tasks SET labels = ?1, updated = ?2
               WHERE key = ?3 AND COALESCE(labels, '') != ?1"#,
            params![labels, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_task_route_reason(&self, key: &str, reason: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET route_reason = ?1, updated = ?2 WHERE key = ?3",
            params![reason, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_run_checklist(&self, run_id: i64, text: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET checklist = ?1 WHERE id = ?2",
            params![text, run_id],
        )?;
        Ok(())
    }

    pub fn run_checklist(&self, run_id: i64) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT checklist FROM runs WHERE id = ?1",
                params![run_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn set_comment_cursor(&self, key: &str, cursor: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET comment_cursor = ?1, updated = ?2 WHERE key = ?3",
            params![cursor, now_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn comment_cursor(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT comment_cursor FROM tasks WHERE key = ?1",
                params![key],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn enqueue_message(&self, key: &str, body: &str, source: &str) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO messages (task_key, body, source, received) VALUES (?1, ?2, ?3, ?4)",
            params![key, body, source, now_rfc3339()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn pending_messages(&self, key: &str) -> Result<Vec<Message>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT id, body, source FROM messages
               WHERE task_key = ?1 AND consumed_by_run IS NULL
               ORDER BY id ASC"#,
        )?;
        let rows = stmt.query_map(params![key], |r| {
            Ok(Message {
                id: r.get(0)?,
                body: r.get(1)?,
                source: r.get(2)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn mark_consumed(&self, ids: &[i64], run_id: i64) -> Result<()> {
        let conn = self.lock();
        for id in ids {
            conn.execute(
                "UPDATE messages SET consumed_by_run = ?1 WHERE id = ?2",
                params![run_id, id],
            )?;
        }
        Ok(())
    }

    /// Bodies of `key`'s messages marked taken by `mark` (a sentinel, not a
    /// run), oldest first (#525: a chat turn the hub moved to another
    /// worker).
    pub fn marked(&self, key: &str, mark: i64) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT body FROM messages
               WHERE task_key = ?1 AND consumed_by_run = ?2
               ORDER BY id ASC"#,
        )?;
        let rows = stmt.query_map(params![key, mark], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn unconsume_run(&self, run_id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE messages SET consumed_by_run = NULL WHERE consumed_by_run = ?1",
            params![run_id],
        )?;
        Ok(())
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        Ok(v)
    }

    /// Every `meta` row whose key starts with `prefix`, as `(rest of the
    /// key, value)`. One read for a whole family of keys.
    pub fn meta_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT key, value FROM meta WHERE substr(key, 1, ?2) = ?1 ORDER BY key")?;
        let rows = stmt.query_map(params![prefix, prefix.chars().count() as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (key, value) = row?;
            out.push((key[prefix.len()..].to_string(), value));
        }
        Ok(out)
    }

    pub fn meta_delete(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Read one `meta` row, compute its new value and write it, in one
    /// `BEGIN IMMEDIATE` transaction: another connection (another process on
    /// the same db file too) cannot write the row in between. `f` returns
    /// `None` to leave the row as it is. Returns what was stored.
    pub fn meta_update(
        &self,
        key: &str,
        f: impl FnOnce(Option<&str>) -> Option<String>,
    ) -> Result<Option<String>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let old: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        let new = f(old.as_deref());
        if let Some(v) = &new {
            tx.execute(
                r#"INSERT INTO meta (key, value) VALUES (?1, ?2)
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
                params![key, v],
            )?;
        }
        tx.commit()?;
        Ok(new.or(old))
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO meta (key, value) VALUES (?1, ?2)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
            params![key, value],
        )?;
        Ok(())
    }

    /// Run a multi-key `meta` read/write sequence inside one `BEGIN IMMEDIATE`
    /// transaction so all updates commit or roll back atomically.
    pub fn meta_tx<T>(&self, f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    pub fn tx_meta_get(tx: &rusqlite::Transaction<'_>, key: &str) -> Result<Option<String>> {
        let v = tx
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        Ok(v)
    }

    pub fn tx_meta_set(tx: &rusqlite::Transaction<'_>, key: &str, value: &str) -> Result<()> {
        tx.execute(
            r#"INSERT INTO meta (key, value) VALUES (?1, ?2)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
            params![key, value],
        )?;
        Ok(())
    }

    pub fn tx_meta_delete(tx: &rusqlite::Transaction<'_>, key: &str) -> Result<()> {
        tx.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn enabled_override(&self, name: &str) -> Result<Option<bool>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT enabled_override FROM provider_state WHERE name = ?1",
                params![name],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        Ok(v.map(|n| n != 0))
    }

    pub fn set_enabled_override(&self, name: &str, enabled: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO provider_state (name, cooldown_until, degraded, enabled_override)
               VALUES (?1, NULL, 0, ?2)
               ON CONFLICT(name) DO UPDATE SET enabled_override = excluded.enabled_override"#,
            params![name, if enabled { 1 } else { 0 }],
        )?;
        Ok(())
    }
}

pub(super) fn delete_refuse_reason_conn(conn: &Connection, key: &str) -> Result<Option<String>> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM tasks WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    match status {
        None => Ok(Some(format!("unknown task {key}"))),
        Some(ref s) if s == "running" => Ok(Some(format!("task {key} is running"))),
        Some(ref s) if !Db::removable_status(s) => Ok(Some(format!(
            "task {key} is {s} (only finished, failed, cancelled, or needs_attention may be removed)"
        ))),
        Some(_) if has_open_run_conn(conn, key)? => Ok(Some(format!("task {key} has an open run"))),
        Some(_) => Ok(None),
    }
}

pub(super) fn delete_task_rows_conn(conn: &Connection, key: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM events WHERE run_id IN (SELECT id FROM runs WHERE task_key = ?1)",
        params![key],
    )?;
    conn.execute(
        "DELETE FROM verify_results WHERE task_key = ?1 OR run_id IN (SELECT id FROM runs WHERE task_key = ?1)",
        params![key],
    )?;
    conn.execute(
        "DELETE FROM usage WHERE run_id IN (SELECT id FROM runs WHERE task_key = ?1)",
        params![key],
    )?;
    conn.execute(
        "DELETE FROM turns WHERE task_key = ?1 OR run_id IN (SELECT id FROM runs WHERE task_key = ?1)",
        params![key],
    )?;
    conn.execute(
        "DELETE FROM shadow_results WHERE task_key = ?1",
        params![key],
    )?;
    conn.execute("DELETE FROM messages WHERE task_key = ?1", params![key])?;
    conn.execute(
        "DELETE FROM task_sessions WHERE task_key = ?1",
        params![key],
    )?;
    conn.execute("DELETE FROM runs WHERE task_key = ?1", params![key])?;
    conn.execute("DELETE FROM idempotency WHERE task_key = ?1", params![key])?;
    conn.execute("DELETE FROM pool_slots WHERE task_key = ?1", params![key])?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![crate::target_branch::meta_key(key)],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![crate::proof_credit::used_key(key)],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![crate::proof_credit::stale_key(key)],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![super::pool::slot_released_key(key)],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![crate::notify::class_meta_key(key)],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![format!("hub_held:{key}")],
    )?;
    conn.execute(
        "DELETE FROM meta WHERE key = ?1",
        params![alloc_claim_key(key)],
    )?;
    conn.execute("DELETE FROM tasks WHERE key = ?1", params![key])?;
    Ok(())
}

#[cfg(test)]
mod conflict_tests {
    use super::*;

    #[test]
    fn a_claim_with_no_task_row_past_the_grace_period_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let keys = vec!["task-a".to_string(), "task-b".to_string()];
        let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);

        // A live claim is skipped: the next candidate is handed out.
        assert_eq!(
            db.claim_allocated_key_at(&keys, t0).unwrap().as_deref(),
            Some("task-a")
        );
        let soon = t0 + SignedDuration::from_mins(5);
        assert_eq!(
            db.claim_allocated_key_at(&keys, soon).unwrap().as_deref(),
            Some("task-b")
        );

        // Past the grace period, a claim with no task row (a crash between
        // the claim and the insert) is reused and its time is renewed.
        let late = t0 + ALLOC_CLAIM_GRACE + SignedDuration::from_secs(1);
        assert_eq!(
            db.claim_allocated_key_at(&keys, late).unwrap().as_deref(),
            Some("task-a")
        );
        assert_eq!(
            db.meta_get("alloc:task-a").unwrap().as_deref(),
            Some(crate::rfc3339::millis(late).as_str())
        );

        // A legacy `1` claim counts as stale; a key with a task row never is.
        db.meta_set("alloc:task-c", "1").unwrap();
        db.upsert_task("task-d", "/repo", None).unwrap();
        db.meta_set("alloc:task-d", "1").unwrap();
        let more = vec!["task-d".to_string(), "task-c".to_string()];
        assert_eq!(
            db.claim_allocated_key_at(&more, late).unwrap().as_deref(),
            Some("task-c")
        );
    }

    #[test]
    fn is_key_conflict_matches_only_meta_key_uniqueness() {
        let pk = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY),
            Some("UNIQUE constraint failed: meta.key".into()),
        );
        assert!(is_key_conflict(&pk));

        let uniq = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE),
            Some("UNIQUE constraint failed: meta.key".into()),
        );
        assert!(is_key_conflict(&uniq));

        let other_table = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY),
            Some("UNIQUE constraint failed: tasks.key".into()),
        );
        assert!(!is_key_conflict(&other_table));

        let not_null = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_NOTNULL),
            Some("NOT NULL constraint failed: meta.value".into()),
        );
        assert!(!is_key_conflict(&not_null));

        let check = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_CHECK),
            Some("CHECK constraint failed".into()),
        );
        assert!(!is_key_conflict(&check));

        // Real SQLite errors against the actual meta table.
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let conn = db.lock();
        conn.execute("INSERT INTO meta (key, value) VALUES ('alloc:k', '1')", [])
            .unwrap();
        let dup_err = conn
            .execute("INSERT INTO meta (key, value) VALUES ('alloc:k', '1')", [])
            .unwrap_err();
        assert!(is_key_conflict(&dup_err), "{dup_err:?}");
        let null_err = conn
            .execute(
                "INSERT INTO meta (key, value) VALUES ('alloc:k2', NULL)",
                [],
            )
            .unwrap_err();
        assert!(!is_key_conflict(&null_err), "{null_err:?}");
    }
}

use super::*;

/// Attempts [`read_start_token_retrying`] makes, and the pause between them.
const START_TOKEN_ATTEMPTS: u32 = 4;
const START_TOKEN_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(25);

/// Read a just-spawned process's start token, retrying a few quick times so
/// a transient `ps` or `/proc` failure does not store the run as tokenless
/// (#556). Stops at once when the PID is gone.
fn read_start_token_retrying(pid: i64) -> Option<String> {
    read_start_token_with(pid, crate::owner::process_start_token)
}

pub(super) fn read_start_token_with(
    pid: i64,
    mut read: impl FnMut(i64) -> Option<String>,
) -> Option<String> {
    for attempt in 0..START_TOKEN_ATTEMPTS {
        if attempt > 0 {
            if !super::pid_alive(pid) {
                return None;
            }
            std::thread::sleep(START_TOKEN_RETRY_PAUSE);
        }
        if let Some(tok) = read(pid).filter(|t| !t.is_empty()) {
            return Some(tok);
        }
    }
    None
}

/// Runs history cleanup may drop: ended before `?1`, and not part of the
/// current wall-clock window of a task that can still start without a new
/// turn (queued, running, held, failed, needs attention), so the kill-switch
/// spend and turn totals (#665) survive `run_retention` and
/// `atr gc --history-older-than`. A finished (`waiting`) or cancelled task's
/// next start comes with a new turn, which opens a new window anyway.
const PRUNABLE_RUN: &str = "ended IS NOT NULL AND ended < ?1 AND NOT EXISTS (
    SELECT 1 FROM tasks t WHERE t.key = runs.task_key
    AND t.status NOT IN ('waiting', 'done', 'cancelled')
    AND runs.started >= t.clock_started)";

impl Db {
    /// Keep-warm: (provider, ended, input + cache_read + cache_write) of the
    /// task's last finished run.
    pub fn keepwarm_last_run(&self, key: &str) -> Result<Option<(String, String, u64)>> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT r.provider, r.ended, COALESCE(u.input + u.cache_read + u.cache_write, 0)
                 FROM runs r LEFT JOIN usage u ON u.run_id = r.id
                 WHERE r.task_key = ?1 AND r.ended IS NOT NULL ORDER BY r.id DESC LIMIT 1",
                params![key],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?.max(0) as u64,
                    ))
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Keep-warm pings for (task, provider, session) at or after `since`.
    pub fn keepwarm_since(
        &self,
        key: &str,
        provider: &str,
        session: &str,
        since: &str,
    ) -> Result<KeepWarmSince> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT at, ok, warm FROM keepwarm_pings
             WHERE task_key = ?1 AND provider = ?2 AND session_id = ?3
             ORDER BY id",
        )?;
        let since_ts = crate::rfc3339::parse(since);
        let mut out = KeepWarmSince::default();
        let rows = stmt.query_map(params![key, provider, session], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)? != 0,
            ))
        })?;
        for row in rows {
            let (at, ok, warm) = row?;
            let after = match (crate::rfc3339::parse(&at), since_ts) {
                (Some(a), Some(s)) => a >= s,
                _ => at.as_str() >= since,
            };
            if !after {
                continue;
            }
            out.count += 1;
            out.last_at = Some(at);
            out.last_cold = !(ok && warm);
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_keepwarm_ping(
        &self,
        key: &str,
        provider: &str,
        session: &str,
        ok: bool,
        warm: bool,
        usage: &crate::providers::UsageNumbers,
        note: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO keepwarm_pings
               (task_key, provider, session_id, at, ok, warm, input, output, cache_read, cache_write, cost_usd, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                key,
                provider,
                session,
                now_rfc3339(),
                ok as i64,
                warm as i64,
                usage.input as i64,
                usage.output as i64,
                usage.cache_read as i64,
                usage.cache_write as i64,
                usage.cost_usd,
                note
            ],
        )?;
        Ok(())
    }

    /// Model recorded on the latest run for this task and provider.
    pub fn latest_run_model(&self, task_key: &str, provider: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                r#"SELECT model FROM runs
                   WHERE task_key = ?1 AND provider = ?2
                   ORDER BY id DESC LIMIT 1"#,
                params![task_key, provider],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v.filter(|s| !s.is_empty()))
    }

    pub fn start_run(&self, task_key: &str, provider: &str, model: &str) -> Result<i64> {
        let owner = crate::owner::current();
        self.start_run_as(task_key, provider, model, Some(&owner))
    }

    /// Insert an open run, optionally stamped with `owner` (None = unowned /
    /// leftover from a dead process or a pre-owner schema).
    pub fn start_run_as(
        &self,
        task_key: &str,
        provider: &str,
        model: &str,
        owner: Option<&crate::owner::OwnerId>,
    ) -> Result<i64> {
        let now = now_rfc3339();
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO runs (task_key, provider, model, started, last_event_at,
                                 owner_pid, owner_started)
               VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)"#,
            params![
                task_key,
                provider,
                model,
                now,
                owner.map(|o| o.pid),
                owner.map(|o| o.started.as_str()),
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Claim a provider slot and start a run in one write-locked transaction
    /// so two processes cannot both pass `max_parallel`. Counts only open
    /// runs whose owner is still alive. Interactive TUI turns count.
    pub fn try_start_run(
        &self,
        task_key: &str,
        provider: &str,
        model: &str,
        max_parallel: u32,
    ) -> Result<Option<i64>> {
        self.try_start_run_as(task_key, provider, model, max_parallel, "")
    }

    /// [`Self::try_start_run`] for an assistant run of roster bot `bot`
    /// (#673; `''` = the default assistant). The bot is written in the same
    /// insert, so a run never exists without the bot it runs as.
    pub fn try_start_run_as(
        &self,
        task_key: &str,
        provider: &str,
        model: &str,
        max_parallel: u32,
        bot: &str,
    ) -> Result<Option<i64>> {
        let owner = crate::owner::current();
        let now = now_rfc3339();
        let cap = max_parallel.max(1);
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let live = count_live_provider_runs_locked(&tx, provider)?;
        if live >= cap {
            return Ok(None);
        }
        tx.execute(
            r#"INSERT INTO runs (task_key, provider, model, started, last_event_at,
                                 owner_pid, owner_started, bot)
               VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7)"#,
            params![
                task_key,
                provider,
                model,
                now,
                owner.pid,
                owner.started.as_str(),
                bot,
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Some(id))
    }

    /// Record the spawned child/agent PID together with its OS start token so
    /// orphan cleanup and liveness checks survive PID reuse (#556).
    pub fn set_run_pid(&self, run_id: i64, pid: u32) -> Result<()> {
        // Capture outside the DB mutex (`ps` runs on macOS).
        let started = read_start_token_retrying(i64::from(pid));
        self.set_run_pid_with_token(run_id, pid, started.as_deref())
    }

    /// Fill in `pid_started` for an open run whose token read failed at
    /// record time (#556). Only for a PID this process spawned and still
    /// holds unwaited (its in-flight child), so the PID cannot have been
    /// reused. True when the row was filled.
    pub fn backfill_run_pid_token(&self, run_id: i64, pid: u32) -> Result<bool> {
        if pid == 0 {
            return Ok(false);
        }
        let missing = {
            let conn = self.lock();
            conn.query_row(
                "SELECT 1 FROM runs
                 WHERE id = ?1 AND pid = ?2 AND ended IS NULL
                   AND (pid_started IS NULL OR pid_started = '')",
                params![run_id, i64::from(pid)],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        };
        if !missing {
            return Ok(false);
        }
        // Read outside the DB mutex (`ps` runs on macOS).
        let Some(tok) = crate::owner::process_start_token(i64::from(pid)) else {
            return Ok(false);
        };
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE runs SET pid_started = ?1
             WHERE id = ?2 AND pid = ?3 AND ended IS NULL
               AND (pid_started IS NULL OR pid_started = '')",
            params![tok, run_id, i64::from(pid)],
        )?;
        Ok(n > 0)
    }

    /// Record a run's child PID with an explicit start token (`None` leaves
    /// `pid_started` NULL, matching a migrated legacy row).
    pub fn set_run_pid_with_token(
        &self,
        run_id: i64,
        pid: u32,
        started: Option<&str>,
    ) -> Result<()> {
        let started = started.filter(|s| !s.is_empty());
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET pid = ?1, pid_started = ?2 WHERE id = ?3",
            params![i64::from(pid), started, run_id],
        )?;
        Ok(())
    }

    pub fn touch_run(&self, run_id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET last_event_at = ?1 WHERE id = ?2",
            params![now_rfc3339(), run_id],
        )?;
        Ok(())
    }

    pub fn set_run_session(&self, run_id: i64, session: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET session_id = ?1 WHERE id = ?2",
            params![session, run_id],
        )?;
        Ok(())
    }

    pub fn set_run_model(&self, run_id: i64, model: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET model = ?1 WHERE id = ?2 AND (model IS NULL OR model = '')",
            params![model, run_id],
        )?;
        Ok(())
    }

    pub fn set_run_handoff(&self, run_id: i64, handoff: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET handoff = ?1 WHERE id = ?2",
            params![handoff, run_id],
        )?;
        Ok(())
    }

    pub fn set_run_prefix_hash(&self, run_id: i64, hash: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET prefix_hash = ?1 WHERE id = ?2",
            params![hash, run_id],
        )?;
        Ok(())
    }

    pub fn set_run_cache_sig(&self, run_id: i64, sig: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET cache_sig = ?1 WHERE id = ?2",
            params![sig, run_id],
        )?;
        Ok(())
    }

    pub fn set_run_cache_classification(
        &self,
        run_id: i64,
        class: &str,
        reason: &str,
        idle_secs: Option<i64>,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET cache_class = ?1, cache_reason = ?2, cache_idle_secs = ?3 WHERE id = ?4",
            params![class, reason, idle_secs, run_id],
        )?;
        Ok(())
    }

    /// Most recent finished run for `(session, provider)` before `except_run`.
    pub fn last_session_run(
        &self,
        session: &str,
        provider: &str,
        except_run: i64,
    ) -> Result<Option<PriorSessionRun>> {
        let conn = self.lock();
        let row = conn
            .query_row(
                r#"SELECT id, ended, model, prefix_hash, cache_sig, outcome
                   FROM runs
                   WHERE session_id = ?1 AND provider = ?2 AND id != ?3
                     AND ended IS NOT NULL
                   ORDER BY id DESC LIMIT 1"#,
                params![session, provider, except_run],
                |r| {
                    Ok(PriorSessionRun {
                        id: r.get(0)?,
                        ended: r.get(1)?,
                        model: r.get(2)?,
                        prefix_hash: r.get(3)?,
                        cache_sig: r.get(4)?,
                        outcome: r.get(5)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Latest warm keep-warm ping timestamp at or after `since` for `(task, provider, session)`.
    pub fn last_warm_keepwarm_ping(
        &self,
        key: &str,
        provider: &str,
        session: &str,
        since: &str,
    ) -> Result<Option<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT at FROM keepwarm_pings
             WHERE task_key = ?1 AND provider = ?2 AND session_id = ?3
               AND ok = 1 AND warm = 1
             ORDER BY id DESC",
        )?;
        let since_ts = crate::rfc3339::parse(since);
        let rows = stmt.query_map(params![key, provider, session], |r| r.get::<_, String>(0))?;
        for row in rows {
            let at = row?;
            let after = match (crate::rfc3339::parse(&at), since_ts) {
                (Some(a), Some(s)) => a >= s,
                _ => at.as_str() >= since,
            };
            if after {
                return Ok(Some(at));
            }
        }
        Ok(None)
    }

    /// Finished runs started at or after `since` (RFC 3339 UTC) for 24h doctor cache checks.
    pub fn cache_miss_runs_since(
        &self,
        since: &str,
    ) -> Result<Vec<crate::cache_miss::CacheRunRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT provider, cache_class, cache_reason, cache_idle_secs
               FROM runs
               WHERE ended IS NOT NULL AND started >= ?1
               ORDER BY id"#,
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(crate::cache_miss::CacheRunRow {
                provider: r.get(0)?,
                cache_class: r.get(1)?,
                cache_reason: r.get(2)?,
                cache_idle_secs: r.get(3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Finished runs within calendar-day range `from_day..=to_day` in `tz`, optionally filtered by repo.
    pub fn cache_miss_runs_range(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
        repo_paths: Option<&[String]>,
        cutoff: Option<Timestamp>,
    ) -> Result<Vec<crate::cache_miss::CacheRunRow>> {
        let since = format!("{from_day}T00:00:00Z");
        let until = format!("{to_day}T00:00:00Z");
        let since = crate::tz::DisplayTz::parse_utc(&since)
            .map(|t| t - SignedDuration::from_hours(24))
            .map(crate::rfc3339::secs)
            .unwrap_or(since);
        let until = crate::tz::DisplayTz::parse_utc(&until)
            .map(|t| t + SignedDuration::from_hours(48))
            .map(crate::rfc3339::secs)
            .unwrap_or(until);
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT r.provider, r.started, r.cache_class, r.cache_reason, r.cache_idle_secs, t.repo
               FROM runs r
               LEFT JOIN tasks t ON t.key = r.task_key
               WHERE r.ended IS NOT NULL AND r.started >= ?1 AND r.started < ?2
               ORDER BY r.id"#,
        )?;
        let rows = stmt.query_map(params![since, until], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (provider, started, cache_class, cache_reason, cache_idle_secs, task_repo) = row?;
            if let Some(want) = repo_paths {
                let keep = task_repo.as_deref().is_some_and(|p| {
                    want.iter().any(|w| {
                        p == w
                            || std::path::Path::new(p).file_name()
                                == std::path::Path::new(w).file_name()
                    })
                });
                if !keep {
                    continue;
                }
            }
            let at = crate::tz::DisplayTz::parse_utc(&started);
            if cutoff.is_some_and(|c| at.is_some_and(|t| t < c)) {
                continue;
            }
            let day = at
                .map(|t| tz.day(t))
                .unwrap_or_else(|| started.chars().take(10).collect());
            if day.as_str() < from_day || day.as_str() > to_day {
                continue;
            }
            out.push(crate::cache_miss::CacheRunRow {
                provider,
                cache_class,
                cache_reason,
                cache_idle_secs,
            });
        }
        Ok(out)
    }

    pub fn last_prefix_hash(
        &self,
        session: &str,
        provider: &str,
        except_run: i64,
    ) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                r#"SELECT prefix_hash FROM runs
                   WHERE session_id = ?1 AND provider = ?2 AND id != ?3
                     AND prefix_hash IS NOT NULL AND prefix_hash != ''
                   ORDER BY id DESC LIMIT 1"#,
                params![session, provider, except_run],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn session_prefix_changed(&self, key: &str) -> Result<bool> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            r#"SELECT COUNT(*) FROM (
                   SELECT session_id FROM runs
                   WHERE task_key = ?1 AND session_id IS NOT NULL
                     AND prefix_hash IS NOT NULL AND prefix_hash != ''
                   GROUP BY session_id
                   HAVING COUNT(DISTINCT prefix_hash) > 1
               )"#,
            params![key],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn set_run_times(&self, run_id: i64, started: &str, ended: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET started = ?1, ended = ?2 WHERE id = ?3",
            params![started, ended, run_id],
        )?;
        Ok(())
    }

    pub fn insert_event_at(
        &self,
        run_id: i64,
        kind: &str,
        raw: &str,
        recorded: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO events (run_id, recorded, kind, raw_json) VALUES (?1, ?2, ?3, ?4)",
            params![run_id, recorded, kind, raw],
        )?;
        Ok(())
    }

    pub fn prune_events(&self, before: &str, dry_run: bool) -> Result<u64> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE recorded < ?1",
            params![before],
            |r| r.get(0),
        )?;
        if !dry_run && n > 0 {
            conn.execute("DELETE FROM events WHERE recorded < ?1", params![before])?;
        }
        Ok(n as u64)
    }

    pub fn prune_runs(&self, before: &str, dry_run: bool) -> Result<u64> {
        let conn = self.lock();
        if dry_run {
            let n: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM runs WHERE {PRUNABLE_RUN}"),
                params![before],
                |r| r.get(0),
            )?;
            return Ok(n as u64);
        }
        // `usage` rows intentionally survive `prune_runs` even though `usage.run_id`
        // declares `FOREIGN KEY(run_id) REFERENCES runs(id)`. Disable FK checks
        // outside the transaction and unconditionally restore via `ForeignKeysOff`.
        let mut fk = ForeignKeysOff::new(conn)?;
        let tx =
            fk.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let n: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM runs WHERE {PRUNABLE_RUN}"),
            params![before],
            |r| r.get(0),
        )?;
        if n > 0 {
            tx.execute(
                &format!(
                    "DELETE FROM events WHERE run_id IN (SELECT id FROM runs WHERE {PRUNABLE_RUN})"
                ),
                params![before],
            )?;
            tx.execute(
                &format!(
                    "DELETE FROM turns WHERE run_id IN (SELECT id FROM runs WHERE {PRUNABLE_RUN})"
                ),
                params![before],
            )?;
            tx.execute(
                &format!("DELETE FROM verify_results WHERE run_id IN (SELECT id FROM runs WHERE {PRUNABLE_RUN})"),
                params![before],
            )?;
            tx.execute(
                &format!("DELETE FROM runs WHERE {PRUNABLE_RUN}"),
                params![before],
            )?;
        }
        tx.commit()?;
        Ok(n as u64)
    }

    pub fn insert_event(&self, run_id: i64, kind: &str, raw: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO events (run_id, recorded, kind, raw_json) VALUES (?1, ?2, ?3, ?4)",
            params![run_id, now_rfc3339(), kind, raw],
        )?;
        Ok(())
    }

    pub fn events_for_run(&self, run_id: i64) -> Result<Vec<EventRow>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT run_id, kind, raw_json FROM events WHERE run_id = ?1 ORDER BY id")?;
        let rows = stmt.query_map(params![run_id], row_to_event)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn events_for_task(&self, key: &str) -> Result<Vec<EventRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT e.run_id, e.kind, e.raw_json FROM events e
               JOIN runs r ON r.id = e.run_id
               WHERE r.task_key = ?1
               ORDER BY e.id"#,
        )?;
        let rows = stmt.query_map(params![key], row_to_event)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn all_messages(&self, key: &str) -> Result<Vec<Message>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT id, body, source FROM messages
               WHERE task_key = ?1 ORDER BY id ASC"#,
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

    /// Messages a run consumed (its prompt), oldest first.
    pub fn messages_for_run(&self, run_id: i64) -> Result<Vec<Message>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT id, body, source FROM messages
               WHERE consumed_by_run = ?1 ORDER BY id ASC"#,
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(Message {
                id: r.get(0)?,
                body: r.get(1)?,
                source: r.get(2)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn finish_run(&self, run_id: i64, outcome: &str, exit_code: Option<i32>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET ended = ?1, outcome = ?2, exit_code = ?3 WHERE id = ?4",
            params![now_rfc3339(), outcome, exit_code, run_id],
        )?;
        Ok(())
    }

    /// [`Db::finish_run`] for a run that has no outcome yet. False when the
    /// run already ended: the outcome it has is kept.
    pub fn finish_run_if_open(
        &self,
        run_id: i64,
        outcome: &str,
        exit_code: Option<i32>,
    ) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE runs SET ended = ?1, outcome = ?2, exit_code = ?3
             WHERE id = ?4 AND ended IS NULL AND outcome IS NULL",
            params![now_rfc3339(), outcome, exit_code, run_id],
        )?;
        Ok(n > 0)
    }

    /// Agent turns this run has taken so far (#665).
    /// The run's turns raised to `turns`; never lowered, so the turn cap a
    /// Grok run is charged as it starts (#667) stays.
    pub fn set_run_turns(&self, run_id: i64, turns: u64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET turns = MAX(turns, ?1) WHERE id = ?2",
            params![i64::try_from(turns).unwrap_or(i64::MAX), run_id],
        )?;
        Ok(())
    }

    /// Drop the turns charged to a run whose CLI never started (no pid was
    /// stored: the spawn failed). True when a charge was dropped (#667).
    pub fn uncharge_unspawned_run(&self, run_id: i64) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE runs SET turns = 0 WHERE id = ?1 AND turns > 0
             AND (pid IS NULL OR pid = 0)",
            params![run_id],
        )?;
        Ok(n > 0)
    }

    /// A run that used tokens but reported no turns counts as one turn.
    pub fn ensure_run_turn(&self, run_id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET turns = 1 WHERE id = ?1 AND turns = 0
             AND EXISTS (SELECT 1 FROM usage u WHERE u.run_id = ?1
                         AND u.input + u.output + u.cache_read > 0)",
            params![run_id],
        )?;
        Ok(())
    }

    /// The loop cutoff's record of a finished run: its failure signature
    /// (empty = it did not fail) and work-tree fingerprint (#665).
    pub fn set_run_failure(
        &self,
        run_id: i64,
        signature: &str,
        progress: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET failure_sig = ?1, progress = ?2 WHERE id = ?3",
            params![signature, progress, run_id],
        )?;
        Ok(())
    }

    /// What a task has spent since its wall clock last started (#665):
    /// input + output tokens, reported cost and turns, over every run,
    /// resume and provider of the task.
    pub fn task_spend(&self, key: &str) -> Result<crate::kill_switch::Totals> {
        let conn = self.lock();
        let (tokens, cost, turns) = conn.query_row(
            "SELECT COALESCE(SUM(u.input + u.output), 0), COALESCE(SUM(u.cost_usd), 0.0),
                    COALESCE(SUM(r.turns), 0)
             FROM runs r JOIN tasks t ON t.key = r.task_key
             LEFT JOIN usage u ON u.run_id = r.id
             WHERE r.task_key = ?1 AND r.started >= t.clock_started",
            params![key],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )?;
        Ok(crate::kill_switch::Totals {
            tokens: u64::try_from(tokens).unwrap_or(0),
            cost_usd: cost,
            turns: u64::try_from(turns).unwrap_or(0),
        })
    }

    /// The task's classified runs since its wall clock last started, newest
    /// first, leaving out `except` (the run being judged).
    pub fn past_failures(
        &self,
        key: &str,
        except: Option<i64>,
        limit: usize,
    ) -> Result<Vec<crate::kill_switch::PastRun>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT r.failure_sig, r.progress, r.provider, r.session_id
             FROM runs r JOIN tasks t ON t.key = r.task_key
             WHERE r.task_key = ?1 AND r.started >= t.clock_started
               AND r.failure_sig IS NOT NULL AND r.id != ?2
             ORDER BY r.id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                key,
                except.unwrap_or(-1),
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| {
                Ok(crate::kill_switch::PastRun {
                    signature: r.get::<_, String>(0)?,
                    progress: r.get::<_, Option<String>>(1)?,
                    session: crate::kill_switch::session_identity(
                        &r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?.as_deref(),
                    ),
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn set_run_outcome(&self, run_id: i64, outcome: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET outcome = ?1 WHERE id = ?2",
            params![outcome, run_id],
        )?;
        Ok(())
    }

    /// [`Self::set_run_outcome`], only while the run is still its task's
    /// newest: another process may have started one since it was read. `true`
    /// when it was set.
    pub fn set_latest_run_outcome(&self, run_id: i64, outcome: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE runs SET outcome = ?1 WHERE id = ?2
             AND id = (SELECT MAX(r.id) FROM runs r WHERE r.task_key = runs.task_key)",
            params![outcome, run_id],
        )?;
        Ok(n > 0)
    }

    pub fn open_runs(&self) -> Result<Vec<RunRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT} FROM runs WHERE ended IS NULL"
        ))?;
        let rows = stmt.query_map([], row_to_run)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn list_runs(&self, key: Option<&str>) -> Result<Vec<RunRow>> {
        let conn = self.lock();
        if let Some(key) = key {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_SELECT} FROM runs WHERE task_key = ?1 ORDER BY id"
            ))?;
            let rows = stmt.query_map(params![key], row_to_run)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT} FROM runs ORDER BY id DESC LIMIT 50"
        ))?;
        let rows = stmt.query_map([], row_to_run)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Latest run per `task_key` in a single query (avoids N+1 on `/status` and `/dashboard.json`).
    pub fn latest_runs_by_task(&self) -> Result<std::collections::HashMap<String, RunRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {RUN_SELECT} FROM runs \
             WHERE id IN (SELECT MAX(id) FROM runs GROUP BY task_key)"
        ))?;
        let rows = stmt.query_map([], row_to_run)?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let r = row?;
            map.insert(r.task_key.clone(), r);
        }
        Ok(map)
    }

    pub fn start_turn(&self, run_id: i64, task_key: &str) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO turns (run_id, task_key, started) VALUES (?1, ?2, ?3)",
            params![run_id, task_key, now_rfc3339()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_turn(&self, turn_id: i64, outcome: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE turns SET ended = ?1, outcome = ?2 WHERE id = ?3",
            params![now_rfc3339(), outcome, turn_id],
        )?;
        Ok(())
    }

    pub fn runnable_keys(&self) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT DISTINCT t.key FROM tasks t
               WHERE t.status IN ('queued', 'waiting')
                 AND EXISTS (
                   SELECT 1 FROM messages m
                   WHERE m.task_key = t.key AND m.consumed_by_run IS NULL
                 )
               ORDER BY t.updated ASC"#,
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Unfinished run row — the live CLI (or its post-processing) still owns the task.
    pub fn open_run_for_task(&self, key: &str) -> Result<Option<i64>> {
        let conn = self.lock();
        let id = conn
            .query_row(
                "SELECT id FROM runs WHERE task_key = ?1 AND outcome IS NULL ORDER BY id DESC LIMIT 1",
                params![key],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(id)
    }

    pub fn task_is_running(&self, key: &str) -> Result<bool> {
        let conn = self.lock();
        let status: Option<String> = conn
            .query_row(
                "SELECT status FROM tasks WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(matches!(status.as_deref(), Some("running")))
    }

    /// Restart the per-task wall clock: only runs started from now on count
    /// toward `task_timeout`.
    pub fn restart_task_clock(&self, key: &str) -> Result<()> {
        let conn = self.lock();
        let now = now_rfc3339();
        conn.execute(
            "UPDATE tasks SET clock_started = ?1, updated = ?1 WHERE key = ?2",
            params![now, key],
        )?;
        Ok(())
    }

    /// Start of the current wall-clock window: the first run started at or
    /// after the task's `clock_started` (all runs when it was never reset).
    pub fn wall_clock_started(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT MIN(r.started) FROM runs r JOIN tasks t ON t.key = r.task_key
                 WHERE r.task_key = ?1 AND r.started >= t.clock_started",
                params![key],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn first_run_started(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT MIN(started) FROM runs WHERE task_key = ?1",
                params![key],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }
    pub fn run_outcome(&self, run_id: i64) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT outcome FROM runs WHERE id = ?1",
                params![run_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn finished_run_count(&self, key: &str) -> Result<i64> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM runs WHERE task_key = ?1 AND ended IS NOT NULL",
            params![key],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// Finished runs that ended cleanly for this task+session (a proof lane's
    /// verdict outcome, #685, is a clean end too). Used so a session's
    /// cold first run (including after stalls) does not trip the low-cache warn.
    pub fn successful_session_runs(&self, key: &str, session: &str) -> Result<i64> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            r#"SELECT COUNT(*) FROM runs
               WHERE task_key = ?1 AND session_id = ?2
                 AND ended IS NOT NULL
                 AND outcome IN ('success', 'proof_failed', 'proof_flaky', 'not_proven')"#,
            params![key, session],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    pub fn run_by_id(&self, run_id: i64) -> Result<Option<RunRow>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                &format!("SELECT {RUN_SELECT} FROM runs WHERE id = ?1"),
                params![run_id],
                row_to_run,
            )
            .optional()?;
        Ok(v)
    }

    pub fn insert_shadow_result(&self, r: &ShadowResult) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO shadow_results (
                   task_key, run_id, provider, outcome, duration_ms, input, output,
                   cache_read, cache_write, cost_usd, cache_hit, tests, diff, diffstat,
                   verify, recorded
               ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"#,
            params![
                r.task_key,
                r.run_id,
                r.provider,
                r.outcome,
                r.duration_ms,
                r.input,
                r.output,
                r.cache_read,
                r.cache_write,
                r.cost_usd,
                r.cache_hit,
                r.tests,
                r.diff,
                r.diffstat,
                r.verify,
                r.recorded
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_shadow_results(&self, since: Option<&str>) -> Result<Vec<ShadowResult>> {
        let conn = self.lock();
        let sql = r#"SELECT task_key, run_id, provider, outcome, duration_ms, input, output,
                            cache_read, cache_write, cost_usd, cache_hit, tests, diff,
                            COALESCE(diffstat, ''), COALESCE(verify, ''), recorded
                     FROM shadow_results
                     WHERE (?1 IS NULL OR recorded >= ?1)
                     ORDER BY id"#;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(ShadowResult {
                task_key: r.get(0)?,
                run_id: r.get(1)?,
                provider: r.get(2)?,
                outcome: r.get(3)?,
                duration_ms: r.get(4)?,
                input: r.get(5)?,
                output: r.get(6)?,
                cache_read: r.get(7)?,
                cache_write: r.get(8)?,
                cost_usd: r.get(9)?,
                cache_hit: r.get(10)?,
                tests: r.get(11)?,
                diff: r.get(12)?,
                diffstat: r.get(13)?,
                verify: r.get(14)?,
                recorded: r.get(15)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn insert_verify_check(&self, run_id: i64, key: &str, c: &VerifyCheck) -> Result<i64> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO verify_results (
                   run_id, task_key, command, passed, exit_code, duration_ms, output, recorded
               ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            params![
                run_id,
                key,
                c.command,
                if c.passed { 1 } else { 0 },
                c.exit_code,
                c.duration_ms,
                c.output,
                c.recorded
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn verify_checks_for_run(&self, run_id: i64) -> Result<Vec<VerifyCheck>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT command, passed, exit_code, duration_ms, output, recorded
               FROM verify_results WHERE run_id = ?1 ORDER BY id"#,
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(VerifyCheck {
                command: r.get(0)?,
                passed: r.get::<_, i64>(1)? != 0,
                exit_code: r.get(2)?,
                duration_ms: r.get(3)?,
                output: r.get(4)?,
                recorded: r.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn verify_summary_for_run(&self, run_id: i64) -> Result<String> {
        Ok(crate::verify::format_checks(
            &self.verify_checks_for_run(run_id)?,
        ))
    }

    pub fn runs_on_day(&self, tz: &crate::tz::DisplayTz, day: &str) -> Result<Vec<RunRow>> {
        let conn = self.lock();
        let mut out = Vec::new();
        if let Ok(d) = day.parse::<jiff::civil::Date>() {
            // +/- 1 day in UTC safely brackets any local calendar date worldwide.
            let lo = d
                .yesterday()
                .map(|x| format!("{x}T00:00:00Z"))
                .unwrap_or_default();
            let hi = d
                .tomorrow()
                .and_then(|x| x.tomorrow())
                .map(|x| format!("{x}T00:00:00Z"))
                .unwrap_or_else(|_| "9999-12-31T23:59:59Z".into());
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_SELECT} FROM runs WHERE ended IS NOT NULL AND started >= ?1 AND started < ?2"
            ))?;
            let rows = stmt.query_map(params![lo, hi], row_to_run)?;
            for r in rows {
                let r = r?;
                if let Some(t) = crate::tz::DisplayTz::parse_utc(&r.started) {
                    if tz.day(t) == day {
                        out.push(r);
                    }
                }
            }
        } else {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_SELECT} FROM runs WHERE ended IS NOT NULL"
            ))?;
            let rows = stmt.query_map([], row_to_run)?;
            for r in rows {
                let r = r?;
                if let Some(t) = crate::tz::DisplayTz::parse_utc(&r.started) {
                    if tz.day(t) == day {
                        out.push(r);
                    }
                }
            }
        }
        Ok(out)
    }
}

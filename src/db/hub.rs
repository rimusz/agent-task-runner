use super::*;

/// Quota samples are kept this long.
pub const QUOTA_SAMPLE_KEEP_DAYS: i64 = 35;
/// A reading is written again after this long even when it has not changed.
pub const QUOTA_SAMPLE_EVERY_SECS: i64 = 3600;

impl Db {
    /// Record quota readings taken at `now` (#318): a reading is written
    /// when its whole-number % differs from the newest sample of the same
    /// worker, provider and window, or when that sample is an hour old.
    /// Samples older than 35 days are dropped. Returns how many were written.
    pub fn hub_record_quota_samples(
        &self,
        readings: &[QuotaSample],
        now: jiff::Timestamp,
    ) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let mut written = 0;
        for r in readings {
            let last: Option<(f64, String)> = tx
                .query_row(
                    "SELECT pct, at FROM hub_quota_samples
                     WHERE worker = ?1 AND provider = ?2 AND metric = ?3
                     ORDER BY at DESC LIMIT 1",
                    params![r.worker, r.provider, r.metric],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let due = match last {
                None => true,
                Some((pct, at)) => {
                    pct.round() != r.pct.round()
                        || crate::rfc3339::parse(&at)
                            .map(|t| (now - t).as_secs() >= QUOTA_SAMPLE_EVERY_SECS)
                            .unwrap_or(true)
                }
            };
            if due {
                tx.execute(
                    "INSERT INTO hub_quota_samples (worker, provider, metric, pct, resets_at, at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![r.worker, r.provider, r.metric, r.pct, r.resets_at, r.at],
                )?;
                written += 1;
            }
        }
        let cutoff = now - jiff::SignedDuration::from_hours(24 * QUOTA_SAMPLE_KEEP_DAYS);
        tx.execute(
            "DELETE FROM hub_quota_samples WHERE at < ?1",
            params![crate::rfc3339::millis(cutoff)],
        )?;
        tx.commit()?;
        Ok(written)
    }

    /// Samples taken at or after `since` (RFC 3339), oldest first.
    pub fn hub_quota_samples_since(&self, since: &str) -> Result<Vec<QuotaSample>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT worker, provider, metric, pct, resets_at, at FROM hub_quota_samples
             WHERE at >= ?1 ORDER BY at, rowid",
        )?;
        let rows = st.query_map(params![since], |r| {
            Ok(QuotaSample {
                worker: r.get(0)?,
                provider: r.get(1)?,
                metric: r.get(2)?,
                pct: r.get(3)?,
                resets_at: r.get(4)?,
                at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Upsert one worker's daily usage rows into `hub_usage_daily`. A day
    /// the worker still reports replaces what the hub holds for it; a day the
    /// worker no longer reports (gc'd there) is left alone.
    pub fn hub_upsert_usage_daily(&self, rows: &[HubUsageDay], at: &str) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        for r in rows {
            tx.execute(
                "INSERT INTO hub_usage_daily (worker, provider, day, kind, runs, successes,
                     input, cached, cache_write, output, cost_usd, at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT(worker, provider, day) DO UPDATE SET kind = excluded.kind,
                     runs = excluded.runs, successes = excluded.successes,
                     input = excluded.input, cached = excluded.cached,
                     cache_write = excluded.cache_write, output = excluded.output,
                     cost_usd = excluded.cost_usd, at = excluded.at",
                params![
                    r.worker,
                    r.provider,
                    r.day,
                    r.kind,
                    r.runs,
                    r.successes,
                    r.input,
                    r.cached,
                    r.cache_write,
                    r.output,
                    r.cost_usd,
                    at
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Roll-up rows with `day >= from_day`, oldest day first.
    pub fn hub_usage_daily_since(&self, from_day: &str) -> Result<Vec<HubUsageDay>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT worker, provider, day, kind, runs, successes, input, cached, cache_write,
                 output, cost_usd
             FROM hub_usage_daily WHERE day >= ?1 ORDER BY day, provider, worker",
        )?;
        let rows = st
            .query_map(params![from_day], |r| {
                Ok(HubUsageDay {
                    worker: r.get(0)?,
                    provider: r.get(1)?,
                    day: r.get(2)?,
                    kind: r.get(3)?,
                    runs: r.get(4)?,
                    successes: r.get(5)?,
                    input: r.get(6)?,
                    cached: r.get(7)?,
                    cache_write: r.get(8)?,
                    output: r.get(9)?,
                    cost_usd: r.get(10)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Replace every lane row (and the wake record) of one issue: a fresh
    /// claim starts a new cycle.
    pub fn hub_replace_issue(&self, repo: &str, issue: i64, lanes: &[HubLane]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM hub_lanes WHERE repo = ?1 AND issue = ?2",
            params![repo, issue],
        )?;
        tx.execute(
            "DELETE FROM hub_wakes WHERE repo = ?1 AND issue = ?2",
            params![repo, issue],
        )?;
        let now = now_rfc3339();
        for l in lanes {
            tx.execute(
                "INSERT INTO hub_lanes (repo, issue, lane, intake, kind, worker, label, state,
                    tries, misses, task_key, detail, created, updated, head_sha, labels_sig,
                    route_reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14, ?15, ?16)",
                params![
                    repo,
                    issue,
                    l.lane,
                    l.intake,
                    l.kind,
                    l.worker,
                    l.label,
                    l.state,
                    l.tries,
                    l.misses,
                    l.task_key,
                    l.detail,
                    now,
                    l.head_sha,
                    l.labels_sig,
                    l.route_reason,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn hub_lane_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<HubLane> {
        Ok(HubLane {
            repo: r.get(0)?,
            issue: r.get(1)?,
            lane: r.get(2)?,
            intake: r.get(3)?,
            kind: r.get(4)?,
            worker: r.get(5)?,
            label: r.get(6)?,
            state: r.get(7)?,
            tries: r.get(8)?,
            misses: r.get(9)?,
            task_key: r.get(10)?,
            detail: r.get(11)?,
            created: r.get(12)?,
            head_sha: r.get(13)?,
            labels_sig: r.get(14)?,
            route_reason: r.get(15)?,
            seen_detail: r.get(11)?,
        })
    }

    const HUB_LANE_COLS: &'static str =
        "repo, issue, lane, intake, kind, worker, label, state, tries, misses, task_key, detail, created, head_sha, labels_sig, route_reason";

    /// Insert one lane when `(repo, issue, lane)` is absent. Does not touch
    /// other lanes or the wake record. `Ok(true)` when a row was inserted.
    pub fn hub_insert_lane_if_absent(&self, l: &HubLane) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let n: i64 = tx.query_row(
            "SELECT COUNT(*) FROM hub_lanes WHERE repo = ?1 AND issue = ?2 AND lane = ?3",
            params![l.repo, l.issue, l.lane],
            |r| r.get(0),
        )?;
        if n > 0 {
            tx.rollback()?;
            return Ok(false);
        }
        let now = now_rfc3339();
        tx.execute(
            "INSERT INTO hub_lanes (repo, issue, lane, intake, kind, worker, label, state,
                tries, misses, task_key, detail, created, updated, head_sha, labels_sig,
                route_reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13, ?14, ?15, ?16)",
            params![
                l.repo,
                l.issue,
                l.lane,
                l.intake,
                l.kind,
                l.worker,
                l.label,
                l.state,
                l.tries,
                l.misses,
                l.task_key,
                l.detail,
                now,
                l.head_sha,
                l.labels_sig,
                l.route_reason,
            ],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Lanes of one issue, `ios` before `android`, the whole-issue lane first.
    pub fn hub_lanes_for(&self, repo: &str, issue: i64) -> Result<Vec<HubLane>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {} FROM hub_lanes WHERE repo = ?1 AND issue = ?2 ORDER BY lane",
            Self::HUB_LANE_COLS
        ))?;
        let rows = st
            .query_map(params![repo, issue], Self::hub_lane_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every lane row (any state), oldest first.
    pub fn hub_all_lanes(&self) -> Result<Vec<HubLane>> {
        let conn = self.lock();
        let mut st = conn.prepare(&format!(
            "SELECT {} FROM hub_lanes ORDER BY created, repo, issue, lane",
            Self::HUB_LANE_COLS
        ))?;
        let rows = st
            .query_map([], Self::hub_lane_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Lanes still waiting on their worker.
    pub fn hub_active_lanes(&self) -> Result<Vec<HubLane>> {
        Ok(self
            .hub_all_lanes()?
            .into_iter()
            .filter(|l| l.state == "assigned")
            .collect())
    }

    /// Issues that have lane rows but no finished wake record.
    pub fn hub_unwoken_issues(&self) -> Result<Vec<(String, i64)>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT DISTINCT l.repo, l.issue FROM hub_lanes l
             WHERE NOT EXISTS (SELECT 1 FROM hub_wakes w
                 WHERE w.repo = l.repo AND w.issue = l.issue AND w.state IN ('sent', 'gave_up'))
             ORDER BY l.repo, l.issue",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Ask the hub to move every still-assigned lane it claimed on this
    /// worker (`/drain <worker> --cancel`), started or not. The hub honors
    /// the mark on its next outcome pass, outside the automatic-retry budget.
    pub fn hub_mark_reassign_worker(&self, worker: &str) -> Result<usize> {
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE hub_lanes SET detail = ?2, tries = 0, updated = ?3
             WHERE worker = ?1 AND state = 'assigned' AND intake != ''",
            params![worker, HUB_DRAIN_CANCEL_MARK, now_rfc3339()],
        )?)
    }

    /// Drop the `/drain --cancel` mark from this worker's still-assigned
    /// lanes (an undrain). A `/hub reassign` mark stays. Returns the rows changed.
    pub fn hub_clear_reassign_worker(&self, worker: &str) -> Result<usize> {
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE hub_lanes SET detail = '', updated = ?3
             WHERE worker = ?1 AND state = 'assigned' AND detail = ?2",
            params![worker, HUB_DRAIN_CANCEL_MARK, now_rfc3339()],
        )?)
    }

    /// Ask the hub to move every still-assigned lane of an issue to another
    /// worker on its next outcome poll (`/hub reassign`). Returns the rows marked.
    pub fn hub_request_reassign(&self, repo: &str, issue: i64) -> Result<usize> {
        let conn = self.lock();
        Ok(conn.execute(
            "UPDATE hub_lanes SET detail = ?3, tries = 0, updated = ?4
             WHERE repo = ?1 AND issue = ?2 AND state = 'assigned' AND intake != ''",
            params![repo, issue, HUB_REASSIGN_MARK, now_rfc3339()],
        )?)
    }

    /// Forget one issue's cycle (lane rows and wake). GitHub labels are not touched.
    pub fn hub_reset_issue(&self, repo: &str, issue: i64) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let n = tx.execute(
            "DELETE FROM hub_lanes WHERE repo = ?1 AND issue = ?2",
            params![repo, issue],
        )?;
        tx.execute(
            "DELETE FROM hub_wakes WHERE repo = ?1 AND issue = ?2",
            params![repo, issue],
        )?;
        tx.commit()?;
        Ok(n)
    }

    /// Update one lane after a status poll, retry, or move.
    ///
    /// An owner's reassign mark (`/hub reassign`, `/drain --cancel`) written
    /// after this lane was read is kept: the write is skipped unless it sets
    /// the mark itself, was read with the mark, or moves the lane to another
    /// worker. The next hub pass reads the mark and acts on it. A mark that
    /// was cleared after the read (`/undrain`) is not written back, and a
    /// write from that read is skipped altogether.
    pub fn hub_update_lane(&self, l: &HubLane) -> Result<()> {
        self.hub_update_lane_checked(l).map(|_| ())
    }

    /// [`Self::hub_update_lane`], saying whether the row was written (false:
    /// skipped for a changed reassign mark, or the row is gone).
    pub fn hub_update_lane_checked(&self, l: &HubLane) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE hub_lanes SET worker = ?4, label = ?5, state = ?6, tries = ?7, misses = ?8,
                 task_key = ?9, detail = ?10, updated = ?11, created = ?12,
                 head_sha = ?13, labels_sig = ?14, route_reason = ?15
             WHERE repo = ?1 AND issue = ?2 AND lane = ?3
               -- A move to another worker may replace a mark it did not see:
               -- the lane leaves that worker, which is what the mark asked.
               AND (detail NOT IN (?17, ?18) OR ?10 IN (?17, ?18) OR ?16 IN (?17, ?18)
                    OR worker != ?4)
               AND NOT (?16 IN (?17, ?18) AND detail NOT IN (?17, ?18))",
            params![
                l.repo,
                l.issue,
                l.lane,
                l.worker,
                l.label,
                l.state,
                l.tries,
                l.misses,
                l.task_key,
                l.detail,
                now_rfc3339(),
                l.created,
                l.head_sha,
                l.labels_sig,
                l.route_reason,
                l.seen_detail,
                HUB_REASSIGN_MARK,
                HUB_DRAIN_CANCEL_MARK,
            ],
        )?;
        if n == 0 {
            tracing::debug!(
                repo = %l.repo,
                issue = l.issue,
                lane = %l.lane,
                "hub: lane write skipped: its reassign mark changed after it was read, or the row is gone"
            );
        }
        Ok(n > 0)
    }

    /// Update `labels_sig` on all lane rows for `(repo, issue)`.
    pub fn hub_set_labels_sig(&self, repo: &str, issue: i64, sig: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE hub_lanes SET labels_sig = ?3, updated = ?4
             WHERE repo = ?1 AND issue = ?2",
            params![repo, issue, sig, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Record a hub lifecycle event (ack timeout, expiry, supersede, reset).
    pub fn hub_record_event(
        &self,
        repo: &str,
        issue: i64,
        lane: &str,
        kind: &str,
        detail: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hub_events (repo, issue, lane, kind, detail, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![repo, issue, lane, kind, detail, now_rfc3339()],
        )?;
        Ok(())
    }

    fn hub_event_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<HubEvent> {
        Ok(HubEvent {
            id: r.get(0)?,
            repo: r.get(1)?,
            issue: r.get(2)?,
            lane: r.get(3)?,
            kind: r.get(4)?,
            detail: r.get(5)?,
            at: r.get(6)?,
        })
    }

    /// Hub lifecycle events for one issue, oldest first.
    pub fn hub_events_for(&self, repo: &str, issue: i64) -> Result<Vec<HubEvent>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT id, repo, issue, lane, kind, detail, at
             FROM hub_events WHERE repo = ?1 AND issue = ?2 ORDER BY id ASC",
        )?;
        let rows = st
            .query_map(params![repo, issue], Self::hub_event_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Most recent hub lifecycle events across all issues, newest first.
    pub fn hub_recent_events(&self, limit: usize) -> Result<Vec<HubEvent>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT id, repo, issue, lane, kind, detail, at
             FROM hub_events ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = st
            .query_map(params![limit as i64], Self::hub_event_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// `(verdict, state, attempts)` of the wake for one issue, if any.
    pub fn hub_wake_record(&self, repo: &str, issue: i64) -> Result<Option<(String, String, i64)>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT verdict, state, attempts FROM hub_wakes WHERE repo = ?1 AND issue = ?2",
                params![repo, issue],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    }

    /// `(state, attempts)` of the wake for one issue, if any.
    pub fn hub_wake(&self, repo: &str, issue: i64) -> Result<Option<(String, i64)>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT state, attempts FROM hub_wakes WHERE repo = ?1 AND issue = ?2",
                params![repo, issue],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// `created` of the current lane rows: one claim writes one timestamp.
    pub fn hub_cycle_id(&self, repo: &str, issue: i64) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT created FROM hub_lanes WHERE repo = ?1 AND issue = ?2 ORDER BY created LIMIT 1",
                params![repo, issue],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    /// True when this issue+kind+signature was already recorded.
    pub fn hub_noted(&self, repo: &str, issue: i64, kind: &str, sig: &str) -> Result<bool> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM hub_notes WHERE repo = ?1 AND issue = ?2 AND kind = ?3 AND sig = ?4",
            params![repo, issue, kind, sig],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Record a hub note. A repeat of the same signature is a no-op.
    pub fn hub_note(&self, repo: &str, issue: i64, kind: &str, sig: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO hub_notes (repo, issue, kind, sig, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo, issue, kind, sig, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Every note of one kind for an issue, newest first.
    pub fn hub_notes_of(&self, repo: &str, issue: i64, kind: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT sig FROM hub_notes WHERE repo = ?1 AND issue = ?2 AND kind = ?3 ORDER BY rowid DESC",
        )?;
        let rows = st
            .query_map(params![repo, issue, kind], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Forget every hub note of one kind for an issue.
    pub fn hub_notes_clear(&self, repo: &str, issue: i64, kind: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM hub_notes WHERE repo = ?1 AND issue = ?2 AND kind = ?3",
            params![repo, issue, kind],
        )?;
        Ok(())
    }

    /// Forget one hub note.
    pub fn hub_note_forget(&self, repo: &str, issue: i64, kind: &str, sig: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM hub_notes WHERE repo = ?1 AND issue = ?2 AND kind = ?3 AND sig = ?4",
            params![repo, issue, kind, sig],
        )?;
        Ok(())
    }

    /// Record a hub note, or move its time to now when it is already there.
    pub fn hub_note_touch(&self, repo: &str, issue: i64, kind: &str, sig: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hub_notes (repo, issue, kind, sig, at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(repo, issue, kind, sig) DO UPDATE SET at = excluded.at",
            params![repo, issue, kind, sig, now_rfc3339()],
        )?;
        Ok(())
    }

    /// Record a hub note as the newest of its kind: a repeat of an older
    /// signature moves it to the front of [`Self::hub_notes_of`].
    pub fn hub_note_latest(&self, repo: &str, issue: i64, kind: &str, sig: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM hub_notes WHERE repo = ?1 AND issue = ?2 AND kind = ?3 AND sig = ?4",
            params![repo, issue, kind, sig],
        )?;
        conn.execute(
            "INSERT INTO hub_notes (repo, issue, kind, sig, at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![repo, issue, kind, sig, now_rfc3339()],
        )?;
        Ok(())
    }

    /// When this hub note was last written, if ever.
    pub fn hub_note_at(
        &self,
        repo: &str,
        issue: i64,
        kind: &str,
        sig: &str,
    ) -> Result<Option<String>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                "SELECT at FROM hub_notes WHERE repo = ?1 AND issue = ?2 AND kind = ?3 AND sig = ?4",
                params![repo, issue, kind, sig],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    /// Every note of one kind, any issue: (repo, issue, sig, at).
    pub fn hub_notes_kind(&self, kind: &str) -> Result<Vec<(String, i64, String, String)>> {
        let conn = self.lock();
        let mut st = conn.prepare("SELECT repo, issue, sig, at FROM hub_notes WHERE kind = ?1")?;
        let rows = st
            .query_map(params![kind], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Forget the notes of one kind written before `before` (RFC 3339).
    pub fn hub_notes_prune(&self, kind: &str, before: &str) -> Result<usize> {
        let conn = self.lock();
        Ok(conn.execute(
            "DELETE FROM hub_notes WHERE kind = ?1 AND at < ?2",
            params![kind, before],
        )?)
    }

    /// Store the latest report of one worker. An empty `last_event` keeps the
    /// one already recorded (a plain heartbeat carries no task report).
    pub fn hub_record_heartbeat(&self, h: &HubHeartbeat) -> Result<()> {
        let conn = self.lock();
        Self::record_heartbeat_on(&conn, h)
    }

    /// [`Self::hub_record_heartbeat`] for a report without the hub's key:
    /// the stored `intake_paused` (in `detail`, which the hub's watch reads)
    /// is kept, read and written under one lock so a concurrent keyed report
    /// is never overwritten.
    pub fn hub_record_heartbeat_keeping_pause(&self, h: &HubHeartbeat) -> Result<()> {
        let conn = self.lock();
        let old: Option<String> = conn
            .query_row(
                "SELECT detail FROM hub_heartbeats WHERE worker = ?1",
                params![h.worker],
                |r| r.get(0),
            )
            .optional()?;
        let paused = old
            .and_then(|d| serde_json::from_str::<serde_json::Value>(&d).ok())
            .and_then(|v| v.get("intake_paused").and_then(|p| p.as_bool()))
            .unwrap_or(false);
        let mut h = h.clone();
        if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&h.detail) {
            if let Some(o) = v.as_object_mut() {
                o.insert("intake_paused".into(), paused.into());
                h.detail = v.to_string();
            }
        }
        Self::record_heartbeat_on(&conn, &h)
    }

    fn record_heartbeat_on(conn: &rusqlite::Connection, h: &HubHeartbeat) -> Result<()> {
        conn.execute(
            "INSERT INTO hub_heartbeats (worker, at, version, interval_secs, running, queued,
                 detail, last_event, last_event_at, reports)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1)
             ON CONFLICT(worker) DO UPDATE SET at = excluded.at, version = excluded.version,
                 interval_secs = excluded.interval_secs, running = excluded.running,
                 queued = excluded.queued, detail = excluded.detail,
                 last_event = CASE WHEN excluded.last_event = '' THEN hub_heartbeats.last_event
                     ELSE excluded.last_event END,
                 last_event_at = CASE WHEN excluded.last_event = ''
                     THEN hub_heartbeats.last_event_at ELSE excluded.last_event_at END,
                 reports = hub_heartbeats.reports + 1",
            params![
                h.worker,
                h.at,
                h.version,
                h.interval_secs,
                h.running,
                h.queued,
                h.detail,
                h.last_event,
                h.last_event_at,
            ],
        )?;
        Ok(())
    }

    /// Record one load/memory sample (upsert on worker + second) and drop
    /// this worker's samples older than `keep`.
    pub fn hub_record_worker_sample(
        &self,
        s: &HubWorkerSample,
        keep: std::time::Duration,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hub_worker_samples
                 (worker, at, load_per_core, mem_avail_mb, mem_free_pct, slots_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(worker, at) DO UPDATE SET load_per_core = excluded.load_per_core,
                 mem_avail_mb = excluded.mem_avail_mb, mem_free_pct = excluded.mem_free_pct,
                 slots_json = excluded.slots_json",
            params![
                s.worker,
                s.at,
                s.load_per_core,
                s.mem_avail_mb,
                s.mem_free_pct,
                s.slots_json
            ],
        )?;
        if let Some(at) = crate::rfc3339::parse(&s.at) {
            let cutoff = at - jiff::SignedDuration::from_secs(keep.as_secs() as i64);
            conn.execute(
                "DELETE FROM hub_worker_samples WHERE worker = ?1 AND at < ?2",
                params![s.worker, crate::rfc3339::secs(cutoff)],
            )?;
        }
        Ok(())
    }

    /// Samples at or after `since` (RFC 3339, whole seconds), oldest first.
    pub fn hub_worker_samples_since(&self, since: &str) -> Result<Vec<HubWorkerSample>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT worker, at, load_per_core, mem_avail_mb, mem_free_pct, slots_json
             FROM hub_worker_samples WHERE at >= ?1 ORDER BY worker, at",
        )?;
        let rows = st
            .query_map(params![since], |r| {
                Ok(HubWorkerSample {
                    worker: r.get(0)?,
                    at: r.get(1)?,
                    load_per_core: r.get(2)?,
                    mem_avail_mb: r.get(3)?,
                    mem_free_pct: r.get(4)?,
                    slots_json: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The last report of every worker that ever sent one, by worker name.
    pub fn hub_heartbeats(&self) -> Result<Vec<HubHeartbeat>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT worker, at, version, interval_secs, running, queued, detail, last_event,
                 last_event_at, reports
             FROM hub_heartbeats ORDER BY worker",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok(HubHeartbeat {
                    worker: r.get(0)?,
                    at: r.get(1)?,
                    version: r.get(2)?,
                    interval_secs: r.get(3)?,
                    running: r.get(4)?,
                    queued: r.get(5)?,
                    detail: r.get(6)?,
                    last_event: r.get(7)?,
                    last_event_at: r.get(8)?,
                    reports: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// What the worker-side reporter needs of every task, in one read: key,
    /// status, repo, issue, role, parent and the id of its newest run.
    pub fn task_report_rows(&self) -> Result<Vec<TaskReportRow>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT t.key, t.status, COALESCE(t.repo, ''), t.issue, t.role,
                 COALESCE(t.parent_key, ''),
                 COALESCE((SELECT MAX(r.id) FROM runs r WHERE r.task_key = t.key), 0),
                 t.shadow
             FROM tasks t",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok(TaskReportRow {
                    key: r.get(0)?,
                    status: r.get(1)?,
                    repo: r.get(2)?,
                    issue: r.get(3)?,
                    role: r.get(4)?,
                    parent: r.get(5)?,
                    last_run: r.get(6)?,
                    shadow: r.get::<_, i64>(7)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every `hub_baseline` row as `(worker, task_key, stamp)`. An empty
    /// `task_key` is a marker row; see `crate::hub::baseline`.
    pub fn hub_baseline_rows(&self) -> Result<Vec<(String, String, String)>> {
        let conn = self.lock();
        let mut st = conn.prepare(
            "SELECT worker, task_key, stamp FROM hub_baseline ORDER BY worker, task_key",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Write baseline rows in one transaction, replacing rows with the same
    /// `(worker, task_key)`.
    pub fn hub_baseline_put(&self, rows: &[(String, String, String)]) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let now = now_rfc3339();
        for (worker, key, stamp) in rows {
            tx.execute(
                "INSERT INTO hub_baseline (worker, task_key, stamp, at) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(worker, task_key) DO UPDATE SET stamp = excluded.stamp,
                     at = excluded.at",
                params![worker, key, stamp, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop one recorded task: it has changed since the hub first saw it.
    pub fn hub_baseline_forget(&self, worker: &str, task_key: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM hub_baseline WHERE worker = ?1 AND task_key = ?2 AND task_key != ''",
            params![worker, task_key],
        )?;
        Ok(())
    }

    /// Drop every recorded task (markers stay). Returns the rows removed.
    pub fn hub_baseline_forget_tasks(&self) -> Result<usize> {
        let conn = self.lock();
        Ok(conn.execute("DELETE FROM hub_baseline WHERE task_key != ''", [])?)
    }

    /// True when this state db has held a hub cycle before: any lane, wake
    /// or lifecycle event row.
    pub fn hub_has_run(&self) -> Result<bool> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM hub_lanes) + (SELECT COUNT(*) FROM hub_wakes)
                  + (SELECT COUNT(*) FROM hub_events)",
            [],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn hub_set_wake(
        &self,
        repo: &str,
        issue: i64,
        verdict: &str,
        state: &str,
        attempts: i64,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO hub_wakes (repo, issue, verdict, state, attempts, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(repo, issue) DO UPDATE SET verdict = excluded.verdict,
                 state = excluded.state, attempts = excluded.attempts, at = excluded.at",
            params![repo, issue, verdict, state, attempts, now_rfc3339()],
        )?;
        Ok(())
    }
}

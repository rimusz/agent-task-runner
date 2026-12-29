use super::*;

/// The UTC hour `t` falls in, as RFC 3339 (`2026-12-07T09:00:00Z`).
pub fn hour_of(t: Timestamp) -> String {
    let h = t.as_second().div_euclid(3600) * 3600;
    crate::rfc3339::secs(Timestamp::from_second(h).unwrap_or(t))
}

fn day_range_bounds(from_day: &str, to_day: &str) -> (String, String) {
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
    (since, until)
}

impl Db {
    #[allow(clippy::too_many_arguments)]
    pub fn insert_usage(
        &self,
        run_id: i64,
        turn_id: Option<i64>,
        provider: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        cost_usd: Option<f64>,
        cost_kind: Option<&str>,
        raw_json: &str,
    ) -> Result<()> {
        self.insert_usage_at(
            run_id,
            turn_id,
            provider,
            input,
            output,
            cache_read,
            cache_write,
            cost_usd,
            cost_kind,
            raw_json,
            &now_rfc3339(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_usage_at(
        &self,
        run_id: i64,
        turn_id: Option<i64>,
        provider: &str,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        cost_usd: Option<f64>,
        cost_kind: Option<&str>,
        raw_json: &str,
        recorded: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO usage (run_id, turn_id, provider, input, output, cache_read,
                   cache_write, cost_usd, cost_kind, raw_json, recorded)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
               ON CONFLICT(run_id) DO UPDATE SET
                   turn_id = excluded.turn_id,
                   provider = excluded.provider,
                   input = excluded.input,
                   output = excluded.output,
                   cache_read = excluded.cache_read,
                   cache_write = excluded.cache_write,
                   cost_usd = excluded.cost_usd,
                   cost_kind = excluded.cost_kind,
                   raw_json = excluded.raw_json,
                   recorded = excluded.recorded"#,
            params![
                run_id,
                turn_id,
                provider,
                input as i64,
                output as i64,
                cache_read as i64,
                cache_write as i64,
                cost_usd,
                cost_kind,
                raw_json,
                recorded
            ],
        )?;
        Ok(())
    }

    pub fn set_usage_resume(&self, run_id: i64, resume: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE usage SET is_resume = ?1 WHERE run_id = ?2",
            params![if resume { 1 } else { 0 }, run_id],
        )?;
        Ok(())
    }

    /// Per-provider run stats for runs started at/after `since` (RFC 3339 UTC).
    pub fn provider_run_stats(&self, since: &str) -> Result<Vec<ProviderRunStats>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT r.provider, COUNT(*),
                      SUM(CASE WHEN r.outcome = 'success' THEN 1 ELSE 0 END),
                      COALESCE(SUM(u.t), 0), SUM(u.c)
               FROM runs r
               LEFT JOIN (SELECT run_id, SUM(input + output + cache_read + cache_write) AS t,
                                 SUM(cost_usd) AS c
                          FROM usage GROUP BY run_id) u ON u.run_id = r.id
               WHERE r.started >= ?1
               GROUP BY r.provider ORDER BY r.provider"#,
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(ProviderRunStats {
                provider: r.get(0)?,
                runs: r.get(1)?,
                successes: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                tokens: r.get(3)?,
                cost_usd: r.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Latest clean run end per provider. A proof lane that did not pass (#685)
    /// still shows its provider works.
    pub fn last_success_by_provider(&self) -> Result<HashMap<String, String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT provider, MAX(ended) FROM runs WHERE outcome IN ('success', 'proof_failed', 'proof_flaky', 'not_proven')
             AND ended IS NOT NULL GROUP BY provider",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<Result<HashMap<_, _>, _>>()
            .map_err(Into::into)
    }

    /// Total tokens and summed cost for one run (cost None when never reported).
    pub fn run_totals(&self, run_id: i64) -> Result<(i64, Option<f64>)> {
        let conn = self.lock();
        conn.query_row(
            "SELECT COALESCE(SUM(input + output + cache_read + cache_write), 0), SUM(cost_usd) FROM usage WHERE run_id = ?1",
            params![run_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(Into::into)
    }

    /// Most recent event of a run (for a one-line progress hint).
    pub fn last_event_for_run(&self, run_id: i64) -> Result<Option<EventRow>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT run_id, kind, raw_json FROM events WHERE run_id = ?1 ORDER BY id DESC LIMIT 1",
            params![run_id],
            row_to_event,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Prompt for a run: first message that run consumed, else the task's first.
    pub fn run_prompt(&self, key: &str, run_id: i64) -> Result<Option<String>> {
        let conn = self.lock();
        conn.query_row(
            "SELECT body FROM messages WHERE task_key = ?1
             ORDER BY (consumed_by_run = ?2) DESC, id LIMIT 1",
            params![key, run_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Chat assistant runs started at or after `since` and their tokens
    /// (input + output + cache read) for the `bot features` doctor line (#400).
    pub fn assistant_usage_since(&self, since: &str) -> Result<(u64, u64)> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT r.task_key,
                      COALESCE(SUM(u.input + u.output + u.cache_read), 0)
               FROM runs r LEFT JOIN usage u ON u.run_id = r.id
               WHERE r.started >= ?1
                 AND (r.task_key LIKE 'tg%' OR r.task_key LIKE 'sl!_%' ESCAPE '!')
               GROUP BY r.id"#,
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let (mut runs, mut tokens) = (0u64, 0u64);
        for row in rows {
            let (key, t) = row?;
            if crate::telegram::is_assistant_key(&key) {
                runs += 1;
                tokens += t.max(0) as u64;
            }
        }
        Ok((runs, tokens))
    }

    /// What roster bot `bot` (#675) used since `since` (RFC 3339): its chat
    /// turns (assistant runs that ran as it, `runs.bot`), the input + output
    /// tokens of those turns and of every run of the tasks started from its
    /// chats (`tasks.bot` on a task row that is not a chat session), and how
    /// many such tasks were created. Tokens count only where the provider
    /// reported usage. Reads the same `runs` / `usage` rows as the per-task
    /// kill-switch (`task_spend`); there is no second counter.
    pub fn bot_usage_since(
        &self,
        bot: &str,
        since: &str,
    ) -> Result<crate::telegram::budget::Usage> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT r.task_key, r.bot, COALESCE(t.bot, ''),
                      COALESCE(SUM(u.input + u.output), 0)
               FROM runs r
               LEFT JOIN tasks t ON t.key = r.task_key
               LEFT JOIN usage u ON u.run_id = r.id
               WHERE r.started >= ?2 AND (r.bot = ?1 OR t.bot = ?1)
               GROUP BY r.id"#,
        )?;
        let rows = stmt.query_map(params![bot, since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        let mut out = crate::telegram::budget::Usage::default();
        for row in rows {
            let (key, run_bot, task_bot, tokens) = row?;
            // A chat turn belongs to the bot it ran as, even when the chat
            // moved to another bot since; any other run to its task's bot.
            let counts = if crate::telegram::is_assistant_key(&key) {
                run_bot == bot
            } else {
                task_bot == bot
            };
            if !counts {
                continue;
            }
            if crate::telegram::is_assistant_key(&key) {
                out.turns += 1;
            }
            out.tokens += u64::try_from(tokens).unwrap_or(0);
        }
        drop(stmt);
        let mut stmt = conn.prepare("SELECT key FROM tasks WHERE bot = ?1 AND created >= ?2")?;
        let keys = stmt.query_map(params![bot, since], |r| r.get::<_, String>(0))?;
        for key in keys {
            if !crate::telegram::is_assistant_key(&key?) {
                out.tasks += 1;
            }
        }
        Ok(out)
    }

    pub fn list_usage_for_run(&self, run_id: i64) -> Result<Vec<UsageRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT run_id, provider, input, output, cache_read, cache_write,
                      cost_usd, cost_kind
               FROM usage WHERE run_id = ?1 ORDER BY id"#,
        )?;
        let rows = stmt.query_map(params![run_id], |r| {
            Ok(UsageRow {
                run_id: r.get(0)?,
                provider: r.get(1)?,
                input: r.get(2)?,
                output: r.get(3)?,
                cache_read: r.get(4)?,
                cache_write: r.get(5)?,
                cost_usd: r.get(6)?,
                cost_kind: r.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// `(input, output, cost_usd, run_count)` since `since` (RFC3339).
    pub fn usage_since(&self, provider: &str, since: &str) -> Result<(i64, i64, f64, i64)> {
        let conn = self.lock();
        let (input, output, cost): (i64, i64, f64) = conn.query_row(
            r#"SELECT COALESCE(SUM(input), 0), COALESCE(SUM(output), 0),
                      COALESCE(SUM(cost_usd), 0)
               FROM usage WHERE provider = ?1 AND recorded >= ?2"#,
            params![provider, since],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let runs: i64 = conn.query_row(
            r#"SELECT COUNT(*) FROM runs
               WHERE provider = ?1 AND started >= ?2 AND ended IS NOT NULL"#,
            params![provider, since],
            |r| r.get(0),
        )?;
        Ok((input, output, cost, runs))
    }

    pub fn usage_oldest(&self, provider: &str, since: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                r#"SELECT MIN(recorded) FROM usage WHERE provider = ?1 AND recorded >= ?2"#,
                params![provider, since],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn record_limit(
        &self,
        provider: &str,
        reset_at: Option<&str>,
        message: &str,
        raw: &str,
        recorded: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO provider_limits (provider, recorded, reset_at, message, raw_json)
               VALUES (?1, ?2, ?3, ?4, ?5)"#,
            params![provider, recorded, reset_at, message, raw],
        )?;
        conn.execute(
            r#"INSERT INTO provider_state (name, cooldown_until, degraded, last_limit_at, quota_reset_at)
               VALUES (?1, NULL, 0, ?2, ?3)
               ON CONFLICT(name) DO UPDATE SET
                   last_limit_at = excluded.last_limit_at,
                   quota_reset_at = COALESCE(excluded.quota_reset_at, provider_state.quota_reset_at)"#,
            params![provider, recorded, reset_at],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_provider_usage(
        &self,
        provider: &str,
        window: &str,
        utilization: Option<f64>,
        balance: Option<f64>,
        credit_usage_percent: Option<f64>,
        resets_at: Option<&str>,
        status: Option<&str>,
        updated_at: &str,
    ) -> Result<()> {
        let window = canonical_usage_window(window);
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO provider_usage
               (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
               ON CONFLICT(provider, window) DO UPDATE SET
                   utilization = excluded.utilization,
                   balance = excluded.balance,
                   credit_usage_percent = excluded.credit_usage_percent,
                   resets_at = excluded.resets_at,
                   status = excluded.status,
                   updated_at = excluded.updated_at"#,
            params![
                provider,
                window,
                utilization,
                balance,
                credit_usage_percent,
                resets_at,
                status,
                updated_at
            ],
        )?;
        Ok(())
    }

    pub fn list_provider_usage(&self, provider: &str) -> Result<Vec<ProviderUsageRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at
               FROM provider_usage WHERE provider = ?1 ORDER BY window"#,
        )?;
        let rows = stmt.query_map(params![provider], |r| {
            Ok(ProviderUsageRow {
                provider: r.get(0)?,
                window: r.get(1)?,
                utilization: r.get(2)?,
                balance: r.get(3)?,
                credit_usage_percent: r.get(4)?,
                resets_at: r.get(5)?,
                status: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn provider_usage_updated(&self, provider: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT MAX(updated_at) FROM provider_usage WHERE provider = ?1",
                params![provider],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    /// Forget the provider-level reset `record_limit` stored. For a limit of
    /// one model when the provider walks on to its next model (#361 review):
    /// a provider-level reset would hold the whole provider.
    pub fn clear_quota_reset(&self, name: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE provider_state SET quota_reset_at = NULL WHERE name = ?1",
            params![name],
        )?;
        Ok(())
    }

    pub fn quota_reset_at(&self, name: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT quota_reset_at FROM provider_state WHERE name = ?1",
                params![name],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn last_limit_at(&self, name: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT last_limit_at FROM provider_state WHERE name = ?1",
                params![name],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn set_cooldown(&self, name: &str, until: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO provider_state (name, cooldown_until, degraded)
               VALUES (?1, ?2, 0)
               ON CONFLICT(name) DO UPDATE SET cooldown_until = excluded.cooldown_until"#,
            params![name, until],
        )?;
        Ok(())
    }

    pub fn set_degraded_until(&self, name: &str, until: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO provider_state (name, degraded, degraded_until)
               VALUES (?1, ?2, ?3)
               ON CONFLICT(name) DO UPDATE SET
                 degraded = excluded.degraded,
                 degraded_until = excluded.degraded_until"#,
            params![name, i64::from(until.is_some()), until],
        )?;
        Ok(())
    }

    pub fn provider_blocked(&self, name: &str) -> Result<(bool, bool)> {
        let conn = self.lock();
        let row = conn
            .query_row(
                "SELECT cooldown_until, degraded, degraded_until FROM provider_state WHERE name = ?1",
                params![name],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, i64>(1)? != 0,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((until, degraded_flag, degraded_until)) = row else {
            return Ok((false, false));
        };
        let cooling = future_ts(until.as_deref());
        let degraded = future_ts(degraded_until.as_deref());
        let stale_flag = degraded_flag && !degraded;
        drop(conn);
        if stale_flag {
            // Window expired, or leftover degraded=1 with a NULL until.
            use crate::util::ResultLogExt;
            self.set_degraded_until(name, None)
                .or_log("db.set_degraded_until");
        }
        Ok((cooling, degraded))
    }

    pub fn set_model_cooldown(&self, provider: &str, model: &str, until: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO model_cooldown (provider, model, until)
               VALUES (?1, ?2, ?3)
               ON CONFLICT(provider, model) DO UPDATE SET until = excluded.until"#,
            params![provider, model, until],
        )?;
        Ok(())
    }

    /// Models whose cooldown is still in the future.
    pub fn cooled_models(&self, provider: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT model, until FROM model_cooldown WHERE provider = ?1")?;
        let rows = stmt.query_map(params![provider], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (model, until) = row?;
            if future_ts(Some(&until)) {
                out.push(model);
            }
        }
        Ok(out)
    }

    pub fn cooldown_until(&self, name: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT cooldown_until FROM provider_state WHERE name = ?1",
                params![name],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(v)
    }

    pub fn usage_by_day(&self, days: u32) -> Result<Vec<UsageDay>> {
        self.usage_by_day_tz(days, &crate::tz::DisplayTz::system())
    }

    pub fn usage_by_day_tz(&self, days: u32, tz: &crate::tz::DisplayTz) -> Result<Vec<UsageDay>> {
        let since = crate::rfc3339::secs(
            Timestamp::now() - SignedDuration::from_hours(24 * i64::from(days)),
        );
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT provider, recorded, input, output, cache_read, cache_write,
                      COALESCE(cost_usd, 0)
               FROM usage WHERE recorded >= ?1"#,
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, f64>(6)?,
            ))
        })?;
        let mut acc: std::collections::BTreeMap<(std::cmp::Reverse<String>, String), UsageDay> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (provider, recorded, input, output, cr, cw, cost) = row?;
            let day = crate::tz::DisplayTz::parse_utc(&recorded)
                .map(|t| tz.day(t))
                .unwrap_or_else(|| recorded.chars().take(10).collect());
            let e = acc
                .entry((std::cmp::Reverse(day.clone()), provider.clone()))
                .or_insert(UsageDay {
                    provider: provider.clone(),
                    day,
                    input: 0,
                    output: 0,
                    cache_read: 0,
                    cache_write: 0,
                    cost_usd: 0.0,
                    runs: 0,
                });
            e.input += input;
            e.output += output;
            e.cache_read += cr;
            e.cache_write += cw;
            e.cost_usd += cost;
            e.runs += 1;
        }
        Ok(acc.into_values().collect())
    }

    /// Calendar-day aggregates in `tz` for `from_day`..=`to_day` (YYYY-MM-DD, inclusive).
    pub fn usage_by_day_range(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
    ) -> Result<Vec<UsageDay>> {
        self.usage_by_day_range_filtered(from_day, to_day, tz, None)
    }

    /// Same as [`Self::usage_by_day_range`], optionally keeping only rows whose
    /// task.repo matches one of `repo_paths` (exact path or trailing name).
    pub fn usage_by_day_range_filtered(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
        repo_paths: Option<&[String]>,
    ) -> Result<Vec<UsageDay>> {
        self.usage_by_day_range_since(from_day, to_day, tz, repo_paths, None)
    }

    /// Same as [`Self::usage_by_day_range_filtered`], and with `since` only
    /// rows recorded at or after it (a rolling window such as the last 24
    /// hours, #403).
    pub fn usage_by_day_range_since(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
        repo_paths: Option<&[String]>,
        since: Option<Timestamp>,
    ) -> Result<Vec<UsageDay>> {
        Ok(self
            .usage_by_day_range_inner(from_day, to_day, tz, repo_paths, since)?
            .into_iter()
            .map(|(day, _)| day)
            .collect())
    }

    /// Calendar-day aggregates in `tz` for `from_day`..=`to_day`, keeping
    /// `None` when no row in a `(day, provider)` bucket reported `cost_usd`.
    pub fn usage_by_day_range_with_cost(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
    ) -> Result<Vec<(UsageDay, Option<f64>)>> {
        self.usage_by_day_range_inner(from_day, to_day, tz, None, None)
    }

    fn usage_by_day_range_inner(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
        repo_paths: Option<&[String]>,
        cutoff: Option<Timestamp>,
    ) -> Result<Vec<(UsageDay, Option<f64>)>> {
        let (since, until) = day_range_bounds(from_day, to_day);
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT u.provider, u.recorded, u.input, u.output, u.cache_read, u.cache_write,
                      u.cost_usd, t.repo
               FROM usage u
               LEFT JOIN runs r ON r.id = u.run_id
               LEFT JOIN tasks t ON t.key = r.task_key
               WHERE u.recorded >= ?1 AND u.recorded < ?2"#,
        )?;
        let rows = stmt.query_map(params![since, until], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<f64>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut acc: std::collections::BTreeMap<
            (std::cmp::Reverse<String>, String),
            (UsageDay, Option<f64>),
        > = std::collections::BTreeMap::new();
        for row in rows {
            let (provider, recorded, input, output, cr, cw, cost, task_repo) = row?;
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
            let at = crate::tz::DisplayTz::parse_utc(&recorded);
            if cutoff.is_some_and(|s| at.is_some_and(|t| t < s)) {
                continue;
            }
            let day = at
                .map(|t| tz.day(t))
                .unwrap_or_else(|| recorded.chars().take(10).collect());
            if day.as_str() < from_day || day.as_str() > to_day {
                continue;
            }
            let e = acc
                .entry((std::cmp::Reverse(day.clone()), provider.clone()))
                .or_insert_with(|| {
                    (
                        UsageDay {
                            provider: provider.clone(),
                            day,
                            input: 0,
                            output: 0,
                            cache_read: 0,
                            cache_write: 0,
                            cost_usd: 0.0,
                            runs: 0,
                        },
                        None,
                    )
                });
            e.0.input += input;
            e.0.output += output;
            e.0.cache_read += cr;
            e.0.cache_write += cw;
            if let Some(c) = cost {
                e.0.cost_usd += c;
                e.1 = Some(e.1.unwrap_or(0.0) + c);
            }
            e.0.runs += 1;
        }
        Ok(acc.into_values().collect())
    }

    /// Per-provider usage at or after `since`, bucketed by UTC hour (#338).
    /// `day` holds the hour (`2026-12-07T09:00:00Z`); newest hour first.
    pub fn usage_by_hour_since(&self, since: Timestamp) -> Result<Vec<(UsageDay, Option<f64>)>> {
        // `recorded` is RFC 3339 text: read from an hour early, keep by the parsed time.
        let from = crate::rfc3339::secs(since - SignedDuration::from_hours(1));
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT provider, recorded, input, output, cache_read, cache_write, cost_usd
               FROM usage WHERE recorded >= ?1",
        )?;
        let rows = stmt.query_map(params![from], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, Option<f64>>(6)?,
            ))
        })?;
        let mut acc: std::collections::BTreeMap<
            (std::cmp::Reverse<String>, String),
            (UsageDay, Option<f64>),
        > = std::collections::BTreeMap::new();
        for row in rows {
            let (provider, recorded, input, output, cr, cw, cost) = row?;
            let Some(at) = crate::tz::DisplayTz::parse_utc(&recorded) else {
                continue;
            };
            if at < since {
                continue;
            }
            let hour = hour_of(at);
            let e = acc
                .entry((std::cmp::Reverse(hour.clone()), provider.clone()))
                .or_insert_with(|| {
                    (
                        UsageDay {
                            provider,
                            day: hour,
                            input: 0,
                            output: 0,
                            cache_read: 0,
                            cache_write: 0,
                            cost_usd: 0.0,
                            runs: 0,
                        },
                        None,
                    )
                });
            e.0.input += input;
            e.0.output += output;
            e.0.cache_read += cr;
            e.0.cache_write += cw;
            if let Some(c) = cost {
                e.0.cost_usd += c;
                e.1 = Some(e.1.unwrap_or(0.0) + c);
            }
            e.0.runs += 1;
        }
        Ok(acc.into_values().collect())
    }

    /// Per-provider run counts and successes started at or after `since`,
    /// bucketed by UTC hour (#338). `day` holds the hour.
    pub fn provider_run_stats_by_hour_since(
        &self,
        since: Timestamp,
    ) -> Result<Vec<ProviderDayRunStats>> {
        let from = crate::rfc3339::secs(since - SignedDuration::from_hours(1));
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT provider, started, outcome FROM runs WHERE started >= ?1")?;
        let rows = stmt.query_map(params![from], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut acc: std::collections::BTreeMap<(String, String), ProviderDayRunStats> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (provider, started, outcome) = row?;
            let Some(at) = crate::tz::DisplayTz::parse_utc(&started) else {
                continue;
            };
            if at < since {
                continue;
            }
            let hour = hour_of(at);
            let e = acc
                .entry((hour.clone(), provider.clone()))
                .or_insert_with(|| ProviderDayRunStats {
                    day: hour,
                    provider,
                    runs: 0,
                    successes: 0,
                });
            e.runs += 1;
            if outcome.as_deref() == Some("success") {
                e.successes += 1;
            }
        }
        Ok(acc.into_values().collect())
    }

    /// Per-provider run counts and successes bucketed by `started` day in `tz`.
    pub fn provider_run_stats_by_day_range(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
    ) -> Result<Vec<ProviderDayRunStats>> {
        let (since, until) = day_range_bounds(from_day, to_day);
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT provider, started, outcome FROM runs WHERE started >= ?1 AND started < ?2",
        )?;
        let rows = stmt.query_map(params![since, until], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut acc: std::collections::BTreeMap<(String, String), ProviderDayRunStats> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (provider, started, outcome) = row?;
            let day = crate::tz::DisplayTz::parse_utc(&started)
                .map(|t| tz.day(t))
                .unwrap_or_else(|| started.chars().take(10).collect());
            if day.as_str() < from_day || day.as_str() > to_day {
                continue;
            }
            let e = acc
                .entry((day.clone(), provider.clone()))
                .or_insert_with(|| ProviderDayRunStats {
                    day,
                    provider,
                    runs: 0,
                    successes: 0,
                });
            e.runs += 1;
            if outcome.as_deref() == Some("success") {
                e.successes += 1;
            }
        }
        Ok(acc.into_values().collect())
    }

    /// Per-row usage for `from_day`..=`to_day` in `tz`; with `since`, only
    /// rows recorded at or after it.
    pub fn usage_detail_range(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
        repo_paths: Option<&[String]>,
        cutoff: Option<Timestamp>,
    ) -> Result<Vec<UsageDetail>> {
        let (since, until) = day_range_bounds(from_day, to_day);
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT u.provider, u.recorded, u.input, u.output, u.cache_read, u.cache_write,
                      COALESCE(u.cost_usd, 0), COALESCE(u.is_resume, 0), t.repo
               FROM usage u
               LEFT JOIN runs r ON r.id = u.run_id
               LEFT JOIN tasks t ON t.key = r.task_key
               WHERE u.recorded >= ?1 AND u.recorded < ?2"#,
        )?;
        let rows = stmt.query_map(params![since, until], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, f64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, Option<String>>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (provider, recorded, input, output, cr, cw, cost, resume, task_repo) = row?;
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
            let at = crate::tz::DisplayTz::parse_utc(&recorded);
            if cutoff.is_some_and(|s| at.is_some_and(|t| t < s)) {
                continue;
            }
            let day = at
                .map(|t| tz.day(t))
                .unwrap_or_else(|| recorded.chars().take(10).collect());
            if day.as_str() < from_day || day.as_str() > to_day {
                continue;
            }
            out.push(UsageDetail {
                provider,
                input,
                output,
                cache_read: cr,
                cache_write: cw,
                cost_usd: cost,
                is_resume: resume != 0,
            });
        }
        Ok(out)
    }

    pub fn usage_totals(&self, days: u32) -> Result<Vec<UsageDay>> {
        let since = crate::rfc3339::secs(
            Timestamp::now() - SignedDuration::from_hours(24 * i64::from(days)),
        );
        let conn = self.lock();
        let mut stmt = conn.prepare(
            r#"SELECT provider, 'all',
                      SUM(input), SUM(output), SUM(cache_read), SUM(cache_write),
                      COALESCE(SUM(cost_usd), 0), COUNT(*)
               FROM usage
               WHERE recorded >= ?1
               GROUP BY provider
               ORDER BY provider"#,
        )?;
        let rows = stmt.query_map(params![since], |r| {
            Ok(UsageDay {
                provider: r.get(0)?,
                day: r.get(1)?,
                input: r.get(2)?,
                output: r.get(3)?,
                cache_read: r.get(4)?,
                cache_write: r.get(5)?,
                cost_usd: r.get(6)?,
                runs: r.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

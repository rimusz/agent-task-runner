use super::*;

/// How long an opener waits for another process that is migrating the db.
const MIGRATE_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

type Step = fn(&Connection) -> Result<()>;

/// Run one migration statement. "already exists" and "duplicate column" are
/// the idempotent case (the column or table was added by an earlier step).
/// Any other error fails startup with the statement in the message, instead
/// of being ignored.
fn ddl(conn: &Connection, sql: &str) -> Result<()> {
    match conn.execute(sql, []) {
        Ok(_) => Ok(()),
        Err(e) => {
            let msg = e.to_string().to_ascii_lowercase();
            if msg.contains("already exists") || msg.contains("duplicate column") {
                Ok(())
            } else {
                Err(anyhow::anyhow!("migration failed ({sql}): {e}"))
            }
        }
    }
}

/// Every schema step, oldest first: `(the version it leaves the db at, step)`.
const STEPS: [(i64, Step); 16] = [
    (1, Db::migrate_v1),
    (2, Db::migrate_v2),
    (3, Db::migrate_v3),
    (4, Db::migrate_v4),
    (5, Db::migrate_v5),
    (6, Db::migrate_v6),
    (7, Db::migrate_v7),
    (8, Db::migrate_v8),
    (9, Db::migrate_v9),
    (10, Db::migrate_v10),
    (11, Db::migrate_v11),
    (12, Db::migrate_v12),
    (13, Db::migrate_v13),
    (14, Db::migrate_v14),
    (15, Db::migrate_v15),
    (16, Db::migrate_v16),
];

impl Db {
    /// Bring the db at `path` up to schema `target` (#283). Nothing happens
    /// when it is there already. Otherwise the steps run in one transaction
    /// that holds the write lock from before the first read, so two
    /// processes that start together never migrate the same db twice, and a
    /// step that fails leaves the db at the schema it had. A db that already
    /// holds tables is copied first ([`schema::backup_before_migration`]);
    /// when that copy cannot be made, nothing is migrated.
    pub(super) fn migrate(&self, path: &Path, target: i64) -> Result<()> {
        let conn = self.lock();
        if schema::user_version(&conn)? >= target {
            return Ok(());
        }
        conn.busy_timeout(MIGRATE_WAIT)?;
        let done = Self::migrate_locked(&conn, path, target);
        conn.busy_timeout(BUSY_WAIT)?;
        done
    }

    fn migrate_locked(conn: &Connection, path: &Path, target: i64) -> Result<()> {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        // Read again under the lock: another process may have migrated it
        // while this one waited.
        let version = schema::user_version(&tx)?;
        if version > target {
            return Err(SchemaTooNew::new(path, version, target).into());
        }
        if version == target {
            return Ok(());
        }
        let tables: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
            [],
            |r| r.get(0),
        )?;
        if tables > 0 {
            schema::backup_before_migration(path, version, target)?;
        }
        for (n, step) in STEPS {
            if version < n && n <= target {
                step(&tx)?;
                tx.pragma_update(None, "user_version", n)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// `hub_usage_daily`: the hub's own per-worker, per-provider, per-day
    /// usage roll-up (#316), upserted from each worker's `GET /usage/daily`.
    /// Worker-side gc deletes usage rows with their tasks; this table keeps
    /// the days, and a machine that is down keeps its history. An extra
    /// table, so an older binary never reads or drops it.
    fn migrate_v11(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_usage_daily (
                worker TEXT NOT NULL,
                provider TEXT NOT NULL,
                day TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT '',
                runs INTEGER NOT NULL DEFAULT 0,
                successes INTEGER NOT NULL DEFAULT 0,
                input INTEGER NOT NULL DEFAULT 0,
                cached INTEGER NOT NULL DEFAULT 0,
                cache_write INTEGER NOT NULL DEFAULT 0,
                output INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL,
                at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (worker, provider, day)
            );
            "#,
        )?;
        Ok(())
    }

    /// `hub_quota_samples`: the quota % of each provider window on each
    /// worker over time (#318), for the trend lines on the hub page. An
    /// extra table, so an older binary never reads or drops it. Schema 12:
    /// 11 is already `hub_usage_daily` on main.
    fn migrate_v12(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_quota_samples (
                worker TEXT NOT NULL,
                provider TEXT NOT NULL,
                metric TEXT NOT NULL,
                pct REAL NOT NULL,
                resets_at TEXT NOT NULL DEFAULT '',
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hub_quota_samples
                ON hub_quota_samples(worker, provider, metric, at);
            "#,
        )?;
        Ok(())
    }

    /// `tasks.bot` (#673): which assistant of the roster (`[[telegram.bot]]`)
    /// a chat session belongs to. Chat sessions are task rows (`tg<chat>`,
    /// `sl_<channel>`), so this is the chats' bot column; `runs.bot` is the
    /// bot a run ran as. Every existing row
    /// gets `''`, the default assistant ([`crate::config::DEFAULT_BOT`]), so
    /// with no roster nothing changes. Additive and idempotent. The items and
    /// automations tables are not schema steps: their `bot` column is added
    /// by `ensure_bot_column` when they are written.
    fn migrate_v16(conn: &Connection) -> Result<()> {
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN bot TEXT NOT NULL DEFAULT ''",
        )?;
        // The bot an assistant run ran as, so what its reply does (the turn
        // log, `ATR:` memory commands) stays with that bot even when the
        // chat moves to another one before the reply is handled.
        ddl(
            conn,
            "ALTER TABLE runs ADD COLUMN bot TEXT NOT NULL DEFAULT ''",
        )
    }

    /// The per-task kill-switch (#665): `tasks.kill_switch` holds a task's
    /// own limits (JSON, empty = inherit); `runs.turns` the agent turns a
    /// run took, `runs.failure_sig` its failure signature (empty = it did not
    /// fail, `NULL` = not classified) and `runs.progress` a work-tree
    /// fingerprint for the no-progress check. Additive and idempotent.
    fn migrate_v15(conn: &Connection) -> Result<()> {
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN kill_switch TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE runs ADD COLUMN turns INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN failure_sig TEXT")?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN progress TEXT")?;
        // Runs from before the column count one turn when they used tokens,
        // the same fallback a finished run gets, so a window open across the
        // upgrade keeps its turn total.
        conn.execute(
            "UPDATE runs SET turns = 1 WHERE turns = 0
             AND EXISTS (SELECT 1 FROM usage u WHERE u.run_id = runs.id
                         AND u.input + u.output + u.cache_read > 0)",
            [],
        )?;
        Ok(())
    }

    /// `runs.pid_started`: OS start token captured alongside `runs.pid`
    /// (#556) so orphan kill and liveness checks verify process identity and
    /// survive PID reuse. Existing rows keep `NULL` (unknown identity: never
    /// tree-killed on a bare PID match). Additive and idempotent.
    fn migrate_v14(conn: &Connection) -> Result<()> {
        let have: bool = {
            let mut st = conn.prepare("PRAGMA table_info(runs)")?;
            let rows = st.query_map([], |r| r.get::<_, String>(1))?;
            let mut found = false;
            for name in rows {
                found |= name? == "pid_started";
            }
            found
        };
        if !have {
            conn.execute("ALTER TABLE runs ADD COLUMN pid_started TEXT", [])?;
        }
        Ok(())
    }

    /// `hub_worker_samples`: one load and memory reading per worker per
    /// status poll (#321), for the 24 h line on each machine card. An extra
    /// table, so an older binary never reads or drops it. Schema 13: 11 is
    /// `hub_usage_daily` and 12 is `hub_quota_samples`.
    fn migrate_v13(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_worker_samples (
                worker TEXT NOT NULL,
                at TEXT NOT NULL,
                load_per_core REAL NOT NULL,
                mem_avail_mb INTEGER,
                mem_free_pct REAL,
                slots_json TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (worker, at)
            );
            "#,
        )?;
        Ok(())
    }

    /// `tasks.finished_at`: when a task reached the status it rests in
    /// (#246). `updated` was read as that time, but every label poll, cursor
    /// move and owner or slot write moves it. Rows that already rest get the
    /// end of their newest finished run; one with no run keeps the column
    /// empty and readers fall back to `updated`. An extra column with a
    /// default: an older binary neither selects nor needs it. Idempotent.
    fn migrate_v10(conn: &Connection) -> Result<()> {
        let have: bool = {
            let mut st = conn.prepare("PRAGMA table_info(tasks)")?;
            let rows = st.query_map([], |r| r.get::<_, String>(1))?;
            let mut found = false;
            for name in rows {
                found |= name? == "finished_at";
            }
            found
        };
        if !have {
            conn.execute(
                "ALTER TABLE tasks ADD COLUMN finished_at TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        let resting = RESTING_STATUSES
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute(
            &format!(
                r#"UPDATE tasks SET finished_at = COALESCE(
                       (SELECT MAX(r.ended) FROM runs r
                         WHERE r.task_key = tasks.key AND r.ended IS NOT NULL),
                       '')
                   WHERE finished_at = '' AND status IN ({resting})"#
            ),
            [],
        )?;
        Ok(())
    }

    /// `hub_baseline`: what each worker already showed the first time this
    /// hub read it (#234). Rows with an empty `task_key` are markers (the
    /// worker has been read; an empty `worker` too means this state db has
    /// been looked at). An extra table, so an older binary never reads or
    /// drops it.
    fn migrate_v9(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_baseline (
                worker TEXT NOT NULL,
                task_key TEXT NOT NULL,
                stamp TEXT NOT NULL DEFAULT '',
                at TEXT NOT NULL,
                PRIMARY KEY (worker, task_key)
            );
            "#,
        )?;
        Ok(())
    }

    /// `hub_heartbeats`: the last report each worker pushed to this hub
    /// (`POST /hub/report`, #211). An extra table, so an older binary that
    /// opens this database never reads or drops it.
    fn migrate_v8(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_heartbeats (
                worker TEXT PRIMARY KEY,
                at TEXT NOT NULL,
                version TEXT NOT NULL DEFAULT '',
                interval_secs INTEGER NOT NULL DEFAULT 0,
                running INTEGER NOT NULL DEFAULT 0,
                queued INTEGER NOT NULL DEFAULT 0,
                detail TEXT NOT NULL DEFAULT '',
                last_event TEXT NOT NULL DEFAULT '',
                last_event_at TEXT NOT NULL DEFAULT '',
                reports INTEGER NOT NULL DEFAULT 0
            );
            "#,
        )?;
        Ok(())
    }

    /// Add `route_reason` to `tasks` and `hub_lanes` (#197 smart router).
    /// Idempotent via `PRAGMA table_info`.
    fn migrate_v7(conn: &Connection) -> Result<()> {
        for table in ["tasks", "hub_lanes"] {
            let mut have = std::collections::HashSet::new();
            {
                let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
                let rows = st.query_map([], |r| r.get::<_, String>(1))?;
                for name in rows {
                    have.insert(name?);
                }
            }
            if !have.contains("route_reason") {
                conn.execute(
                    &format!(
                        "ALTER TABLE {table} ADD COLUMN route_reason TEXT NOT NULL DEFAULT ''"
                    ),
                    [],
                )?;
            }
        }
        Ok(())
    }

    /// Add per-run prompt-cache classification columns to `runs`. Idempotent.
    fn migrate_v6(conn: &Connection) -> Result<()> {
        let mut have = std::collections::HashSet::new();
        {
            let mut st = conn.prepare("PRAGMA table_info(runs)")?;
            let rows = st.query_map([], |r| r.get::<_, String>(1))?;
            for name in rows {
                have.insert(name?);
            }
        }
        for (name, ddl) in [
            ("cache_class", "TEXT"),
            ("cache_reason", "TEXT"),
            ("cache_sig", "TEXT"),
            ("cache_idle_secs", "INTEGER"),
        ] {
            if !have.contains(name) {
                conn.execute(&format!("ALTER TABLE runs ADD COLUMN {name} {ddl}"), [])?;
            }
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_runs_session_id ON runs(session_id, provider, id) WHERE session_id IS NOT NULL",
            [],
        )?;
        Ok(())
    }

    /// Add `head_sha` and `labels_sig` to `hub_lanes` and create `hub_events`
    /// for DBs upgrading from v4. Idempotent.
    fn migrate_v5(conn: &Connection) -> Result<()> {
        let mut have = std::collections::HashSet::new();
        {
            let mut st = conn.prepare("PRAGMA table_info(hub_lanes)")?;
            let rows = st.query_map([], |r| r.get::<_, String>(1))?;
            for name in rows {
                have.insert(name?);
            }
        }
        for (name, ddl) in [
            ("head_sha", "TEXT NOT NULL DEFAULT ''"),
            ("labels_sig", "TEXT NOT NULL DEFAULT ''"),
        ] {
            if !have.contains(name) {
                conn.execute(
                    &format!("ALTER TABLE hub_lanes ADD COLUMN {name} {ddl}"),
                    [],
                )?;
            }
        }
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                issue INTEGER NOT NULL,
                lane TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL,
                detail TEXT NOT NULL DEFAULT '',
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hub_events_issue ON hub_events(repo, issue, id);
            "#,
        )?;
        Ok(())
    }

    /// Re-add `tasks` columns that were only ever added inside `migrate_v1`,
    /// which is skipped for DBs already at user_version >= 3 (so an upgrade
    /// crashed with `no such column: liveness_paths`). Idempotent: each column
    /// is added only when `PRAGMA table_info` does not list it.
    fn migrate_v4(conn: &Connection) -> Result<()> {
        let mut have = std::collections::HashSet::new();
        {
            let mut st = conn.prepare("PRAGMA table_info(tasks)")?;
            let rows = st.query_map([], |r| r.get::<_, String>(1))?;
            for name in rows {
                have.insert(name?);
            }
        }
        const COLS: &[(&str, &str)] = &[
            ("stall_resumes", "INTEGER"),
            ("overflow_on_cap", "INTEGER"),
            ("run_timeout", "TEXT NOT NULL DEFAULT ''"),
            ("check_only", "INTEGER NOT NULL DEFAULT 0"),
            ("loop_flows", "TEXT NOT NULL DEFAULT ''"),
            ("loop_flows_note", "TEXT NOT NULL DEFAULT ''"),
            ("liveness_paths", "TEXT"),
        ];
        for (name, ddl) in COLS {
            if !have.contains(*name) {
                conn.execute(&format!("ALTER TABLE tasks ADD COLUMN {name} {ddl}"), [])?;
            }
        }
        Ok(())
    }

    fn migrate_v3(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS model_cooldown (
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                until TEXT NOT NULL,
                PRIMARY KEY (provider, model)
            );
            "#,
        )?;
        Ok(())
    }

    fn migrate_v2(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_events_run_id ON events(run_id);
            CREATE INDEX IF NOT EXISTS idx_events_recorded ON events(recorded);
            CREATE INDEX IF NOT EXISTS idx_runs_task_key ON runs(task_key);
            CREATE INDEX IF NOT EXISTS idx_runs_open ON runs(ended) WHERE ended IS NULL;
            CREATE INDEX IF NOT EXISTS idx_runs_provider_open ON runs(provider, ended) WHERE ended IS NULL;
            CREATE INDEX IF NOT EXISTS idx_messages_pending ON messages(task_key, consumed_by_run) WHERE consumed_by_run IS NULL;
            CREATE INDEX IF NOT EXISTS idx_verify_results_run_id ON verify_results(run_id);
            CREATE INDEX IF NOT EXISTS idx_usage_provider_recorded ON usage(provider, recorded);
            CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
            CREATE INDEX IF NOT EXISTS idx_tasks_parent_key ON tasks(parent_key) WHERE parent_key IS NOT NULL;
            "#,
        )?;
        Ok(())
    }

    fn migrate_v1(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS tasks (
                key TEXT PRIMARY KEY,
                repo TEXT,
                issue INTEGER,
                status TEXT NOT NULL,
                provider TEXT,
                session_id TEXT,
                worktree TEXT,
                stall_retries INTEGER NOT NULL DEFAULT 0,
                handoff TEXT,
                tried TEXT,
                comment_cursor TEXT,
                created TEXT NOT NULL,
                updated TEXT NOT NULL,
                shadow INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_key TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                pid INTEGER,
                started TEXT NOT NULL,
                ended TEXT,
                outcome TEXT,
                last_event_at TEXT,
                exit_code INTEGER,
                session_id TEXT,
                FOREIGN KEY(task_key) REFERENCES tasks(key)
            );
            CREATE TABLE IF NOT EXISTS turns (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id INTEGER NOT NULL,
                task_key TEXT NOT NULL,
                started TEXT NOT NULL,
                ended TEXT,
                outcome TEXT,
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_key TEXT NOT NULL,
                body TEXT NOT NULL,
                source TEXT NOT NULL,
                received TEXT NOT NULL,
                consumed_by_run INTEGER,
                FOREIGN KEY(task_key) REFERENCES tasks(key)
            );
            CREATE TABLE IF NOT EXISTS usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id INTEGER NOT NULL,
                turn_id INTEGER,
                provider TEXT NOT NULL,
                input INTEGER NOT NULL DEFAULT 0,
                output INTEGER NOT NULL DEFAULT 0,
                cache_read INTEGER NOT NULL DEFAULT 0,
                cache_write INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL,
                cost_kind TEXT,
                raw_json TEXT,
                recorded TEXT NOT NULL,
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            CREATE TABLE IF NOT EXISTS provider_state (
                name TEXT PRIMARY KEY,
                cooldown_until TEXT,
                degraded INTEGER NOT NULL DEFAULT 0,
                degraded_until TEXT
            );
            CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id INTEGER NOT NULL,
                recorded TEXT NOT NULL,
                kind TEXT NOT NULL,
                raw_json TEXT NOT NULL,
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            CREATE TABLE IF NOT EXISTS task_sessions (
                task_key TEXT NOT NULL,
                provider TEXT NOT NULL,
                session_id TEXT NOT NULL,
                updated TEXT NOT NULL,
                PRIMARY KEY (task_key, provider)
            );
            CREATE TABLE IF NOT EXISTS shadow_results (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_key TEXT NOT NULL,
                run_id INTEGER,
                provider TEXT NOT NULL,
                outcome TEXT NOT NULL,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                input INTEGER NOT NULL DEFAULT 0,
                output INTEGER NOT NULL DEFAULT 0,
                cache_read INTEGER NOT NULL DEFAULT 0,
                cache_write INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL NOT NULL DEFAULT 0,
                cache_hit REAL,
                tests TEXT,
                diff TEXT,
                diffstat TEXT,
                verify TEXT,
                recorded TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS verify_results (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id INTEGER NOT NULL,
                task_key TEXT NOT NULL,
                command TEXT NOT NULL,
                passed INTEGER NOT NULL,
                exit_code INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                output TEXT,
                recorded TEXT NOT NULL,
                FOREIGN KEY(run_id) REFERENCES runs(id)
            );
            "#,
        )?;
        ddl(
            conn,
            "ALTER TABLE provider_state ADD COLUMN degraded_until TEXT",
        )?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN handoff TEXT")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN shadow INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(conn, "ALTER TABLE shadow_results ADD COLUMN diffstat TEXT")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN verify_retries INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(conn, "ALTER TABLE shadow_results ADD COLUMN verify TEXT")?;
        ddl(
            conn,
            "ALTER TABLE provider_state ADD COLUMN quota_reset_at TEXT",
        )?;
        ddl(
            conn,
            "ALTER TABLE provider_state ADD COLUMN last_limit_at TEXT",
        )?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS provider_limits (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider TEXT NOT NULL,
                recorded TEXT NOT NULL,
                reset_at TEXT,
                message TEXT,
                raw_json TEXT
            );
            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            "#,
        )?;
        ddl(
            conn,
            "ALTER TABLE provider_state ADD COLUMN enabled_override INTEGER",
        )?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN prefix_hash TEXT")?;
        ddl(
            conn,
            "ALTER TABLE usage ADD COLUMN is_resume INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN protect_tests_skip INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN labels TEXT")?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN checklist TEXT")?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS provider_usage (
                provider TEXT NOT NULL,
                window TEXT NOT NULL,
                utilization REAL,
                balance REAL,
                credit_usage_percent REAL,
                resets_at TEXT,
                status TEXT,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (provider, window)
            );
            "#,
        )?;
        ddl(
            conn,
            "ALTER TABLE provider_usage ADD COLUMN credit_usage_percent REAL",
        )?;
        ddl(
            conn,
            "DELETE FROM usage WHERE id NOT IN (SELECT MAX(id) FROM usage GROUP BY run_id)",
        )?;
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS usage_one_per_run ON usage(run_id)",
            [],
        )?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN parent_key TEXT")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN role TEXT NOT NULL DEFAULT 'worker'",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN deps TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN review_rounds INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN provider_hint TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN model_override TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN title TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN needs TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN workspace_kind TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN output_kind TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN output_spec TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN source_kind TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN result_text TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN result_diff TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN result_pr_url TEXT NOT NULL DEFAULT ''",
        )?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS lessons (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                text TEXT NOT NULL,
                task_key TEXT NOT NULL DEFAULT '',
                run_id INTEGER,
                signal TEXT NOT NULL,
                created TEXT NOT NULL,
                last_hit TEXT,
                hits INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0,
                shadow INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS lessons_repo ON lessons(repo);
            "#,
        )?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN lessons TEXT")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN pin_strict INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN compare_decision TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN clock_started TEXT NOT NULL DEFAULT ''",
        )?;
        // Retry/hold (retry-deps-gating) and owner stamps (tui-serve-coexist)
        // are additive: each `ALTER` / `CREATE TABLE IF NOT EXISTS` is
        // idempotent, so a v0.1.31 `state.db` upgrades regardless of which
        // feature's DDL ran first.
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN retry_attempt INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN retry_next_at TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN retry_reason TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN hold_reason TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN hold_notified INTEGER NOT NULL DEFAULT 0",
        )?;
        conn.execute_batch(
            r#"
            UPDATE tasks SET workspace_kind = CASE
                WHEN workspace_kind != '' THEN workspace_kind
                WHEN repo IS NULL OR repo = '' THEN 'none'
                ELSE 'git'
            END;
            UPDATE tasks SET output_kind = CASE
                WHEN output_kind != '' THEN output_kind
                ELSE 'reply'
            END;
            UPDATE tasks SET source_kind = CASE
                WHEN source_kind != '' THEN source_kind
                WHEN issue IS NOT NULL THEN 'github'
                ELSE 'cli'
            END;
            "#,
        )?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS idempotency (
                id_key TEXT PRIMARY KEY,
                request_hash TEXT NOT NULL,
                task_key TEXT NOT NULL,
                outcome TEXT NOT NULL DEFAULT '',
                created TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idempotency_task ON idempotency(task_key);
            "#,
        )?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN owner_pid INTEGER")?;
        ddl(conn, "ALTER TABLE runs ADD COLUMN owner_started TEXT")?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN owner_pid INTEGER")?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN owner_started TEXT")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN check_only INTEGER NOT NULL DEFAULT 0",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN run_timeout TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN stall_resumes INTEGER")?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN overflow_on_cap INTEGER")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN loop_flows TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN loop_flows_note TEXT NOT NULL DEFAULT ''",
        )?;
        ddl(conn, "ALTER TABLE tasks ADD COLUMN liveness_paths TEXT")?;
        ddl(
            conn,
            "ALTER TABLE tasks ADD COLUMN route_reason TEXT NOT NULL DEFAULT ''",
        )?;
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS owners (
                pid INTEGER NOT NULL,
                started TEXT NOT NULL,
                kind TEXT NOT NULL,
                heartbeat TEXT NOT NULL,
                PRIMARY KEY (pid, started)
            );
            CREATE INDEX IF NOT EXISTS owners_kind ON owners(kind);
            CREATE TABLE IF NOT EXISTS keepwarm_pings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_key TEXT NOT NULL,
                provider TEXT NOT NULL,
                session_id TEXT NOT NULL,
                at TEXT NOT NULL,
                ok INTEGER NOT NULL,
                warm INTEGER NOT NULL,
                input INTEGER NOT NULL DEFAULT 0,
                output INTEGER NOT NULL DEFAULT 0,
                cache_read INTEGER NOT NULL DEFAULT 0,
                cache_write INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL,
                note TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS keepwarm_task ON keepwarm_pings(task_key, provider);
            "#,
        )?;
        // Hub mode (`docs/HUB.md`): one row per assigned lane, one per end-wake.
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS hub_lanes (
                repo TEXT NOT NULL,
                issue INTEGER NOT NULL,
                lane TEXT NOT NULL DEFAULT '',
                intake TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL DEFAULT 'proof',
                worker TEXT NOT NULL,
                label TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'assigned',
                tries INTEGER NOT NULL DEFAULT 0,
                misses INTEGER NOT NULL DEFAULT 0,
                task_key TEXT NOT NULL DEFAULT '',
                detail TEXT NOT NULL DEFAULT '',
                created TEXT NOT NULL,
                updated TEXT NOT NULL,
                head_sha TEXT NOT NULL DEFAULT '',
                labels_sig TEXT NOT NULL DEFAULT '',
                route_reason TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (repo, issue, lane)
            );
            CREATE TABLE IF NOT EXISTS hub_wakes (
                repo TEXT NOT NULL,
                issue INTEGER NOT NULL,
                verdict TEXT NOT NULL,
                state TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                at TEXT NOT NULL,
                PRIMARY KEY (repo, issue)
            );
            -- One row per hub note (multi-class comment, class-label release).
            -- Extra table: a 0.1.66 binary never reads or drops it.
            CREATE TABLE IF NOT EXISTS hub_notes (
                repo TEXT NOT NULL,
                issue INTEGER NOT NULL,
                kind TEXT NOT NULL,
                sig TEXT NOT NULL,
                at TEXT NOT NULL,
                PRIMARY KEY (repo, issue, kind, sig)
            );
            CREATE TABLE IF NOT EXISTS hub_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                repo TEXT NOT NULL,
                issue INTEGER NOT NULL,
                lane TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL,
                detail TEXT NOT NULL DEFAULT '',
                at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_hub_events_issue ON hub_events(repo, issue, id);
            "#,
        )?;
        // One owner task per pool worktree. Released when that task is no
        // longer running, in flight, in a live run, or queued to continue
        // on this path. See `allocate_pool_slot`.
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS pool_slots (
                path TEXT PRIMARY KEY,
                slot INTEGER NOT NULL,
                task_key TEXT NOT NULL,
                acquired TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS pool_slots_task ON pool_slots(task_key);
            "#,
        )?;
        Self::normalize_legacy_usage(conn)?;
        Ok(())
    }

    /// Old Grok rows stored `prepaidBalance` cents and `creditUsagePercent`
    /// as-is with utilization blank. Convert once: balance/100, used fraction
    /// = percent/100. Empty `cost_kind`: `est` when a dollar figure exists,
    /// otherwise `plan` (cursor / spark / grok without an estimate). Grok
    /// rows that already have (or can recover) a cost stay `est`.
    fn normalize_legacy_usage(conn: &Connection) -> Result<()> {
        conn.execute(
            r#"UPDATE provider_usage
               SET utilization = credit_usage_percent / 100.0,
                   balance = CASE
                       WHEN balance IS NOT NULL THEN balance / 100.0
                       ELSE NULL
                   END
               WHERE utilization IS NULL
                 AND credit_usage_percent IS NOT NULL"#,
            [],
        )?;
        dedupe_provider_usage_windows(conn)?;
        conn.execute(
            r#"UPDATE usage SET cost_kind = 'est'
               WHERE cost_usd IS NOT NULL
                 AND (cost_kind IS NULL OR cost_kind = '')"#,
            [],
        )?;
        conn.execute(
            r#"UPDATE usage SET cost_kind = 'plan'
               WHERE cost_usd IS NULL
                 AND (cost_kind IS NULL OR cost_kind = '')"#,
            [],
        )?;
        recover_grok_cost_from_raw(conn)?;
        let grok_cache_done: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params!["usage_grok_cli_cache_read"],
                |r| r.get(0),
            )
            .optional()?;
        if grok_cache_done.as_deref() != Some("1") {
            recover_grok_cache_from_raw(conn)?;
            conn.execute(
                r#"INSERT INTO meta (key, value) VALUES ('usage_grok_cli_cache_read', '1')
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
                [],
            )?;
        }
        conn.execute(
            r#"UPDATE usage SET cost_kind = 'est'
               WHERE lower(provider) = 'grok'
                 AND cost_usd IS NOT NULL
                 AND cost_kind = 'plan'"#,
            [],
        )?;
        // `grok usage` reports `costUsdTicks` (1 USD = 1e10 ticks). Older atr
        // divided by 1e6, so those rows are 10,000x too high. Fix them once.
        let grok_ticks_done: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params!["usage_grok_ticks_1e10"],
                |r| r.get(0),
            )
            .optional()?;
        if grok_ticks_done.as_deref() != Some("1") {
            conn.execute(
                r#"UPDATE usage SET cost_usd = cost_usd / 10000.0
                   WHERE cost_usd IS NOT NULL
                     AND raw_json LIKE '%"source":"grok usage"%'"#,
                [],
            )?;
            conn.execute(
                r#"INSERT INTO meta (key, value) VALUES ('usage_grok_ticks_1e10', '1')
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
                [],
            )?;
        }
        // Codex-kind rows used to store inclusive input (cached ⊂ input).
        // Subtract once so totals and hit% match the live extractor.
        let codex_done: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params!["usage_codex_input_uncached"],
                |r| r.get(0),
            )
            .optional()?;
        if codex_done.as_deref() != Some("1") {
            conn.execute(
                r#"UPDATE usage SET input = input - cache_read
                   WHERE lower(provider) IN ('codex', 'spark')
                     AND cache_read > 0
                     AND input >= cache_read"#,
                [],
            )?;
            conn.execute(
                r#"INSERT INTO meta (key, value) VALUES ('usage_codex_input_uncached', '1')
                   ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
                [],
            )?;
        }
        Ok(())
    }
}

/// Merge `usage_period_type_*` rows onto their canonical window. Prefer a
/// row that already has utilization, then the latest `updated_at`.
fn dedupe_provider_usage_windows(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        r#"SELECT provider, window, utilization, balance, credit_usage_percent,
                  resets_at, status, updated_at
           FROM provider_usage"#,
    )?;
    let rows = stmt
        .query_map([], |r| {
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
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);

    let mut groups: HashMap<(String, String), Vec<ProviderUsageRow>> = HashMap::new();
    for r in rows {
        let canon = canonical_usage_window(&r.window);
        groups
            .entry((r.provider.clone(), canon))
            .or_default()
            .push(r);
    }
    for ((provider, canon), mut members) in groups {
        if members.len() == 1 && members[0].window == canon {
            continue;
        }
        members.sort_by(|a, b| {
            a.utilization
                .is_some()
                .cmp(&b.utilization.is_some())
                .then_with(|| a.updated_at.cmp(&b.updated_at))
        });
        let winner = members.pop().expect("group is non-empty");
        for loser in &members {
            conn.execute(
                "DELETE FROM provider_usage WHERE provider = ?1 AND window = ?2",
                params![loser.provider, loser.window],
            )?;
        }
        if winner.window != canon {
            conn.execute(
                "UPDATE provider_usage SET window = ?1 WHERE provider = ?2 AND window = ?3",
                params![canon, provider, winner.window],
            )?;
        }
    }
    Ok(())
}

/// Grok rows written from atr's `grok usage` record were re-parsed with the
/// generic extractor, which dropped `cachedReadTokens` and kept the inclusive
/// `inputTokens`. Re-derive them once from `raw_json`.
fn recover_grok_cache_from_raw(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        r#"SELECT id, raw_json FROM usage
           WHERE lower(provider) = 'grok'
             AND cache_read = 0
             AND raw_json LIKE '%"source":"grok usage"%'"#,
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for (id, raw) in rows {
        let Some(v) = raw.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) else {
            continue;
        };
        let u = crate::providers::extract_usage("grok", &v);
        if u.cache_read == 0 {
            continue;
        }
        conn.execute(
            "UPDATE usage SET input = ?1, cache_read = ?2, cache_write = ?3 WHERE id = ?4",
            params![
                u.input as i64,
                u.cache_read as i64,
                u.cache_write as i64,
                id
            ],
        )?;
    }
    Ok(())
}

/// Old grok usage rows sometimes stored the dollar figure only in `raw_json`
/// (progress last-wins or a backfill that saw `cost_usd` NULL).
fn recover_grok_cost_from_raw(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        r#"SELECT id, raw_json FROM usage
           WHERE lower(provider) = 'grok'
             AND cost_usd IS NULL"#,
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for (id, raw) in rows {
        let Some(raw) = raw.filter(|s| !s.is_empty()) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        if let Some(cost) = crate::providers::extract_usage("grok", &v).cost_usd {
            conn.execute(
                "UPDATE usage SET cost_usd = ?1, cost_kind = 'est' WHERE id = ?2",
                params![cost, id],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod ddl_tests {
    use super::ddl;

    #[test]
    fn duplicate_column_is_kept_and_any_other_error_names_the_statement() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (id INTEGER);").unwrap();
        ddl(&conn, "ALTER TABLE t ADD COLUMN extra TEXT").unwrap();
        ddl(&conn, "ALTER TABLE t ADD COLUMN extra TEXT").unwrap();
        let err = ddl(&conn, "ALTER TABLE missing ADD COLUMN extra TEXT").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("migration failed"), "{msg}");
        assert!(msg.contains("ALTER TABLE missing"), "{msg}");
        let err = ddl(&conn, "NOT SQL AT ALL").unwrap_err();
        assert!(err.to_string().contains("migration failed"), "{err}");
    }
}

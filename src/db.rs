use anyhow::{Context, Result};
use jiff::{SignedDuration, Timestamp};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// Strip Grok's `USAGE_PERIOD_TYPE_` prefix so `usage_period_type_weekly`
/// and `weekly` share one `provider_usage` primary key.
pub fn canonical_usage_window(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    lower
        .strip_prefix("usage_period_type_")
        .unwrap_or(&lower)
        .to_string()
}

pub fn now_rfc3339() -> String {
    crate::rfc3339::millis(Timestamp::now())
}

/// Keep-warm pings for one session since its last real run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeepWarmSince {
    pub count: u32,
    pub last_at: Option<String>,
    /// The latest ping failed or found the cache cold.
    pub last_cold: bool,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub key: String,
    pub repo: Option<String>,
    pub issue: Option<i64>,
    pub status: String,
    pub provider: Option<String>,
    pub session_id: Option<String>,
    pub worktree: Option<String>,
    pub stall_retries: i64,
    pub handoff: Option<String>,
    pub tried: Option<String>,
    pub created: String,
    pub updated: String,
    pub shadow: bool,
    pub verify_retries: i64,
    pub protect_tests_skip: bool,
    pub labels: String,
    pub parent_key: Option<String>,
    pub role: String,
    pub deps: String,
    pub review_rounds: i64,
    pub provider_hint: String,
    /// Model to use when the task runs on `provider_hint`; other providers
    /// keep their own. Empty = none.
    pub model_override: String,
    pub title: String,
    /// git | dir | none
    pub workspace_kind: String,
    /// reply | pr | issue_comment | branch | patch | text | webhook
    pub output_kind: String,
    /// webhook URL, patch path, telegram chat id, inbox results dir
    pub output_spec: String,
    /// github | mcp | cli | http | telegram | inbox
    pub source_kind: String,
    pub result_text: String,
    pub result_diff: String,
    pub result_pr_url: String,
    /// Comma list of required provider capabilities (browser, desktop).
    pub needs: String,
    /// Compare arm: run only on `provider`, never fail over to another one.
    pub pin_strict: bool,
    /// Compare parent: the judge's decision as JSON (empty until judged).
    pub compare_decision: String,
    /// When the per-task wall clock (`task_timeout`) was last restarted
    /// (retry or a new turn on a finished task); empty = first run.
    pub clock_started: String,
    /// Transient provider-error retries already scheduled (0 = none yet).
    pub retry_attempt: i64,
    /// RFC 3339; empty = not waiting on a retry.
    pub retry_next_at: String,
    pub retry_reason: String,
    /// Human-needed `after` hold (`held` status).
    pub hold_reason: String,
    pub hold_notified: bool,
    /// Proof/verification: success with no file changes is `checked`, not no-op.
    pub check_only: bool,
    /// Per-task `run_timeout` override (`90m`, `3h`). Empty = inherit.
    pub run_timeout: String,
    /// Per-task same-session resume budget. `None` = inherit.
    pub stall_resumes: Option<u32>,
    /// Per-task overflow-on-cap. `None` = inherit.
    pub overflow_on_cap: Option<bool>,
    /// Comma-separated Dev Client flow ids for a Nixer proof lane. Empty = none.
    pub loop_flows: String,
    /// Why `loop_flows` was chosen (explicit, derived, fallback, or ignored).
    pub loop_flows_note: String,
}

impl Default for Task {
    fn default() -> Self {
        Self {
            key: String::new(),
            repo: None,
            issue: None,
            status: "queued".into(),
            provider: None,
            session_id: None,
            worktree: None,
            stall_retries: 0,
            handoff: None,
            tried: None,
            created: String::new(),
            updated: String::new(),
            shadow: false,
            verify_retries: 0,
            protect_tests_skip: false,
            labels: String::new(),
            parent_key: None,
            role: "worker".into(),
            deps: String::new(),
            review_rounds: 0,
            provider_hint: String::new(),
            model_override: String::new(),
            title: String::new(),
            workspace_kind: "git".into(),
            output_kind: "reply".into(),
            output_spec: String::new(),
            source_kind: String::new(),
            result_text: String::new(),
            result_diff: String::new(),
            result_pr_url: String::new(),
            needs: String::new(),
            pin_strict: false,
            compare_decision: String::new(),
            clock_started: String::new(),
            retry_attempt: 0,
            retry_next_at: String::new(),
            retry_reason: String::new(),
            hold_reason: String::new(),
            hold_notified: false,
            check_only: false,
            run_timeout: String::new(),
            stall_resumes: None,
            overflow_on_cap: None,
            loop_flows: String::new(),
            loop_flows_note: String::new(),
        }
    }
}

const TASK_SELECT: &str = "key, repo, issue, status, provider, session_id, worktree,
                          stall_retries, handoff, tried, created, updated, shadow,
                          verify_retries, protect_tests_skip, labels, parent_key, role,
                          deps, review_rounds, provider_hint, title,
                          workspace_kind, output_kind, output_spec, source_kind,
                          result_text, result_diff, result_pr_url, needs,
                          pin_strict, compare_decision, clock_started,
                          retry_attempt, retry_next_at, retry_reason,
                          hold_reason, hold_notified, model_override, check_only,
                          run_timeout, stall_resumes, overflow_on_cap,
                          loop_flows, loop_flows_note";

const RUN_SELECT: &str = "id, task_key, provider, model, pid, started, ended, outcome,
                          last_event_at, exit_code, session_id, handoff, prefix_hash,
                          owner_pid, owner_started";

#[derive(Debug, Clone)]
pub struct RunRow {
    pub id: i64,
    pub task_key: String,
    pub provider: String,
    pub model: Option<String>,
    pub pid: Option<i64>,
    pub started: String,
    pub ended: Option<String>,
    pub outcome: Option<String>,
    pub last_event_at: Option<String>,
    pub exit_code: Option<i64>,
    pub session_id: Option<String>,
    pub handoff: Option<String>,
    pub prefix_hash: Option<String>,
    pub owner_pid: Option<i64>,
    pub owner_started: Option<String>,
}

impl RunRow {
    pub fn owner_alive(&self) -> bool {
        crate::owner::owner_alive(
            self.owner_pid.unwrap_or(0),
            self.owner_started.as_deref().unwrap_or(""),
        )
    }
}

#[derive(Debug, Clone)]
pub struct ProviderUsageRow {
    pub provider: String,
    pub window: String,
    pub utilization: Option<f64>,
    pub balance: Option<f64>,
    pub credit_usage_percent: Option<f64>,
    pub resets_at: Option<String>,
    pub status: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderRunStats {
    pub provider: String,
    pub runs: i64,
    pub successes: i64,
    pub tokens: i64,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub run_id: i64,
    pub kind: String,
    pub raw: String,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: i64,
    pub body: String,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct IdempotencyRow {
    pub id_key: String,
    pub request_hash: String,
    pub task_key: String,
    pub outcome: String,
}

#[derive(Debug, Clone)]
pub struct UsageDay {
    pub provider: String,
    pub day: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub runs: i64,
}

#[derive(Debug, Clone)]
pub struct UsageRow {
    pub run_id: i64,
    pub provider: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: Option<f64>,
    pub cost_kind: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UsageDetail {
    pub provider: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub is_resume: bool,
}

/// One lane of a hub-assigned issue (`lane` is `""` for a whole-issue task).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HubLane {
    pub repo: String,
    pub issue: i64,
    pub lane: String,
    pub intake: String,
    pub kind: String,
    pub worker: String,
    pub label: String,
    /// `assigned`, `passed`, or `failed`.
    pub state: String,
    /// Retries/moves used (0 or 1).
    pub tries: i64,
    /// Consecutive status polls that could not reach the worker.
    pub misses: i64,
    pub task_key: String,
    pub detail: String,
    pub created: String,
}

const CURRENT_SCHEMA_VERSION: i64 = 2;

struct ForeignKeysOff<'a>(std::sync::MutexGuard<'a, Connection>);

impl<'a> ForeignKeysOff<'a> {
    fn new(conn: std::sync::MutexGuard<'a, Connection>) -> Result<Self> {
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        Ok(Self(conn))
    }
}

impl Drop for ForeignKeysOff<'_> {
    fn drop(&mut self) {
        let _ = self.0.pragma_update(None, "foreign_keys", "ON");
    }
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("create db dir {}", dir.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("open sqlite {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Db {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.lock();
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version >= CURRENT_SCHEMA_VERSION {
            return Ok(());
        }
        if version < 1 {
            Self::migrate_v1(&conn)?;
            conn.pragma_update(None, "user_version", 1i64)?;
        }
        if version < 2 {
            Self::migrate_v2(&conn)?;
            conn.pragma_update(None, "user_version", 2i64)?;
        }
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
        let _ = conn.execute(
            "ALTER TABLE provider_state ADD COLUMN degraded_until TEXT",
            [],
        );
        let _ = conn.execute("ALTER TABLE runs ADD COLUMN handoff TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN shadow INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE shadow_results ADD COLUMN diffstat TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN verify_retries INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE shadow_results ADD COLUMN verify TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE provider_state ADD COLUMN quota_reset_at TEXT",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE provider_state ADD COLUMN last_limit_at TEXT",
            [],
        );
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
        let _ = conn.execute(
            "ALTER TABLE provider_state ADD COLUMN enabled_override INTEGER",
            [],
        );
        let _ = conn.execute("ALTER TABLE runs ADD COLUMN prefix_hash TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE usage ADD COLUMN is_resume INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN protect_tests_skip INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE tasks ADD COLUMN labels TEXT", []);
        let _ = conn.execute("ALTER TABLE runs ADD COLUMN checklist TEXT", []);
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
        let _ = conn.execute(
            "ALTER TABLE provider_usage ADD COLUMN credit_usage_percent REAL",
            [],
        );
        let _ = conn.execute(
            "DELETE FROM usage WHERE id NOT IN (SELECT MAX(id) FROM usage GROUP BY run_id)",
            [],
        );
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS usage_one_per_run ON usage(run_id)",
            [],
        )?;
        let _ = conn.execute("ALTER TABLE tasks ADD COLUMN parent_key TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN role TEXT NOT NULL DEFAULT 'worker'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN deps TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN review_rounds INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN provider_hint TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN model_override TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN title TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN needs TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN workspace_kind TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN output_kind TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN output_spec TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN source_kind TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN result_text TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN result_diff TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN result_pr_url TEXT NOT NULL DEFAULT ''",
            [],
        );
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
        let _ = conn.execute("ALTER TABLE runs ADD COLUMN lessons TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN pin_strict INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN compare_decision TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN clock_started TEXT NOT NULL DEFAULT ''",
            [],
        );
        // Retry/hold (retry-deps-gating) and owner stamps (tui-serve-coexist)
        // are additive: each `ALTER` / `CREATE TABLE IF NOT EXISTS` is
        // idempotent, so a v0.1.31 `state.db` upgrades regardless of which
        // feature's DDL ran first.
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN retry_attempt INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN retry_next_at TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN retry_reason TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN hold_reason TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN hold_notified INTEGER NOT NULL DEFAULT 0",
            [],
        );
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
        let _ = conn.execute("ALTER TABLE runs ADD COLUMN owner_pid INTEGER", []);
        let _ = conn.execute("ALTER TABLE runs ADD COLUMN owner_started TEXT", []);
        let _ = conn.execute("ALTER TABLE tasks ADD COLUMN owner_pid INTEGER", []);
        let _ = conn.execute("ALTER TABLE tasks ADD COLUMN owner_started TEXT", []);
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN check_only INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN run_timeout TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute("ALTER TABLE tasks ADD COLUMN stall_resumes INTEGER", []);
        let _ = conn.execute("ALTER TABLE tasks ADD COLUMN overflow_on_cap INTEGER", []);
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN loop_flows TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE tasks ADD COLUMN loop_flows_note TEXT NOT NULL DEFAULT ''",
            [],
        );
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

    pub fn upsert_task(&self, key: &str, repo: &str, issue: Option<i64>) -> Result<Task> {
        self.upsert_task_spec(key, repo, issue, None, None, None, None)
    }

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
        let out = output_kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("reply");
        let spec = output_spec.unwrap_or("").trim();
        let src = source_kind
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| if issue.is_some() { "github" } else { "" });
        let conn = self.lock();
        conn.execute(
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
                    WHEN excluded.output_kind = '' THEN tasks.output_kind
                    ELSE excluded.output_kind
                END,
                output_spec = CASE
                    WHEN excluded.output_spec = '' THEN tasks.output_spec
                    ELSE excluded.output_spec
                END,
                source_kind = CASE
                    WHEN excluded.source_kind = '' THEN tasks.source_kind
                    ELSE excluded.source_kind
                END,
                updated = excluded.updated
            "#,
            params![key, repo, issue, now, ws, out, spec, src],
        )?;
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
            "SELECT {TASK_SELECT} FROM tasks WHERE role != 'reflect' ORDER BY updated DESC"
        ))?;
        let rows = stmt.query_map([], row_to_task)?;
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

    pub fn set_status(&self, key: &str, status: &str) -> Result<()> {
        let conn = self.lock();
        if status == "running" {
            let owner = crate::owner::current();
            conn.execute(
                r#"UPDATE tasks SET status = ?1, updated = ?2,
                       owner_pid = ?3, owner_started = ?4 WHERE key = ?5"#,
                params![status, now_rfc3339(), owner.pid, owner.started, key],
            )?;
        } else {
            conn.execute(
                r#"UPDATE tasks SET status = ?1, updated = ?2,
                       owner_pid = NULL, owner_started = NULL WHERE key = ?3"#,
                params![status, now_rfc3339(), key],
            )?;
        }
        Ok(())
    }

    /// Queue a task unless it is running, in one statement. A separate read
    /// then `set_status` races the scheduler's `claim_task` and can flip a
    /// task it just claimed back to `queued` while its run is live.
    pub fn queue_unless_running(&self, key: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE tasks SET status = 'queued', updated = ?1 WHERE key = ?2 AND status != 'running'",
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

    pub fn set_run_timeout(&self, key: &str, timeout: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET run_timeout = ?1, updated = ?2 WHERE key = ?3",
            params![timeout, now_rfc3339(), key],
        )?;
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

    /// Touched-flow list for a Nixer proof lane, plus the reason it was chosen.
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
            "SELECT {TASK_SELECT} FROM tasks WHERE parent_key = ?1 AND role != 'reflect' ORDER BY updated DESC"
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
            r#"UPDATE tasks SET status = 'running', updated = ?1,
                   owner_pid = ?2, owner_started = ?3
               WHERE key = ?4 AND status IN ('queued', 'waiting')"#,
            params![now_rfc3339(), owner.pid, owner.started, key],
        )?;
        Ok(n == 1)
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

    pub fn set_timestamps(&self, key: &str, created: &str, updated: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET created = ?1, updated = ?2 WHERE key = ?3",
            params![created, updated, key],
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

    pub fn set_task_labels(&self, key: &str, labels: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE tasks SET labels = ?1, updated = ?2 WHERE key = ?3",
            params![labels, now_rfc3339(), key],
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

    pub fn unconsume_run(&self, run_id: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE messages SET consumed_by_run = NULL WHERE consumed_by_run = ?1",
            params![run_id],
        )?;
        Ok(())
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
                                 owner_pid, owner_started)
               VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)"#,
            params![
                task_key,
                provider,
                model,
                now,
                owner.pid,
                owner.started.as_str(),
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(Some(id))
    }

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
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT pid, started FROM owners WHERE kind = ?1")?;
        let rows = stmt.query_map(params![kind], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (pid, started) = row?;
            if crate::owner::owner_alive(pid, &started) {
                return Ok(true);
            }
        }
        Ok(false)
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

    pub fn set_run_pid(&self, run_id: i64, pid: u32) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET pid = ?1 WHERE id = ?2",
            params![pid as i64, run_id],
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
                r#"SELECT COUNT(*) FROM runs
                   WHERE ended IS NOT NULL AND ended < ?1"#,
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
            r#"SELECT COUNT(*) FROM runs
               WHERE ended IS NOT NULL AND ended < ?1"#,
            params![before],
            |r| r.get(0),
        )?;
        if n > 0 {
            tx.execute(
                r#"DELETE FROM events WHERE run_id IN (
                       SELECT id FROM runs WHERE ended IS NOT NULL AND ended < ?1
                   )"#,
                params![before],
            )?;
            tx.execute(
                r#"DELETE FROM turns WHERE run_id IN (
                       SELECT id FROM runs WHERE ended IS NOT NULL AND ended < ?1
                   )"#,
                params![before],
            )?;
            tx.execute(
                r#"DELETE FROM verify_results WHERE run_id IN (
                       SELECT id FROM runs WHERE ended IS NOT NULL AND ended < ?1
                   )"#,
                params![before],
            )?;
            tx.execute(
                "DELETE FROM runs WHERE ended IS NOT NULL AND ended < ?1",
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

    pub fn finish_run(&self, run_id: i64, outcome: &str, exit_code: Option<i32>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET ended = ?1, outcome = ?2, exit_code = ?3 WHERE id = ?4",
            params![now_rfc3339(), outcome, exit_code, run_id],
        )?;
        Ok(())
    }

    pub fn set_run_outcome(&self, run_id: i64, outcome: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE runs SET outcome = ?1 WHERE id = ?2",
            params![outcome, run_id],
        )?;
        Ok(())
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

    /// Latest successful run end per provider.
    pub fn last_success_by_provider(&self) -> Result<HashMap<String, String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT provider, MAX(ended) FROM runs WHERE outcome = 'success' AND ended IS NOT NULL GROUP BY provider",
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

    /// Successful finished runs for this task+session. Used so a session's
    /// cold first run (including after stalls) does not trip the low-cache warn.
    pub fn successful_session_runs(&self, key: &str, session: &str) -> Result<i64> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            r#"SELECT COUNT(*) FROM runs
               WHERE task_key = ?1 AND session_id = ?2
                 AND ended IS NOT NULL AND outcome = 'success'"#,
            params![key, session],
            |r| r.get(0),
        )?;
        Ok(n)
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
            let _ = self.set_degraded_until(name, None);
        }
        Ok((cooling, degraded))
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
            r#"SELECT u.provider, u.recorded, u.input, u.output, u.cache_read, u.cache_write,
                      COALESCE(u.cost_usd, 0), t.repo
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
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        let mut acc: std::collections::BTreeMap<(std::cmp::Reverse<String>, String), UsageDay> =
            std::collections::BTreeMap::new();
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
            let day = crate::tz::DisplayTz::parse_utc(&recorded)
                .map(|t| tz.day(t))
                .unwrap_or_else(|| recorded.chars().take(10).collect());
            if day.as_str() < from_day || day.as_str() > to_day {
                continue;
            }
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

    pub fn usage_detail_range(
        &self,
        from_day: &str,
        to_day: &str,
        tz: &crate::tz::DisplayTz,
        repo_paths: Option<&[String]>,
    ) -> Result<Vec<UsageDetail>> {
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
            let day = crate::tz::DisplayTz::parse_utc(&recorded)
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

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get::<_, String>(0)
            })
            .optional()?;
        Ok(v)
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
                    tries, misses, task_key, detail, created, updated)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
                params![
                    repo, issue, l.lane, l.intake, l.kind, l.worker, l.label, l.state, l.tries,
                    l.misses, l.task_key, l.detail, now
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
        })
    }

    const HUB_LANE_COLS: &'static str =
        "repo, issue, lane, intake, kind, worker, label, state, tries, misses, task_key, detail, created";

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
                tries, misses, task_key, detail, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
            params![
                l.repo, l.issue, l.lane, l.intake, l.kind, l.worker, l.label, l.state, l.tries,
                l.misses, l.task_key, l.detail, now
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

    /// Update one lane after a status poll, retry, or move.
    pub fn hub_update_lane(&self, l: &HubLane) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE hub_lanes SET worker = ?4, label = ?5, state = ?6, tries = ?7, misses = ?8,
                 task_key = ?9, detail = ?10, updated = ?11
             WHERE repo = ?1 AND issue = ?2 AND lane = ?3",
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
                now_rfc3339()
            ],
        )?;
        Ok(())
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

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT INTO meta (key, value) VALUES (?1, ?2)
               ON CONFLICT(key) DO UPDATE SET value = excluded.value"#,
            params![key, value],
        )?;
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

fn row_to_task(r: &rusqlite::Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        key: r.get(0)?,
        repo: r.get(1)?,
        issue: r.get(2)?,
        status: r.get(3)?,
        provider: r.get(4)?,
        session_id: r.get(5)?,
        worktree: r.get(6)?,
        stall_retries: r.get(7)?,
        handoff: r.get(8)?,
        tried: r.get(9)?,
        created: r.get(10)?,
        updated: r.get(11)?,
        shadow: r.get::<_, i64>(12).unwrap_or(0) != 0,
        verify_retries: r.get::<_, i64>(13).unwrap_or(0),
        protect_tests_skip: r.get::<_, i64>(14).unwrap_or(0) != 0,
        labels: r.get::<_, Option<String>>(15)?.unwrap_or_default(),
        parent_key: r.get::<_, Option<String>>(16).ok().flatten(),
        role: r
            .get::<_, Option<String>>(17)?
            .unwrap_or_else(|| "worker".into()),
        deps: r.get::<_, Option<String>>(18)?.unwrap_or_default(),
        review_rounds: r.get::<_, i64>(19).unwrap_or(0),
        provider_hint: r.get::<_, Option<String>>(20)?.unwrap_or_default(),
        title: r.get::<_, Option<String>>(21)?.unwrap_or_default(),
        workspace_kind: r.get::<_, Option<String>>(22)?.unwrap_or_default(),
        output_kind: r.get::<_, Option<String>>(23)?.unwrap_or_default(),
        output_spec: r.get::<_, Option<String>>(24)?.unwrap_or_default(),
        source_kind: r.get::<_, Option<String>>(25)?.unwrap_or_default(),
        result_text: r.get::<_, Option<String>>(26)?.unwrap_or_default(),
        result_diff: r.get::<_, Option<String>>(27)?.unwrap_or_default(),
        result_pr_url: r.get::<_, Option<String>>(28)?.unwrap_or_default(),
        needs: r.get::<_, Option<String>>(29)?.unwrap_or_default(),
        pin_strict: r.get::<_, Option<i64>>(30)?.unwrap_or(0) != 0,
        compare_decision: r.get::<_, Option<String>>(31)?.unwrap_or_default(),
        clock_started: r.get::<_, Option<String>>(32)?.unwrap_or_default(),
        retry_attempt: r.get::<_, Option<i64>>(33)?.unwrap_or(0),
        retry_next_at: r.get::<_, Option<String>>(34)?.unwrap_or_default(),
        retry_reason: r.get::<_, Option<String>>(35)?.unwrap_or_default(),
        hold_reason: r.get::<_, Option<String>>(36)?.unwrap_or_default(),
        hold_notified: r.get::<_, Option<i64>>(37)?.unwrap_or(0) != 0,
        model_override: r.get::<_, Option<String>>(38)?.unwrap_or_default(),
        check_only: r.get::<_, Option<i64>>(39)?.unwrap_or(0) != 0,
        run_timeout: r.get::<_, Option<String>>(40)?.unwrap_or_default(),
        stall_resumes: r
            .get::<_, Option<i64>>(41)?
            .and_then(|n| u32::try_from(n).ok()),
        overflow_on_cap: r.get::<_, Option<i64>>(42)?.map(|n| n != 0),
        loop_flows: r.get::<_, Option<String>>(43)?.unwrap_or_default(),
        loop_flows_note: r.get::<_, Option<String>>(44)?.unwrap_or_default(),
    })
}

#[derive(Debug, Clone)]
pub struct ShadowResult {
    pub task_key: String,
    pub run_id: Option<i64>,
    pub provider: String,
    pub outcome: String,
    pub duration_ms: i64,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub cache_hit: Option<f64>,
    pub tests: String,
    pub diff: String,
    pub diffstat: String,
    pub verify: String,
    pub recorded: String,
}

#[derive(Debug, Clone)]
pub struct VerifyCheck {
    pub command: String,
    pub passed: bool,
    pub exit_code: i32,
    pub duration_ms: i64,
    pub output: String,
    pub recorded: String,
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

fn row_to_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        task_key: r.get(1)?,
        provider: r.get(2)?,
        model: r.get(3)?,
        pid: r.get(4)?,
        started: r.get(5)?,
        ended: r.get(6)?,
        outcome: r.get(7)?,
        last_event_at: r.get(8)?,
        exit_code: r.get(9)?,
        session_id: r.get(10)?,
        handoff: r.get(11)?,
        prefix_hash: r.get::<_, Option<String>>(12)?,
        owner_pid: r.get(13).ok().flatten(),
        owner_started: r.get(14).ok().flatten(),
    })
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

fn task_open_run_live(conn: &Connection, task_key: &str) -> Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT owner_pid, owner_started, pid FROM runs WHERE task_key = ?1 AND ended IS NULL",
    )?;
    let rows = stmt
        .query_map(params![task_key], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for (owner_pid, owner_started, pid) in rows {
        if crate::owner::owner_alive(
            owner_pid.unwrap_or(0),
            owner_started.as_deref().unwrap_or(""),
        ) {
            return Ok(true);
        }
        if pid_alive(pid.unwrap_or(0)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_open_run_conn(conn: &Connection, key: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE task_key = ?1 AND ended IS NULL",
        params![key],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

fn delete_refuse_reason_conn(conn: &Connection, key: &str) -> Result<Option<String>> {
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

fn delete_task_rows_conn(conn: &Connection, key: &str) -> Result<()> {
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
    conn.execute("DELETE FROM tasks WHERE key = ?1", params![key])?;
    Ok(())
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

fn count_live_provider_runs_locked(conn: &Connection, provider: &str) -> Result<u32> {
    let mut stmt = conn.prepare(
        "SELECT owner_pid, owner_started FROM runs WHERE ended IS NULL AND provider = ?1",
    )?;
    let rows = stmt.query_map(params![provider], |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    let mut n = 0u32;
    for row in rows {
        let (pid, started) = row?;
        if crate::owner::owner_alive(pid.unwrap_or(0), started.as_deref().unwrap_or("")) {
            n += 1;
        }
    }
    Ok(n)
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        run_id: r.get(0)?,
        kind: r.get(1)?,
        raw: r.get(2)?,
    })
}

fn row_to_idempotency(r: &rusqlite::Row<'_>) -> rusqlite::Result<IdempotencyRow> {
    Ok(IdempotencyRow {
        id_key: r.get(0)?,
        request_hash: r.get(1)?,
        task_key: r.get(2)?,
        outcome: r.get(3)?,
    })
}

pub fn pid_alive(pid: i64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn cooldown_rfc3339(d: std::time::Duration) -> String {
    let until =
        Timestamp::now() + SignedDuration::try_from(d).unwrap_or(SignedDuration::from_mins(30));
    crate::rfc3339::millis(until)
}

fn future_ts(s: Option<&str>) -> bool {
    ts_in_future(s, Timestamp::now())
}

pub fn ts_in_future(s: Option<&str>, now: Timestamp) -> bool {
    s.and_then(crate::rfc3339::parse)
        .map(|t| t > now)
        .unwrap_or(false)
}

/// One stored lesson: a short, evidence-backed note for a repo. `task_key`,
/// `run_id` and `signal` come from atr's own records (or `manual`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Lesson {
    pub id: i64,
    pub repo: String,
    pub text: String,
    pub task_key: String,
    pub run_id: Option<i64>,
    pub signal: String,
    pub created: String,
    pub last_hit: Option<String>,
    pub hits: i64,
    pub pinned: bool,
    pub shadow: bool,
}

/// Fields for a new lesson.
#[derive(Debug, Clone, Default)]
pub struct NewLesson<'a> {
    pub repo: &'a str,
    pub text: &'a str,
    pub task_key: &'a str,
    pub run_id: Option<i64>,
    pub signal: &'a str,
    pub shadow: bool,
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_unless_running_never_overwrites_running() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("q-1", "/tmp/r", None).unwrap();
        assert!(db.claim_task("q-1").unwrap());
        assert!(!db.queue_unless_running("q-1").unwrap());
        assert_eq!(db.get_task("q-1").unwrap().unwrap().status, "running");
        db.set_status("q-1", "waiting").unwrap();
        assert!(db.queue_unless_running("q-1").unwrap());
        assert_eq!(db.get_task("q-1").unwrap().unwrap().status, "queued");
    }

    #[test]
    fn ts_in_future_accepts_mixed_historical_strings() {
        let now = crate::rfc3339::parse("2026-10-13T12:00:00Z").unwrap();
        assert!(!ts_in_future(Some("2026-10-13T12:00:00.000Z"), now));
        assert!(!ts_in_future(Some("2026-10-13T12:00:00Z"), now));
        assert!(!ts_in_future(Some("2026-10-13T12:00:00.000+00:00"), now));
        assert!(ts_in_future(Some("2026-10-13T12:00:00.001Z"), now));
        assert!(!ts_in_future(Some("2026-10-13T11:59:59.000Z"), now));
    }

    fn new_lesson<'a>(repo: &'a str, text: &'a str) -> NewLesson<'a> {
        NewLesson {
            repo,
            text,
            signal: "manual",
            ..Default::default()
        }
    }

    #[test]
    fn lessons_prune_oldest_unpinned_and_keep_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let a = db.add_lesson(&new_lesson("app", "a"), 3).unwrap();
        let b = db.add_lesson(&new_lesson("app", "b"), 3).unwrap();
        let c = db.add_lesson(&new_lesson("app", "c"), 3).unwrap();
        db.add_lesson(&new_lesson("other", "x"), 3).unwrap();
        assert!(db.set_lesson_pinned(a, true).unwrap());
        // b was hit recently, so c (older activity) goes first once over cap.
        {
            let conn = db.lock();
            conn.execute(
                "UPDATE lessons SET created = '2026-01-01T00:00:00Z' WHERE repo = 'app'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE lessons SET last_hit = '2026-06-01T00:00:00Z' WHERE id = ?1",
                params![b],
            )
            .unwrap();
        }
        let d = db.add_lesson(&new_lesson("app", "d"), 3).unwrap();
        let ids: Vec<i64> = db
            .list_lessons(Some("app"))
            .unwrap()
            .iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&a), "pinned kept");
        assert!(ids.contains(&b), "recently hit kept");
        assert!(ids.contains(&d), "new one kept");
        assert!(!ids.contains(&c), "oldest unpinned pruned");
        assert_eq!(ids[0], a, "pinned listed first");
        assert_eq!(db.list_lessons(Some("other")).unwrap().len(), 1);
        assert_eq!(db.list_lessons(None).unwrap().len(), 4);
        assert_eq!(
            db.lesson_counts().unwrap(),
            vec![("app".into(), 3), ("other".into(), 1)]
        );
    }

    #[test]
    fn lessons_clear_pin_and_run_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let a = db.add_lesson(&new_lesson("app", "a"), 20).unwrap();
        let b = db.add_lesson(&new_lesson("app", "b"), 20).unwrap();
        assert!(!db.set_lesson_pinned(999, true).unwrap());
        db.upsert_task("app-1", "", None).unwrap();
        let run = db.start_run("app-1", "claude", "").unwrap();
        db.record_lessons_injected(run, &[a, b]).unwrap();
        assert_eq!(db.run_lessons(run).unwrap(), vec![a, b]);
        assert_eq!(db.get_lesson(a).unwrap().unwrap().hits, 1);
        assert_eq!(db.clear_lessons("app", Some(a)).unwrap(), 1);
        assert_eq!(db.clear_lessons("other", None).unwrap(), 0);
        assert_eq!(db.clear_lessons("app", None).unwrap(), 1);
        assert!(db.list_lessons(Some("app")).unwrap().is_empty());
    }
    #[test]
    fn degraded_flag_clears_when_window_expires() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let past = crate::rfc3339::millis(Timestamp::now() - SignedDuration::from_mins(1));
        db.set_degraded_until("claude", Some(&past)).unwrap();
        let (cooling, degraded) = db.provider_blocked("claude").unwrap();
        assert!(!cooling);
        assert!(!degraded, "expired degraded_until must not block");
        let conn = db.lock();
        let (flag, until): (i64, Option<String>) = conn
            .query_row(
                "SELECT degraded, degraded_until FROM provider_state WHERE name = 'claude'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(flag, 0);
        assert!(until.is_none());
    }

    #[test]
    fn open_run_for_task_tracks_unfinished_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-live", "/repo", Some(1)).unwrap();
        assert!(db.open_run_for_task("acme-live").unwrap().is_none());
        let id = db.start_run("acme-live", "claude", "m").unwrap();
        assert_eq!(db.open_run_for_task("acme-live").unwrap(), Some(id));
        db.finish_run(id, "success", Some(0)).unwrap();
        assert!(db.open_run_for_task("acme-live").unwrap().is_none());
    }

    #[test]
    fn leftover_degraded_flag_without_until_clears() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO provider_state (name, degraded, degraded_until) VALUES ('grok', 1, NULL)",
                [],
            )
            .unwrap();
        }
        let (_, degraded) = db.provider_blocked("grok").unwrap();
        assert!(!degraded);
        let conn = db.lock();
        let flag: i64 = conn
            .query_row(
                "SELECT degraded FROM provider_state WHERE name = 'grok'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(flag, 0);
    }

    #[test]
    fn successful_session_runs_ignore_stalls() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-1", "/repo", Some(1)).unwrap();
        let stalled = db.start_run("acme-1", "grok", "m").unwrap();
        db.set_run_session(stalled, "sess-a").unwrap();
        db.finish_run(stalled, "stalled", None).unwrap();
        assert_eq!(db.finished_run_count("acme-1").unwrap(), 1);
        assert_eq!(db.successful_session_runs("acme-1", "sess-a").unwrap(), 0);
        let ok = db.start_run("acme-1", "grok", "m").unwrap();
        db.set_run_session(ok, "sess-a").unwrap();
        db.finish_run(ok, "success", Some(0)).unwrap();
        assert_eq!(db.successful_session_runs("acme-1", "sess-a").unwrap(), 1);
        assert_eq!(db.successful_session_runs("acme-1", "other").unwrap(), 0);
    }

    #[test]
    fn parent_child_task_links() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("p", "/repo", Some(1)).unwrap();
        db.set_task_role("p", "parent").unwrap();
        db.upsert_task("p-s1", "/repo", Some(1)).unwrap();
        db.set_parent_key("p-s1", "p").unwrap();
        db.set_task_role("p-s1", "worker").unwrap();
        db.set_task_title("p-s1", "one").unwrap();
        db.upsert_task("p-s2", "/repo", Some(1)).unwrap();
        db.set_parent_key("p-s2", "p").unwrap();
        db.set_task_deps("p-s2", "p-s1").unwrap();
        let kids = db.children_of("p").unwrap();
        assert_eq!(kids.len(), 2);
        let t = db.get_task("p-s1").unwrap().unwrap();
        assert_eq!(t.parent_key.as_deref(), Some("p"));
        assert_eq!(t.role, "worker");
        assert_eq!(t.title, "one");
    }

    #[test]
    fn task_sessions_are_isolated_per_provider() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-2", "/repo", Some(2)).unwrap();
        db.set_provider_session("acme-2", Some("claude"), Some("claude-sid"))
            .unwrap();
        db.set_provider_session("acme-2", Some("grok"), Some("grok-sid"))
            .unwrap();
        assert_eq!(
            db.task_session("acme-2", "claude").unwrap().as_deref(),
            Some("claude-sid")
        );
        assert_eq!(
            db.task_session("acme-2", "grok").unwrap().as_deref(),
            Some("grok-sid")
        );
        // Failover clears the task pointer, not the per-provider map.
        db.set_provider_session("acme-2", None, None).unwrap();
        let task = db.get_task("acme-2").unwrap().unwrap();
        assert!(task.session_id.is_none());
        assert!(task.provider.is_none());
        assert_eq!(
            db.task_session("acme-2", "claude").unwrap().as_deref(),
            Some("claude-sid")
        );
        assert_eq!(
            db.task_session("acme-2", "grok").unwrap().as_deref(),
            Some("grok-sid")
        );
        // Forgetting one provider leaves the others.
        db.set_provider_session("acme-2", Some("claude"), None)
            .unwrap();
        assert!(db.task_session("acme-2", "claude").unwrap().is_none());
        assert_eq!(
            db.task_session("acme-2", "grok").unwrap().as_deref(),
            Some("grok-sid")
        );
    }

    #[test]
    fn usage_days_follow_display_timezone() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-tz", "/repo", None).unwrap();
        let run = db.start_run("acme-tz", "claude", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        // 02:00 UTC is the previous calendar day in America/New_York. A few
        // days back stays inside usage_by_day_tz(30) without a calendar date
        // that ages out of the window (2026-10-14 fell out on 2026-11-17).
        let day = (Timestamp::now() - SignedDuration::from_hours(48))
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .date();
        let recorded_utc = day
            .at(2, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .expect("02:00 UTC")
            .timestamp();
        let recorded = crate::rfc3339::secs(recorded_utc);
        db.insert_usage_at(
            run,
            None,
            "claude",
            10,
            2,
            0,
            0,
            Some(1.0),
            Some("est"),
            "{}",
            &recorded,
        )
        .unwrap();
        let utc = crate::tz::DisplayTz::parse("UTC").unwrap();
        let ny = crate::tz::DisplayTz::parse("America/New_York").unwrap();
        let utc_day = utc.day(recorded_utc);
        let ny_day = ny.day(recorded_utc);
        assert_ne!(
            utc_day, ny_day,
            "02:00 UTC must land on the previous NY calendar day"
        );
        let utc_days = db.usage_by_day_tz(30, &utc).unwrap();
        let ny_days = db.usage_by_day_tz(30, &ny).unwrap();
        assert!(
            utc_days
                .iter()
                .any(|d| d.day == utc_day && d.provider == "claude"),
            "{utc_days:?}"
        );
        assert!(
            ny_days
                .iter()
                .any(|d| d.day == ny_day && d.provider == "claude"),
            "{ny_days:?}"
        );
        let range = db.usage_by_day_range(&utc_day, &utc_day, &utc).unwrap();
        assert!(
            range
                .iter()
                .any(|d| d.day == utc_day && d.provider == "claude" && d.input == 10),
            "{range:?}"
        );
        let empty = db
            .usage_by_day_range("2000-01-01", "2000-01-01", &utc)
            .unwrap();
        assert!(empty.is_empty(), "{empty:?}");
        let ny_range = db.usage_by_day_range(&ny_day, &ny_day, &ny).unwrap();
        assert!(
            ny_range
                .iter()
                .any(|d| d.day == ny_day && d.provider == "claude"),
            "{ny_range:?}"
        );
    }

    #[test]
    fn usage_upsert_keeps_one_row_per_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-u", "/repo", None).unwrap();
        let run = db.start_run("acme-u", "grok", "m").unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
        db.insert_usage(run, None, "grok", 10, 2, 90, 5, None, Some("plan"), "{}")
            .unwrap();
        db.insert_usage(run, None, "grok", 10, 2, 90, 5, None, Some("plan"), "{}")
            .unwrap();
        db.insert_usage(
            run,
            None,
            "grok",
            10,
            2,
            90,
            5,
            Some(0.004),
            Some("est"),
            "{}",
        )
        .unwrap();
        let rows = db.list_usage_for_run(run).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].input, 10);
        assert_eq!(rows[0].output, 2);
        assert!((rows[0].cost_usd.unwrap() - 0.004).abs() < 1e-9);
        assert_eq!(rows[0].cost_kind.as_deref(), Some("est"));
        let days = db.usage_by_day(1).unwrap();
        let grok = days.iter().find(|d| d.provider == "grok").unwrap();
        assert_eq!(grok.input, 10);
        assert_eq!(grok.runs, 1);
        assert!((grok.cost_usd - 0.004).abs() < 1e-9);
    }

    #[test]
    fn migrate_converts_old_grok_units_and_backfills_cost_kind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let db = Db::open(&path).unwrap();
            let reset = "2026-10-16T07:36:00.000+00:00";
            db.upsert_provider_usage(
                "grok",
                "weekly",
                None,
                Some(14032.0),
                Some(1.0),
                Some(reset),
                None,
                "2026-10-13T12:00:00.000+00:00",
            )
            .unwrap();
            db.upsert_task("acme-m", "/repo", None).unwrap();
            let cursor_run = db.start_run("acme-m", "cursor", "m").unwrap();
            db.finish_run(cursor_run, "success", Some(0)).unwrap();
            db.insert_usage(
                cursor_run, None, "cursor", 80, 40, 400, 15, None, None, "{}",
            )
            .unwrap();
            let spark_run = db.start_run("acme-m", "spark", "m").unwrap();
            db.finish_run(spark_run, "success", Some(0)).unwrap();
            db.insert_usage(spark_run, None, "spark", 1, 1, 0, 0, None, Some(""), "{}")
                .unwrap();
            let grok_run = db.start_run("acme-m", "grok", "m").unwrap();
            db.finish_run(grok_run, "success", Some(0)).unwrap();
            db.insert_usage(grok_run, None, "grok", 10, 2, 90, 5, None, None, "{}")
                .unwrap();
            let claude_run = db.start_run("acme-m", "claude", "m").unwrap();
            db.finish_run(claude_run, "success", Some(0)).unwrap();
            db.insert_usage(
                claude_run,
                None,
                "claude",
                100,
                50,
                800,
                20,
                Some(0.0123),
                None,
                "{}",
            )
            .unwrap();
            let grok_est = db.start_run("acme-m", "grok", "m").unwrap();
            db.finish_run(grok_est, "success", Some(0)).unwrap();
            db.insert_usage(
                grok_est,
                None,
                "grok",
                10,
                2,
                90,
                5,
                Some(0.004),
                None,
                "{}",
            )
            .unwrap();
            db.lock().pragma_update(None, "user_version", 0i64).unwrap();
        }
        let db = Db::open(&path).unwrap();
        let grok = db.list_provider_usage("grok").unwrap();
        assert_eq!(grok.len(), 1);
        assert!((grok[0].utilization.unwrap() - 0.01).abs() < 1e-9);
        assert!((grok[0].balance.unwrap() - 140.32).abs() < 1e-9);
        let tz = crate::tz::DisplayTz::parse("UTC").unwrap();
        let now = crate::rfc3339::parse("2026-10-13T12:00:00Z").unwrap();
        assert_eq!(
            crate::reported::format_provider_usage(
                &crate::reported::provider_usage_view(&db, "grok"),
                &tz,
                now,
            ),
            "weekly 1% · resets Oct 16"
        );
        let runs = db.list_runs(Some("acme-m")).unwrap();
        let by = |name: &str| {
            let id = runs.iter().find(|r| r.provider == name).unwrap().id;
            db.list_usage_for_run(id).unwrap().remove(0)
        };
        let cursor = by("cursor");
        assert_eq!(cursor.cost_kind.as_deref(), Some("plan"));
        assert!(cursor.cost_usd.is_none());
        let spark = runs
            .iter()
            .find(|r| r.provider == "spark")
            .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
            .unwrap();
        assert_eq!(spark.cost_kind.as_deref(), Some("plan"));
        let grok_plan = runs
            .iter()
            .filter(|r| r.provider == "grok")
            .find(|r| db.list_usage_for_run(r.id).unwrap()[0].cost_usd.is_none())
            .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
            .unwrap();
        assert_eq!(grok_plan.cost_kind.as_deref(), Some("plan"));
        let grok_est = runs
            .iter()
            .filter(|r| r.provider == "grok")
            .find(|r| db.list_usage_for_run(r.id).unwrap()[0].cost_usd.is_some())
            .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
            .unwrap();
        assert_eq!(grok_est.cost_kind.as_deref(), Some("est"));
        let claude = by("claude");
        assert_eq!(claude.cost_kind.as_deref(), Some("est"));
        // Second open must not divide again.
        drop(db);
        let db = Db::open(&path).unwrap();
        let grok = db.list_provider_usage("grok").unwrap();
        assert!((grok[0].utilization.unwrap() - 0.01).abs() < 1e-9);
        assert!((grok[0].balance.unwrap() - 140.32).abs() < 1e-9);
    }

    #[test]
    fn migrate_grok_ticks_divides_old_cost_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let raw = r#"{"source":"grok usage","sessionId":"g","usage":{"inputTokens":19090,"cost_usd":126.8336}}"#;
        {
            let db = Db::open(&path).unwrap();
            db.upsert_task("acme-gt", "/repo", None).unwrap();
            let run = db.start_run("acme-gt", "grok", "m").unwrap();
            db.finish_run(run, "success", Some(0)).unwrap();
            db.insert_usage(
                run,
                None,
                "grok",
                1,
                1,
                0,
                0,
                Some(126.8336),
                Some("est"),
                raw,
            )
            .unwrap();
            let other = db.start_run("acme-gt", "claude", "m").unwrap();
            db.finish_run(other, "success", Some(0)).unwrap();
            db.insert_usage(
                other,
                None,
                "claude",
                1,
                1,
                0,
                0,
                Some(0.5),
                Some("est"),
                "{}",
            )
            .unwrap();
            db.meta_set("usage_grok_ticks_1e10", "0").unwrap();
            db.lock().pragma_update(None, "user_version", 0i64).unwrap();
        }
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            let runs = db.list_runs(Some("acme-gt")).unwrap();
            let g = runs.iter().find(|r| r.provider == "grok").unwrap();
            let row = db.list_usage_for_run(g.id).unwrap().remove(0);
            assert!((row.cost_usd.unwrap() - 0.01268336).abs() < 1e-9);
            let c = runs.iter().find(|r| r.provider == "claude").unwrap();
            let row = db.list_usage_for_run(c.id).unwrap().remove(0);
            assert_eq!(row.cost_usd, Some(0.5));
        }
    }

    #[test]
    fn migrate_grok_usage_record_recovers_cache_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let raw = r#"{"sessionId":"0f5cd62a-4e84-4649-9e0b-4d9558d478f6","source":"grok usage","usage":{"cacheCreationTokens":0,"cachedReadTokens":81792,"cost_usd":0.03995612,"inputTokens":117874,"outputTokens":743}}"#;
        {
            let db = Db::open(&path).unwrap();
            db.upsert_task("acme-gc", "/repo", None).unwrap();
            let run = db.start_run("acme-gc", "grok", "m").unwrap();
            db.finish_run(run, "success", Some(0)).unwrap();
            db.insert_usage(
                run,
                None,
                "grok",
                117874,
                743,
                0,
                0,
                Some(0.03995612),
                Some("est"),
                raw,
            )
            .unwrap();
            db.meta_set("usage_grok_cli_cache_read", "0").unwrap();
            db.lock().pragma_update(None, "user_version", 0i64).unwrap();
        }
        for _ in 0..2 {
            let db = Db::open(&path).unwrap();
            let runs = db.list_runs(Some("acme-gc")).unwrap();
            let row = db.list_usage_for_run(runs[0].id).unwrap().remove(0);
            assert_eq!(row.cache_read, 81792);
            assert_eq!(row.input, 117874 - 81792, "subtracted once");
            assert_eq!(row.output, 743);
        }
    }

    #[test]
    fn migrate_codex_input_subtracts_cached_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let db = Db::open(&path).unwrap();
            db.upsert_task("acme-cx", "/repo", None).unwrap();
            let run = db.start_run("acme-cx", "codex", "m").unwrap();
            db.finish_run(run, "success", Some(0)).unwrap();
            db.insert_usage(
                run,
                None,
                "codex",
                200,
                30,
                160,
                10,
                None,
                Some("plan"),
                "{}",
            )
            .unwrap();
            let spark = db.start_run("acme-cx", "spark", "m").unwrap();
            db.finish_run(spark, "success", Some(0)).unwrap();
            db.insert_usage(
                spark,
                None,
                "spark",
                200,
                30,
                160,
                10,
                None,
                Some("plan"),
                "{}",
            )
            .unwrap();
            db.meta_set("usage_codex_input_uncached", "0").unwrap();
            db.lock().pragma_update(None, "user_version", 0i64).unwrap();
        }
        let db = Db::open(&path).unwrap();
        let runs = db.list_runs(Some("acme-cx")).unwrap();
        let codex = runs.iter().find(|r| r.provider == "codex").unwrap();
        let row = db.list_usage_for_run(codex.id).unwrap().remove(0);
        assert_eq!(row.input, 40);
        assert_eq!(row.cache_read, 160);
        let spark = runs.iter().find(|r| r.provider == "spark").unwrap();
        let row = db.list_usage_for_run(spark.id).unwrap().remove(0);
        assert_eq!(row.input, 40);
        drop(db);
        let db = Db::open(&path).unwrap();
        let runs = db.list_runs(Some("acme-cx")).unwrap();
        let codex = runs.iter().find(|r| r.provider == "codex").unwrap();
        let row = db.list_usage_for_run(codex.id).unwrap().remove(0);
        assert_eq!(row.input, 40, "second open must not subtract again");
    }

    #[test]
    fn migrate_renames_and_dedupes_grok_window_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let _db = Db::open(&path).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                r#"INSERT INTO provider_usage
                   (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
                   VALUES ('grok', 'usage_period_type_weekly', NULL, 14032.0, 1.0,
                           '2026-10-16T07:36:00.000+00:00', NULL, '2026-10-13T12:00:00.000+00:00')"#,
                [],
            )
            .unwrap();
            conn.execute(
                r#"INSERT INTO provider_usage
                   (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
                   VALUES ('grok', 'weekly', 0.01, 140.32, 1.0,
                           '2026-10-16T07:36:00.000+00:00', NULL, '2026-10-14T10:00:00.000+00:00')"#,
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 0i64).unwrap();
        }
        let db = Db::open(&path).unwrap();
        let grok = db.list_provider_usage("grok").unwrap();
        assert_eq!(grok.len(), 1, "{grok:?}");
        assert_eq!(grok[0].window, "weekly");
        assert!((grok[0].utilization.unwrap() - 0.01).abs() < 1e-9);
        assert!((grok[0].balance.unwrap() - 140.32).abs() < 1e-9);
        let tz = crate::tz::DisplayTz::parse("UTC").unwrap();
        let now = crate::rfc3339::parse("2026-10-13T12:00:00Z").unwrap();
        assert_eq!(
            crate::reported::format_provider_usage(
                &crate::reported::provider_usage_view(&db, "grok"),
                &tz,
                now,
            ),
            "weekly 1% · resets Oct 16"
        );
        db.upsert_provider_usage(
            "grok",
            "usage_period_type_weekly",
            Some(0.02),
            Some(140.32),
            Some(2.0),
            Some("2026-10-16T07:36:00.000+00:00"),
            None,
            "2026-10-14T11:00:00.000+00:00",
        )
        .unwrap();
        let grok = db.list_provider_usage("grok").unwrap();
        assert_eq!(grok.len(), 1, "upsert must canonicalize onto weekly");
        assert_eq!(grok[0].window, "weekly");
        assert!((grok[0].utilization.unwrap() - 0.02).abs() < 1e-9);
    }

    #[test]
    fn migrate_renames_lone_prefixed_grok_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let _db = Db::open(&path).unwrap();
        }
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                r#"INSERT INTO provider_usage
                   (provider, window, utilization, balance, credit_usage_percent, resets_at, status, updated_at)
                   VALUES ('grok', 'usage_period_type_weekly', 0.01, 140.32, 1.0,
                           '2026-10-16T07:36:00.000+00:00', NULL, '2026-10-13T12:00:00.000+00:00')"#,
                [],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 0i64).unwrap();
        }
        let db = Db::open(&path).unwrap();
        let grok = db.list_provider_usage("grok").unwrap();
        assert_eq!(grok.len(), 1);
        assert_eq!(grok[0].window, "weekly");
    }

    #[test]
    fn migrate_recovers_grok_cost_kind_from_raw() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let grok_raw = r#"{"text":"done","sessionId":"g1","usage":{"input_tokens":10,"cache_read_input_tokens":90,"cache_creation_input_tokens":5,"output_tokens":12},"total_cost_usd":0.004}"#;
        {
            let db = Db::open(&path).unwrap();
            db.upsert_task("acme-gk", "/repo", None).unwrap();
            let from_raw = db.start_run("acme-gk", "grok", "m").unwrap();
            db.finish_run(from_raw, "success", Some(0)).unwrap();
            db.insert_usage(
                from_raw,
                None,
                "grok",
                10,
                12,
                90,
                5,
                None,
                Some("plan"),
                grok_raw,
            )
            .unwrap();
            let already_cost = db.start_run("acme-gk", "grok", "m").unwrap();
            db.finish_run(already_cost, "success", Some(0)).unwrap();
            db.insert_usage(
                already_cost,
                None,
                "grok",
                10,
                12,
                90,
                5,
                Some(0.007),
                Some("plan"),
                "{}",
            )
            .unwrap();
            let no_cost = db.start_run("acme-gk", "grok", "m").unwrap();
            db.finish_run(no_cost, "success", Some(0)).unwrap();
            db.insert_usage(
                no_cost,
                None,
                "grok",
                10,
                12,
                90,
                5,
                None,
                Some("plan"),
                "{}",
            )
            .unwrap();
            let codex = db.start_run("acme-gk", "codex", "m").unwrap();
            db.finish_run(codex, "success", Some(0)).unwrap();
            db.insert_usage(
                codex,
                None,
                "codex",
                40,
                30,
                160,
                10,
                None,
                Some("plan"),
                "{}",
            )
            .unwrap();
            db.lock().pragma_update(None, "user_version", 0i64).unwrap();
        }
        let db = Db::open(&path).unwrap();
        let runs = db.list_runs(Some("acme-gk")).unwrap();
        let grok_usage: Vec<_> = runs
            .iter()
            .filter(|r| r.provider == "grok")
            .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
            .collect();
        let recovered = grok_usage
            .iter()
            .find(|u| {
                u.cost_usd
                    .map(|c| (c - 0.004).abs() < 1e-9)
                    .unwrap_or(false)
            })
            .unwrap();
        assert_eq!(recovered.cost_kind.as_deref(), Some("est"));
        let flipped = grok_usage
            .iter()
            .find(|u| {
                u.cost_usd
                    .map(|c| (c - 0.007).abs() < 1e-9)
                    .unwrap_or(false)
            })
            .unwrap();
        assert_eq!(flipped.cost_kind.as_deref(), Some("est"));
        let still_plan = grok_usage.iter().find(|u| u.cost_usd.is_none()).unwrap();
        assert_eq!(still_plan.cost_kind.as_deref(), Some("plan"));
        let codex = runs
            .iter()
            .find(|r| r.provider == "codex")
            .map(|r| db.list_usage_for_run(r.id).unwrap().remove(0))
            .unwrap();
        assert_eq!(codex.cost_kind.as_deref(), Some("plan"));
        assert!(codex.cost_usd.is_none());
    }

    #[test]
    fn empty_repo_on_upsert_keeps_existing() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-1", "/shadow/src", Some(1)).unwrap();
        db.upsert_task("acme-1", "", Some(1)).unwrap();
        let t = db.get_task("acme-1").unwrap().unwrap();
        assert_eq!(t.repo.as_deref(), Some("/shadow/src"));
    }

    #[test]
    fn migrate_keeps_existing_tasks_and_backfills_generic_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"
                CREATE TABLE tasks (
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
                INSERT INTO tasks (key, repo, issue, status, created, updated)
                VALUES ('acme-12', '/src/acme', 12, 'waiting', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                INSERT INTO tasks (key, repo, issue, status, created, updated)
                VALUES ('local-1', '/tmp/notes', NULL, 'queued', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
                "#,
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let gh = db.get_task("acme-12").unwrap().unwrap();
        assert_eq!(gh.issue, Some(12));
        assert_eq!(gh.repo.as_deref(), Some("/src/acme"));
        assert_eq!(gh.status, "waiting");
        assert_eq!(gh.workspace_kind, "git");
        assert_eq!(gh.output_kind, "reply");
        assert_eq!(gh.source_kind, "github");
        let local = db.get_task("local-1").unwrap().unwrap();
        assert_eq!(local.issue, None);
        assert_eq!(local.workspace_kind, "git");
        assert_eq!(local.source_kind, "cli");
        db.upsert_task("answer-1", "", None).unwrap();
        let none = db.get_task("answer-1").unwrap().unwrap();
        assert_eq!(none.workspace_kind, "none");
        assert_eq!(none.issue, None);
        assert!(!gh.check_only);
        assert!(!local.check_only);
        assert!(!none.check_only);
    }

    #[test]
    fn migrate_adds_check_only_default_false_on_existing_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        write_v0_1_31_main_schema(&path);
        let cols = sqlite_columns(&path, "tasks");
        assert!(!cols.iter().any(|c| c == "check_only"), "{cols:?}");
        assert!(!cols.iter().any(|c| c == "loop_flows"), "{cols:?}");
        let db = Db::open(&path).unwrap();
        let t = db.get_task("acme-12").unwrap().unwrap();
        assert!(!t.check_only);
        assert!(t.loop_flows.is_empty(), "{}", t.loop_flows);
        assert!(t.loop_flows_note.is_empty(), "{}", t.loop_flows_note);
        let cols = sqlite_columns(&path, "tasks");
        assert!(cols.iter().any(|c| c == "check_only"), "{cols:?}");
        assert!(cols.iter().any(|c| c == "loop_flows"), "{cols:?}");
        assert!(cols.iter().any(|c| c == "loop_flows_note"), "{cols:?}");
        db.set_check_only("acme-12", true).unwrap();
        assert!(db.get_task("acme-12").unwrap().unwrap().check_only);
        db.upsert_task("next", "/r", None).unwrap();
        assert!(!db.get_task("next").unwrap().unwrap().check_only);
    }

    #[test]
    fn prefix_hash_change_is_detected_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("acme-1", "/repo", None).unwrap();
        let a = db.start_run("acme-1", "claude", "m").unwrap();
        db.set_run_session(a, "sid-1").unwrap();
        db.set_run_prefix_hash(a, "aaa").unwrap();
        db.finish_run(a, "success", Some(0)).unwrap();
        assert!(!db.session_prefix_changed("acme-1").unwrap());
        let b = db.start_run("acme-1", "claude", "m").unwrap();
        db.set_run_session(b, "sid-1").unwrap();
        db.set_run_prefix_hash(b, "bbb").unwrap();
        db.finish_run(b, "success", Some(0)).unwrap();
        assert!(db.session_prefix_changed("acme-1").unwrap());
        assert_eq!(
            db.last_prefix_hash("sid-1", "claude", b)
                .unwrap()
                .as_deref(),
            Some("aaa")
        );
    }

    fn count_for(db: &Db, sql: &str, key: &str) -> i64 {
        let conn = db.lock();
        conn.query_row(sql, params![key], |r| r.get(0)).unwrap()
    }

    #[test]
    fn delete_task_removes_children_refuses_running() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("keep", "/repo-a", None).unwrap();
        db.set_status("keep", "waiting").unwrap();
        db.upsert_task("gone", "/repo-a", None).unwrap();
        db.set_status("gone", "waiting").unwrap();
        db.set_provider_session("gone", Some("claude"), Some("sid-gone"))
            .unwrap();
        let rid = db.start_run("gone", "claude", "m").unwrap();
        db.start_turn(rid, "gone").unwrap();
        db.finish_run(rid, "success", Some(0)).unwrap();
        db.insert_event(rid, "assistant", "{}").unwrap();
        db.enqueue_message("gone", "hello", "cli").unwrap();
        db.insert_verify_check(
            rid,
            "gone",
            &VerifyCheck {
                command: "true".into(),
                passed: true,
                exit_code: 0,
                duration_ms: 1,
                output: String::new(),
                recorded: now_rfc3339(),
            },
        )
        .unwrap();
        db.insert_shadow_result(&ShadowResult {
            task_key: "gone".into(),
            run_id: Some(rid),
            provider: "claude".into(),
            outcome: "success".into(),
            duration_ms: 1,
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cost_usd: 0.0,
            cache_hit: None,
            tests: String::new(),
            diff: String::new(),
            diffstat: String::new(),
            verify: String::new(),
            recorded: now_rfc3339(),
        })
        .unwrap();

        db.delete_task("gone").unwrap();
        assert!(db.get_task("gone").unwrap().is_none());
        assert!(db.get_task("keep").unwrap().is_some());
        assert!(db.list_runs(Some("gone")).unwrap().is_empty());
        assert!(db.events_for_task("gone").unwrap().is_empty());
        assert!(db.all_messages("gone").unwrap().is_empty());
        assert!(db.task_session("gone", "claude").unwrap().is_none());
        assert_eq!(
            count_for(
                &db,
                "SELECT COUNT(*) FROM turns WHERE task_key = ?1",
                "gone"
            ),
            0
        );
        assert_eq!(
            count_for(
                &db,
                "SELECT COUNT(*) FROM verify_results WHERE task_key = ?1",
                "gone"
            ),
            0
        );
        assert_eq!(
            count_for(
                &db,
                "SELECT COUNT(*) FROM shadow_results WHERE task_key = ?1",
                "gone"
            ),
            0
        );

        db.upsert_task("live", "/repo-a", None).unwrap();
        db.set_status("live", "running").unwrap();
        let err = db.delete_task("live").unwrap_err().to_string();
        assert!(err.contains("running"), "{err}");
        assert!(db.get_task("live").unwrap().is_some());

        db.upsert_task("queued", "/repo-a", None).unwrap();
        let err = db.delete_task("queued").unwrap_err().to_string();
        assert!(err.contains("queued"), "{err}");

        db.upsert_task("open", "/repo-a", None).unwrap();
        db.set_status("open", "waiting").unwrap();
        db.start_run("open", "claude", "m").unwrap();
        let err = db.delete_task("open").unwrap_err().to_string();
        assert!(err.contains("open run"), "{err}");
        assert!(db.get_task("open").unwrap().is_some());
    }

    #[test]
    fn try_start_run_enforces_max_parallel_in_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let a = Db::open(&path).unwrap();
        let b = Db::open(&path).unwrap();
        a.upsert_task("t1", "/r", None).unwrap();
        b.upsert_task("t2", "/r", None).unwrap();
        assert!(a.try_start_run("t1", "claude", "m", 1).unwrap().is_some());
        assert!(
            b.try_start_run("t2", "claude", "m", 1).unwrap().is_none(),
            "second process must not exceed max_parallel"
        );
        assert_eq!(a.live_provider_run_count("claude").unwrap(), 1);
        assert!(b.try_start_run("t2", "claude", "m", 2).unwrap().is_some());
        assert_eq!(a.live_provider_run_count("claude").unwrap(), 2);
    }

    #[test]
    fn try_start_run_ignores_dead_owner_slots() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("dead", "/r", None).unwrap();
        db.upsert_task("next", "/r", None).unwrap();
        let run = db.start_run("dead", "claude", "m").unwrap();
        db.set_run_owner(
            run,
            Some(&crate::owner::OwnerId {
                pid: 1_999_999_999,
                started: "1".into(),
            }),
        )
        .unwrap();
        assert!(
            db.try_start_run("next", "claude", "m", 1)
                .unwrap()
                .is_some(),
            "dead owner must not hold a slot"
        );
    }

    #[test]
    fn register_owner_detects_live_serve() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        assert!(!db.live_owner_kind(crate::owner::KIND_SERVE).unwrap());
        db.register_owner(crate::owner::KIND_SERVE).unwrap();
        assert!(db.live_owner_kind(crate::owner::KIND_SERVE).unwrap());
        assert!(!db.live_owner_kind(crate::owner::KIND_TUI).unwrap());
    }

    #[test]
    fn retry_and_hold_columns_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("a", "/r", None).unwrap();
        db.set_retry("a", 2, Some("2026-01-01T00:02:00.000Z"), "overloaded")
            .unwrap();
        db.set_hold("a", "after b failed", true).unwrap();
        let t = db.get_task("a").unwrap().unwrap();
        assert_eq!(t.retry_attempt, 2);
        assert_eq!(t.retry_next_at, "2026-01-01T00:02:00.000Z");
        assert_eq!(t.retry_reason, "overloaded");
        assert_eq!(t.hold_reason, "after b failed");
        assert!(t.hold_notified);
        db.clear_retry("a").unwrap();
        db.clear_hold("a").unwrap();
        let t = db.get_task("a").unwrap().unwrap();
        assert_eq!(t.retry_attempt, 0);
        assert!(t.retry_next_at.is_empty());
        assert!(t.hold_reason.is_empty());
        assert!(!t.hold_notified);
    }

    /// Schema `atr` v0.1.31 (main) left after `migrate()`: `clock_started` and
    /// `idempotency`, but no retry/hold columns, no owner stamps, no `owners`.
    fn write_v0_1_31_main_schema(path: &std::path::Path) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE tasks (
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
                shadow INTEGER NOT NULL DEFAULT 0,
                verify_retries INTEGER NOT NULL DEFAULT 0,
                protect_tests_skip INTEGER NOT NULL DEFAULT 0,
                labels TEXT,
                parent_key TEXT,
                role TEXT NOT NULL DEFAULT 'worker',
                deps TEXT NOT NULL DEFAULT '',
                review_rounds INTEGER NOT NULL DEFAULT 0,
                provider_hint TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL DEFAULT '',
                needs TEXT NOT NULL DEFAULT '',
                workspace_kind TEXT NOT NULL DEFAULT '',
                output_kind TEXT NOT NULL DEFAULT '',
                output_spec TEXT NOT NULL DEFAULT '',
                source_kind TEXT NOT NULL DEFAULT '',
                result_text TEXT NOT NULL DEFAULT '',
                result_diff TEXT NOT NULL DEFAULT '',
                result_pr_url TEXT NOT NULL DEFAULT '',
                pin_strict INTEGER NOT NULL DEFAULT 0,
                compare_decision TEXT NOT NULL DEFAULT '',
                clock_started TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE runs (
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
                handoff TEXT,
                prefix_hash TEXT,
                checklist TEXT,
                lessons TEXT,
                FOREIGN KEY(task_key) REFERENCES tasks(key)
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                task_key TEXT NOT NULL,
                body TEXT NOT NULL,
                source TEXT NOT NULL,
                received TEXT NOT NULL,
                consumed_by_run INTEGER,
                FOREIGN KEY(task_key) REFERENCES tasks(key)
            );
            CREATE TABLE idempotency (
                id_key TEXT PRIMARY KEY,
                request_hash TEXT NOT NULL,
                task_key TEXT NOT NULL,
                outcome TEXT NOT NULL DEFAULT '',
                created TEXT NOT NULL
            );
            INSERT INTO tasks (key, repo, issue, status, created, updated, workspace_kind, output_kind, source_kind, clock_started)
            VALUES ('acme-12', '/src/acme', 12, 'waiting', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 'git', 'reply', 'github', '2026-01-01T00:00:00Z');
            INSERT INTO runs (task_key, provider, model, started, ended, outcome)
            VALUES ('acme-12', 'claude', 'm', '2026-01-01T00:00:00Z', '2026-01-01T00:01:00Z', 'success');
            INSERT INTO messages (task_key, body, source, received)
            VALUES ('acme-12', 'fix it', 'cli', '2026-01-01T00:00:00Z');
            INSERT INTO idempotency (id_key, request_hash, task_key, outcome, created)
            VALUES ('ik-1', 'hash-1', 'acme-12', 'ok', '2026-01-01T00:00:00Z');
            "#,
        )
        .unwrap();
    }

    fn sqlite_columns(path: &std::path::Path, table: &str) -> Vec<String> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    fn sqlite_has_table(path: &std::path::Path, name: &str) -> bool {
        let conn = rusqlite::Connection::open(path).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap();
        n == 1
    }

    fn assert_v0_1_31_upgraded(path: &std::path::Path) {
        let db = Db::open(path).unwrap();
        let t = db.get_task("acme-12").unwrap().unwrap();
        assert_eq!(t.status, "waiting");
        assert_eq!(t.repo.as_deref(), Some("/src/acme"));
        assert_eq!(t.issue, Some(12));
        assert_eq!(t.clock_started, "2026-01-01T00:00:00Z");
        assert_eq!(t.retry_attempt, 0);
        assert!(t.retry_next_at.is_empty());
        assert!(t.retry_reason.is_empty());
        assert!(t.hold_reason.is_empty());
        assert!(!t.hold_notified);
        assert!(db.get_idempotency("ik-1").unwrap().is_some());
        assert_eq!(db.list_runs(Some("acme-12")).unwrap().len(), 1);
        assert_eq!(db.all_messages("acme-12").unwrap().len(), 1);

        let task_cols = sqlite_columns(path, "tasks");
        for col in [
            "retry_attempt",
            "retry_next_at",
            "retry_reason",
            "hold_reason",
            "hold_notified",
            "owner_pid",
            "owner_started",
            "clock_started",
            "check_only",
            "run_timeout",
            "stall_resumes",
            "overflow_on_cap",
            "loop_flows",
            "loop_flows_note",
        ] {
            assert!(task_cols.iter().any(|c| c == col), "missing tasks.{col}");
        }
        let run_cols = sqlite_columns(path, "runs");
        assert!(run_cols.iter().any(|c| c == "owner_pid"));
        assert!(run_cols.iter().any(|c| c == "owner_started"));
        assert!(sqlite_has_table(path, "owners"));

        db.register_owner(crate::owner::KIND_SERVE).unwrap();
        assert!(db.live_owner_kind(crate::owner::KIND_SERVE).unwrap());
        db.upsert_task("next", "/r", None).unwrap();
        assert!(db
            .try_start_run("next", "claude", "m", 1)
            .unwrap()
            .is_some());
    }

    #[test]
    fn migrate_from_v0_1_31_main_db_is_additive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        write_v0_1_31_main_schema(&path);
        assert!(!sqlite_has_table(&path, "owners"));
        let before = sqlite_columns(&path, "tasks");
        assert!(!before.iter().any(|c| c == "retry_attempt"));
        assert!(!before.iter().any(|c| c == "owner_pid"));
        assert_v0_1_31_upgraded(&path);
    }

    #[test]
    fn migrate_from_v0_1_31_applies_in_either_feature_order() {
        // Retry/hold columns first (as if that branch migrated), then coexist.
        let dir = tempfile::tempdir().unwrap();
        let retry_first = dir.path().join("retry-first.db");
        write_v0_1_31_main_schema(&retry_first);
        {
            let conn = rusqlite::Connection::open(&retry_first).unwrap();
            conn.execute_batch(
                r#"
                ALTER TABLE tasks ADD COLUMN retry_attempt INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE tasks ADD COLUMN retry_next_at TEXT NOT NULL DEFAULT '';
                ALTER TABLE tasks ADD COLUMN retry_reason TEXT NOT NULL DEFAULT '';
                ALTER TABLE tasks ADD COLUMN hold_reason TEXT NOT NULL DEFAULT '';
                ALTER TABLE tasks ADD COLUMN hold_notified INTEGER NOT NULL DEFAULT 0;
                "#,
            )
            .unwrap();
        }
        assert_v0_1_31_upgraded(&retry_first);

        // Owner stamps first, then retry/hold.
        let owner_first = dir.path().join("owner-first.db");
        write_v0_1_31_main_schema(&owner_first);
        {
            let conn = rusqlite::Connection::open(&owner_first).unwrap();
            conn.execute_batch(
                r#"
                ALTER TABLE runs ADD COLUMN owner_pid INTEGER;
                ALTER TABLE runs ADD COLUMN owner_started TEXT;
                ALTER TABLE tasks ADD COLUMN owner_pid INTEGER;
                ALTER TABLE tasks ADD COLUMN owner_started TEXT;
                CREATE TABLE IF NOT EXISTS owners (
                    pid INTEGER NOT NULL,
                    started TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    heartbeat TEXT NOT NULL,
                    PRIMARY KEY (pid, started)
                );
                "#,
            )
            .unwrap();
        }
        assert_v0_1_31_upgraded(&owner_first);
    }

    fn claude_slots(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let root = dir.join("wt");
        (
            root.join("repo/.atr/wt/claude-0"),
            root.join("repo/.atr/wt/claude-1"),
        )
    }

    #[test]
    fn pool_slots_concurrent_dispatch_gets_distinct_slots() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("s.db");
        let db = Db::open(&db_path).unwrap();
        for key in ["mini-299-fa2180dd-ios", "mini-282-05f5f64e-ios"] {
            db.upsert_task(key, "/repo", None).unwrap();
            db.set_status(key, "running").unwrap();
        }
        drop(db);
        let (s0, s1) = claude_slots(dir.path());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for key in ["mini-299-fa2180dd-ios", "mini-282-05f5f64e-ios"] {
            let db_path = db_path.clone();
            let barrier = barrier.clone();
            let s0 = s0.clone();
            let s1 = s1.clone();
            let key = key.to_string();
            handles.push(std::thread::spawn(move || {
                let db = Db::open(&db_path).unwrap();
                barrier.wait();
                let candidates = [(0u32, s0.as_path()), (1u32, s1.as_path())];
                db.allocate_pool_slot(&key, &candidates, None, &[])
                    .unwrap()
                    .expect("a free slot")
            }));
        }
        let mut slots: Vec<u32> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        slots.sort_unstable();
        assert_eq!(slots, vec![0, 1], "two live tasks must not share claude-0");
    }

    #[test]
    fn pool_slot_lingering_finished_task_does_not_steal_a_live_slot() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let (s0, s1) = claude_slots(dir.path());
        let candidates = [(0u32, s0.as_path()), (1u32, s1.as_path())];

        db.upsert_task("mini-29839d8b-ios-c", "/repo", None)
            .unwrap();
        db.set_worktree("mini-29839d8b-ios-c", &s0.display().to_string())
            .unwrap();
        db.set_status("mini-29839d8b-ios-c", "waiting").unwrap();
        assert!(db
            .hold_pool_slot("mini-29839d8b-ios-c", 0, &s0, &[])
            .unwrap());

        db.upsert_task("mini-299-fa2180dd-ios", "/repo", None)
            .unwrap();
        db.set_status("mini-299-fa2180dd-ios", "running").unwrap();
        assert_eq!(
            db.allocate_pool_slot("mini-299-fa2180dd-ios", &candidates, Some(&s0), &[])
                .unwrap(),
            Some(0),
            "a waiting task must not keep the slot"
        );
        db.set_worktree("mini-299-fa2180dd-ios", &s0.display().to_string())
            .unwrap();
        assert_eq!(
            db.worktree_blocked_by(&s0, "mini-282-05f5f64e-ios", &[])
                .unwrap()
                .as_deref(),
            Some("mini-299-fa2180dd-ios")
        );

        // Retry / -c style reuse: B's stored path is still claude-0.
        db.upsert_task("mini-282-05f5f64e-ios", "/repo", None)
            .unwrap();
        db.set_worktree("mini-282-05f5f64e-ios", &s0.display().to_string())
            .unwrap();
        db.set_status("mini-282-05f5f64e-ios", "running").unwrap();
        assert_eq!(
            db.allocate_pool_slot("mini-282-05f5f64e-ios", &candidates, Some(&s0), &[])
                .unwrap(),
            Some(1)
        );

        db.upsert_task("mini-300", "/repo", None).unwrap();
        db.set_status("mini-300", "running").unwrap();
        assert_eq!(
            db.allocate_pool_slot("mini-300", &candidates, None, &[])
                .unwrap(),
            None,
            "a full pool waits; it must not fall back to slot 0"
        );

        assert_eq!(
            db.allocate_pool_slot("mini-299-fa2180dd-ios", &candidates, Some(&s0), &[])
                .unwrap(),
            Some(0),
            "the same task keeps its slot across retry"
        );
    }

    #[test]
    fn user_version_is_idempotent_and_indexes_cover_hot_queries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let db = Db::open(&path).unwrap();
        db.upsert_task("parent-1", "/repo", None).unwrap();
        db.upsert_task_spec("child-1", "/repo", None, None, None, None, None)
            .unwrap();
        db.set_parent_key("child-1", "parent-1").unwrap();
        let rid = db.start_run("parent-1", "claude", "m").unwrap();
        db.insert_event(rid, "assistant", "{}").unwrap();
        db.finish_run(rid, "success", Some(0)).unwrap();
        drop(db);

        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            let v: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, CURRENT_SCHEMA_VERSION);
            let plan = |sql: &str| -> String {
                let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                st.query_map([], |r| r.get::<_, String>(3))
                    .unwrap()
                    .filter_map(Result::ok)
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            assert!(
                plan("SELECT run_id, kind, raw_json FROM events WHERE run_id = 1")
                    .contains("idx_events_run_id")
            );
            assert!(plan("SELECT key FROM tasks WHERE parent_key = 'parent-1'")
                .contains("idx_tasks_parent_key"));
            assert!(plan("SELECT id FROM runs WHERE task_key = 'parent-1'")
                .contains("idx_runs_task_key"));
            assert!(plan(
                "SELECT id FROM messages WHERE task_key = 'parent-1' AND consumed_by_run IS NULL"
            )
            .contains("idx_messages_pending"));
        }

        // Reopen existing v2 database preserves rows and user_version.
        let db2 = Db::open(&path).unwrap();
        assert_eq!(db2.children_of("parent-1").unwrap().len(), 1);
        assert_eq!(db2.events_for_task("parent-1").unwrap().len(), 1);
    }

    #[test]
    fn delete_task_keeps_fk_on_and_prune_runs_restores_fk_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();

        db.upsert_task("del-task", "/repo", None).unwrap();
        let rid = db.start_run("del-task", "claude", "m").unwrap();
        db.insert_usage_at(
            rid,
            None,
            "claude",
            10,
            2,
            0,
            0,
            Some(0.5),
            Some("est"),
            "{}",
            "2026-01-01T00:00:00Z",
        )
        .unwrap();
        db.finish_run(rid, "success", Some(0)).unwrap();
        db.set_status("del-task", "waiting").unwrap();
        db.delete_task("del-task").unwrap();
        let fk: i64 = db
            .lock()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);

        db.upsert_task("keep-task", "/repo", None).unwrap();
        let rid2 = db.start_run("keep-task", "claude", "m").unwrap();
        db.insert_usage_at(
            rid2,
            None,
            "claude",
            20,
            4,
            0,
            0,
            Some(1.0),
            Some("est"),
            "{}",
            "2025-01-01T00:00:00Z",
        )
        .unwrap();
        db.finish_run(rid2, "success", Some(0)).unwrap();
        db.set_run_times(rid2, "2025-01-01T00:00:00Z", "2025-01-01T00:01:00Z")
            .unwrap();
        let pruned = db.prune_runs("2026-01-01T00:00:00Z", false).unwrap();
        assert_eq!(pruned, 1);
        let fk2: i64 = db
            .lock()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk2, 1, "prune_runs must restore foreign_keys = ON");
    }
}

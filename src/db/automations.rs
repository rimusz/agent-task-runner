//! The automations table (#402, part B). Like the items tables it is not a
//! schema step: the first write while `[telegram.automations]` is on makes
//! it (`CREATE TABLE IF NOT EXISTS`), `user_version` stays as it is, and a
//! read before then answers empty and makes nothing. A host with
//! automations off keeps exactly the db it had; an older atr opens a db
//! that has the table and never reads it.
//!
//! A column added later goes into [`ensure_automations_table`] as an
//! idempotent `ALTER TABLE … ADD COLUMN` with a default.

use super::*;
use crate::automations::{self, Automation, Kind, State};

const AUTOMATIONS_TABLE: &str = r#"
    CREATE TABLE IF NOT EXISTS automations (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        kind TEXT NOT NULL,
        spec TEXT NOT NULL DEFAULT '',
        text TEXT NOT NULL DEFAULT '',
        origin TEXT NOT NULL DEFAULT '',
        state TEXT NOT NULL DEFAULT 'active',
        next_at TEXT,
        fired_at TEXT,
        fired_count INTEGER NOT NULL DEFAULT 0,
        created TEXT NOT NULL,
        updated TEXT NOT NULL,
        bot TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX IF NOT EXISTS idx_automations_due ON automations(state, next_at);
"#;

fn ensure_automations_table(conn: &Connection) -> Result<()> {
    if !automations_table_exists(conn)? {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(AUTOMATIONS_TABLE)?;
        tx.commit()?;
    }
    // #673: automations made before the roster belong to the default assistant.
    ensure_bot_column(conn, "automations")
}

fn automations_table_exists(conn: &Connection) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'automations'",
        [],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// The `bot` column as a read names it (#673): a table from before the
/// roster that no write has reached yet has none, and a read never changes
/// it, so every row there reads as the default assistant's.
fn bot_expr(conn: &Connection) -> Result<&'static str> {
    Ok(if has_bot_column(conn, "automations")? {
        "bot"
    } else {
        "''"
    })
}

/// The columns [`row_to_automation`] reads, in its order.
fn columns(conn: &Connection) -> Result<String> {
    Ok(format!(
        "id, kind, spec, text, origin, state, next_at, fired_at, fired_count, created, updated, {}",
        bot_expr(conn)?
    ))
}

/// `<bot> IN (?n, ?n+1, …)` for the bots in `bots`, the placeholders
/// numbered from `first`. An empty list matches nothing.
fn bot_in(owner: &str, bots: &[&str], first: usize) -> String {
    if bots.is_empty() {
        return "0".to_string();
    }
    let marks: Vec<String> = (0..bots.len()).map(|i| format!("?{}", first + i)).collect();
    format!("{owner} IN ({})", marks.join(", "))
}

fn row_to_automation(r: &rusqlite::Row<'_>) -> rusqlite::Result<Automation> {
    let kind: String = r.get(1)?;
    let state: String = r.get(5)?;
    Ok(Automation {
        id: r.get(0)?,
        kind: Kind::parse(&kind).unwrap_or(Kind::Remind),
        spec: r.get(2)?,
        text: r.get(3)?,
        origin: r.get(4)?,
        state: State::parse(&state).unwrap_or(State::Active),
        next_at: r.get(6)?,
        fired_at: r.get(7)?,
        fired_count: r.get(8)?,
        created: r.get(9)?,
        updated: r.get(10)?,
        bot: r.get(11)?,
    })
}

impl Db {
    /// A new active automation of the default assistant. `next_at` (RFC
    /// 3339) is when it is due next.
    pub fn automation_create(
        &self,
        kind: Kind,
        spec: &str,
        text: &str,
        origin: &str,
        next_at: Option<&str>,
    ) -> Result<i64> {
        self.automation_create_for(
            crate::config::DEFAULT_BOT,
            kind,
            spec,
            text,
            origin,
            next_at,
        )
    }

    /// [`Self::automation_create`] for the roster bot `bot` (#673). The
    /// owner is the caller's choice, not read from `origin`.
    pub fn automation_create_for(
        &self,
        bot: &str,
        kind: Kind,
        spec: &str,
        text: &str,
        origin: &str,
        next_at: Option<&str>,
    ) -> Result<i64> {
        let text = automations::clean(text, automations::TEXT_MAX);
        anyhow::ensure!(!text.is_empty(), "an automation needs text");
        let spec = automations::clean(spec, automations::TEXT_MAX);
        let origin = automations::clean(origin, 300);
        let now = now_rfc3339();
        let conn = self.lock();
        ensure_automations_table(&conn)?;
        conn.execute(
            "INSERT INTO automations (kind, spec, text, origin, state, next_at, created, updated, bot)
             VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?6, ?6, ?7)",
            params![kind.as_str(), spec, text, origin, next_at, now, bot],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn automation_get(&self, id: i64) -> Result<Option<Automation>> {
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(None);
        }
        let columns = columns(&conn)?;
        Ok(conn
            .query_row(
                &format!("SELECT {columns} FROM automations WHERE id = ?1"),
                params![id],
                row_to_automation,
            )
            .optional()?)
    }

    /// Active automations of every bot first (soonest due first), then,
    /// with `all`, the ended ones (newest change first). At most `limit`.
    pub fn automations_list(&self, all: bool, limit: usize) -> Result<Vec<Automation>> {
        self.automations_list_where(None, None, all, limit)
    }

    /// [`Self::automations_list`] with the automations of `bot` only (#673).
    pub fn automations_list_of(
        &self,
        bot: &str,
        all: bool,
        limit: usize,
    ) -> Result<Vec<Automation>> {
        self.automations_list_where(Some(bot), None, all, limit)
    }

    /// [`Self::automations_list_of`] for one chat or thread (`origin`).
    pub fn automations_list_from(
        &self,
        bot: &str,
        origin: &str,
        all: bool,
        limit: usize,
    ) -> Result<Vec<Automation>> {
        self.automations_list_where(Some(bot), Some(origin), all, limit)
    }

    fn automations_list_where(
        &self,
        bot: Option<&str>,
        origin: Option<&str>,
        all: bool,
        limit: usize,
    ) -> Result<Vec<Automation>> {
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(Vec::new());
        }
        let filter = if all { "" } else { "AND state = 'active'" };
        let columns = columns(&conn)?;
        let owner = bot_expr(&conn)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM automations
             WHERE (?2 IS NULL OR {owner} = ?2) AND (?3 IS NULL OR origin = ?3) {filter}
             ORDER BY state <> 'active', CASE WHEN state = 'active' THEN next_at END,
                      updated DESC, id DESC
             LIMIT ?1"
        ))?;
        let rows = stmt
            .query_map(params![limit as i64, bot, origin], row_to_automation)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Active automations of `kind` of one of `bots` due at or before `now`
    /// (RFC 3339), soonest first. `bots` are the bots that are configured
    /// (#673; [`crate::config::DEFAULT_BOT`] for the default assistant): one
    /// of a bot that is gone stays active and unsent until it is back.
    pub fn automations_due(
        &self,
        kind: Kind,
        now: &str,
        limit: usize,
        bots: &[&str],
    ) -> Result<Vec<Automation>> {
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(Vec::new());
        }
        let columns = columns(&conn)?;
        let mine = bot_in(bot_expr(&conn)?, bots, 4);
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM automations
             WHERE kind = ?1 AND state = 'active' AND next_at IS NOT NULL AND next_at <= ?2
               AND {mine}
             ORDER BY next_at, id LIMIT ?3"
        ))?;
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(3 + bots.len());
        let (kind, limit) = (kind.as_str(), limit as i64);
        args.extend([&kind as &dyn rusqlite::ToSql, &now, &limit]);
        args.extend(bots.iter().map(|b| b as &dyn rusqlite::ToSql));
        let rows = stmt
            .query_map(args.as_slice(), row_to_automation)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Active automations of `kind` whose `spec` is `spec` (the waits on one
    /// task), oldest first: of one of `bots`, or of every bot with `None`.
    pub fn automations_waiting(
        &self,
        kind: Kind,
        spec: &str,
        bots: Option<&[&str]>,
    ) -> Result<Vec<Automation>> {
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(Vec::new());
        }
        let columns = columns(&conn)?;
        let mine = match bots {
            Some(bots) => bot_in(bot_expr(&conn)?, bots, 3),
            None => "1".to_string(),
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM automations
             WHERE kind = ?1 AND spec = ?2 AND state = 'active' AND {mine} ORDER BY id"
        ))?;
        let bots = bots.unwrap_or_default();
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(2 + bots.len());
        let kind = kind.as_str();
        args.extend([&kind as &dyn rusqlite::ToSql, &spec]);
        args.extend(bots.iter().map(|b| b as &dyn rusqlite::ToSql));
        let rows = stmt
            .query_map(args.as_slice(), row_to_automation)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Move an active automation's next time (a wait checked again later).
    pub fn automation_reschedule(&self, id: i64, next_at: &str) -> Result<bool> {
        let now = now_rfc3339();
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(false);
        }
        let n = conn.execute(
            "UPDATE automations SET next_at = ?1, updated = ?2 WHERE id = ?3 AND state = 'active'",
            params![next_at, now, id],
        )?;
        Ok(n > 0)
    }

    /// It fired: stamp the time and the count. `seen` is the `next_at` the
    /// caller read; the row changes only while it is still active with that
    /// same `next_at`, so two ticks (or two processes on one db) that read
    /// the same due row never both fire it. `next_at` is when it is due
    /// again (a repeating one) or `None`, which ends it (`done`).
    pub fn automation_fired(
        &self,
        id: i64,
        seen: Option<&str>,
        next_at: Option<&str>,
    ) -> Result<bool> {
        let now = now_rfc3339();
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(false);
        }
        let n = conn.execute(
            "UPDATE automations SET
                fired_at = ?1, fired_count = fired_count + 1, updated = ?1,
                next_at = ?2,
                state = CASE WHEN ?2 IS NULL THEN 'done' ELSE 'active' END
             WHERE id = ?3 AND state = 'active' AND next_at IS ?4",
            params![now, next_at, id, seen],
        )?;
        Ok(n > 0)
    }

    /// Cancel an active automation. False when there is none to cancel.
    pub fn automation_cancel(&self, id: i64) -> Result<bool> {
        let now = now_rfc3339();
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(false);
        }
        let n = conn.execute(
            "UPDATE automations SET state = 'cancelled', next_at = NULL, updated = ?1
             WHERE id = ?2 AND state = 'active'",
            params![now, id],
        )?;
        Ok(n > 0)
    }

    /// How many automations are active (0 before the first one).
    pub fn automations_active(&self) -> Result<u64> {
        let conn = self.lock();
        if !automations_table_exists(&conn)? {
            return Ok(0);
        }
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM automations WHERE state = 'active'",
            [],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        (dir, db)
    }

    #[test]
    fn reads_before_the_first_automation_make_nothing() {
        let (_d, db) = db();
        assert!(db.automations_list(true, 10).unwrap().is_empty());
        assert!(db
            .automations_due(Kind::Remind, "2030-01-01T00:00:00.000Z", 10, &[""])
            .unwrap()
            .is_empty());
        assert_eq!(db.automation_get(1).unwrap(), None);
        assert_eq!(db.automations_active().unwrap(), 0);
        assert!(!db.automation_cancel(1).unwrap());
        assert!(!db.automation_fired(1, None, None).unwrap());
        assert!(!automations_table_exists(&db.lock()).unwrap());
        let user_version: i64 = db
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        db.automation_create(Kind::Remind, "", "x", "tg:1", None)
            .unwrap();
        assert!(automations_table_exists(&db.lock()).unwrap());
        let after: i64 = db
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, user_version, "not a schema step");
    }

    #[test]
    fn a_reminder_is_due_once_and_then_done() {
        let (_d, db) = db();
        let early = db
            .automation_create(
                Kind::Remind,
                "",
                "call back",
                "tg:1",
                Some("2026-12-12T09:00:00.000Z"),
            )
            .unwrap();
        let late = db
            .automation_create(
                Kind::Remind,
                "",
                "later",
                "tg:1",
                Some("2026-12-12T18:00:00.000Z"),
            )
            .unwrap();
        assert!(db
            .automation_create(Kind::Remind, "", "  ", "", None)
            .is_err());
        let due = db
            .automations_due(Kind::Remind, "2026-12-12T10:00:00.000Z", 10, &[""])
            .unwrap();
        assert_eq!(due.iter().map(|a| a.id).collect::<Vec<_>>(), vec![early]);
        let seen = Some("2026-12-12T09:00:00.000Z");
        assert!(db.automation_fired(early, seen, None).unwrap());
        assert!(
            !db.automation_fired(early, seen, None).unwrap(),
            "fires once"
        );
        let a = db.automation_get(early).unwrap().unwrap();
        assert_eq!((a.state, a.fired_count), (State::Done, 1));
        assert!(a.fired_at.is_some() && a.next_at.is_none());
        assert!(db
            .automations_due(Kind::Remind, "2026-12-12T10:00:00.000Z", 10, &[""])
            .unwrap()
            .is_empty());
        // The list: active first, ended ones only with `all`.
        let active: Vec<i64> = db
            .automations_list(false, 10)
            .unwrap()
            .iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(active, vec![late]);
        assert_eq!(db.automations_list(true, 10).unwrap().len(), 2);
        assert_eq!(db.automations_active().unwrap(), 1);
        assert!(db.automation_cancel(late).unwrap());
        assert!(!db.automation_cancel(late).unwrap());
        assert_eq!(db.automations_active().unwrap(), 0);
        assert_eq!(
            db.automation_get(late).unwrap().unwrap().state,
            State::Cancelled
        );
    }

    #[test]
    fn a_repeating_one_stays_active_with_its_next_time() {
        let (_d, db) = db();
        let id = db
            .automation_create(
                Kind::Remind,
                "",
                "daily",
                "tg:1",
                Some("2026-12-12T09:00:00.000Z"),
            )
            .unwrap();
        assert!(db
            .automation_fired(
                id,
                Some("2026-12-12T09:00:00.000Z"),
                Some("2026-12-13T09:00:00.000Z")
            )
            .unwrap());
        let a = db.automation_get(id).unwrap().unwrap();
        assert_eq!(a.state, State::Active);
        assert_eq!(a.next_at.as_deref(), Some("2026-12-13T09:00:00.000Z"));
        assert_eq!(a.fired_count, 1);
        // A second tick that read the same due row does not fire it again.
        assert!(!db
            .automation_fired(
                id,
                Some("2026-12-12T09:00:00.000Z"),
                Some("2026-12-13T09:00:00.000Z")
            )
            .unwrap());
        assert_eq!(db.automation_get(id).unwrap().unwrap().fired_count, 1);
    }

    /// #673: each automation belongs to one bot; a bot's list, a chat's
    /// list and the due and waiting reads of the configured bots never hold
    /// another's.
    #[test]
    fn automations_of_one_bot_never_show_under_another() {
        let (_d, db) = db();
        let at = Some("2026-12-12T09:00:00.000Z");
        let mine = db
            .automation_create(Kind::Remind, "", "default", "tg:42", at)
            .unwrap();
        let a = db
            .automation_create_for("alpha", Kind::Remind, "", "a", "tg:7", at)
            .unwrap();
        let b = db
            .automation_create_for("beta", Kind::WhenTask, "k1", "b", "tg:7", None)
            .unwrap();
        let ids = |rows: Vec<Automation>| rows.iter().map(|a| a.id).collect::<Vec<_>>();
        assert_eq!(
            ids(db.automations_list_of("", true, 10).unwrap()),
            vec![mine]
        );
        assert_eq!(
            ids(db.automations_list_of("alpha", true, 10).unwrap()),
            vec![a]
        );
        assert_eq!(db.automations_list(true, 10).unwrap().len(), 3);
        assert_eq!(
            ids(db.automations_list_from("beta", "tg:7", false, 10).unwrap()),
            vec![b]
        );
        assert!(db
            .automations_list_from("", "tg:7", true, 10)
            .unwrap()
            .is_empty());
        assert_eq!(db.automation_get(a).unwrap().unwrap().bot, "alpha");
        let now = "2026-12-12T10:00:00.000Z";
        assert_eq!(
            ids(db
                .automations_due(Kind::Remind, now, 10, &["", "alpha"])
                .unwrap()),
            vec![mine, a]
        );
        assert_eq!(
            ids(db.automations_due(Kind::Remind, now, 10, &[""]).unwrap()),
            vec![mine]
        );
        assert!(db
            .automations_due(Kind::Remind, now, 10, &[])
            .unwrap()
            .is_empty());
        assert_eq!(
            ids(db
                .automations_waiting(Kind::WhenTask, "k1", Some(&["", "beta"]))
                .unwrap()),
            vec![b]
        );
        assert!(db
            .automations_waiting(Kind::WhenTask, "k1", Some(&[""]))
            .unwrap()
            .is_empty());
        assert_eq!(db.automations_active().unwrap(), 3, "doctor counts all");
    }

    /// #673: rows from before the `bot` column read as the default
    /// assistant's, and reading them does not change the table.
    #[test]
    fn automations_without_the_bot_column_read_as_the_default_assistants() {
        let (_d, db) = db();
        let at = Some("2026-12-12T09:00:00.000Z");
        db.automation_create(Kind::Remind, "", "old", "tg:42", at)
            .unwrap();
        db.execute_batch_for_test("ALTER TABLE automations DROP COLUMN bot")
            .unwrap();
        assert_eq!(db.automations_list_of("", true, 10).unwrap().len(), 1);
        assert!(db
            .automations_list_of("alpha", true, 10)
            .unwrap()
            .is_empty());
        assert_eq!(db.automation_get(1).unwrap().unwrap().bot, "");
        let due = db
            .automations_due(Kind::Remind, "2026-12-12T10:00:00.000Z", 10, &[""])
            .unwrap();
        assert_eq!(due.len(), 1);
        assert!(!has_bot_column(&db.lock(), "automations").unwrap());
    }

    #[test]
    fn text_is_stored_without_tokens() {
        let (_d, db) = db();
        let token = format!("ghp_{}", "c".repeat(36));
        let id = db
            .automation_create(Kind::Remind, "", &format!("use {token}"), "tg:1", None)
            .unwrap();
        assert!(!db
            .automation_get(id)
            .unwrap()
            .unwrap()
            .text
            .contains(&token));
    }
}

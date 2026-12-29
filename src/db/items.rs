//! The items tables (#402, part A). Not a schema step: the tables are made on
//! the first write while `[telegram.items]` is on (`CREATE TABLE IF NOT
//! EXISTS`, idempotent), and `user_version` stays as it is. So a host with
//! items off has exactly the db it had before, and an older atr still opens
//! a db that has them (it never reads them). A read before the first write
//! finds no tables and answers empty without creating them.
//!
//! A column added later goes into [`ensure_items_tables`] as an idempotent
//! `ALTER TABLE … ADD COLUMN` with a default, never as a schema step.

use super::*;
use crate::items::{self, Comment, Counts, Item, Link, LinkKind, Status};

const ITEMS_TABLES: &str = r#"
    CREATE TABLE IF NOT EXISTS items (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        title TEXT NOT NULL,
        done_means TEXT NOT NULL DEFAULT '',
        status TEXT NOT NULL DEFAULT 'in_progress',
        question TEXT NOT NULL DEFAULT '',
        options TEXT NOT NULL DEFAULT '[]',
        origin TEXT NOT NULL DEFAULT '',
        created TEXT NOT NULL,
        updated TEXT NOT NULL,
        closed_at TEXT,
        bot TEXT NOT NULL DEFAULT ''
    );
    CREATE INDEX IF NOT EXISTS idx_items_status ON items(status, updated);
    CREATE TABLE IF NOT EXISTS item_links (
        item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
        kind TEXT NOT NULL,
        ref TEXT NOT NULL,
        added TEXT NOT NULL,
        PRIMARY KEY (item_id, kind, ref)
    );
    CREATE INDEX IF NOT EXISTS idx_item_links_ref ON item_links(kind, ref);
    CREATE TABLE IF NOT EXISTS item_comments (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
        at TEXT NOT NULL,
        author TEXT NOT NULL,
        body TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_item_comments_item ON item_comments(item_id, id);
"#;

/// Create the items tables when they are missing, all three in one
/// transaction: a crash part way leaves none of them, never `items` alone.
/// Only the write paths call it.
pub(super) fn ensure_items_tables(conn: &Connection) -> Result<()> {
    // All three, so a set left partial by an older build is completed.
    if items_table_count(conn)? != 3 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(ITEMS_TABLES)?;
        tx.commit()?;
    }
    // #673: items made before the roster belong to the default assistant.
    ensure_bot_column(conn, "items")
}

/// True when the items tables exist (a read never creates them).
fn items_tables_exist(conn: &Connection) -> Result<bool> {
    Ok(items_table_count(conn)? == 3)
}

/// How many of the three items tables exist.
fn items_table_count(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
         AND name IN ('items', 'item_links', 'item_comments')",
        [],
        |r| r.get(0),
    )?)
}

/// The `items` table itself exists (a write to an item may go on; a set
/// left partial is completed first). Reads use [`items_tables_exist`]: a
/// partial set reads as empty and is never an error.
fn items_table_present(conn: &Connection) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'items'",
        [],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// The `bot` column of `items` as a read names it (#673): a table from before
/// the roster that no write has reached yet has none, and a read never
/// changes it, so every row there reads as the default assistant's.
fn bot_expr(conn: &Connection) -> Result<&'static str> {
    Ok(if has_bot_column(conn, "items")? {
        "bot"
    } else {
        "''"
    })
}

/// The columns [`row_to_item`] reads, in its order.
fn item_columns(conn: &Connection) -> Result<String> {
    Ok(format!(
        "id, title, done_means, status, question, options, origin, created, updated, closed_at, {}",
        bot_expr(conn)?
    ))
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    let status: String = r.get(3)?;
    let options: String = r.get(5)?;
    Ok(Item {
        id: r.get(0)?,
        title: r.get(1)?,
        done_means: r.get(2)?,
        status: Status::parse(&status).unwrap_or(Status::InProgress),
        question: r.get(4)?,
        options: serde_json::from_str(&options).unwrap_or_default(),
        origin: r.get(6)?,
        created: r.get(7)?,
        updated: r.get(8)?,
        closed_at: r.get(9)?,
        bot: r.get(10)?,
    })
}

/// One new item row of `bot`, `in progress`; the tables exist already. On
/// its own so a handoff between bots (#673) can make it in the transaction
/// that stores the message.
pub(super) fn insert_item(
    conn: &Connection,
    bot: &str,
    title: &str,
    done_means: &str,
    origin: &str,
) -> Result<i64> {
    let title = items::clean(title, items::TITLE_MAX);
    anyhow::ensure!(!title.is_empty(), "an item needs a title");
    let done_means = items::clean(done_means, items::TEXT_MAX);
    let origin = items::clean(origin, items::REF_MAX);
    let now = now_rfc3339();
    conn.execute(
        "INSERT INTO items (title, done_means, status, origin, created, updated, bot)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
        params![
            title,
            done_means,
            Status::InProgress.as_str(),
            origin,
            now,
            bot
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

impl Db {
    /// A new item of `bot`, `in progress`, linked to `reference`, in one
    /// transaction: no item without its link.
    pub fn item_create_linked(
        &self,
        bot: &str,
        title: &str,
        done_means: &str,
        origin: &str,
        kind: LinkKind,
        reference: &str,
    ) -> Result<i64> {
        let reference = items::clean(reference, items::REF_MAX);
        anyhow::ensure!(!reference.is_empty(), "a link needs a reference");
        let title = items::clean(title, items::TITLE_MAX);
        anyhow::ensure!(!title.is_empty(), "an item needs a title");
        let done_means = items::clean(done_means, items::TEXT_MAX);
        let origin = items::clean(origin, items::REF_MAX);
        let now = now_rfc3339();
        let conn = self.lock();
        ensure_items_tables(&conn)?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO items (title, done_means, status, origin, created, updated, bot)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![
                title,
                done_means,
                Status::InProgress.as_str(),
                origin,
                now,
                bot
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO item_links (item_id, kind, ref, added) VALUES (?1, ?2, ?3, ?4)",
            params![id, kind.as_str(), reference, now],
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// A new item of the default assistant, `in progress`. The title must
    /// not be empty.
    pub fn item_create(&self, title: &str, done_means: &str, origin: &str) -> Result<i64> {
        self.item_create_for(crate::config::DEFAULT_BOT, title, done_means, origin)
    }

    /// [`Self::item_create`] for the roster bot `bot` (#673). The owner is
    /// the caller's choice, not read from `origin`, so one bot can make an
    /// item for another.
    pub fn item_create_for(
        &self,
        bot: &str,
        title: &str,
        done_means: &str,
        origin: &str,
    ) -> Result<i64> {
        let conn = self.lock();
        ensure_items_tables(&conn)?;
        insert_item(&conn, bot, title, done_means, origin)
    }

    pub fn item_get(&self, id: i64) -> Result<Option<Item>> {
        let conn = self.lock();
        if !items_tables_exist(&conn)? {
            return Ok(None);
        }
        let columns = item_columns(&conn)?;
        Ok(conn
            .query_row(
                &format!("SELECT {columns} FROM items WHERE id = ?1"),
                params![id],
                row_to_item,
            )
            .optional()?)
    }

    /// Items of every bot, newest change first: the open ones only, or every
    /// item. At most `limit`.
    pub fn items_list(&self, open_only: bool, limit: usize) -> Result<Vec<Item>> {
        self.items_list_where(None, open_only, limit)
    }

    /// [`Self::items_list`] with the items of `bot` only (#673).
    pub fn items_list_of(&self, bot: &str, open_only: bool, limit: usize) -> Result<Vec<Item>> {
        self.items_list_where(Some(bot), open_only, limit)
    }

    fn items_list_where(
        &self,
        bot: Option<&str>,
        open_only: bool,
        limit: usize,
    ) -> Result<Vec<Item>> {
        let conn = self.lock();
        if !items_tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let filter = if open_only {
            "AND status NOT IN ('done', 'cancelled')"
        } else {
            ""
        };
        let columns = item_columns(&conn)?;
        let owner = bot_expr(&conn)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM items WHERE (?2 IS NULL OR {owner} = ?2) {filter}
             ORDER BY updated DESC, id DESC LIMIT ?1"
        ))?;
        let rows = stmt
            .query_map(params![limit as i64, bot], row_to_item)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The open items of `bot` made from one chat or thread (`origin`),
    /// newest change first, at most `limit`.
    pub fn items_open_from(&self, bot: &str, origin: &str, limit: usize) -> Result<Vec<Item>> {
        let conn = self.lock();
        if !items_tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let columns = item_columns(&conn)?;
        let owner = bot_expr(&conn)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {columns} FROM items
             WHERE origin = ?1 AND {owner} = ?3 AND status NOT IN ('done', 'cancelled')
             ORDER BY updated DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt
            .query_map(params![origin, limit as i64, bot], row_to_item)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Set the status. Leaving `needs you` clears the question and its
    /// options; done and cancelled stamp `closed_at`, any other status
    /// clears it. False when there is no such item.
    pub fn item_set_status(&self, id: i64, status: Status) -> Result<bool> {
        let now = now_rfc3339();
        let conn = self.lock();
        if !items_table_present(&conn)? {
            return Ok(false);
        }
        // A set left partial by an older build is completed first.
        ensure_items_tables(&conn)?;
        let n = conn.execute(
            "UPDATE items SET
                status = ?1,
                question = CASE WHEN ?1 = 'needs_you' THEN question ELSE '' END,
                options = CASE WHEN ?1 = 'needs_you' THEN options ELSE '[]' END,
                closed_at = CASE
                    WHEN ?1 IN ('done', 'cancelled') THEN COALESCE(closed_at, ?2)
                    ELSE NULL END,
                updated = ?2
             WHERE id = ?3",
            params![status.as_str(), now, id],
        )?;
        Ok(n > 0)
    }

    /// The item needs the owner: `needs you`, with the question and up to
    /// [`items::OPTIONS_MAX`] quick-reply options. False when there is no
    /// such item.
    pub fn item_needs_you(&self, id: i64, question: &str, options: &[String]) -> Result<bool> {
        let question = items::clean(question, items::TEXT_MAX);
        let options = serde_json::to_string(&items::clean_options(options))?;
        let now = now_rfc3339();
        let conn = self.lock();
        if !items_table_present(&conn)? {
            return Ok(false);
        }
        // A set left partial by an older build is completed first.
        ensure_items_tables(&conn)?;
        let n = conn.execute(
            "UPDATE items SET status = 'needs_you', question = ?1, options = ?2,
                closed_at = NULL, updated = ?3
             WHERE id = ?4",
            params![question, options, now, id],
        )?;
        Ok(n > 0)
    }

    /// Link a task, pull request or issue. Linking the same one twice
    /// changes nothing. False when there is no such item.
    pub fn item_link(&self, id: i64, kind: LinkKind, reference: &str) -> Result<bool> {
        let reference = items::clean(reference, items::REF_MAX);
        anyhow::ensure!(!reference.is_empty(), "a link needs a reference");
        let now = now_rfc3339();
        let conn = self.lock();
        if !items_table_present(&conn)? {
            return Ok(false);
        }
        // A set left partial by an older build is completed first.
        ensure_items_tables(&conn)?;
        let exists: bool = conn
            .query_row("SELECT 1 FROM items WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Ok(false);
        }
        let n = conn.execute(
            "INSERT OR IGNORE INTO item_links (item_id, kind, ref, added) VALUES (?1, ?2, ?3, ?4)",
            params![id, kind.as_str(), reference.as_str(), now],
        )?;
        if n > 0 {
            conn.execute(
                "UPDATE items SET updated = ?1 WHERE id = ?2",
                params![now, id],
            )?;
        }
        Ok(true)
    }

    /// The links of an item, oldest first.
    pub fn item_links(&self, id: i64) -> Result<Vec<Link>> {
        let conn = self.lock();
        if !items_tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare("SELECT kind, ref FROM item_links WHERE item_id = ?1 ORDER BY added, rowid")?;
        let rows = stmt
            .query_map(params![id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, reference)| LinkKind::parse(&k).map(|kind| Link { kind, reference }))
            .collect())
    }

    /// The open items that link `reference` (for example a task key whose
    /// events should update them).
    pub fn items_linked_to(&self, kind: LinkKind, reference: &str) -> Result<Vec<i64>> {
        let conn = self.lock();
        if !items_tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT l.item_id FROM item_links l JOIN items i ON i.id = l.item_id
             WHERE l.kind = ?1 AND l.ref = ?2 AND i.status NOT IN ('done', 'cancelled')
             ORDER BY l.item_id",
        )?;
        let rows = stmt
            .query_map(
                params![kind.as_str(), items::clean(reference, items::REF_MAX)],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<Vec<i64>>>()?;
        Ok(rows)
    }

    /// Add a comment. `author` is who wrote it (`owner`, `assistant`, `atr`).
    /// Returns the comment id, or None when there is no such item.
    pub fn item_comment(&self, id: i64, author: &str, body: &str) -> Result<Option<i64>> {
        let body = items::clean(body, items::COMMENT_MAX);
        anyhow::ensure!(!body.is_empty(), "a comment needs text");
        let author = items::clean(author, 40);
        let now = now_rfc3339();
        let conn = self.lock();
        if !items_table_present(&conn)? {
            return Ok(None);
        }
        // A set left partial by an older build is completed first.
        ensure_items_tables(&conn)?;
        let exists: bool = conn
            .query_row("SELECT 1 FROM items WHERE id = ?1", params![id], |_| Ok(()))
            .optional()?
            .is_some();
        if !exists {
            return Ok(None);
        }
        conn.execute(
            "INSERT INTO item_comments (item_id, at, author, body) VALUES (?1, ?2, ?3, ?4)",
            params![id, now, author, body],
        )?;
        let cid = conn.last_insert_rowid();
        conn.execute(
            "UPDATE items SET updated = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        Ok(Some(cid))
    }

    /// The comments of an item, oldest first.
    pub fn item_comments(&self, id: i64) -> Result<Vec<Comment>> {
        let conn = self.lock();
        if !items_tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT id, item_id, at, author, body FROM item_comments
             WHERE item_id = ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map(params![id], |r| {
                Ok(Comment {
                    id: r.get(0)?,
                    item_id: r.get(1)?,
                    at: r.get(2)?,
                    author: r.get(3)?,
                    body: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The owner's answer to a needs-you question, in one transaction: only
    /// while the item still needs you with exactly `question` and `options`
    /// (else nothing changes and the answer is `false`). The answer is kept
    /// as a note (`answered: <choice>`) and the item goes to `then`.
    pub fn item_answer(
        &self,
        id: i64,
        question: &str,
        options: &[String],
        choice: &str,
        then: Status,
    ) -> Result<bool> {
        let body = items::clean(&format!("answered: {choice}"), items::COMMENT_MAX);
        let now = now_rfc3339();
        let options = serde_json::to_string(options)?;
        let conn = self.lock();
        if !items_table_present(&conn)? {
            return Ok(false);
        }
        // A set left partial by an older build is completed first.
        ensure_items_tables(&conn)?;
        let tx = conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE items SET
                status = ?1,
                question = '',
                options = '[]',
                closed_at = CASE
                    WHEN ?1 IN ('done', 'cancelled') THEN COALESCE(closed_at, ?2)
                    ELSE NULL END,
                updated = ?2
             WHERE id = ?3 AND status = 'needs_you' AND question = ?4 AND options = ?5",
            params![then.as_str(), now, id, question, options],
        )?;
        if n == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO item_comments (item_id, at, author, body) VALUES (?1, ?2, 'owner', ?3)",
            params![id, now, body],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// How many items of every bot are in each status (all zero before the
    /// first item).
    pub fn item_counts(&self) -> Result<Counts> {
        self.item_counts_where(None)
    }

    /// [`Self::item_counts`] with the items of `bot` only (#673).
    pub fn item_counts_of(&self, bot: &str) -> Result<Counts> {
        self.item_counts_where(Some(bot))
    }

    fn item_counts_where(&self, bot: Option<&str>) -> Result<Counts> {
        let conn = self.lock();
        let mut counts = Counts::default();
        if !items_tables_exist(&conn)? {
            return Ok(counts);
        }
        let owner = bot_expr(&conn)?;
        let mut stmt = conn.prepare(&format!(
            "SELECT status, COUNT(*) FROM items WHERE (?1 IS NULL OR {owner} = ?1) GROUP BY status"
        ))?;
        let rows = stmt
            .query_map(params![bot], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (s, n) in rows {
            // The same reading as `row_to_item`: a status this atr does not
            // know counts as in progress, so the list and the counts agree.
            let s = Status::parse(&s).unwrap_or(Status::InProgress);
            counts.add(s, n.max(0) as u64);
        }
        Ok(counts)
    }
}

#[cfg(test)]
pub(super) fn items_tables_exist_for_test(db: &Db) -> bool {
    items_tables_exist(&db.lock()).unwrap()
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
    fn reads_before_the_first_item_create_nothing() {
        let (_d, db) = db();
        assert!(db.items_list(false, 50).unwrap().is_empty());
        assert_eq!(db.item_get(1).unwrap(), None);
        assert_eq!(db.item_counts().unwrap(), Counts::default());
        assert!(db.item_links(1).unwrap().is_empty());
        assert!(db.item_comments(1).unwrap().is_empty());
        assert!(db.items_linked_to(LinkKind::Task, "t1").unwrap().is_empty());
        assert!(!db.item_set_status(1, Status::Done).unwrap());
        assert!(!db.item_needs_you(1, "q", &[]).unwrap());
        assert!(!db.item_link(1, LinkKind::Task, "t1").unwrap());
        assert_eq!(db.item_comment(1, "owner", "hi").unwrap(), None);
        assert!(!items_tables_exist_for_test(&db), "a read made the tables");
        db.item_create("first", "", "").unwrap();
        assert!(items_tables_exist_for_test(&db));
    }

    #[test]
    fn the_tables_are_made_together_or_not_at_all() {
        let (_d, db) = db();
        // A step that fails after `items` was made rolls the whole set back.
        let conn = db.lock();
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute_batch("CREATE TABLE items (id INTEGER PRIMARY KEY); CREATE TABLE broken (")
            .unwrap_err();
        drop(tx);
        assert!(!items_tables_exist(&conn).unwrap());
        drop(conn);
        db.item_create("a", "", "").unwrap();
        let conn = db.lock();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
                 AND name IN ('items', 'item_links', 'item_comments')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn a_partial_table_set_is_completed_on_the_next_write() {
        let (_d, db) = db();
        db.execute_batch_for_test(
            "CREATE TABLE items (
                id INTEGER PRIMARY KEY AUTOINCREMENT, title TEXT NOT NULL,
                done_means TEXT NOT NULL DEFAULT '', status TEXT NOT NULL DEFAULT 'in_progress',
                question TEXT NOT NULL DEFAULT '', options TEXT NOT NULL DEFAULT '[]',
                origin TEXT NOT NULL DEFAULT '', created TEXT NOT NULL, updated TEXT NOT NULL,
                closed_at TEXT)",
        )
        .unwrap();
        // An item already in it: a link or a note completes the set too.
        db.execute_batch_for_test(
            "INSERT INTO items (title, created, updated) VALUES ('old', 'x', 'x')",
        )
        .unwrap();
        assert!(db.item_link(1, LinkKind::Task, "t0").unwrap());
        assert!(db.item_comment(1, "owner", "x").unwrap().is_some());
        let id = db.item_create("a", "", "").unwrap();
        assert!(db.item_link(id, LinkKind::Task, "t1").unwrap());
    }

    #[test]
    fn an_item_made_with_its_link_has_both_or_neither() {
        let (_d, db) = db();
        let id = db
            .item_create_linked("", "Fix it", "", "tg:1", LinkKind::Task, "k1")
            .unwrap();
        assert_eq!(db.items_linked_to(LinkKind::Task, "k1").unwrap(), vec![id]);
        assert!(db
            .item_create_linked("", "x", "", "", LinkKind::Task, " ")
            .is_err());
        assert!(db
            .item_create_linked("", " ", "", "", LinkKind::Task, "k2")
            .is_err());
        assert_eq!(db.items_list(false, 10).unwrap().len(), 1);
    }

    /// #673: each item belongs to one bot, and a list, a count or a chat's
    /// open items of one bot never hold another's.
    #[test]
    fn items_of_one_bot_never_show_under_another() {
        let (_d, db) = db();
        let mine = db.item_create("default", "", "tg:42").unwrap();
        let a = db.item_create_for("alpha", "a", "", "tg:7").unwrap();
        let b = db
            .item_create_linked("beta", "b", "", "tg:7", LinkKind::Task, "k1")
            .unwrap();
        let ids = |rows: Vec<Item>| rows.iter().map(|i| i.id).collect::<Vec<_>>();
        assert_eq!(ids(db.items_list_of("", false, 10).unwrap()), vec![mine]);
        assert_eq!(ids(db.items_list_of("alpha", true, 10).unwrap()), vec![a]);
        assert_eq!(ids(db.items_list_of("beta", true, 10).unwrap()), vec![b]);
        assert_eq!(db.items_list(false, 10).unwrap().len(), 3);
        // The same origin, two bots: each reads its own.
        assert_eq!(
            ids(db.items_open_from("alpha", "tg:7", 10).unwrap()),
            vec![a]
        );
        assert!(db.items_open_from("", "tg:7", 10).unwrap().is_empty());
        assert_eq!(db.item_get(b).unwrap().unwrap().bot, "beta");
        db.item_set_status(a, Status::Done).unwrap();
        assert!(db.items_list_of("alpha", true, 10).unwrap().is_empty());
        assert_eq!(db.item_counts_of("alpha").unwrap().open(), 0);
        assert_eq!(db.item_counts_of("beta").unwrap().open(), 1);
        assert_eq!(db.item_counts().unwrap().open(), 2);
    }

    /// #673: items from before the `bot` column read as the default
    /// assistant's, and reading them does not change the table.
    #[test]
    fn items_without_the_bot_column_read_as_the_default_assistants() {
        let (_d, db) = db();
        db.item_create("old", "", "tg:42").unwrap();
        db.execute_batch_for_test("ALTER TABLE items DROP COLUMN bot")
            .unwrap();
        assert_eq!(db.items_list_of("", true, 10).unwrap().len(), 1);
        assert!(db.items_list_of("alpha", true, 10).unwrap().is_empty());
        assert_eq!(db.items_open_from("", "tg:42", 10).unwrap().len(), 1);
        assert_eq!(db.item_get(1).unwrap().unwrap().bot, "");
        assert_eq!(db.item_counts_of("").unwrap().open(), 1);
        assert_eq!(db.item_counts_of("alpha").unwrap().open(), 0);
        assert!(!has_bot_column(&db.lock(), "items").unwrap());
    }

    #[test]
    fn an_answer_counts_only_for_the_question_asked_and_lands_once() {
        let (_d, db) = db();
        let id = db.item_create("a", "", "").unwrap();
        let opts: Vec<String> = vec!["Done".into(), "Not yet".into()];
        db.item_needs_you(id, "Is it done?", &opts).unwrap();
        // Another question: nothing changes.
        assert!(!db
            .item_answer(id, "Other?", &opts, "Done", Status::Done)
            .unwrap());
        assert!(db
            .item_answer(id, "Is it done?", &opts, "Done", Status::Done)
            .unwrap());
        let it = db.item_get(id).unwrap().unwrap();
        assert_eq!(it.status, Status::Done);
        assert!(it.closed_at.is_some() && it.question.is_empty());
        // The same answer again: already answered.
        assert!(!db
            .item_answer(id, "Is it done?", &opts, "Done", Status::Done)
            .unwrap());
        let notes = db.item_comments(id).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].body, "answered: Done");
    }

    #[test]
    fn an_item_lives_from_in_progress_to_done() {
        let (_d, db) = db();
        let id = db
            .item_create(
                "  Ship the login fix ",
                "PR merged and green",
                "tg:<chat-id>",
            )
            .unwrap();
        let it = db.item_get(id).unwrap().unwrap();
        assert_eq!(it.title, "Ship the login fix");
        assert_eq!(it.done_means, "PR merged and green");
        assert_eq!(it.status, Status::InProgress);
        assert_eq!(it.origin, "tg:<chat-id>");
        assert!(it.options.is_empty() && it.question.is_empty());
        assert_eq!(it.closed_at, None);

        let opts: Vec<String> = vec!["Merge".into(), "Wait".into()];
        assert!(db.item_needs_you(id, "Merge now?", &opts).unwrap());
        let it = db.item_get(id).unwrap().unwrap();
        assert_eq!(it.status, Status::NeedsYou);
        assert_eq!(it.question, "Merge now?");
        assert_eq!(it.options, opts);
        assert_eq!(db.item_counts().unwrap().needs_you, 1);

        // Leaving needs-you clears the question.
        assert!(db.item_set_status(id, Status::Waiting).unwrap());
        let it = db.item_get(id).unwrap().unwrap();
        assert_eq!((it.status, it.question.as_str()), (Status::Waiting, ""));
        assert!(it.options.is_empty());

        assert!(db.item_set_status(id, Status::Done).unwrap());
        let done = db.item_get(id).unwrap().unwrap();
        assert_eq!(done.status, Status::Done);
        let closed = done.closed_at.clone().expect("closed_at stamped");
        // Done again keeps the first stamp; reopening clears it.
        assert!(db.item_set_status(id, Status::Done).unwrap());
        assert_eq!(db.item_get(id).unwrap().unwrap().closed_at, Some(closed));
        assert!(db.item_set_status(id, Status::InProgress).unwrap());
        assert_eq!(db.item_get(id).unwrap().unwrap().closed_at, None);
        assert!(!db.item_set_status(id + 1, Status::Done).unwrap());
    }

    #[test]
    fn an_empty_title_or_comment_is_refused() {
        let (_d, db) = db();
        assert!(db.item_create("   ", "", "").is_err());
        let id = db.item_create("t", "", "").unwrap();
        assert!(db.item_comment(id, "owner", "  ").is_err());
        assert!(db.item_link(id, LinkKind::Pr, " ").is_err());
    }

    #[test]
    fn links_are_kept_once_and_found_by_reference_while_open() {
        let (_d, db) = db();
        let a = db.item_create("a", "", "").unwrap();
        let b = db.item_create("b", "", "").unwrap();
        assert!(db.item_link(a, LinkKind::Task, "tg-1").unwrap());
        assert!(db.item_link(a, LinkKind::Task, "tg-1").unwrap());
        assert!(db.item_link(a, LinkKind::Pr, "example/app-repo#7").unwrap());
        assert!(db.item_link(b, LinkKind::Task, "tg-1").unwrap());
        assert!(!db.item_link(b + 1, LinkKind::Task, "tg-1").unwrap());
        assert_eq!(
            db.item_links(a).unwrap(),
            vec![
                Link {
                    kind: LinkKind::Task,
                    reference: "tg-1".into()
                },
                Link {
                    kind: LinkKind::Pr,
                    reference: "example/app-repo#7".into()
                },
            ]
        );
        assert_eq!(
            db.items_linked_to(LinkKind::Task, "tg-1").unwrap(),
            vec![a, b]
        );
        db.item_set_status(b, Status::Cancelled).unwrap();
        assert_eq!(db.items_linked_to(LinkKind::Task, "tg-1").unwrap(), vec![a]);
        assert!(db
            .items_linked_to(LinkKind::Issue, "tg-1")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn comments_keep_their_order_and_never_store_a_token() {
        let (_d, db) = db();
        let id = db.item_create("a", "", "").unwrap();
        let token = format!("xoxb-{}", "1234567890-abcdefghij");
        db.item_comment(id, "owner", "first").unwrap().unwrap();
        db.item_comment(id, "assistant", &format!("token {token} here"))
            .unwrap()
            .unwrap();
        let c = db.item_comments(id).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(
            (c[0].author.as_str(), c[0].body.as_str()),
            ("owner", "first")
        );
        assert!(!c[1].body.contains(&token), "{}", c[1].body);
        assert_eq!(db.item_comment(id + 1, "owner", "x").unwrap(), None);
    }

    #[test]
    fn the_list_shows_open_items_newest_change_first() {
        let (_d, db) = db();
        let a = db.item_create("a", "", "").unwrap();
        let b = db.item_create("b", "", "").unwrap();
        let c = db.item_create("c", "", "").unwrap();
        db.item_set_status(b, Status::Done).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        db.item_comment(a, "owner", "bump").unwrap();
        let open: Vec<i64> = db
            .items_list(true, 10)
            .unwrap()
            .iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(open, vec![a, c]);
        assert_eq!(db.items_list(false, 10).unwrap().len(), 3);
        assert_eq!(db.items_list(false, 1).unwrap().len(), 1);
        let counts = db.item_counts().unwrap();
        assert_eq!((counts.open(), counts.done), (2, 1));
        // A status this atr does not know: open in the list and in the counts.
        db.execute_batch_for_test(&format!("UPDATE items SET status = 'later' WHERE id = {c}"))
            .unwrap();
        assert_eq!(db.items_list(true, 10).unwrap().len(), 2);
        assert_eq!(db.item_counts().unwrap().open(), 2);
    }
}

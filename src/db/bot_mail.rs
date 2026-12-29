//! The mailbox between roster bots (#673, part 4): `bot_messages` and
//! `bot_threads`. Like the items and automations tables they are not a schema
//! step: the first message makes them (`CREATE TABLE IF NOT EXISTS`),
//! `user_version` stays as it is, and a read before then answers empty and
//! makes nothing. A config with fewer than two bots never gets here.
//!
//! A column added later goes into [`ensure_tables`] as an idempotent
//! `ALTER TABLE … ADD COLUMN` with a default.

use super::*;
use crate::bot_mail::{self, BotMessage, BotThread, Kind, State};

const TABLES: &str = r#"
    CREATE TABLE IF NOT EXISTS bot_threads (
        id INTEGER PRIMARY KEY,
        started_by TEXT NOT NULL,
        started_with TEXT NOT NULL,
        stopped TEXT,
        created TEXT NOT NULL,
        updated TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS bot_messages (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        thread_id INTEGER NOT NULL,
        reply_to INTEGER,
        hop INTEGER NOT NULL DEFAULT 0,
        kind TEXT NOT NULL,
        from_bot TEXT NOT NULL,
        to_bot TEXT NOT NULL,
        body TEXT NOT NULL,
        from_session TEXT NOT NULL DEFAULT '',
        to_session TEXT NOT NULL DEFAULT '',
        item_id INTEGER,
        state TEXT NOT NULL DEFAULT 'queued',
        created TEXT NOT NULL,
        delivered_at TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_bot_messages_thread ON bot_messages(thread_id, id);
    CREATE INDEX IF NOT EXISTS idx_bot_messages_state ON bot_messages(state, id);
"#;

const COLUMNS: &str = "id, thread_id, reply_to, hop, kind, from_bot, to_bot, body, \
from_session, to_session, item_id, state, created, delivered_at";

/// A message to store ([`Db::bot_message_send`]).
#[derive(Debug, Clone)]
pub struct NewBotMessage<'a> {
    pub kind: Kind,
    pub from: &'a str,
    pub to: &'a str,
    pub body: &'a str,
    pub from_session: &'a str,
    pub to_session: &'a str,
    /// The message it follows; none starts a thread.
    pub reply_to: Option<i64>,
    /// A handoff's item for the recipient: title, what done means, origin.
    pub item: Option<(&'a str, &'a str, &'a str)>,
}

/// What became of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotSend {
    /// Stored. `stopped`: it reached this limit, so it is the thread's last
    /// message (it is still delivered).
    Stored {
        message: Box<BotMessage>,
        stopped: Option<String>,
    },
    /// Not stored: the thread is stopped, for this reason.
    Stopped { thread: i64, why: String },
}

fn tables_exist(conn: &Connection) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'
         AND name IN ('bot_messages', 'bot_threads')",
        [],
        |r| r.get(0),
    )?;
    Ok(n == 2)
}

/// Both tables in one transaction. Only the write path calls it.
fn ensure_tables(conn: &Connection) -> Result<()> {
    if !tables_exist(conn)? {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(TABLES)?;
        tx.commit()?;
    }
    Ok(())
}

fn row_to_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<BotMessage> {
    let kind: String = r.get(4)?;
    let state: String = r.get(11)?;
    Ok(BotMessage {
        id: r.get(0)?,
        thread: r.get(1)?,
        reply_to: r.get(2)?,
        hop: r.get(3)?,
        kind: Kind::parse(&kind).unwrap_or(Kind::Question),
        from: r.get(5)?,
        to: r.get(6)?,
        body: r.get(7)?,
        from_session: r.get(8)?,
        to_session: r.get(9)?,
        item: r.get(10)?,
        state: State::parse(&state).unwrap_or(State::Failed),
        created: r.get(12)?,
        delivered: r.get(13)?,
    })
}

fn message(conn: &Connection, id: i64) -> Result<Option<BotMessage>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM bot_messages WHERE id = ?1"),
            params![id],
            row_to_message,
        )
        .optional()?)
}

impl Db {
    /// Store a bot's message, its thread and a handoff's item in one
    /// transaction, so two turns that answer at the same time never pass a
    /// limit together. The message that reaches a limit stops its thread:
    /// a stopped thread takes no message again, whatever the limits are later.
    pub fn bot_message_send(
        &self,
        m: &NewBotMessage<'_>,
        max_hops: u32,
        max_messages: u32,
    ) -> Result<BotSend> {
        let body = crate::items::clean(m.body, bot_mail::BODY_MAX);
        anyhow::ensure!(!body.is_empty(), "a message needs text");
        let now = now_rfc3339();
        let mut conn = self.lock();
        ensure_tables(&conn)?;
        if m.item.is_some() {
            super::items::ensure_items_tables(&conn)?;
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (mut hop, mut count) = (0u32, 0u32);
        let mut thread = None;
        if let Some(parent) = m.reply_to {
            let Some(p) = message(&tx, parent)? else {
                anyhow::bail!("no bot message #{parent}");
            };
            let stopped: Option<String> = tx.query_row(
                "SELECT stopped FROM bot_threads WHERE id = ?1",
                params![p.thread],
                |r| r.get(0),
            )?;
            if let Some(why) = stopped {
                return Ok(BotSend::Stopped {
                    thread: p.thread,
                    why,
                });
            }
            count = tx.query_row(
                "SELECT COUNT(*) FROM bot_messages WHERE thread_id = ?1",
                params![p.thread],
                |r| r.get(0),
            )?;
            hop = p.hop + 1;
            thread = Some(p.thread);
        }
        let item = match m.item {
            Some((title, done_means, origin)) => Some(super::items::insert_item(
                &tx, m.to, title, done_means, origin,
            )?),
            None => None,
        };
        tx.execute(
            "INSERT INTO bot_messages (thread_id, reply_to, hop, kind, from_bot, to_bot, body,
                                       from_session, to_session, item_id, state, created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'queued', ?11)",
            params![
                thread.unwrap_or(0),
                m.reply_to,
                hop,
                m.kind.as_str(),
                m.from,
                m.to,
                body,
                m.from_session,
                m.to_session,
                item,
                now
            ],
        )?;
        let id = tx.last_insert_rowid();
        match thread {
            Some(t) => {
                tx.execute(
                    "UPDATE bot_threads SET updated = ?1 WHERE id = ?2",
                    params![now, t],
                )?;
            }
            None => {
                tx.execute(
                    "UPDATE bot_messages SET thread_id = id WHERE id = ?1",
                    params![id],
                )?;
                tx.execute(
                    "INSERT INTO bot_threads (id, started_by, started_with, created, updated)
                     VALUES (?1, ?2, ?3, ?4, ?4)",
                    params![id, m.from, m.to, now],
                )?;
            }
        }
        let message = message(&tx, id)?.context("the message just stored")?;
        let stopped = if count + 1 >= max_messages {
            Some(format!("max_messages = {max_messages}"))
        } else if hop >= max_hops {
            Some(format!("max_hops = {max_hops}"))
        } else {
            None
        };
        if stopped.is_some() {
            tx.execute(
                "UPDATE bot_threads SET stopped = ?1 WHERE id = ?2",
                params![stopped, message.thread],
            )?;
        }
        tx.commit()?;
        Ok(BotSend::Stored {
            message: Box::new(message),
            stopped,
        })
    }

    pub fn bot_message_get(&self, id: i64) -> Result<Option<BotMessage>> {
        let conn = self.lock();
        if !tables_exist(&conn)? {
            return Ok(None);
        }
        message(&conn, id)
    }

    /// Messages that wait for their recipient, oldest first.
    pub fn bot_messages_queued(&self) -> Result<Vec<BotMessage>> {
        self.bot_messages_where("state = 'queued' OR ?1 < 0", 0)
    }

    /// The messages of one thread, oldest first.
    pub fn bot_thread_messages(&self, thread: i64) -> Result<Vec<BotMessage>> {
        self.bot_messages_where("thread_id = ?1", thread)
    }

    fn bot_messages_where(&self, filter: &str, arg: i64) -> Result<Vec<BotMessage>> {
        let conn = self.lock();
        if !tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM bot_messages WHERE {filter} ORDER BY id"
        ))?;
        let rows = stmt
            .query_map(params![arg], row_to_message)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Take a queued message for a turn in `session`. False when another
    /// tick took it: exactly one caller delivers. It is `sending` until
    /// [`Self::bot_message_settle`].
    pub fn bot_message_claim(&self, id: i64, session: &str) -> Result<bool> {
        let now = now_rfc3339();
        let conn = self.lock();
        if !tables_exist(&conn)? {
            return Ok(false);
        }
        let n = conn.execute(
            "UPDATE bot_messages SET state = 'sending', delivered_at = ?1, to_session = ?2
             WHERE id = ?3 AND state = 'queued'",
            params![now, session, id],
        )?;
        Ok(n > 0)
    }

    /// The turn of a message was queued (`delivered`), or cannot be
    /// (`failed`; the time is then cleared). False when it was settled
    /// before: a delivered message never becomes a failed one.
    pub fn bot_message_settle(&self, id: i64, delivered: bool) -> Result<bool> {
        let state = if delivered {
            State::Delivered
        } else {
            State::Failed
        };
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE bot_messages SET state = ?1,
                    delivered_at = CASE WHEN ?2 THEN delivered_at END
             WHERE id = ?3 AND state IN ('queued', 'sending')",
            params![state.as_str(), delivered, id],
        )?;
        Ok(n > 0)
    }

    /// Whether a bot message's turn waits to start in any chat of `bot`: its
    /// daily budget does not count that turn yet.
    pub fn bot_turn_waits(&self, bot: &str) -> Result<bool> {
        let conn = self.lock();
        if !tables_exist(&conn)? {
            return Ok(false);
        }
        Ok(conn.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM messages m JOIN bot_messages b ON b.to_session = m.task_key
                 WHERE b.to_bot = ?1 AND m.source = ?2 AND m.consumed_by_run IS NULL)",
            params![bot, bot_mail::SOURCE],
            |r| r.get(0),
        )?)
    }

    /// Settle messages taken before `before` (RFC 3339) whose process died
    /// while it queued their turn: `delivered` when that turn's chat message
    /// was stored, else `queued` again. So none is lost and none comes twice.
    pub fn bot_messages_recover(&self, before: &str) -> Result<usize> {
        let mut conn = self.lock();
        if !tables_exist(&conn)? {
            return Ok(0);
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let ids: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM bot_messages WHERE state = 'sending' AND delivered_at < ?1",
            )?;
            let rows = stmt.query_map(params![before], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for id in &ids {
            let head = format!("{}\n", bot_mail::head_line(*id));
            tx.execute(
                "UPDATE bot_messages SET state = CASE WHEN EXISTS (
                     SELECT 1 FROM messages
                     WHERE source = ?1 AND substr(body, 1, length(?2)) = ?2
                 ) THEN 'delivered' ELSE 'queued' END WHERE id = ?3",
                params![bot_mail::SOURCE, head, id],
            )?;
        }
        tx.commit()?;
        Ok(ids.len())
    }

    pub fn bot_thread_get(&self, id: i64) -> Result<Option<BotThread>> {
        Ok(self.bot_threads_where(Some(id), 1)?.pop())
    }

    /// The threads, newest change first, at most `limit` (for a read-only
    /// list; [`Self::bot_thread_messages`] reads one).
    pub fn bot_threads(&self, limit: usize) -> Result<Vec<BotThread>> {
        self.bot_threads_where(None, limit)
    }

    fn bot_threads_where(&self, id: Option<i64>, limit: usize) -> Result<Vec<BotThread>> {
        let conn = self.lock();
        if !tables_exist(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare(
            "SELECT id, started_by, started_with, stopped, created, updated,
                    (SELECT COUNT(*) FROM bot_messages m WHERE m.thread_id = t.id)
             FROM bot_threads t WHERE ?1 IS NULL OR id = ?1
             ORDER BY updated DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![id, limit as i64], |r| {
                Ok(BotThread {
                    id: r.get(0)?,
                    started_by: r.get(1)?,
                    started_with: r.get(2)?,
                    stopped: r.get(3)?,
                    created: r.get(4)?,
                    updated: r.get(5)?,
                    messages: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Whether the mailbox tables exist, for the off-by-default tests.
    #[cfg(test)]
    pub(crate) fn bot_mail_tables_exist(&self) -> bool {
        tables_exist(&self.lock()).unwrap()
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

    fn new(from: &'static str, to: &'static str, reply_to: Option<i64>) -> NewBotMessage<'static> {
        NewBotMessage {
            kind: if reply_to.is_some() {
                Kind::Reply
            } else {
                Kind::Question
            },
            from,
            to,
            body: "text",
            from_session: "tg7",
            to_session: "tg8",
            reply_to,
            item: None,
        }
    }

    fn stored(s: BotSend) -> BotMessage {
        match s {
            BotSend::Stored { message, .. } => *message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn reads_make_no_table_and_the_schema_version_stays() {
        let (_d, db) = db();
        assert!(db.bot_messages_queued().unwrap().is_empty());
        assert!(db.bot_threads(10).unwrap().is_empty());
        assert!(db.bot_message_get(1).unwrap().is_none());
        assert!(!db.bot_message_claim(1, "tg8").unwrap());
        assert!(!db.bot_mail_tables_exist());
        stored(
            db.bot_message_send(&new("alpha", "beta", None), 4, 8)
                .unwrap(),
        );
        assert!(db.bot_mail_tables_exist());
        let v: i32 = db
            .lock()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, CURRENT_SCHEMA_VERSION as i32);
    }

    #[test]
    fn replies_stay_in_the_thread_and_count_hops() {
        let (_d, db) = db();
        let a = stored(
            db.bot_message_send(&new("alpha", "beta", None), 4, 8)
                .unwrap(),
        );
        let other = stored(
            db.bot_message_send(&new("alpha", "beta", None), 4, 8)
                .unwrap(),
        );
        let b = stored(
            db.bot_message_send(&new("beta", "alpha", Some(a.id)), 4, 8)
                .unwrap(),
        );
        assert_eq!((a.thread, a.hop, a.reply_to), (a.id, 0, None));
        assert_eq!((b.thread, b.hop, b.reply_to), (a.id, 1, Some(a.id)));
        assert_eq!(other.thread, other.id);
        let ids: Vec<i64> = db
            .bot_thread_messages(a.id)
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![a.id, b.id]);
        assert_eq!(db.bot_thread_get(a.id).unwrap().unwrap().messages, 2);
        assert_eq!(db.bot_threads(10).unwrap().len(), 2);
        assert!(db
            .bot_message_send(&new("beta", "alpha", Some(99)), 4, 8)
            .is_err());
    }

    #[test]
    fn the_message_that_reaches_a_limit_is_the_last_and_still_goes() {
        for (hops, messages, why) in [(2, 50, "max_hops = 2"), (50, 3, "max_messages = 3")] {
            let (_d, db) = db();
            let send = |m: &NewBotMessage<'_>| db.bot_message_send(m, hops, messages).unwrap();
            let a = stored(send(&new("alpha", "beta", None)));
            let b = stored(send(&new("beta", "alpha", Some(a.id))));
            assert_eq!(db.bot_thread_get(a.id).unwrap().unwrap().stopped, None);
            let BotSend::Stored { message, stopped } = send(&new("alpha", "beta", Some(b.id)))
            else {
                panic!("the last one is stored");
            };
            assert_eq!(stopped.as_deref(), Some(why));
            assert_eq!(message.state, State::Queued);
            let refused = BotSend::Stopped {
                thread: a.id,
                why: why.into(),
            };
            assert_eq!(send(&new("beta", "alpha", Some(message.id))), refused);
            // A higher limit does not open it again.
            let later = db.bot_message_send(&new("beta", "alpha", Some(a.id)), 50, 50);
            assert_eq!(later.unwrap(), refused);
            assert_eq!(db.bot_thread_messages(a.id).unwrap().len(), 3);
            assert!(db.bot_message_claim(message.id, "tg8").unwrap());
            assert!(!db.bot_message_claim(message.id, "tg8").unwrap(), "once");
        }
    }

    #[test]
    fn a_message_taken_by_a_process_that_died_is_neither_lost_nor_doubled() {
        let (_d, db) = db();
        let lost = stored(
            db.bot_message_send(&new("alpha", "beta", None), 4, 8)
                .unwrap(),
        );
        let gone = stored(
            db.bot_message_send(&new("alpha", "beta", None), 4, 8)
                .unwrap(),
        );
        for m in [&lost, &gone] {
            assert!(db.bot_message_claim(m.id, "tg8").unwrap());
        }
        // The second one's turn was stored before the process died.
        db.upsert_task("tg8", "/r", None).unwrap();
        let body = bot_mail::turn_body(&gone, None, false);
        db.enqueue_message("tg8", &body, bot_mail::SOURCE).unwrap();
        // Not while it may still be at work.
        assert_eq!(
            db.bot_messages_recover("2000-01-01T00:00:00.000Z").unwrap(),
            0
        );
        assert_eq!(
            db.bot_messages_recover("2999-01-01T00:00:00.000Z").unwrap(),
            2
        );
        let state = |id| db.bot_message_get(id).unwrap().unwrap().state;
        assert_eq!(state(lost.id), State::Queued);
        assert_eq!(state(gone.id), State::Delivered);
        assert!(!db.bot_message_settle(gone.id, false).unwrap());
        assert_eq!(state(gone.id), State::Delivered, "not failed afterwards");
    }

    #[test]
    fn a_handoff_makes_the_recipients_item_with_the_message_or_not_at_all() {
        let (_d, db) = db();
        let mut m = new("alpha", "beta", None);
        m.kind = Kind::Handoff;
        m.item = Some(("Fix login", "PR merged", "tg:8"));
        let a = stored(db.bot_message_send(&m, 4, 2).unwrap());
        let it = db.item_get(a.item.unwrap()).unwrap().unwrap();
        assert_eq!((it.bot.as_str(), it.title.as_str()), ("beta", "Fix login"));
        assert_eq!(it.origin, "tg:8");
        // Refused by the limit: no second item.
        stored(
            db.bot_message_send(&new("beta", "alpha", Some(a.id)), 4, 2)
                .unwrap(),
        );
        m.reply_to = Some(a.id);
        assert!(matches!(
            db.bot_message_send(&m, 4, 2).unwrap(),
            BotSend::Stopped { .. }
        ));
        assert_eq!(db.items_list(false, 10).unwrap().len(), 1);
    }
}

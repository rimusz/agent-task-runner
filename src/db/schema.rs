//! Which schema a state db is at, and what `Db::open` does about it (#283).
//!
//! - A db **newer** than this binary is refused ([`SchemaTooNew`]). An older
//!   atr used to open it without a word: it neither knew nor kept the newer
//!   columns, and a later upgrade then read rows it could not trust.
//!   `atr --allow-newer-db` ([`allow_newer_read_only`]) opens such a db
//!   read-only, for `atr doctor` and the commands that only read.
//! - A db **older** than this binary is copied before it is migrated
//!   ([`backup_before_migration`]), by the binary that migrates it. `atr
//!   upgrade` is run by the old binary, so only the new one can be trusted to
//!   save every state db it changes, whichever way it was installed.

use anyhow::{Context, Result};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// The state db schema this binary reads and writes (`PRAGMA user_version`).
pub const CURRENT_SCHEMA_VERSION: i64 = 10;

/// The global flag that opens a newer db read-only.
pub const ALLOW_NEWER_FLAG: &str = "--allow-newer-db";

/// What `Db::open` does with a db whose schema is newer than the binary's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newer {
    /// Fail with [`SchemaTooNew`]. Everything that writes.
    Refuse,
    /// Open it read-only: SQLite itself rejects every write.
    ReadOnly,
}

static NEWER_READ_ONLY: AtomicBool = AtomicBool::new(false);

/// From now on this process opens a db of a newer schema read-only instead
/// of refusing it. `main` calls it for `--allow-newer-db`, and only for
/// `atr doctor` and the read commands; nothing turns it off again.
pub fn allow_newer_read_only() {
    NEWER_READ_ONLY.store(true, Ordering::SeqCst);
}

pub(super) fn newer_policy() -> Newer {
    if NEWER_READ_ONLY.load(Ordering::SeqCst) {
        Newer::ReadOnly
    } else {
        Newer::Refuse
    }
}

/// A state db written by a newer atr than this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaTooNew {
    pub path: PathBuf,
    /// The schema the db is at.
    pub db_schema: i64,
    /// The schema this binary knows.
    pub atr_schema: i64,
    /// The copy a newer atr left beside the db before it migrated it away
    /// from this binary's schema, when there is one.
    pub backup: Option<PathBuf>,
}

impl SchemaTooNew {
    pub(crate) fn new(path: &Path, db_schema: i64, atr_schema: i64) -> Self {
        let backup = migration_backup_path(path, atr_schema);
        SchemaTooNew {
            path: path.to_path_buf(),
            db_schema,
            atr_schema,
            backup: backup.is_file().then_some(backup),
        }
    }

    /// How to get a db this binary can open again.
    pub fn fix(&self) -> String {
        let restore = match &self.backup {
            Some(bak) => format!(
                "restore the copy from before the migration (stop the services, then `{}`; tasks since are lost)",
                restore_command(bak, &self.path)
            ),
            None => "restore the backup of this db from before the newer atr ran (`atr rollback` puts back what `atr upgrade` saved)".to_string(),
        };
        format!(
            "upgrade atr (`atr upgrade`), or {restore}. To look only: `atr {ALLOW_NEWER_FLAG} doctor` (read commands open it read-only)"
        )
    }
}

impl std::fmt::Display for SchemaTooNew {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "atr {} needs state db schema {}, but {} is schema {} (a newer atr wrote it): {}",
            env!("ATR_VERSION"),
            self.atr_schema,
            self.path.display(),
            self.db_schema,
            self.fix()
        )
    }
}

impl std::error::Error for SchemaTooNew {}

/// `PRAGMA user_version` of the db at `path`, read through a read-only
/// connection: nothing is created, migrated or changed. `None` when there is
/// no such file.
pub fn schema_version_of(path: &Path) -> Result<Option<i64>> {
    if !path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(path, read_only_flags())
        .with_context(|| format!("open sqlite {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(Some(user_version(&conn)?))
}

pub(super) fn read_only_flags() -> rusqlite::OpenFlags {
    use rusqlite::OpenFlags;
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

pub(super) fn user_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |r| r.get(0))?)
}

/// Where the copy of `db` at `schema` goes: `<db>.schema-<n>.bak`, beside it.
pub fn migration_backup_path(db: &Path, schema: i64) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(format!(".schema-{schema}.bak"));
    PathBuf::from(name)
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// The shell command that puts `backup` back as `db`. The services that use
/// the db must be stopped first.
pub fn restore_command(backup: &Path, db: &Path) -> String {
    let side = |suffix: &str| {
        let mut p = db.as_os_str().to_os_string();
        p.push(suffix);
        shell_quote(Path::new(&p))
    };
    format!(
        "rm -f {} {} && cp {} {}",
        side("-wal"),
        side("-shm"),
        shell_quote(backup),
        shell_quote(db)
    )
}

/// A consistent copy of the SQLite db at `src`, taken through its own
/// connection (`VACUUM INTO`): safe while another connection or process has
/// the db open, and it sees only what is committed.
pub fn vacuum_into(src: &Path, dest: &Path) -> Result<()> {
    if dest.exists() {
        std::fs::remove_file(dest).with_context(|| format!("remove {}", dest.display()))?;
    }
    let conn = Connection::open_with_flags(src, read_only_flags())
        .with_context(|| format!("open sqlite {}", src.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute("VACUUM INTO ?1", [dest.to_string_lossy().as_ref()])
        .with_context(|| format!("vacuum into {}", dest.display()))?;
    Ok(())
}

/// Copy `db` (at schema `from`) to [`migration_backup_path`] before it is
/// migrated to `to`, and say where the copy is and how to put it back. The
/// caller holds the db's write lock and has written nothing yet, so the copy
/// is the db as the older atr left it. Copies this function made for an
/// earlier migration of the same db are removed: one is kept, the newest.
pub(super) fn backup_before_migration(db: &Path, from: i64, to: i64) -> Result<PathBuf> {
    let dest = migration_backup_path(db, from);
    let mut tmp = dest.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let copied = vacuum_into(db, &tmp).and_then(|()| {
        std::fs::rename(&tmp, &dest).with_context(|| format!("rename to {}", dest.display()))
    });
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| {
            format!(
                "cannot back up {} before migrating it from schema {from} to {to}; nothing was changed (free space beside the db, then start atr again)",
                db.display()
            )
        });
    }
    remove_older_backups(db, &dest);
    say(format!(
        "state db {}: schema {from} -> {to}. Copy from before the migration: {}. To go back to the older atr: stop the services, then `{}`",
        db.display(),
        dest.display(),
        restore_command(&dest, db)
    ));
    Ok(dest)
}

/// Lines said before the log was set up. `atr serve` opens its state db
/// first and reads the log path from the config after, so a line logged
/// during that open would reach neither the log file nor the terminal.
static UNSAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Log `line` now, or keep it for [`log_unsaid`] when no log exists yet.
fn say(line: String) {
    if tracing::dispatcher::has_been_set() {
        tracing::info!("{line}");
    } else {
        UNSAID.lock().unwrap_or_else(|e| e.into_inner()).push(line);
    }
}

/// Log what [`say`] kept. `logrotate::init_tracing` calls it once the log is
/// set up.
pub fn log_unsaid() {
    let lines = std::mem::take(&mut *UNSAID.lock().unwrap_or_else(|e| e.into_inner()));
    for line in lines {
        tracing::info!("{line}");
    }
}

fn remove_older_backups(db: &Path, keep: &Path) {
    let (Some(dir), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let prefix = format!("{name}.schema-");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ours = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(&prefix))
            .and_then(|rest| rest.strip_suffix(".bak"))
            .is_some_and(|n| n.parse::<i64>().is_ok());
        if ours && path != keep {
            let _ = std::fs::remove_file(&path);
        }
    }
}

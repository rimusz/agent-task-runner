//! Is a worker idle enough to restart? (#231)
//!
//! `atr upgrade`, `atr service restart` and `atr service install` restart the
//! worker service, and a restart interrupts whatever it is running. They ask
//! here first. Three things count as work in flight:
//!
//! - **running**: a task the service is running now;
//! - **queued**: a task waiting for a slot. A restarted service starts it at
//!   once, so "nothing running" is not idle (the v0.1.75 rollout restarted a
//!   worker with one queued task, which then started mid-rollout);
//! - **open session**: a run that has not ended and whose owner process is
//!   alive, whatever the task row says (an `atr` / `atr ask` session, an
//!   assistant turn).
//!
//! Read from the worker's state db, so it works when the HTTP port does not
//! answer. A task row that says `running` or `queued` while no service
//! listens is left over from a stopped service and holds nothing back: the
//! restart is what picks it up again.

use crate::db::Db;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

/// Work in flight on one worker. Task keys, sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Busy {
    pub running: Vec<String>,
    pub queued: Vec<String>,
    pub sessions: Vec<String>,
}

impl Busy {
    pub fn is_idle(&self) -> bool {
        self.running.is_empty() && self.queued.is_empty() && self.sessions.is_empty()
    }

    /// `1 running (a), 2 queued (b, c), 1 open session (cli-default)`.
    pub fn text(&self) -> String {
        let part = |n: &str, keys: &[String]| {
            if keys.is_empty() {
                return None;
            }
            let shown: Vec<&str> = keys.iter().take(5).map(String::as_str).collect();
            let more = if keys.len() > shown.len() {
                format!(", and {} more", keys.len() - shown.len())
            } else {
                String::new()
            };
            Some(format!("{} {n} ({}{more})", keys.len(), shown.join(", ")))
        };
        let session = if self.sessions.len() == 1 {
            "open session"
        } else {
            "open sessions"
        };
        let parts: Vec<String> = [
            part("running", &self.running),
            part("queued", &self.queued),
            part(session, &self.sessions),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() {
            "idle".into()
        } else {
            parts.join(", ")
        }
    }
}

/// Work in flight in `db`. `service_up`: a service is listening for this db,
/// so its `running` and `queued` rows are live.
pub fn busy_of(db: &Db, service_up: bool) -> Result<Busy> {
    let live: BTreeSet<String> = db
        .open_runs()?
        .into_iter()
        .filter(|r| r.owner_alive())
        .map(|r| r.task_key)
        .collect();
    let mut running = BTreeSet::new();
    let mut queued = BTreeSet::new();
    for t in db.list_all_tasks()? {
        match t.status.as_str() {
            "running" if service_up || live.contains(&t.key) => {
                running.insert(t.key);
            }
            "queued" if service_up => {
                queued.insert(t.key);
            }
            _ => {}
        }
    }
    let sessions = live.into_iter().filter(|k| !running.contains(k)).collect();
    Ok(Busy {
        running: running.into_iter().collect(),
        queued: queued.into_iter().collect(),
        sessions,
    })
}

/// True when something accepts a TCP connection on `listen` (`host:port`).
pub fn listening(listen: &str) -> bool {
    let listen = listen.trim();
    let target = match listen.strip_prefix("0.0.0.0:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => listen.to_string(),
    };
    let Ok(addrs) = target.to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok())
}

/// Work in flight for the worker that runs on `config_path`.
pub fn check(config_path: &Path) -> Result<Busy> {
    check_with(config_path, listening)
}

/// [`check`] with the "is the service up" probe injected.
pub fn check_with(config_path: &Path, up: impl Fn(&str) -> bool) -> Result<Busy> {
    let cfg = crate::config::load_config(config_path)?;
    if !cfg.state_db.exists() {
        // No state yet: nothing has ever run here.
        return Ok(Busy::default());
    }
    // The check only reads, so it may read a db a newer atr wrote (#283):
    // `atr upgrade` is the way out of that state and must not be stopped by
    // it. The db is then opened read-only.
    let db = Db::open_with(&cfg.state_db, crate::db::Newer::ReadOnly)
        .with_context(|| format!("open state db {}", cfg.state_db.display()))?;
    busy_of(&db, up(&cfg.listen))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        (dir, db)
    }

    fn task(db: &Db, key: &str, status: &str) {
        db.upsert_task(key, "/repo", None).unwrap();
        db.set_status(key, status).unwrap();
    }

    #[test]
    fn nothing_in_flight_is_idle() {
        let (_d, db) = new_db();
        for (k, s) in [
            ("a", "waiting"),
            ("b", "done"),
            ("c", "failed"),
            ("d", "held"),
            ("e", "cancelled"),
            ("f", "needs_attention"),
        ] {
            task(&db, k, s);
        }
        let busy = busy_of(&db, true).unwrap();
        assert!(busy.is_idle(), "{busy:?}");
        assert_eq!(busy.text(), "idle");
    }

    /// Running, queued and open-session work each hold a restart on their own.
    #[test]
    fn running_queued_and_open_sessions_all_count() {
        let (_d, db) = new_db();
        task(&db, "run-1", "running");
        let busy = busy_of(&db, true).unwrap();
        assert_eq!(busy.running, vec!["run-1"]);
        assert!(!busy.is_idle());

        let (_d, db) = new_db();
        task(&db, "q-2", "queued");
        task(&db, "q-1", "queued");
        let busy = busy_of(&db, true).unwrap();
        assert_eq!(busy.queued, vec!["q-1", "q-2"]);
        assert!(busy.running.is_empty() && !busy.is_idle());
        assert_eq!(busy.text(), "2 queued (q-1, q-2)");

        // An open run owned by a live process (this test), on a task whose
        // row is not `running`: an open session.
        let (_d, db) = new_db();
        task(&db, "cli-default", "waiting");
        db.start_run("cli-default", "claude", "m").unwrap();
        let busy = busy_of(&db, true).unwrap();
        assert_eq!(busy.sessions, vec!["cli-default"]);
        assert!(busy.running.is_empty() && busy.queued.is_empty());
        assert!(!busy.is_idle());
        assert_eq!(busy.text(), "1 open session (cli-default)");
    }

    #[test]
    fn a_running_task_with_a_live_run_is_listed_once() {
        let (_d, db) = new_db();
        task(&db, "run-1", "running");
        db.start_run("run-1", "claude", "m").unwrap();
        task(&db, "q-1", "queued");
        let busy = busy_of(&db, true).unwrap();
        assert_eq!(busy.running, vec!["run-1"]);
        assert!(busy.sessions.is_empty(), "{busy:?}");
        assert_eq!(busy.text(), "1 running (run-1), 1 queued (q-1)");
    }

    /// With the service down, a `queued` row is waiting for the start it is
    /// being refused, and a `running` row with no live owner is a leftover.
    /// A run whose owner is alive still counts.
    #[test]
    fn a_stopped_service_does_not_hold_its_own_restart() {
        let (_d, db) = new_db();
        task(&db, "stale-run", "running");
        task(&db, "q-1", "queued");
        assert!(busy_of(&db, false).unwrap().is_idle());
        assert!(!busy_of(&db, true).unwrap().is_idle());

        task(&db, "live", "running");
        db.start_run("live", "claude", "m").unwrap();
        let busy = busy_of(&db, false).unwrap();
        assert_eq!(busy.running, vec!["live"]);
        assert!(busy.queued.is_empty());
    }

    #[test]
    fn a_finished_run_is_not_an_open_session() {
        let (_d, db) = new_db();
        task(&db, "t", "waiting");
        let id = db.start_run("t", "claude", "m").unwrap();
        db.finish_run(id, "success", Some(0)).unwrap();
        assert!(busy_of(&db, true).unwrap().is_idle());
    }

    #[test]
    fn long_lists_are_cut() {
        let busy = Busy {
            queued: (0..8).map(|i| format!("q{i}")).collect(),
            ..Default::default()
        };
        assert_eq!(busy.text(), "8 queued (q0, q1, q2, q3, q4, and 3 more)");
    }

    #[test]
    fn listening_sees_a_bound_port_and_not_a_closed_one() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(listening(&format!("127.0.0.1:{port}")));
        assert!(listening(&format!("0.0.0.0:{port}")));
        // The closed port must be one that never listened. This test used to
        // drop `l` and ask for its port again, but a child that another test
        // thread forks while `l` is open holds a copy of the listening socket
        // until its exec, and for that moment the port still accepts (#276).
        // The local port of a client connection is in use, so nobody else can
        // bind it, and nothing ever listens on it.
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let closed = client.local_addr().unwrap().port();
        assert_ne!(closed, port);
        assert!(!listening(&format!("127.0.0.1:{closed}")));
        assert!(!listening(&format!("0.0.0.0:{closed}")));
        assert!(!listening("not an address"));
    }

    #[test]
    fn check_reads_the_configs_state_db() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::service::testing::write_cfg(dir.path(), "127.0.0.1:47499", "");
        // No state db yet.
        assert!(check_with(&cfg, |_| true).unwrap().is_idle());
        let db = Db::open(&dir.path().join("data/state.db")).unwrap();
        task(&db, "q", "queued");
        drop(db);
        assert_eq!(check_with(&cfg, |_| true).unwrap().queued, vec!["q"]);
        assert!(check_with(&cfg, |_| false).unwrap().is_idle());
        assert!(check_with(&dir.path().join("missing.toml"), |_| true).is_err());
    }

    /// #283: the refusal of a newer db says "upgrade atr", and `atr upgrade`
    /// asks this check first. It reads such a db instead of failing on it,
    /// and still sees the work in it.
    #[test]
    fn check_reads_a_state_db_a_newer_atr_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::service::testing::write_cfg(dir.path(), "127.0.0.1:47499", "");
        let path = dir.path().join("data/state.db");
        let db = Db::open(&path).unwrap();
        task(&db, "q", "queued");
        drop(db);
        let newer = crate::db::CURRENT_SCHEMA_VERSION + 1;
        rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", newer)
            .unwrap();
        assert!(Db::open(&path).is_err());
        assert_eq!(check_with(&cfg, |_| true).unwrap().queued, vec!["q"]);
        assert_eq!(
            crate::db::schema::schema_version_of(&path).unwrap(),
            Some(newer)
        );
    }
}

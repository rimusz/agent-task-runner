//! What a hub does the first time it reads a worker (#234).
//!
//! A hub on a state db that has never held a cycle knows nothing about the
//! tasks its workers already show. Adopting them (`Hub::adopt_observed`)
//! replayed old lanes as new cycles and sent end-wakes for work that ended
//! before the hub existed. So the first good `/status` read of each worker
//! records every task on it in `hub_baseline`, and a recorded task is left
//! alone until its status changes. Work that starts later (a new task key,
//! or a recorded task that runs again) is adopted as before.
//!
//! `atr serve --import-history` ([`import_history`]) skips the record for
//! the workers in the config, which is what a hub did up to 0.1.75.

use super::Hub;
use crate::config::Config;
use crate::db::Db;
use crate::hub_config::WorkerEntry;
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;

/// `worker` of the marker row that says this state db has been looked at.
const HUB: &str = "";
/// Statuses of a task that is still going to run or is running.
const IN_FLIGHT: [&str; 3] = ["running", "queued", "held"];

/// The `hub_baseline` table in memory. A row with an empty task key marks a
/// worker as read; the other rows are the tasks it showed then.
#[derive(Default)]
pub(super) struct Baseline {
    rows: HashMap<(String, String), String>,
}

impl Baseline {
    fn load(db: &Db) -> Result<Self> {
        let rows = db
            .hub_baseline_rows()?
            .into_iter()
            .map(|(worker, key, stamp)| ((worker, key), stamp))
            .collect();
        Ok(Self { rows })
    }

    /// True once `worker` has been read, or marked as needing no record.
    pub(super) fn knows(&self, worker: &str) -> bool {
        self.rows.contains_key(&(worker.to_string(), String::new()))
    }
}

fn text<'a>(t: &'a Value, field: &str) -> &'a str {
    t.get(field).and_then(|v| v.as_str()).unwrap_or("").trim()
}

/// What has to stay the same for a recorded task to remain history: its
/// status. `updated` is no use here, a worker also moves it when it clears
/// an owner pid or releases a parked worktree slot, and neither is new work.
fn stamp_of(t: &Value) -> String {
    text(t, "status").to_string()
}

impl Hub<'_> {
    /// Load the baseline. The first call on a state db decides whether the
    /// db is new: one that already holds lanes, wakes or events belongs to a
    /// hub that ran before this table existed, and its workers keep the old
    /// behaviour (nothing recorded, so nothing is silenced by an upgrade).
    pub(super) fn baseline(&self) -> Result<Baseline> {
        let b = Baseline::load(self.db)?;
        if b.knows(HUB) {
            return Ok(b);
        }
        let mut rows = vec![(HUB.to_string(), String::new(), "new".to_string())];
        if self.db.hub_has_run()? {
            rows[0].2 = "upgraded".into();
            for w in &self.cfg.workers {
                rows.push((w.name.clone(), String::new(), "upgraded".into()));
            }
            tracing::info!(
                "hub: this state db already holds hub cycles; tasks on its workers are adopted as before"
            );
        } else {
            tracing::info!(
                "hub: new state db; tasks a worker already shows are recorded as history and not adopted or woken for (start once with --import-history to adopt them)"
            );
        }
        self.db.hub_baseline_put(&rows)?;
        Baseline::load(self.db)
    }

    /// The first good `/status` read of `w`: record every task it shows.
    pub(super) fn meet_worker(
        &self,
        w: &WorkerEntry,
        tasks: &[Value],
        b: &mut Baseline,
    ) -> Result<()> {
        let mut rows = vec![(w.name.clone(), String::new(), "recorded".to_string())];
        let mut in_flight = 0usize;
        for t in tasks {
            let key = text(t, "key");
            if key.is_empty() {
                continue;
            }
            let stamp = stamp_of(t);
            if IN_FLIGHT.contains(&stamp.as_str()) {
                in_flight += 1;
            }
            rows.push((w.name.clone(), key.to_string(), stamp));
        }
        self.db.hub_baseline_put(&rows)?;
        tracing::info!(
            worker = %w.name,
            tasks = rows.len() - 1,
            in_flight,
            "hub: first read of this worker; its existing tasks are recorded as history, no cycle or wake for them until their status changes"
        );
        for (worker, key, stamp) in rows {
            b.rows.insert((worker, key), stamp);
        }
        Ok(())
    }

    /// True while `t` is a recorded task whose status has not changed. Once
    /// it has, the record is dropped and the task is like any other.
    pub(super) fn is_history(&self, w: &WorkerEntry, t: &Value, b: &mut Baseline) -> bool {
        let key = text(t, "key");
        if key.is_empty() {
            return false;
        }
        let id = (w.name.clone(), key.to_string());
        match b.rows.get(&id) {
            None => false,
            Some(stamp) if *stamp == stamp_of(t) => true,
            Some(stamp) => {
                tracing::info!(
                    worker = %w.name,
                    task = %key,
                    was = %stamp,
                    now = %stamp_of(t),
                    "hub: a recorded task changed status; it is followed from now on"
                );
                if let Err(e) = self.db.hub_baseline_forget(&w.name, key) {
                    tracing::warn!(worker = %w.name, task = %key, "hub baseline update failed: {e:#}");
                }
                b.rows.remove(&id);
                false
            }
        }
    }
}

/// `atr serve --import-history`: adopt what the workers in the config show
/// now instead of recording it as history. Drops any tasks already recorded
/// and returns how many there were.
pub fn import_history(db: &Db, cfg: &Config) -> Result<usize> {
    let dropped = db.hub_baseline_forget_tasks()?;
    let mut rows = vec![(HUB.to_string(), String::new(), "import".to_string())];
    for w in &cfg.workers {
        rows.push((w.name.clone(), String::new(), "import".into()));
    }
    db.hub_baseline_put(&rows)?;
    Ok(dropped)
}

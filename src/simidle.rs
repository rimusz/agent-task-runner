//! Idle shutdown of the iOS simulators atr booted.
//!
//! A booted iOS Simulator keeps several GB of memory and a few hundred
//! processes resident long after the proof lane that booted it has ended.
//! After the host has had no iOS lane running or queued for
//! `[proof] simulator_idle_shutdown_minutes` (default 20, `0` = never), atr
//! shuts down the simulators it booted itself, with `xcrun simctl shutdown`.
//!
//! "Booted by atr" is judged from snapshots of the booted devices
//! (`xcrun simctl list -j devices booted`):
//!
//! - When an iOS lane starts and no other iOS lane runs, every booted device
//!   that atr does not already own is the operator's: it was up before the
//!   lane. Those UDIDs go on the operator list.
//! - While an iOS lane runs (every minute) and when it ends, a booted device
//!   that is on neither list was booted during the lane: atr owns it.
//! - A device that is no longer booted leaves both lists, so the next boot
//!   of the same device is judged again.
//!
//! A device on the operator list is never shut down, nor is one atr cannot
//! place (for example booted while atr was not running). A device the
//! operator boots while an iOS lane runs counts as atr's: the snapshots
//! cannot tell the two apart. The lists live in the state db (`meta` key
//! [`META_KEY`]), so a restart of atr keeps them.
//!
//! No shutdown while an iOS lane (a proof lane that is not an Android lane)
//! is running or queued on this host. Linux, and a Mac without a working
//! `xcrun simctl`, do nothing.

use crate::app::Shared;
use crate::config::Config;
use crate::db::{Db, Task};
use anyhow::{bail, Context, Result};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// State db `meta` key of [`State`].
pub const META_KEY: &str = "simulator_idle";
/// How often the idle loop looks.
pub const LOOP_EVERY: Duration = Duration::from_secs(60);
/// `simctl list` answers in well under a second; a hung CoreSimulator does not.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// A shutdown waits for the device to stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(120);

/// One booted simulator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub udid: String,
    pub name: String,
}

/// One idle shutdown pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shutdown {
    /// RFC 3339, UTC.
    pub at: String,
    pub devices: Vec<Device>,
    /// Devices whose `simctl shutdown` failed (atr stops owning them).
    #[serde(default)]
    pub failed: Vec<Device>,
}

/// What atr remembers between passes (state db `meta`, [`META_KEY`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Booted devices atr booted: UDID -> name.
    #[serde(default)]
    pub owned: BTreeMap<String, String>,
    /// Booted devices that were up before an iOS lane started: the
    /// operator's. Never shut down.
    #[serde(default)]
    pub operator: BTreeSet<String>,
    /// Last time an iOS lane ran, ended or was queued (RFC 3339, UTC).
    #[serde(default)]
    pub last_ios_lane: Option<String>,
    #[serde(default)]
    pub last_shutdown: Option<Shutdown>,
}

impl State {
    pub fn load(db: &Db) -> State {
        db.meta_get(META_KEY)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save(&self, db: &Db) {
        match serde_json::to_string(self) {
            Ok(s) => {
                if let Err(e) = db.meta_set(META_KEY, &s) {
                    tracing::warn!("simulator idle shutdown: could not save state: {e:#}");
                }
            }
            Err(e) => tracing::warn!("simulator idle shutdown: could not encode state: {e:#}"),
        }
    }

    /// Forget devices that are not booted any more.
    fn keep_booted(&mut self, booted: &[Device]) {
        let up: BTreeSet<&str> = booted.iter().map(|d| d.udid.as_str()).collect();
        self.owned.retain(|u, _| up.contains(u.as_str()));
        self.operator.retain(|u| up.contains(u.as_str()));
    }

    /// Booted devices on neither list were booted during an iOS lane.
    fn claim_new(&mut self, booted: &[Device]) {
        for d in booted {
            if !self.operator.contains(&d.udid) && !self.owned.contains_key(&d.udid) {
                tracing::info!(
                    udid = %d.udid,
                    name = %d.name,
                    "simulator booted during an iOS lane: atr shuts it down when idle"
                );
                self.owned.insert(d.udid.clone(), d.name.clone());
            }
        }
    }

    /// Booted devices atr does not own are the operator's.
    fn mark_operator(&mut self, booted: &[Device]) {
        for d in booted {
            if !self.owned.contains_key(&d.udid) {
                self.operator.insert(d.udid.clone());
            }
        }
    }

    fn last_lane(&self) -> Option<Timestamp> {
        self.last_ios_lane
            .as_deref()
            .and_then(crate::rfc3339::parse)
    }
}

/// The `xcrun` that runs `simctl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simctl {
    pub program: PathBuf,
}

impl Simctl {
    /// The first executable `xcrun` in `path` (a `PATH` value).
    pub fn from_path_env(path: &OsStr) -> Option<Simctl> {
        std::env::split_paths(path)
            .map(|dir| dir.join("xcrun"))
            .find(|p| is_executable(p))
            .map(|program| Simctl { program })
    }

    /// This host's simctl: macOS, `xcrun` on `PATH`, and `xcrun simctl`
    /// usable (the cached capability probe). `None` anywhere else, and with
    /// `ATR_SIMCTL=off` (the test runner sets it, so a test's proof lane
    /// never reaches the host's real simulators).
    pub fn detect() -> Option<Simctl> {
        if !cfg!(target_os = "macos")
            || std::env::var("ATR_SIMCTL").ok().as_deref() == Some("off")
            || !crate::hostcaps::capabilities().ios
        {
            return None;
        }
        Simctl::from_path_env(&std::env::var_os("PATH")?)
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<std::process::Output> {
        let mut cmd = Command::new(&self.program);
        cmd.arg("simctl").args(args).stdin(Stdio::null());
        crate::util::output_with_timeout(&mut cmd, timeout)
            .with_context(|| format!("xcrun simctl {}", args.join(" ")))
    }

    /// Booted (or booting) devices.
    pub fn booted(&self) -> Result<Vec<Device>> {
        let out = self.run(&["list", "-j", "devices", "booted"], LIST_TIMEOUT)?;
        if !out.status.success() {
            bail!(
                "xcrun simctl list exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        parse_booted(&String::from_utf8_lossy(&out.stdout))
    }

    pub fn shutdown(&self, udid: &str) -> Result<()> {
        let out = self.run(&["shutdown", udid], SHUTDOWN_TIMEOUT)?;
        if !out.status.success() {
            bail!(
                "xcrun simctl shutdown exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `simctl list -j devices` output -> the booted devices, sorted by UDID.
pub fn parse_booted(text: &str) -> Result<Vec<Device>> {
    let v: Value = serde_json::from_str(text).context("simctl list output is not JSON")?;
    let Some(runtimes) = v.get("devices").and_then(Value::as_object) else {
        bail!("simctl list output has no devices object");
    };
    let mut out: Vec<Device> = runtimes
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|d| {
            matches!(
                d.get("state").and_then(Value::as_str),
                Some("Booted") | Some("Booting")
            )
        })
        .filter_map(|d| {
            let udid = d.get("udid").and_then(Value::as_str)?.trim();
            (!udid.is_empty()).then(|| Device {
                udid: udid.to_string(),
                name: d
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.udid.cmp(&b.udid));
    out.dedup_by(|a, b| a.udid == b.udid);
    Ok(out)
}

/// A proof lane that may use a simulator: every proof lane but an Android
/// one (a lane atr cannot place counts as iOS).
pub fn is_ios_lane(cfg: &Config, task: &Task) -> bool {
    crate::slots::is_proof_lane(cfg, task) && lane_of(task) != Some("android")
}

fn lane_of(task: &Task) -> Option<&'static str> {
    if let Some(k) = crate::hub::parse_proof_lane_key(&task.key) {
        return Some(k.lane);
    }
    let from_labels: BTreeSet<&'static str> = task
        .labels
        .split(',')
        .filter_map(crate::hub_config::lane_of_label)
        .filter(|l| crate::hub_config::LANES.contains(l))
        .collect();
    if from_labels.len() == 1 {
        return from_labels.into_iter().next();
    }
    if !from_labels.is_empty() {
        return None;
    }
    let key = task.key.to_ascii_lowercase();
    crate::hub_config::LANES
        .iter()
        .copied()
        .find(|l| key.ends_with(&format!("-{l}")))
}

/// iOS lanes running or queued on this host (from the state db).
pub fn busy_ios_lanes(cfg: &Config, db: &Db) -> Vec<String> {
    db.list_tasks_with_status(&["queued", "running"])
        .unwrap_or_default()
        .into_iter()
        .filter(|t| is_ios_lane(cfg, t))
        .map(|t| t.key)
        .collect()
}

/// The iOS lanes whose agent CLI runs in this process.
#[derive(Debug, Default)]
struct Lanes {
    keys: BTreeSet<String>,
    /// The snapshot at the start of the first of these lanes failed: what
    /// was up before it is unknown, so nothing booted meanwhile is claimed.
    /// Cleared when the last of them ends.
    unsure: bool,
}

impl Lanes {
    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn remove(&mut self, key: &str) {
        self.keys.remove(key);
        if self.keys.is_empty() {
            self.unsure = false;
        }
    }
}

/// Held across a whole pass, so a lane cannot start while atr shuts a
/// simulator down.
#[derive(Debug, Default)]
pub struct Tracker {
    lanes: Mutex<Lanes>,
}

impl Tracker {
    pub const fn new() -> Tracker {
        Tracker {
            lanes: Mutex::new(Lanes {
                keys: BTreeSet::new(),
                unsure: false,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Lanes> {
        crate::util::lock_or_recover(&self.lanes)
    }

    /// Snapshot when an iOS lane's CLI starts.
    pub fn lane_started(&self, db: &Db, sim: &Simctl, key: &str, now: Timestamp) {
        let mut lanes = self.lock();
        let mut st = State::load(db);
        match sim.booted() {
            Ok(booted) => {
                st.keep_booted(&booted);
                if lanes.is_empty() {
                    st.mark_operator(&booted);
                } else if !lanes.unsure {
                    st.claim_new(&booted);
                }
            }
            Err(e) => {
                tracing::warn!(
                    task = %key,
                    "simulator idle shutdown: {e:#}; simulators booted during this lane are not shut down"
                );
                if lanes.is_empty() {
                    lanes.unsure = true;
                }
            }
        }
        lanes.keys.insert(key.to_string());
        st.last_ios_lane = Some(now.to_string());
        st.save(db);
    }

    /// Snapshot when an iOS lane's CLI has ended.
    pub fn lane_ended(&self, db: &Db, sim: &Simctl, key: &str, now: Timestamp) {
        let mut lanes = self.lock();
        let mut st = State::load(db);
        match sim.booted() {
            Ok(booted) => {
                st.keep_booted(&booted);
                if !lanes.unsure {
                    st.claim_new(&booted);
                }
            }
            Err(e) => tracing::warn!(task = %key, "simulator idle shutdown: {e:#}"),
        }
        lanes.remove(key);
        st.last_ios_lane = Some(now.to_string());
        st.save(db);
    }

    fn forget(&self, key: &str) {
        self.lock().remove(key);
    }

    /// One idle pass. Returns the devices it shut down.
    pub fn tick(&self, cfg: &Config, db: &Db, sim: &Simctl, now: Timestamp) -> Vec<Device> {
        let minutes = cfg.proof.simulator_idle_shutdown_minutes;
        if minutes == 0 {
            return Vec::new();
        }
        let lanes = self.lock();
        let mut st = State::load(db);
        let busy = !busy_ios_lanes(cfg, db).is_empty();
        if lanes.is_empty() && st.owned.is_empty() {
            // Nothing to watch: no simctl call on a host without iOS work.
            if busy {
                st.last_ios_lane = Some(now.to_string());
                st.save(db);
            }
            return Vec::new();
        }
        let booted = match sim.booted() {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("simulator idle shutdown: {e:#}");
                return Vec::new();
            }
        };
        st.keep_booted(&booted);
        let mut done = Vec::new();
        if !lanes.is_empty() {
            if !lanes.unsure {
                st.claim_new(&booted);
            }
            st.last_ios_lane = Some(now.to_string());
        } else if busy {
            st.last_ios_lane = Some(now.to_string());
        } else {
            // No iOS lane: whatever else is booted now is the operator's.
            st.mark_operator(&booted);
            let last = match st.last_lane() {
                Some(t) => t,
                None => {
                    st.last_ios_lane = Some(now.to_string());
                    now
                }
            };
            if !st.owned.is_empty() && due(last, minutes).is_some_and(|d| now >= d) {
                done = shut_down_owned(&mut st, sim, minutes, now);
            }
        }
        st.save(db);
        done
    }
}

/// When the owned simulators go down: `minutes` after the last iOS lane.
/// `None` when that is past what a timestamp can hold.
fn due(last: Timestamp, minutes: u64) -> Option<Timestamp> {
    let mins = i64::try_from(minutes)
        .ok()
        .filter(|m| *m <= i64::MAX / 60)?;
    last.checked_add(SignedDuration::from_mins(mins)).ok()
}

fn shut_down_owned(st: &mut State, sim: &Simctl, minutes: u64, now: Timestamp) -> Vec<Device> {
    let mut pass = Shutdown {
        at: now.to_string(),
        ..Shutdown::default()
    };
    for (udid, name) in std::mem::take(&mut st.owned) {
        let d = Device { udid, name };
        match sim.shutdown(&d.udid) {
            Ok(()) => {
                tracing::info!(
                    udid = %d.udid,
                    name = %d.name,
                    idle_minutes = minutes,
                    "simulator idle shutdown: shut down a simulator atr booted"
                );
                pass.devices.push(d);
            }
            Err(e) => {
                tracing::warn!(
                    udid = %d.udid,
                    name = %d.name,
                    "simulator idle shutdown failed (atr stops tracking it): {e:#}"
                );
                pass.failed.push(d);
            }
        }
    }
    let done = pass.devices.clone();
    st.last_shutdown = Some(pass);
    done
}

/// The tracker of this process.
pub static TRACKER: Tracker = Tracker::new();

/// Marks an iOS lane as running until [`lane_end`] (or a drop, when the run
/// task is aborted).
pub struct LaneGuard {
    key: String,
    sim: Simctl,
    ended: bool,
}

impl Drop for LaneGuard {
    fn drop(&mut self) {
        if !self.ended {
            TRACKER.forget(&self.key);
        }
    }
}

/// Before an iOS lane's CLI starts. `None` when the feature is off, on a
/// dry run, for a task that is not an iOS lane, or without simctl.
pub async fn lane_begin(shared: &Arc<Shared>, cfg: &Config, task: &Task) -> Option<LaneGuard> {
    if cfg.dry_run || cfg.proof.simulator_idle_shutdown_minutes == 0 || !is_ios_lane(cfg, task) {
        return None;
    }
    let sim = tokio::task::spawn_blocking(Simctl::detect).await.ok()??;
    let guard = LaneGuard {
        key: task.key.clone(),
        sim: sim.clone(),
        ended: false,
    };
    let shared = shared.clone();
    let key = task.key.clone();
    let _ = tokio::task::spawn_blocking(move || {
        TRACKER.lane_started(&shared.db, &sim, &key, Timestamp::now());
    })
    .await;
    Some(guard)
}

/// After an iOS lane's CLI has ended.
pub async fn lane_end(shared: &Arc<Shared>, guard: Option<LaneGuard>) {
    let Some(mut guard) = guard else {
        return;
    };
    guard.ended = true;
    let shared = shared.clone();
    let key = guard.key.clone();
    let sim = guard.sim.clone();
    let _ = tokio::task::spawn_blocking(move || {
        TRACKER.lane_ended(&shared.db, &sim, &key, Timestamp::now());
    })
    .await;
}

/// `atr serve` loop (task-running roles). Does nothing without simctl.
pub async fn idle_loop(shared: Arc<Shared>) {
    let mut every = tokio::time::interval(LOOP_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let s = shared.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let cfg = crate::util::read_or_recover(&s.config).clone();
            if cfg.dry_run || cfg.proof.simulator_idle_shutdown_minutes == 0 {
                return;
            }
            let Some(sim) = Simctl::detect() else {
                return;
            };
            TRACKER.tick(&cfg, &s.db, &sim, Timestamp::now());
        })
        .await;
    }
}

/// `/status` `simulators`: read from the state db only (no simctl call).
pub fn status_json(cfg: &Config, db: &Db, now: Timestamp) -> Value {
    let minutes = cfg.proof.simulator_idle_shutdown_minutes;
    let st = State::load(db);
    let busy = busy_ios_lanes(cfg, db);
    let next = (minutes > 0 && !st.owned.is_empty() && busy.is_empty())
        .then(|| due(st.last_lane().unwrap_or(now), minutes))
        .flatten()
        // The pass runs once a minute: never show a time already gone.
        .map(|d| std::cmp::max(d, now).to_string());
    json!({
        "idle_shutdown_minutes": minutes,
        "booted_by_atr": st
            .owned
            .iter()
            .map(|(udid, name)| json!({"udid": udid, "name": name}))
            .collect::<Vec<_>>(),
        "ios_lanes_busy": busy.len(),
        "last_ios_lane": st.last_ios_lane,
        "next_shutdown": next,
        "last_shutdown": st.last_shutdown,
    })
}

/// The `atr status` line, `None` when atr has booted nothing and never shut
/// anything down.
pub fn status_line(v: &Value, tz: &crate::tz::DisplayTz) -> Option<String> {
    let s = v.get("simulators").filter(|s| s.is_object())?;
    let owned: Vec<&str> = s
        .get("booted_by_atr")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|d| {
                    d.get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                        .or_else(|| d.get("udid").and_then(Value::as_str))
                        .unwrap_or("?")
                })
                .collect()
        })
        .unwrap_or_default();
    let last = s.get("last_shutdown").filter(|l| l.is_object());
    if owned.is_empty() && last.is_none() {
        return None;
    }
    let when = |raw: Option<&str>| {
        raw.and_then(crate::rfc3339::parse)
            .map(|t| tz.format(t))
            .unwrap_or_else(|| "?".into())
    };
    let mut parts = Vec::new();
    if !owned.is_empty() {
        let mut p = format!("{} booted by atr ({})", owned.len(), owned.join(", "));
        let minutes = s
            .get("idle_shutdown_minutes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if minutes == 0 {
            p.push_str("; idle shutdown off");
        } else if let Some(next) = s.get("next_shutdown").and_then(Value::as_str) {
            p.push_str(&format!("; shutdown planned {}", when(Some(next))));
        } else {
            p.push_str(&format!(
                "; shutdown {minutes} min after the last iOS lane ends"
            ));
        }
        parts.push(p);
    }
    if let Some(l) = last {
        let n = l
            .get("devices")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let failed = l
            .get("failed")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let mut p = format!(
            "last shutdown {}: {n} simulator{}",
            when(l.get("at").and_then(Value::as_str)),
            if n == 1 { "" } else { "s" }
        );
        if failed > 0 {
            p.push_str(&format!(", {failed} failed"));
        }
        parts.push(p);
    }
    Some(format!("simulators: {}", parts.join("; ")))
}

#[cfg(test)]
mod tests;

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
//!
//! The ownership lists and the idle clock are shared with the Android
//! emulators ([`crate::emuidle`]) in [`crate::devidle`].

use crate::app::Shared;
use crate::config::Config;
use crate::db::{Db, Task};
use crate::devidle::{Backend, Devices, Kind, Tracker};
pub use crate::devidle::{Device, Shutdown, State};
use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde_json::Value;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

/// State db `meta` key of [`State`].
pub const META_KEY: &str = "simulator_idle";
/// `simctl list` answers in well under a second; a hung CoreSimulator does not.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// A shutdown waits for the device to stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(120);

/// iOS simulators, `[proof] simulator_idle_shutdown_minutes`.
pub static KIND: Kind = Kind {
    meta_key: META_KEY,
    noun: "simulator",
    lane: "iOS",
    status_key: "simulators",
    id_key: "udid",
    owned_key: "booted_by_atr",
    started: "booted",
    busy_key: "ios_lanes_busy",
    last_lane_key: "last_ios_lane",
    show_id: false,
    minutes: |cfg| cfg.proof.simulator_idle_shutdown_minutes,
    is_lane: is_ios_lane,
};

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

    /// `simctl get_app_container <udid> <bundle> app`: the installed app's
    /// bundle path on that simulator, `None` when it is not installed there.
    pub fn app_container(&self, udid: &str, bundle: &str) -> Result<Option<PathBuf>> {
        let out = self.run(&["get_app_container", udid, bundle, "app"], LIST_TIMEOUT)?;
        if !out.status.success() {
            return Ok(None);
        }
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!path.is_empty()).then(|| PathBuf::from(path)))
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

impl Devices for Simctl {
    fn running(&self) -> Result<Vec<Device>> {
        self.booted()
    }

    fn stop(&self, id: &str) -> Result<()> {
        self.shutdown(id)
    }
}

impl Backend for Simctl {
    fn detect() -> Option<Simctl> {
        Simctl::detect()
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
                id: udid.to_string(),
                name: d
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                ident: None,
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out.dedup_by(|a, b| a.id == b.id);
    Ok(out)
}

/// A proof lane that may use a simulator: every proof lane but an Android
/// one (a lane atr cannot place counts as iOS).
pub fn is_ios_lane(cfg: &Config, task: &Task) -> bool {
    crate::slots::is_proof_lane(cfg, task) && crate::devidle::lane_of(task) != Some("android")
}

/// iOS lanes running or queued on this host (from the state db).
pub fn busy_ios_lanes(cfg: &Config, db: &Db) -> Vec<String> {
    crate::devidle::busy_lanes(&KIND, cfg, db)
}

/// The simulator tracker of this process.
pub static TRACKER: Tracker = Tracker::new(&KIND);

/// Marks an iOS lane as running until [`lane_end`].
pub type LaneGuard = crate::devidle::LaneGuard<Simctl>;

/// Before an iOS lane's CLI starts. `None` when the feature is off, on a
/// dry run, for a task that is not an iOS lane, or without simctl.
pub async fn lane_begin(shared: &Arc<Shared>, cfg: &Config, task: &Task) -> Option<LaneGuard> {
    crate::devidle::lane_begin(&TRACKER, shared, cfg, task).await
}

/// After an iOS lane's CLI has ended.
pub async fn lane_end(shared: &Arc<Shared>, guard: Option<LaneGuard>) {
    crate::devidle::lane_end(shared, guard).await
}

/// `atr serve` loop (task-running roles). Does nothing without simctl.
pub async fn idle_loop(shared: Arc<Shared>) {
    crate::devidle::idle_loop::<Simctl>(&TRACKER, shared).await
}

/// `/status` `simulators`: read from the state db only (no simctl call).
pub fn status_json(cfg: &Config, db: &Db, now: Timestamp) -> Value {
    crate::devidle::status_json(&KIND, cfg, db, now)
}

/// The `atr status` line, `None` when atr has booted nothing and never shut
/// anything down.
pub fn status_line(v: &Value, tz: &crate::tz::DisplayTz) -> Option<String> {
    crate::devidle::status_line(&KIND, v, tz)
}

#[cfg(test)]
mod tests;

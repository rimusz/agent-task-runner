//! Idle shutdown of the Android emulators atr started.
//!
//! A running Android emulator keeps several GB of memory long after the
//! proof lane that started it has ended. After the host has had no Android
//! lane running or queued for `[proof] emulator_idle_shutdown_minutes`
//! (default 20, `0` = never), atr stops the emulators it started itself,
//! with `adb -s <serial> emu kill`.
//!
//! "Started by atr" is judged from snapshots of the running emulators
//! (`adb devices -l`), with the rules of [`crate::devidle`]: what runs when
//! an Android lane starts (and no other Android lane runs) is the
//! operator's and is never stopped; an emulator that appears while an
//! Android lane runs (checked every minute and when it ends) is atr's; a
//! device that is gone leaves the lists. The lists live in the state db
//! (`meta` key [`META_KEY`]), so a restart of atr keeps them.
//!
//! An emulator's serial is its console port, free again as soon as it
//! exits. So atr also records the AVD name (`adb -s <serial> emu avd name`)
//! of each emulator it owns, and an owned serial that comes back with
//! another AVD is another emulator: atr forgets it. What stays
//! indistinguishable is the same AVD started again on the same serial
//! between two snapshots (at most a minute apart).
//!
//! Only `emulator-<port>` serials are looked at: a physical device (USB or
//! network `adb`) is never on a list and never stopped. No shutdown while an
//! Android lane is running or queued on this host. A host without `adb`, and
//! iOS lanes, do nothing. The setting is independent of the simulator one
//! ([`crate::simidle`]).

use crate::app::Shared;
use crate::config::Config;
use crate::db::{Db, Task};
use crate::devidle::{Backend, Device, Devices, Kind, Tracker};
use anyhow::{bail, Context, Result};
use jiff::Timestamp;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

/// State db `meta` key of [`crate::devidle::State`].
pub const META_KEY: &str = "emulator_idle";
/// `adb devices` answers at once once the adb server runs; starting the
/// server takes a few seconds.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// `emu kill` returns once the console took the command.
const KILL_TIMEOUT: Duration = Duration::from_secs(60);
/// `emu avd name` is one console round trip.
const AVD_TIMEOUT: Duration = Duration::from_secs(10);

/// Android emulators, `[proof] emulator_idle_shutdown_minutes`.
pub static KIND: Kind = Kind {
    meta_key: META_KEY,
    noun: "emulator",
    lane: "Android",
    status_key: "emulators",
    id_key: "serial",
    owned_key: "started_by_atr",
    started: "started",
    busy_key: "android_lanes_busy",
    last_lane_key: "last_android_lane",
    show_id: true,
    minutes: |cfg| cfg.proof.emulator_idle_shutdown_minutes,
    is_lane: is_android_lane,
};

/// The `adb` that lists and stops emulators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adb {
    pub program: PathBuf,
}

impl Adb {
    /// The `adb` the Android probe found, when it can run.
    pub fn from_probe(probe: &crate::hostcaps::AndroidProbe) -> Option<Adb> {
        probe
            .adb
            .as_ref()
            .filter(|p| is_executable(p))
            .map(|p| Adb { program: p.clone() })
    }

    /// This host's adb: the first on `PATH`, else under an SDK
    /// (`crate::hostcaps::android_probe`). `None` without one, and with
    /// `ATR_ADB=off` (the test runner sets it, so a test's proof lane never
    /// reaches the host's real emulators).
    pub fn detect() -> Option<Adb> {
        if std::env::var("ATR_ADB").ok().as_deref() == Some("off") {
            return None;
        }
        Adb::from_probe(&crate::hostcaps::android_probe())
    }

    fn run(&self, args: &[&str], timeout: Duration) -> Result<std::process::Output> {
        let mut cmd = Command::new(&self.program);
        cmd.args(args).stdin(Stdio::null());
        crate::util::output_with_timeout(&mut cmd, timeout)
            .with_context(|| format!("adb {}", args.join(" ")))
    }

    /// Running emulators (physical devices left out), each with its AVD
    /// name as name and identity when its console answers.
    pub fn emulators(&self) -> Result<Vec<Device>> {
        let out = self.run(&["devices", "-l"], LIST_TIMEOUT)?;
        if !out.status.success() {
            bail!(
                "adb devices exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let mut devices = parse_devices(&String::from_utf8_lossy(&out.stdout));
        for d in &mut devices {
            if let Some(avd) = self.avd_name(&d.id) {
                d.name.clone_from(&avd);
                d.ident = Some(avd);
            }
        }
        Ok(devices)
    }

    /// `adb -s <serial> emu avd name`: the AVD the emulator on that serial
    /// runs. `None` when the console does not answer (an emulator still
    /// starting) or the serial is not an emulator.
    pub fn avd_name(&self, serial: &str) -> Option<String> {
        if !is_emulator_serial(serial) {
            return None;
        }
        let out = self
            .run(&["-s", serial, "emu", "avd", "name"], AVD_TIMEOUT)
            .ok()?;
        out.status
            .success()
            .then(|| parse_avd_name(&String::from_utf8_lossy(&out.stdout)))
            .flatten()
    }

    /// Serials adb lists in state `device` (emulators and physical devices
    /// that are up and authorized).
    pub fn online(&self) -> Result<Vec<String>> {
        let out = self.run(&["devices"], LIST_TIMEOUT)?;
        if !out.status.success() {
            bail!(
                "adb devices exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(parse_online(&String::from_utf8_lossy(&out.stdout)))
    }

    /// `adb -s <serial> shell dumpsys package <pkg>` output, `None` when
    /// adb fails.
    pub fn dumpsys_package(&self, serial: &str, pkg: &str) -> Result<Option<String>> {
        let out = self.run(
            &["-s", serial, "shell", "dumpsys", "package", pkg],
            LIST_TIMEOUT,
        )?;
        Ok(out
            .status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned()))
    }

    /// `adb -s <serial> shell settings put system font_scale <value>`, then
    /// `settings get` to read it back (#697). `Ok` is the value the device
    /// reports after the write.
    pub fn set_font_scale(&self, serial: &str, value: &str) -> Result<String> {
        let out = self.run(
            &[
                "-s",
                serial,
                "shell",
                "settings",
                "put",
                "system",
                "font_scale",
                value,
            ],
            LIST_TIMEOUT,
        )?;
        if !out.status.success() {
            bail!(
                "settings put exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let out = self.run(
            &[
                "-s",
                serial,
                "shell",
                "settings",
                "get",
                "system",
                "font_scale",
            ],
            LIST_TIMEOUT,
        )?;
        if !out.status.success() {
            bail!(
                "settings get exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// `adb -s <serial> emu kill`. Refuses a serial that is not an emulator.
    pub fn kill(&self, serial: &str) -> Result<()> {
        if !is_emulator_serial(serial) {
            bail!("{serial} is not an emulator: atr never stops a physical device");
        }
        let out = self.run(&["-s", serial, "emu", "kill"], KILL_TIMEOUT)?;
        if !out.status.success() {
            bail!(
                "adb -s {serial} emu kill exited {}: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

impl Devices for Adb {
    fn running(&self) -> Result<Vec<Device>> {
        self.emulators()
    }

    fn stop(&self, id: &str) -> Result<()> {
        self.kill(id)
    }
}

impl Backend for Adb {
    fn detect() -> Option<Adb> {
        Adb::detect()
    }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `emulator-<port>`: the serial adb gives a local emulator. A physical
/// device has its own serial (or `host:port` over the network).
pub fn is_emulator_serial(serial: &str) -> bool {
    serial
        .strip_prefix("emulator-")
        .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// `adb devices -l` output -> the emulators in it (any state: one still
/// booting is `offline`), sorted by serial. The name is the `model:` field.
pub fn parse_devices(text: &str) -> Vec<Device> {
    let mut out: Vec<Device> = text
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let serial = words.next()?;
            if !is_emulator_serial(serial) {
                return None;
            }
            let name = words
                .find_map(|w| w.strip_prefix("model:"))
                .unwrap_or("")
                .to_string();
            Some(Device {
                id: serial.to_string(),
                name,
                ident: None,
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// `adb devices` output -> the serials in state `device`, sorted.
pub fn parse_online(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let serial = words.next()?;
            (words.next() == Some("device")).then(|| serial.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `emu avd name` output (`Pixel_8_API_35`, then `OK`) -> the AVD name.
pub fn parse_avd_name(text: &str) -> Option<String> {
    let first = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let lower = first.to_ascii_lowercase();
    if first == "OK" || first.starts_with("KO") || lower.starts_with("error") {
        return None;
    }
    Some(first.to_string())
}

/// An Android proof lane (a lane atr cannot place is not one).
pub fn is_android_lane(cfg: &Config, task: &Task) -> bool {
    crate::slots::is_proof_lane(cfg, task) && crate::devidle::lane_of(task) == Some("android")
}

/// The emulator tracker of this process.
pub static TRACKER: Tracker = Tracker::new(&KIND);

/// Marks an Android lane as running until [`lane_end`].
pub type LaneGuard = crate::devidle::LaneGuard<Adb>;

/// Before an Android lane's CLI starts. `None` when the setting is off, on
/// a dry run, for a task that is not an Android lane, or without adb.
pub async fn lane_begin(shared: &Arc<Shared>, cfg: &Config, task: &Task) -> Option<LaneGuard> {
    crate::devidle::lane_begin(&TRACKER, shared, cfg, task).await
}

/// After an Android lane's CLI has ended.
pub async fn lane_end(shared: &Arc<Shared>, guard: Option<LaneGuard>) {
    crate::devidle::lane_end(shared, guard).await
}

/// `atr serve` loop (task-running roles). Does nothing without adb.
pub async fn idle_loop(shared: Arc<Shared>) {
    crate::devidle::idle_loop::<Adb>(&TRACKER, shared).await
}

/// `/status` `emulators`: read from the state db only (no adb call).
pub fn status_json(cfg: &Config, db: &Db, now: Timestamp) -> Value {
    crate::devidle::status_json(&KIND, cfg, db, now)
}

/// The `atr status` line, `None` when atr has started no emulator and never
/// stopped one.
pub fn status_line(v: &Value, tz: &crate::tz::DisplayTz) -> Option<String> {
    crate::devidle::status_line(&KIND, v, tz)
}

#[cfg(test)]
mod tests;

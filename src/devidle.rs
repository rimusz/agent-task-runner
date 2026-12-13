//! Idle shutdown of the virtual devices atr started: the shared part of
//! [`crate::simidle`] (iOS simulators) and [`crate::emuidle`] (Android
//! emulators).
//!
//! A [`Kind`] names one sort of device, its setting and its lanes; a
//! [`Devices`] backend lists the running devices and stops one. The rest is
//! the same for both:
//!
//! - When a lane of the kind starts and no other lane of the kind runs,
//!   every running device that atr does not already own is the operator's:
//!   it was up before the lane. Those ids go on the operator list.
//! - While a lane runs (every minute) and when it ends, a running device
//!   that is on neither list was started during the lane: atr owns it.
//! - A device that is no longer running leaves both lists, so the next
//!   start of the same device is judged again.
//! - After the host has had no lane of the kind running or queued for the
//!   kind's idle window, atr stops the devices it owns.
//!
//! A device on the operator list is never stopped, nor is one atr cannot
//! place (for example started while atr was not running). A device the
//! operator starts while a lane runs counts as atr's: the snapshots cannot
//! tell the two apart. The lists live in the state db (`meta` key
//! [`Kind::meta_key`]), so a restart of atr keeps them.

use crate::app::Shared;
use crate::config::Config;
use crate::db::{Db, Task};
use anyhow::Result;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How often the idle loop looks.
pub const LOOP_EVERY: Duration = Duration::from_secs(60);

/// One sort of device: what it is called and which setting and lanes it
/// follows. The two settings are independent.
#[derive(Debug)]
pub struct Kind {
    /// State db `meta` key of [`State`].
    pub meta_key: &'static str,
    /// `simulator` / `emulator`, in log lines and `atr status`.
    pub noun: &'static str,
    /// `iOS` / `Android`: the lanes that use the device.
    pub lane: &'static str,
    /// `/status` object (`simulators` / `emulators`).
    pub status_key: &'static str,
    /// `/status` name of a device id (`udid` / `serial`).
    pub id_key: &'static str,
    /// `/status` list of the devices atr owns.
    pub owned_key: &'static str,
    /// `booted` / `started`: how a device came up.
    pub started: &'static str,
    /// `/status` count of the busy lanes.
    pub busy_key: &'static str,
    /// `/status` time of the last lane.
    pub last_lane_key: &'static str,
    /// `atr status` names a device by its id rather than its name (every
    /// emulator has the same model name).
    pub show_id: bool,
    /// The idle window in minutes; `0` = never.
    pub minutes: fn(&Config) -> u64,
    /// A task that is a lane of this kind.
    pub is_lane: fn(&Config, &Task) -> bool,
}

/// One running device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// Simulator UDID or emulator serial.
    #[serde(alias = "udid")]
    pub id: String,
    pub name: String,
    /// A second identity of the process behind `id`, for a backend whose ids
    /// are reused (an emulator's serial is its console port, free again as
    /// soon as it exits): the AVD name. `None` when the backend has none or
    /// could not read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ident: Option<String>,
}

/// One idle shutdown pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shutdown {
    /// RFC 3339, UTC.
    pub at: String,
    pub devices: Vec<Device>,
    /// Devices whose stop failed (atr stops owning them).
    #[serde(default)]
    pub failed: Vec<Device>,
}

/// What atr remembers between passes (state db `meta`, [`Kind::meta_key`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Running devices atr started: id -> name.
    #[serde(default)]
    pub owned: BTreeMap<String, String>,
    /// [`Device::ident`] of an owned device, when known: id -> identity. A
    /// device whose identity changes under the same id is another process
    /// and is no longer atr's.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub owned_ident: BTreeMap<String, String>,
    /// Running devices that were up before a lane started: the operator's.
    /// Never stopped.
    #[serde(default)]
    pub operator: BTreeSet<String>,
    /// Last time a lane of the kind ran, ended or was queued (RFC 3339, UTC).
    #[serde(default, alias = "last_ios_lane")]
    pub last_lane: Option<String>,
    #[serde(default)]
    pub last_shutdown: Option<Shutdown>,
}

impl State {
    pub fn load(kind: &Kind, db: &Db) -> State {
        db.meta_get(kind.meta_key)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, kind: &Kind, db: &Db) {
        match serde_json::to_string(self) {
            Ok(s) => {
                if let Err(e) = db.meta_set(kind.meta_key, &s) {
                    tracing::warn!("{} idle shutdown: could not save state: {e:#}", kind.noun);
                }
            }
            Err(e) => tracing::warn!("{} idle shutdown: could not encode state: {e:#}", kind.noun),
        }
    }

    /// Forget devices that are not running any more, and owned devices
    /// whose identity changed (the id was reused by another process). Keep
    /// the name and identity of what stays owned up to date: a device
    /// claimed while it was still starting may have had neither.
    fn keep_running(&mut self, kind: &Kind, running: &[Device]) {
        let up: BTreeMap<&str, &Device> = running.iter().map(|d| (d.id.as_str(), d)).collect();
        let idents = &self.owned_ident;
        self.owned.retain(|id, name| {
            let Some(d) = up.get(id.as_str()) else {
                return false;
            };
            match (idents.get(id), d.ident.as_ref()) {
                (Some(was), Some(now)) if was != now => {
                    tracing::info!(
                        id = %id,
                        was = %was,
                        now = %now,
                        "{} {} by atr is gone; {} is now another {}: not atr's",
                        kind.noun,
                        kind.started,
                        id,
                        kind.noun
                    );
                    false
                }
                _ => {
                    // A name read with the identity wins; otherwise fill in
                    // only an empty one (a console that did not answer this
                    // time does not undo a known AVD name).
                    if !d.name.is_empty() && (d.ident.is_some() || name.is_empty()) {
                        name.clone_from(&d.name);
                    }
                    true
                }
            }
        });
        for (id, d) in &up {
            if let (true, Some(now)) = (self.owned.contains_key(*id), d.ident.as_ref()) {
                self.owned_ident
                    .entry((*id).to_string())
                    .or_insert_with(|| now.clone());
            }
        }
        let owned = &self.owned;
        self.owned_ident.retain(|id, _| owned.contains_key(id));
        self.operator.retain(|u| up.contains_key(u.as_str()));
    }

    /// Running devices on neither list were started during a lane.
    fn claim_new(&mut self, kind: &Kind, running: &[Device]) {
        for d in running {
            if !self.operator.contains(&d.id) && !self.owned.contains_key(&d.id) {
                tracing::info!(
                    id = %d.id,
                    name = %d.name,
                    "{} {} during an {} lane: atr shuts it down when idle",
                    kind.noun,
                    kind.started,
                    kind.lane
                );
                self.owned.insert(d.id.clone(), d.name.clone());
                match &d.ident {
                    Some(ident) => {
                        self.owned_ident.insert(d.id.clone(), ident.clone());
                    }
                    None => {
                        self.owned_ident.remove(&d.id);
                    }
                }
            }
        }
    }

    /// Running devices atr does not own are the operator's.
    fn mark_operator(&mut self, running: &[Device]) {
        for d in running {
            if !self.owned.contains_key(&d.id) {
                self.operator.insert(d.id.clone());
            }
        }
    }

    fn last_lane_at(&self) -> Option<Timestamp> {
        self.last_lane.as_deref().and_then(crate::rfc3339::parse)
    }
}

/// Lists the running devices of one kind and stops one.
pub trait Devices {
    /// Running (or starting) devices.
    fn running(&self) -> Result<Vec<Device>>;
    /// Stop one device atr owns.
    fn stop(&self, id: &str) -> Result<()>;
}

/// A backend the service finds on its own host.
pub trait Backend: Devices + Clone + Send + Sync + 'static {
    /// This host's backend; `None` when there is none.
    fn detect() -> Option<Self>;
}

/// The lane a task belongs to (`ios`, `android`, …), from its proof-lane
/// key, its lane labels or the end of its key. `None` when atr cannot tell.
pub fn lane_of(task: &Task) -> Option<&'static str> {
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

/// Lanes of `kind` running or queued on this host (from the state db).
pub fn busy_lanes(kind: &Kind, cfg: &Config, db: &Db) -> Vec<String> {
    db.list_tasks_with_status(&["queued", "running"])
        .unwrap_or_default()
        .into_iter()
        .filter(|t| (kind.is_lane)(cfg, t))
        .map(|t| t.key)
        .collect()
}

/// The lanes of one kind whose agent CLI runs in this process.
#[derive(Debug, Default)]
struct Lanes {
    keys: BTreeSet<String>,
    /// The snapshot at the start of the first of these lanes failed: what
    /// was up before it is unknown, so nothing started meanwhile is claimed.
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

/// Held across a whole pass, so a lane cannot start while atr stops a
/// device.
#[derive(Debug)]
pub struct Tracker {
    kind: &'static Kind,
    lanes: Mutex<Lanes>,
}

impl Tracker {
    pub const fn new(kind: &'static Kind) -> Tracker {
        Tracker {
            kind,
            lanes: Mutex::new(Lanes {
                keys: BTreeSet::new(),
                unsure: false,
            }),
        }
    }

    pub fn kind(&self) -> &'static Kind {
        self.kind
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Lanes> {
        crate::util::lock_or_recover(&self.lanes)
    }

    /// Snapshot when a lane's CLI starts.
    pub fn lane_started(&self, db: &Db, dev: &dyn Devices, key: &str, now: Timestamp) {
        let kind = self.kind;
        let mut lanes = self.lock();
        let mut st = State::load(kind, db);
        match dev.running() {
            Ok(running) => {
                st.keep_running(kind, &running);
                if lanes.is_empty() {
                    st.mark_operator(&running);
                } else if !lanes.unsure {
                    st.claim_new(kind, &running);
                }
            }
            Err(e) => {
                tracing::warn!(
                    task = %key,
                    "{} idle shutdown: {e:#}; {}s {} during this lane are not shut down",
                    kind.noun,
                    kind.noun,
                    kind.started
                );
                if lanes.is_empty() {
                    lanes.unsure = true;
                }
            }
        }
        lanes.keys.insert(key.to_string());
        st.last_lane = Some(now.to_string());
        st.save(kind, db);
    }

    /// Snapshot when a lane's CLI has ended.
    pub fn lane_ended(&self, db: &Db, dev: &dyn Devices, key: &str, now: Timestamp) {
        let kind = self.kind;
        let mut lanes = self.lock();
        let mut st = State::load(kind, db);
        match dev.running() {
            Ok(running) => {
                st.keep_running(kind, &running);
                if !lanes.unsure {
                    st.claim_new(kind, &running);
                }
            }
            Err(e) => tracing::warn!(task = %key, "{} idle shutdown: {e:#}", kind.noun),
        }
        lanes.remove(key);
        st.last_lane = Some(now.to_string());
        st.save(kind, db);
    }

    fn forget(&self, key: &str) {
        self.lock().remove(key);
    }

    /// One idle pass. Returns the devices it stopped.
    pub fn tick(&self, cfg: &Config, db: &Db, dev: &dyn Devices, now: Timestamp) -> Vec<Device> {
        let kind = self.kind;
        let minutes = (kind.minutes)(cfg);
        if minutes == 0 {
            return Vec::new();
        }
        let lanes = self.lock();
        let mut st = State::load(kind, db);
        let busy = !busy_lanes(kind, cfg, db).is_empty();
        if lanes.is_empty() && st.owned.is_empty() {
            // Nothing to watch: no device call on a host without such work.
            if busy {
                st.last_lane = Some(now.to_string());
                st.save(kind, db);
            }
            return Vec::new();
        }
        let running = match dev.running() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("{} idle shutdown: {e:#}", kind.noun);
                return Vec::new();
            }
        };
        st.keep_running(kind, &running);
        let mut done = Vec::new();
        if !lanes.is_empty() {
            if !lanes.unsure {
                st.claim_new(kind, &running);
            }
            st.last_lane = Some(now.to_string());
        } else if busy {
            st.last_lane = Some(now.to_string());
        } else {
            // No lane: whatever else is running now is the operator's.
            st.mark_operator(&running);
            let last = match st.last_lane_at() {
                Some(t) => t,
                None => {
                    st.last_lane = Some(now.to_string());
                    now
                }
            };
            if !st.owned.is_empty() && due(last, minutes).is_some_and(|d| now >= d) {
                // A lane queued while `running()` answered (or while an
                // earlier device went down) keeps what is left.
                let idle = || busy_lanes(kind, cfg, db).is_empty();
                done = stop_owned(kind, &mut st, dev, &idle, minutes, now);
            }
        }
        st.save(kind, db);
        done
    }
}

/// When the owned devices go down: `minutes` after the last lane. `None`
/// when that is past what a timestamp can hold.
fn due(last: Timestamp, minutes: u64) -> Option<Timestamp> {
    let mins = i64::try_from(minutes)
        .ok()
        .filter(|m| *m <= i64::MAX / 60)?;
    last.checked_add(SignedDuration::from_mins(mins)).ok()
}

/// Stop the owned devices, one by one while `idle()` holds. What is left
/// when a lane turns up stays owned and the idle clock starts again.
fn stop_owned(
    kind: &Kind,
    st: &mut State,
    dev: &dyn Devices,
    idle: &dyn Fn() -> bool,
    minutes: u64,
    now: Timestamp,
) -> Vec<Device> {
    let mut pass = Shutdown {
        at: now.to_string(),
        ..Shutdown::default()
    };
    let ids: Vec<String> = st.owned.keys().cloned().collect();
    for id in ids {
        if !idle() {
            tracing::info!(
                "{} idle shutdown: an {} lane was queued; the {}s left stay up",
                kind.noun,
                kind.lane,
                kind.noun
            );
            st.last_lane = Some(now.to_string());
            break;
        }
        let name = st.owned.remove(&id).unwrap_or_default();
        let ident = st.owned_ident.remove(&id);
        let d = Device { id, name, ident };
        match dev.stop(&d.id) {
            Ok(()) => {
                tracing::info!(
                    id = %d.id,
                    name = %d.name,
                    idle_minutes = minutes,
                    "{} idle shutdown: shut down {} {} atr {}",
                    kind.noun,
                    if kind.noun.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" },
                    kind.noun,
                    kind.started
                );
                pass.devices.push(d);
            }
            Err(e) => {
                tracing::warn!(
                    id = %d.id,
                    name = %d.name,
                    "{} idle shutdown failed (atr stops tracking it): {e:#}",
                    kind.noun
                );
                pass.failed.push(d);
            }
        }
    }
    let done = pass.devices.clone();
    if !pass.devices.is_empty() || !pass.failed.is_empty() {
        st.last_shutdown = Some(pass);
    }
    done
}

/// Marks a lane as running until [`lane_end`] (or a drop, when the run task
/// is aborted).
pub struct LaneGuard<B: Backend> {
    tracker: &'static Tracker,
    key: String,
    dev: B,
    ended: bool,
}

impl<B: Backend> Drop for LaneGuard<B> {
    fn drop(&mut self) {
        if !self.ended {
            self.tracker.forget(&self.key);
        }
    }
}

/// Before a lane's CLI starts. `None` when the setting is off, on a dry
/// run, for a task that is not a lane of the tracker's kind, or without a
/// backend on this host.
pub async fn lane_begin<B: Backend>(
    tracker: &'static Tracker,
    shared: &Arc<Shared>,
    cfg: &Config,
    task: &Task,
) -> Option<LaneGuard<B>> {
    let kind = tracker.kind;
    if cfg.dry_run || (kind.minutes)(cfg) == 0 || !(kind.is_lane)(cfg, task) {
        return None;
    }
    let dev = tokio::task::spawn_blocking(B::detect).await.ok()??;
    let guard = LaneGuard {
        tracker,
        key: task.key.clone(),
        dev: dev.clone(),
        ended: false,
    };
    let shared = shared.clone();
    let key = task.key.clone();
    let _ = tokio::task::spawn_blocking(move || {
        tracker.lane_started(&shared.db, &dev, &key, Timestamp::now());
    })
    .await;
    Some(guard)
}

/// After a lane's CLI has ended.
pub async fn lane_end<B: Backend>(shared: &Arc<Shared>, guard: Option<LaneGuard<B>>) {
    let Some(mut guard) = guard else {
        return;
    };
    guard.ended = true;
    let shared = shared.clone();
    let tracker = guard.tracker;
    let key = guard.key.clone();
    let dev = guard.dev.clone();
    let _ = tokio::task::spawn_blocking(move || {
        tracker.lane_ended(&shared.db, &dev, &key, Timestamp::now());
    })
    .await;
}

/// `atr serve` loop (task-running roles). Does nothing without a backend.
pub async fn idle_loop<B: Backend>(tracker: &'static Tracker, shared: Arc<Shared>) {
    let mut every = tokio::time::interval(LOOP_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let s = shared.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let cfg = crate::util::read_or_recover(&s.config).clone();
            if cfg.dry_run || (tracker.kind.minutes)(&cfg) == 0 {
                return;
            }
            let Some(dev) = B::detect() else {
                return;
            };
            tracker.tick(&cfg, &s.db, &dev, Timestamp::now());
        })
        .await;
    }
}

fn device_json(kind: &Kind, d: &Device) -> Value {
    json!({kind.id_key: d.id, "name": d.name})
}

/// The `/status` object of one kind: read from the state db only (no
/// device call).
pub fn status_json(kind: &Kind, cfg: &Config, db: &Db, now: Timestamp) -> Value {
    let minutes = (kind.minutes)(cfg);
    let st = State::load(kind, db);
    let busy = busy_lanes(kind, cfg, db);
    let next = (minutes > 0 && !st.owned.is_empty() && busy.is_empty())
        .then(|| due(st.last_lane_at().unwrap_or(now), minutes))
        .flatten()
        // The pass runs once a minute: never show a time already gone.
        .map(|d| std::cmp::max(d, now).to_string());
    let last_shutdown = st.last_shutdown.as_ref().map(|l| {
        json!({
            "at": l.at,
            "devices": l.devices.iter().map(|d| device_json(kind, d)).collect::<Vec<_>>(),
            "failed": l.failed.iter().map(|d| device_json(kind, d)).collect::<Vec<_>>(),
        })
    });
    json!({
        "idle_shutdown_minutes": minutes,
        kind.owned_key: st
            .owned
            .iter()
            .map(|(id, name)| json!({kind.id_key: id, "name": name}))
            .collect::<Vec<_>>(),
        kind.busy_key: busy.len(),
        kind.last_lane_key: st.last_lane,
        "next_shutdown": next,
        "last_shutdown": last_shutdown,
    })
}

/// The `atr status` line of one kind, `None` when atr has started nothing
/// and never stopped anything.
pub fn status_line(kind: &Kind, v: &Value, tz: &crate::tz::DisplayTz) -> Option<String> {
    let s = v.get(kind.status_key).filter(|s| s.is_object())?;
    let owned: Vec<&str> = s
        .get(kind.owned_key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|d| {
                    let id = d.get(kind.id_key).and_then(Value::as_str);
                    let name = d
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty());
                    if kind.show_id {
                        id.or(name)
                    } else {
                        name.or(id)
                    }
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
        let mut p = format!(
            "{} {} by atr ({})",
            owned.len(),
            kind.started,
            owned.join(", ")
        );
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
                "; shutdown {minutes} min after the last {} lane ends",
                kind.lane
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
            "last shutdown {}: {n} {}{}",
            when(l.get("at").and_then(Value::as_str)),
            kind.noun,
            if n == 1 { "" } else { "s" }
        );
        if failed > 0 {
            p.push_str(&format!(", {failed} failed"));
        }
        parts.push(p);
    }
    Some(format!("{}: {}", kind.status_key, parts.join("; ")))
}

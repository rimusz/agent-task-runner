//! Per-host task-type slots.
//!
//! Caps default to `0` (not enforced), so an existing config behaves as before.
//! A full slot keeps the task `queued`. It does not fail the task.
//!
//! # Classification
//!
//! atr already stores an output kind, labels, a proof-shaped task key, and
//! `check_only`. Those decide the slot, in order:
//!
//! 1. **Exempt** — TUI (`cli-*`), the Telegram assistant (`tg<chat>`), and
//!    roles `reflect` and `plan`. They do not take a slot.
//! 2. **Testing** — a proof label (`atr:test`, `proof`, `[hub] proof_labels`,
//!    or `[hub] proof_class_label`), a proof key (`*-ios` / `*-android`), or
//!    `check_only` on a task that is not scratch. Scratch is workspace `none`
//!    or a `scratch-` key.
//! 3. **Coding** — output `pr`, `branch`, or `patch` (the task builds or
//!    writes a tree), even when it also has a research label.
//! 4. **Research** — label `research` or `atr:research`, a check-only scratch
//!    task, output `text` / `triage` / `issue_comment`, or workspace `none`.
//! 5. **Coding** — label `atr:code`, or any other git/dir task (unlabelled
//!    coding work).
//!
//! A hub review lane (`<key>-review-cli|agy` with its `atr:review-*` label,
//! #356) is research before any of these: it reads and answers, whatever
//! class label the pull request carries.
//!
//! A research task that builds (step 3) or runs tests (step 2) is coding or
//! testing. Research does not count against `max_total`. `max_total` is only
//! testing plus coding, so a full heavy mix cannot starve light research.
//! `max_research` is that light cap on its own.

use crate::config::{Config, HostConfig};
use crate::db::{Db, Task};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSlot {
    Testing,
    Coding,
    Research,
    Exempt,
}

impl TaskSlot {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Testing => "testing",
            Self::Coding => "coding",
            Self::Research => "research",
            Self::Exempt => "exempt",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SlotCounts {
    pub testing: u32,
    pub coding: u32,
    pub research: u32,
}

impl SlotCounts {
    /// Testing + coding. Research is intentionally not included.
    pub fn total(self) -> u32 {
        self.testing.saturating_add(self.coding)
    }

    pub fn to_json(self, host: &HostConfig) -> serde_json::Value {
        serde_json::json!({
            "testing": {"inflight": self.testing, "max": host.max_testing},
            "coding": {"inflight": self.coding, "max": host.max_coding},
            "research": {"inflight": self.research, "max": host.max_research},
            "total": {"inflight": self.total(), "max": host.max_total},
        })
    }

    /// Human fragment for `atr status` when any cap is set. `host` holds
    /// the caps that apply now ([`effective_host`]); with `[host] adaptive`
    /// on, the total names why: `total 1/6 (adaptive: load 0.15/core, 24.0
    /// GB available)`.
    pub fn status_suffix(
        self,
        host: &HostConfig,
        adaptive: Option<&crate::host::AdaptiveTotal>,
    ) -> Option<String> {
        if host.max_testing == 0
            && host.max_coding == 0
            && host.max_research == 0
            && host.max_total == 0
        {
            return None;
        }
        let mut total = pair(self.total(), host.max_total);
        if let Some(a) = adaptive {
            total.push_str(&format!(" (adaptive: {})", a.why));
        }
        Some(format!(
            "slots testing {}, coding {}, research {}, total {total}",
            pair(self.testing, host.max_testing),
            pair(self.coding, host.max_coding),
            pair(self.research, host.max_research),
        ))
    }
}

/// The `[host]` caps that apply right now: `max_total` is the adaptive
/// limit while `[host] adaptive` has its room open (#508), else the config
/// as it is. Every other cap stays the fixed one.
pub fn effective_host<'a>(
    host: &'a HostConfig,
    adaptive: Option<&crate::host::AdaptiveTotal>,
) -> std::borrow::Cow<'a, HostConfig> {
    match adaptive {
        Some(a) if a.limit != host.max_total => {
            let mut h = host.clone();
            h.max_total = a.limit;
            std::borrow::Cow::Owned(h)
        }
        _ => std::borrow::Cow::Borrowed(host),
    }
}

fn pair(inflight: u32, max: u32) -> String {
    if max == 0 {
        inflight.to_string()
    } else {
        format!("{inflight}/{max}")
    }
}

pub fn classify(cfg: &Config, task: &Task) -> TaskSlot {
    if exempt(cfg, task) {
        return TaskSlot::Exempt;
    }
    // A review lane is a read-only answer (#356), whatever class label the
    // pull request carries.
    if is_review_lane(task) {
        return TaskSlot::Research;
    }
    if is_testing(cfg, task) {
        return TaskSlot::Testing;
    }
    if builds(task) {
        return TaskSlot::Coding;
    }
    if research_label(task) || check_only_scratch(task) || light_output(task) || answer_only(task) {
        return TaskSlot::Research;
    }
    TaskSlot::Coding
}

fn exempt(cfg: &Config, task: &Task) -> bool {
    crate::tui::is_tui_key(&task.key)
        || crate::telegram::is_assistant_key(&task.key)
        || task.role == crate::lessons::REFLECT_ROLE
        // A proof or review lane left in the planning role by an older atr
        // runs as one task (#480), inside its slot cap.
        || (task.role == "plan" && !never_plans(cfg, task))
}

pub(crate) fn is_proof_lane(cfg: &Config, task: &Task) -> bool {
    !exempt(cfg, task)
        && !is_review_lane(task)
        && (proof_label(cfg, task) || crate::hub::is_proof_key(&task.key))
}

/// A proof lane or review lane never takes a planning turn (#480). A
/// planning run was not a proof lane (`exempt`), so it skipped the GitHub
/// lookup and its pool tree started at the base branch; the kept tree then
/// carried that base into the real run. Does not look at `role`. A plain
/// check-only task still plans: it has no pull request head to start at,
/// and its subtasks inherit the flag.
pub(crate) fn never_plans(cfg: &Config, task: &Task) -> bool {
    is_review_lane(task) || proof_label(cfg, task) || crate::hub::is_proof_key(&task.key)
}

/// A hub review lane task (`<key>-review-cli` / `-review-agy`, #356).
pub(crate) fn is_review_lane(task: &Task) -> bool {
    crate::hub_config::review_lane_of_task(&task.key, &task.labels).is_some()
}

/// A testing task that boots a simulator or emulator: a proof lane on the
/// iOS or Android lane. It counts as a heavy run (`[host] max_heavy`, #508)
/// next to coding runs.
pub fn boots_device(cfg: &Config, task: &Task) -> bool {
    is_proof_lane(cfg, task) && crate::devidle::lane_of(task).is_some()
}

fn is_testing(cfg: &Config, task: &Task) -> bool {
    if proof_label(cfg, task) || crate::hub::is_proof_key(&task.key) {
        return true;
    }
    task.check_only && !is_scratch(task)
}

fn proof_label(cfg: &Config, task: &Task) -> bool {
    task_labels(task).any(|label| {
        label.eq_ignore_ascii_case("atr:test")
            || label.eq_ignore_ascii_case("proof")
            || cfg
                .hub
                .proof_labels
                .iter()
                .any(|p| p.eq_ignore_ascii_case(label))
            || (!cfg.hub.proof_class_label.is_empty()
                && cfg.hub.proof_class_label.eq_ignore_ascii_case(label))
    })
}

fn research_label(task: &Task) -> bool {
    task_labels(task)
        .any(|l| l.eq_ignore_ascii_case("research") || l.eq_ignore_ascii_case("atr:research"))
}

fn builds(task: &Task) -> bool {
    matches!(
        task.output_kind.trim().to_ascii_lowercase().as_str(),
        "pr" | "branch" | "patch"
    )
}

fn light_output(task: &Task) -> bool {
    matches!(
        task.output_kind.trim().to_ascii_lowercase().as_str(),
        "text" | "triage" | "issue_comment"
    )
}

fn answer_only(task: &Task) -> bool {
    task.workspace_kind == "none"
}

fn check_only_scratch(task: &Task) -> bool {
    task.check_only && is_scratch(task)
}

fn is_scratch(task: &Task) -> bool {
    answer_only(task) || task.key.starts_with("scratch-") || task.key == "scratch"
}

fn task_labels(task: &Task) -> impl Iterator<Item = &str> {
    task.labels
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The live tasks that take a slot, by class. Keys are sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotHolders {
    pub testing: Vec<String>,
    pub coding: Vec<String>,
    pub research: Vec<String>,
    /// The testing holders that boot a simulator or emulator
    /// ([`boots_device`]); a subset of `testing`.
    pub device: Vec<String>,
}

impl SlotHolders {
    /// Heavy runs of this process's tasks: coding plus device lanes.
    pub fn heavy(&self) -> u32 {
        (self.coding.len() + self.device.len()) as u32
    }

    pub fn counts(&self) -> SlotCounts {
        SlotCounts {
            testing: self.testing.len() as u32,
            coding: self.coding.len() as u32,
            research: self.research.len() as u32,
        }
    }
}

pub fn live_counts<'a>(
    cfg: &Config,
    db: &Db,
    inflight_keys: impl IntoIterator<Item = &'a str>,
) -> SlotCounts {
    live_holders(cfg, db, inflight_keys).counts()
}

/// Heavy runs live on this host right now (coding plus device lanes, at
/// least 1 for the run being started): the count the build/test parallelism
/// cap reads, in the runner, in verify and in the `compute.build_jobs`
/// status figure alike (#508 review).
pub fn live_heavy(cfg: &Config, db: &Db) -> u32 {
    live_holders(cfg, db, std::iter::empty::<&str>())
        .heavy()
        .max(1)
}

/// Which live tasks take a slot: this process's in-flight tasks plus the
/// open runs of every owner that is still alive.
pub fn live_holders<'a>(
    cfg: &Config,
    db: &Db,
    inflight_keys: impl IntoIterator<Item = &'a str>,
) -> SlotHolders {
    let mut keys = HashSet::new();
    for key in inflight_keys {
        keys.insert(key.to_string());
    }
    if let Ok(runs) = db.live_open_runs(None) {
        for run in runs {
            keys.insert(run.task_key);
        }
    }
    holders_of(cfg, db, keys)
}

/// [`live_holders`] for a view (`atr status`, `atr tasks`, the dashboard).
/// It also counts a task that a live process has claimed and not opened a
/// run for yet (#249). The serve process has that task in its in-flight map,
/// but `atr status` runs in its own process and cannot see that map: without
/// this, a task that is still preparing its worktree holds a slot the CLI
/// does not show, and the task waiting behind it has no reason.
pub fn view_holders<'a>(
    cfg: &Config,
    db: &Db,
    inflight_keys: impl IntoIterator<Item = &'a str>,
) -> SlotHolders {
    let mut keys = HashSet::new();
    for key in inflight_keys {
        keys.insert(key.to_string());
    }
    if let Ok(runs) = db.live_open_runs(None) {
        for run in runs {
            keys.insert(run.task_key);
        }
    }
    if let Ok(tasks) = db.list_tasks() {
        for t in tasks {
            if t.status == "running"
                && !keys.contains(&t.key)
                && db.task_owner_alive(&t.key).unwrap_or(false)
            {
                keys.insert(t.key);
            }
        }
    }
    holders_of(cfg, db, keys)
}

fn holders_of(cfg: &Config, db: &Db, keys: HashSet<String>) -> SlotHolders {
    let mut out = SlotHolders::default();
    for key in keys {
        let Ok(Some(task)) = db.get_task(&key) else {
            continue;
        };
        match classify(cfg, &task) {
            TaskSlot::Testing => {
                if boots_device(cfg, &task) {
                    out.device.push(key.clone());
                }
                out.testing.push(key)
            }
            TaskSlot::Coding => out.coding.push(key),
            TaskSlot::Research => out.research.push(key),
            TaskSlot::Exempt => {}
        }
    }
    out.testing.sort();
    out.device.sort();
    out.coding.sort();
    out.research.sort();
    out
}

/// `None` means the task may start. A reason means it stays queued. This is
/// the short form from the counts alone; [`slot_wait`] names the holders.
#[cfg(test)]
pub fn wait_reason(host: &HostConfig, slot: TaskSlot, counts: &SlotCounts) -> Option<String> {
    full_cap(host, slot, counts).map(|(name, used, max)| format!("{name} slot full ({used}/{max})"))
}

/// The cap that is full for a task of this class: its name, the slots in
/// use and the limit. The class cap is named before `max_total`.
fn full_cap(
    host: &HostConfig,
    slot: TaskSlot,
    counts: &SlotCounts,
) -> Option<(&'static str, u32, u32)> {
    let full = |name: &'static str, used: u32, max: u32| {
        (max > 0 && used >= max).then_some((name, used, max))
    };
    match slot {
        TaskSlot::Exempt => None,
        TaskSlot::Testing => full("testing", counts.testing, host.max_testing)
            .or_else(|| full("total", counts.total(), host.max_total)),
        TaskSlot::Coding => full("coding", counts.coding, host.max_coding)
            .or_else(|| full("total", counts.total(), host.max_total)),
        TaskSlot::Research => full("research", counts.research, host.max_research),
    }
}

/// A `[host]` slot cap that keeps a task queued, with the tasks in the way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotWait {
    /// `testing`, `coding`, `research`, or `total` (testing plus coding).
    pub cap: &'static str,
    pub used: u32,
    pub max: u32,
    /// The live tasks that count against the cap, sorted.
    pub holders: Vec<String>,
}

/// How many holders a reason names before `and N more`.
const HOLDERS_SHOWN: usize = 3;

impl SlotWait {
    /// `waiting for a testing slot: 1 of 1 in use by reh-alpha-40-ios`
    pub fn reason(&self) -> String {
        let what = match self.cap {
            "total" => "testing or coding",
            other => other,
        };
        let mut out = format!(
            "waiting for a {what} slot: {} of {} in use",
            self.used, self.max
        );
        if !self.holders.is_empty() {
            let shown: Vec<&str> = self
                .holders
                .iter()
                .take(HOLDERS_SHOWN)
                .map(String::as_str)
                .collect();
            out.push_str(&format!(" by {}", shown.join(", ")));
            if self.holders.len() > HOLDERS_SHOWN {
                out.push_str(&format!(" and {} more", self.holders.len() - HOLDERS_SHOWN));
            }
        }
        out
    }

    /// The setting that decides it: `[host] max_testing = 1`.
    pub fn setting(&self) -> String {
        format!("[host] max_{} = {}", self.cap, self.max)
    }
}

/// `None` means the task may start. Otherwise the full cap and who is in it.
pub fn slot_wait(host: &HostConfig, slot: TaskSlot, holders: &SlotHolders) -> Option<SlotWait> {
    let (cap, used, max) = full_cap(host, slot, &holders.counts())?;
    let names = match cap {
        "testing" => holders.testing.clone(),
        "coding" => holders.coding.clone(),
        "research" => holders.research.clone(),
        _ => {
            let mut all = holders.testing.clone();
            all.extend(holders.coding.iter().cloned());
            all.sort();
            all
        }
    };
    Some(SlotWait {
        cap,
        used,
        max,
        holders: names,
    })
}

/// Which host slot a hub assignment needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotNeed {
    Testing,
    Coding,
    Research,
}

/// Free slots left on one worker. `u32::MAX` means that cap is unset (no limit).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRoom {
    pub testing: u32,
    pub coding: u32,
    pub research: u32,
    pub total: u32,
}

impl SlotRoom {
    pub const fn unlimited() -> Self {
        Self {
            testing: u32::MAX,
            coding: u32::MAX,
            research: u32::MAX,
            total: u32::MAX,
        }
    }

    /// `n` tasks of `need` still fit. Research does not use `total`.
    pub fn fits(self, need: SlotNeed, n: u32) -> bool {
        match need {
            SlotNeed::Testing => self.testing >= n && self.total >= n,
            SlotNeed::Coding => self.coding >= n && self.total >= n,
            SlotNeed::Research => self.research >= n,
        }
    }
}

fn dim_room(slots: &serde_json::Value, key: &str) -> u32 {
    let Some(o) = slots.get(key) else {
        return u32::MAX;
    };
    let max = o.get("max").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let inflight = o.get("inflight").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if max == 0 {
        u32::MAX
    } else {
        max.saturating_sub(inflight)
    }
}

/// Free room from a worker `/status` `host.slots` object.
/// Missing object, or a max of 0, means that cap is not enforced.
pub fn room_from_status_slots(slots: Option<&serde_json::Value>) -> SlotRoom {
    let Some(slots) = slots else {
        return SlotRoom::unlimited();
    };
    SlotRoom {
        testing: dim_room(slots, "testing"),
        coding: dim_room(slots, "coding"),
        research: dim_room(slots, "research"),
        total: dim_room(slots, "total"),
    }
}

/// The caps themselves from a worker `/status` `host.slots` object: each
/// `max`, with `u32::MAX` for a cap that is unset (0) or not reported.
pub fn max_from_status_slots(slots: Option<&serde_json::Value>) -> SlotRoom {
    let max = |key: &str| {
        slots
            .and_then(|s| s.get(key))
            .and_then(|o| o.get("max"))
            .and_then(|v| v.as_u64())
            .filter(|m| *m > 0)
            .map_or(u32::MAX, |m| m as u32)
    };
    SlotRoom {
        testing: max("testing"),
        coding: max("coding"),
        research: max("research"),
        total: max("total"),
    }
}

/// Count one hub lane the worker has not started yet against its free room.
pub fn reserve_kind(room: &mut SlotRoom, kind: &str) {
    let sub = |n: &mut u32| *n = n.saturating_sub(1);
    match kind {
        "proof" => {
            sub(&mut room.testing);
            sub(&mut room.total);
        }
        "research" | "review" => sub(&mut room.research),
        _ => {
            sub(&mut room.coding);
            sub(&mut room.total);
        }
    }
}

/// `slots testing 0/1, coding 1/3, …` from a `/status` `host.slots` object.
/// `None` when the object is missing or every max is still 0.
pub fn format_status_slots(slots: &serde_json::Value) -> Option<String> {
    let pair = |key: &str| -> Option<(u32, u32)> {
        let o = slots.get(key)?;
        let inflight = o.get("inflight")?.as_u64()? as u32;
        let max = o.get("max")?.as_u64()? as u32;
        Some((inflight, max))
    };
    let testing = pair("testing")?;
    let coding = pair("coding")?;
    let research = pair("research")?;
    let total = pair("total")?;
    if testing.1 == 0 && coding.1 == 0 && research.1 == 0 && total.1 == 0 {
        return None;
    }
    Some(format!(
        "slots testing {}, coding {}, research {}, total {}",
        pair_fmt(testing),
        pair_fmt(coding),
        pair_fmt(research),
        pair_fmt(total),
    ))
}

fn pair_fmt((inflight, max): (u32, u32)) -> String {
    pair(inflight, max)
}

/// The five `[host]` caps on how many tasks run at once. `0` is "no cap".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Caps {
    pub testing: u32,
    pub coding: u32,
    pub research: u32,
    pub total: u32,
    pub heavy: u32,
}

impl Caps {
    pub fn of(host: &HostConfig) -> Self {
        Self {
            testing: host.max_testing,
            coding: host.max_coding,
            research: host.max_research,
            total: host.max_total,
            heavy: host.max_heavy,
        }
    }

    /// From a worker `/status` `host` object (`slots.<kind>.max`,
    /// `heavy.max`). `None` when the worker does not report `slots`.
    pub fn from_status_host(host: &serde_json::Value) -> Option<Self> {
        let slots = host.get("slots")?;
        let max = |v: Option<&serde_json::Value>| v.and_then(|m| m.as_u64()).unwrap_or(0) as u32;
        let slot = |key: &str| max(slots.get(key).and_then(|o| o.get("max")));
        Some(Self {
            testing: slot("testing"),
            coding: slot("coding"),
            research: slot("research"),
            total: slot("total"),
            heavy: max(host.pointer("/heavy/max")),
        })
    }

    /// No cap is set: only the load/memory gate limits the host.
    pub fn none_set(self) -> bool {
        self == Self::default()
    }

    /// `testing 1, coding 3, research 3, total 3, heavy off`.
    pub fn summary(self) -> String {
        let one = |name: &str, max: u32| {
            if max == 0 {
                format!("{name} off")
            } else {
                format!("{name} {max}")
            }
        };
        [
            one("testing", self.testing),
            one("coding", self.coding),
            one("research", self.research),
            one("total", self.total),
            one("heavy", self.heavy),
        ]
        .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn a_review_lane_is_research_even_on_a_pull_request_labelled_for_proof() {
        let cfg = cfg();
        let t = Task {
            key: "app-repo-5-review-agy".into(),
            labels: "atr:review-agy,atr:test".into(),
            output_kind: "text".into(),
            ..Task::default()
        };
        assert!(is_review_lane(&t));
        assert!(!is_proof_lane(&cfg, &t));
        assert_eq!(classify(&cfg, &t), TaskSlot::Research);
        // Without the lane label it is what its labels say, as before.
        let plain = Task {
            labels: "atr:test".into(),
            ..t
        };
        assert!(!is_review_lane(&plain));
        assert_eq!(classify(&cfg, &plain), TaskSlot::Testing);
    }

    #[test]
    fn proof_and_review_lanes_never_plan() {
        let cfg = cfg();
        let task = |key: &str, labels: &str| Task {
            key: key.into(),
            labels: labels.into(),
            ..Task::default()
        };
        assert!(never_plans(&cfg, &task("app-repo-5", "atr:test")));
        assert!(never_plans(&cfg, &task("app-repo-5-android", "")));
        assert!(never_plans(
            &cfg,
            &task("app-repo-5-review-agy", "atr:review-agy")
        ));
        assert!(!never_plans(
            &cfg,
            &Task {
                check_only: true,
                ..task("app-repo-5", "")
            }
        ));
        assert!(!never_plans(&cfg, &task("app-repo-5", "bug")));
        // The planning role itself does not hide a proof lane (#480): it
        // stays in the testing cap, not slot-exempt.
        let leftover = Task {
            role: "plan".into(),
            ..task("app-repo-5", "atr:test")
        };
        assert!(never_plans(&cfg, &leftover));
        assert!(is_proof_lane(&cfg, &leftover));
        assert_eq!(classify(&cfg, &leftover), TaskSlot::Testing);
        let coding_plan = Task {
            role: "plan".into(),
            ..task("app-repo-5", "bug")
        };
        assert_eq!(classify(&cfg, &coding_plan), TaskSlot::Exempt);
    }

    fn host(total: u32, testing: u32, coding: u32, research: u32) -> HostConfig {
        HostConfig {
            max_total: total,
            max_testing: testing,
            max_coding: coding,
            max_research: research,
            ..HostConfig::default()
        }
    }

    fn task(key: &str, labels: &str, output: &str, workspace: &str, check_only: bool) -> Task {
        Task {
            key: key.into(),
            labels: labels.into(),
            output_kind: output.into(),
            workspace_kind: workspace.into(),
            check_only,
            ..Task::default()
        }
    }

    fn cfg() -> Config {
        crate::config::parse_config_toml(
            r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
"#,
        )
        .unwrap()
    }

    #[test]
    fn classifies_from_output_proof_labels_and_check_only_scratch() {
        let cfg = cfg();
        assert_eq!(
            classify(&cfg, &task("t", "atr:test", "reply", "git", false)),
            TaskSlot::Testing
        );
        assert_eq!(
            classify(&cfg, &task("mhost-ab12cd34-ios", "", "reply", "git", false)),
            TaskSlot::Testing
        );
        assert_eq!(
            classify(&cfg, &task("proof-run", "", "reply", "git", true)),
            TaskSlot::Testing,
            "check-only on a real workspace runs tests"
        );
        assert_eq!(
            classify(&cfg, &task("scratch-capacity", "", "reply", "git", true)),
            TaskSlot::Research,
            "check-only scratch is light research"
        );
        assert_eq!(
            classify(&cfg, &task("code", "atr:code", "pr", "git", false)),
            TaskSlot::Coding
        );
        assert_eq!(
            classify(&cfg, &task("plain", "", "reply", "git", false)),
            TaskSlot::Coding
        );
        assert_eq!(
            classify(&cfg, &task("notes", "atr:research", "pr", "git", false)),
            TaskSlot::Coding,
            "research that builds counts as coding"
        );
        assert_eq!(
            classify(&cfg, &task("notes", "research", "reply", "git", true)),
            TaskSlot::Testing,
            "research that runs tests on a repo counts as testing"
        );
        assert_eq!(
            classify(&cfg, &task("ask", "research", "text", "none", false)),
            TaskSlot::Research
        );
        assert_eq!(
            classify(&cfg, &task("cli-default", "", "reply", "git", false)),
            TaskSlot::Exempt
        );
        let mut reflect = task("x-reflect", "", "reply", "git", false);
        reflect.role = crate::lessons::REFLECT_ROLE.into();
        assert_eq!(classify(&cfg, &reflect), TaskSlot::Exempt);
    }

    #[test]
    fn testing_blocks_a_second_testing_task() {
        let host = host(3, 1, 3, 3);
        let counts = SlotCounts {
            testing: 1,
            coding: 0,
            research: 0,
        };
        let reason = wait_reason(&host, TaskSlot::Testing, &counts).unwrap();
        assert_eq!(reason, "testing slot full (1/1)");
        assert_eq!(wait_reason(&host, TaskSlot::Coding, &counts), None);
        assert_eq!(wait_reason(&host, TaskSlot::Research, &counts), None);
    }

    #[test]
    fn coding_fills_to_three() {
        let host = host(3, 1, 3, 3);
        let open = SlotCounts {
            testing: 0,
            coding: 2,
            research: 0,
        };
        assert_eq!(wait_reason(&host, TaskSlot::Coding, &open), None);
        let full = SlotCounts {
            testing: 0,
            coding: 3,
            research: 0,
        };
        assert_eq!(
            wait_reason(&host, TaskSlot::Coding, &full).as_deref(),
            Some("coding slot full (3/3)")
        );
        let mixed = SlotCounts {
            testing: 1,
            coding: 2,
            research: 0,
        };
        assert_eq!(
            wait_reason(&host, TaskSlot::Coding, &mixed).as_deref(),
            Some("total slot full (3/3)"),
            "1 testing + 2 coding fills max_total"
        );
        assert_eq!(
            wait_reason(&host, TaskSlot::Testing, &mixed).as_deref(),
            Some("testing slot full (1/1)")
        );
    }

    #[test]
    fn research_does_not_starve_when_heavy_slots_are_full() {
        let host = host(3, 1, 3, 3);
        let counts = SlotCounts {
            testing: 1,
            coding: 2,
            research: 2,
        };
        assert!(wait_reason(&host, TaskSlot::Coding, &counts).is_some());
        assert!(wait_reason(&host, TaskSlot::Testing, &counts).is_some());
        assert_eq!(
            wait_reason(&host, TaskSlot::Research, &counts),
            None,
            "research has its own cap and does not use max_total"
        );
        let research_full = SlotCounts {
            testing: 0,
            coding: 0,
            research: 3,
        };
        assert_eq!(
            wait_reason(&host, TaskSlot::Research, &research_full).as_deref(),
            Some("research slot full (3/3)")
        );
    }

    /// #508: with `[host] adaptive` open the total cap is the higher one,
    /// and the line says why; every other cap stays fixed.
    #[test]
    fn adaptive_raises_only_the_total_and_says_why() {
        let host = HostConfig {
            adaptive: true,
            max_total_adaptive: 6,
            ..host(3, 2, 3, 3)
        };
        let counts = SlotCounts {
            testing: 1,
            coding: 2,
            research: 0,
        };
        let open = crate::host::AdaptiveTotal {
            limit: 6,
            open: true,
            why: "load 0.15/core, 24.0 GB available".into(),
        };
        let caps = effective_host(&host, Some(&open));
        assert_eq!(caps.max_total, 6);
        assert_eq!((caps.max_coding, caps.max_testing), (host.max_coding, 2));
        assert_eq!(wait_reason(&caps, TaskSlot::Coding, &counts), None);
        assert_eq!(
            wait_reason(&host, TaskSlot::Coding, &counts).as_deref(),
            Some("total slot full (3/3)")
        );
        let line = counts.status_suffix(&caps, Some(&open)).unwrap();
        assert!(
            line.ends_with("total 3/6 (adaptive: load 0.15/core, 24.0 GB available)"),
            "{line}"
        );
        assert_eq!(caps.max_total, counts.to_json(&caps)["total"]["max"]);
        // Held: the fixed cap, and the reason.
        let held = crate::host::AdaptiveTotal {
            limit: 3,
            open: false,
            why: "held: memory pressure warn".into(),
        };
        let caps = effective_host(&host, Some(&held));
        assert_eq!(caps.max_total, 3);
        let line = counts.status_suffix(&caps, Some(&held)).unwrap();
        assert!(
            line.ends_with("total 3/3 (adaptive: held: memory pressure warn)"),
            "{line}"
        );
        // Off: the config as it is.
        assert_eq!(effective_host(&host, None).max_total, 3);
    }

    /// #508: a proof lane on the iOS or Android lane boots a simulator or
    /// emulator, so it is a heavy run next to the coding runs.
    #[test]
    fn a_device_lane_is_a_heavy_run() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        for key in ["app-repo-7-ios", "app-repo-7-android", "code-1"] {
            db.upsert_task_spec(
                key,
                "/repo",
                None,
                Some("git"),
                Some("pr"),
                None,
                Some("cli"),
            )
            .unwrap();
            db.start_run(key, "claude", "m").unwrap();
        }
        // A testing task that boots nothing: a plain check-only run.
        db.upsert_task_spec(
            "check-1",
            "/repo",
            None,
            Some("git"),
            Some("text"),
            None,
            Some("cli"),
        )
        .unwrap();
        db.set_check_only("check-1", true).unwrap();
        db.start_run("check-1", "claude", "m").unwrap();
        let holders = live_holders(&cfg, &db, std::iter::empty());
        assert_eq!(holders.testing.len(), 3, "{holders:?}");
        assert_eq!(
            holders.device,
            vec![
                "app-repo-7-android".to_string(),
                "app-repo-7-ios".to_string()
            ]
        );
        assert_eq!(holders.heavy(), 3, "1 coding + 2 device lanes");
        // The runner and verify cap build parallelism on the same count
        // `compute.build_jobs` publishes, device lanes included.
        assert_eq!(live_heavy(&cfg, &db), 3);
        let empty = crate::db::Db::open(&dir.path().join("e.db")).unwrap();
        assert_eq!(live_heavy(&cfg, &empty), 1, "the run being started");
        let ios = db.get_task("app-repo-7-ios").unwrap().unwrap();
        assert!(boots_device(&cfg, &ios));
        let check = db.get_task("check-1").unwrap().unwrap();
        assert!(!boots_device(&cfg, &check));
        let code = db.get_task("code-1").unwrap().unwrap();
        assert!(!boots_device(&cfg, &code));
    }

    #[test]
    fn unset_keys_keep_old_behaviour() {
        let host = host(0, 0, 0, 0);
        let counts = SlotCounts {
            testing: 4,
            coding: 6,
            research: 6,
        };
        assert_eq!(wait_reason(&host, TaskSlot::Testing, &counts), None);
        assert_eq!(wait_reason(&host, TaskSlot::Coding, &counts), None);
        assert_eq!(wait_reason(&host, TaskSlot::Research, &counts), None);
        assert!(counts.status_suffix(&host, None).is_none());
    }

    #[test]
    fn live_runs_count_toward_coding_and_leave_research_room() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg();
        cfg.host.max_total = 3;
        cfg.host.max_testing = 1;
        cfg.host.max_coding = 3;
        cfg.host.max_research = 3;
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        for i in 0..3 {
            let key = format!("code-{i}");
            db.upsert_task_spec(
                &key,
                "/repo",
                None,
                Some("git"),
                Some("pr"),
                None,
                Some("cli"),
            )
            .unwrap();
            db.start_run(&key, "claude", "m").unwrap();
        }
        db.upsert_task_spec(
            "ask",
            "",
            None,
            Some("none"),
            Some("text"),
            None,
            Some("cli"),
        )
        .unwrap();
        let counts = live_counts(&cfg, &db, std::iter::empty());
        assert_eq!(counts.coding, 3, "{counts:?}");
        assert_eq!(
            wait_reason(&cfg.host, TaskSlot::Coding, &counts).as_deref(),
            Some("coding slot full (3/3)")
        );
        let ask = db.get_task("ask").unwrap().unwrap();
        assert_eq!(classify(&cfg, &ask), TaskSlot::Research);
        assert_eq!(wait_reason(&cfg.host, TaskSlot::Research, &counts), None);
        let suffix = counts.status_suffix(&cfg.host, None).unwrap();
        assert!(suffix.contains("coding 3/3"), "{suffix}");
        assert!(suffix.contains("research 0/3"), "{suffix}");
    }

    #[test]
    fn caps_read_config_and_worker_status_and_name_what_is_off() {
        assert!(Caps::of(&HostConfig::default()).none_set());
        let mut h = host(3, 1, 3, 3);
        let caps = Caps::of(&h);
        assert!(!caps.none_set());
        assert_eq!(
            caps.summary(),
            "testing 1, coding 3, research 3, total 3, heavy off"
        );
        h.max_heavy = 2;
        assert!(Caps::of(&h).summary().ends_with("heavy 2"));
        // Only the heavy cap set still counts as "a cap is set".
        let only_heavy = HostConfig {
            max_heavy: 2,
            ..HostConfig::default()
        };
        assert!(!Caps::of(&only_heavy).none_set());

        // A worker that does not report `slots` is unknown, not "no caps".
        assert_eq!(
            Caps::from_status_host(&serde_json::json!({"waiting": false})),
            None
        );
        let unset = serde_json::json!({
            "slots": {
                "testing": {"inflight": 0, "max": 0},
                "coding": {"inflight": 2, "max": 0},
                "research": {"inflight": 0, "max": 0},
                "total": {"inflight": 2, "max": 0},
            },
            "heavy": {"atr": 2, "external": 0, "max": 0},
        });
        assert!(Caps::from_status_host(&unset).unwrap().none_set());
        let set = serde_json::json!({
            "slots": {
                "testing": {"inflight": 0, "max": 1},
                "coding": {"inflight": 2, "max": 3},
                "research": {"inflight": 0, "max": 3},
                "total": {"inflight": 2, "max": 3},
            },
            "heavy": {"atr": 2, "external": 0, "max": 3},
        });
        assert_eq!(
            Caps::from_status_host(&set).unwrap(),
            Caps {
                testing: 1,
                coding: 3,
                research: 3,
                total: 3,
                heavy: 3
            }
        );
    }

    #[test]
    fn status_room_treats_missing_and_zero_max_as_unlimited() {
        assert_eq!(room_from_status_slots(None), SlotRoom::unlimited());
        let open = serde_json::json!({
            "testing": {"inflight": 4, "max": 0},
            "coding": {"inflight": 4, "max": 0},
            "research": {"inflight": 4, "max": 0},
            "total": {"inflight": 4, "max": 0},
        });
        assert_eq!(room_from_status_slots(Some(&open)), SlotRoom::unlimited());
        assert!(format_status_slots(&open).is_none());
        let capped = serde_json::json!({
            "testing": {"inflight": 1, "max": 1},
            "coding": {"inflight": 2, "max": 3},
            "research": {"inflight": 0, "max": 3},
            "total": {"inflight": 3, "max": 3},
        });
        let room = room_from_status_slots(Some(&capped));
        assert!(!room.fits(SlotNeed::Testing, 1));
        assert!(!room.fits(SlotNeed::Coding, 1), "total is full");
        assert!(room.fits(SlotNeed::Research, 1));
        let text = format_status_slots(&capped).unwrap();
        assert!(text.contains("testing 1/1"), "{text}");
        assert!(text.contains("total 3/3"), "{text}");
    }

    /// #249: the plain reason names who is in the way.
    #[test]
    fn slot_wait_names_the_cap_the_count_and_the_holders() {
        let mut host = HostConfig {
            max_testing: 1,
            ..HostConfig::default()
        };
        let keys = |list: &[&str]| list.iter().map(|k| k.to_string()).collect::<Vec<_>>();
        let mut holders = SlotHolders {
            testing: keys(&["reh-alpha-40-ios"]),
            ..SlotHolders::default()
        };
        let w = slot_wait(&host, TaskSlot::Testing, &holders).unwrap();
        assert_eq!(
            w.reason(),
            "waiting for a testing slot: 1 of 1 in use by reh-alpha-40-ios"
        );
        assert_eq!(w.setting(), "[host] max_testing = 1");
        // Same cap, the count-only short form.
        assert_eq!(
            wait_reason(&host, TaskSlot::Testing, &holders.counts()).as_deref(),
            Some("testing slot full (1/1)")
        );
        // Other classes are not behind the testing cap.
        assert_eq!(slot_wait(&host, TaskSlot::Coding, &holders), None);
        assert_eq!(slot_wait(&host, TaskSlot::Research, &holders), None);
        assert_eq!(slot_wait(&host, TaskSlot::Exempt, &holders), None);

        // More holders than fit: the first three, then how many more.
        host.max_coding = 5;
        holders.coding = keys(&["c1", "c2", "c3", "c4", "c5"]);
        let w = slot_wait(&host, TaskSlot::Coding, &holders).unwrap();
        assert_eq!(
            w.reason(),
            "waiting for a coding slot: 5 of 5 in use by c1, c2, c3 and 2 more"
        );
        assert_eq!(w.setting(), "[host] max_coding = 5");

        // `max_total` is testing plus coding, named only when the class cap has room.
        let host = HostConfig {
            max_total: 2,
            ..HostConfig::default()
        };
        let holders = SlotHolders {
            testing: keys(&["t-ios"]),
            coding: keys(&["code-1"]),
            research: keys(&["r1"]),
            device: keys(&["t-ios"]),
        };
        let w = slot_wait(&host, TaskSlot::Testing, &holders).unwrap();
        assert_eq!(
            w.reason(),
            "waiting for a testing or coding slot: 2 of 2 in use by code-1, t-ios"
        );
        assert_eq!(w.setting(), "[host] max_total = 2");
        assert_eq!(slot_wait(&host, TaskSlot::Research, &holders), None);

        // Research has its own cap.
        let host = HostConfig {
            max_research: 1,
            ..HostConfig::default()
        };
        assert_eq!(
            slot_wait(&host, TaskSlot::Research, &holders)
                .unwrap()
                .reason(),
            "waiting for a research slot: 1 of 1 in use by r1"
        );
    }
}

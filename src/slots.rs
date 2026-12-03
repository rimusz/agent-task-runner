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
//! 5. **Coding** — label `atr:code`, or any other git/dir task (reviews and
//!    unlabelled coding work).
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

    /// Human fragment for `atr status` when any cap is set.
    pub fn status_suffix(self, host: &HostConfig) -> Option<String> {
        if host.max_testing == 0
            && host.max_coding == 0
            && host.max_research == 0
            && host.max_total == 0
        {
            return None;
        }
        Some(format!(
            "slots testing {}, coding {}, research {}, total {}",
            pair(self.testing, host.max_testing),
            pair(self.coding, host.max_coding),
            pair(self.research, host.max_research),
            pair(self.total(), host.max_total),
        ))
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
    if exempt(task) {
        return TaskSlot::Exempt;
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

fn exempt(task: &Task) -> bool {
    crate::tui::is_tui_key(&task.key)
        || crate::telegram::is_assistant_key(&task.key)
        || task.role == "reflect"
        || task.role == "plan"
}

pub(crate) fn is_proof_lane(cfg: &Config, task: &Task) -> bool {
    !exempt(task) && (proof_label(cfg, task) || crate::hub::is_proof_key(&task.key))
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

pub fn live_counts<'a>(
    cfg: &Config,
    db: &Db,
    inflight_keys: impl IntoIterator<Item = &'a str>,
) -> SlotCounts {
    let mut keys = HashSet::new();
    for key in inflight_keys {
        keys.insert(key.to_string());
    }
    if let Ok(runs) = db.live_open_runs(None) {
        for run in runs {
            keys.insert(run.task_key);
        }
    }
    let mut counts = SlotCounts::default();
    for key in keys {
        let Ok(Some(task)) = db.get_task(&key) else {
            continue;
        };
        match classify(cfg, &task) {
            TaskSlot::Testing => counts.testing += 1,
            TaskSlot::Coding => counts.coding += 1,
            TaskSlot::Research => counts.research += 1,
            TaskSlot::Exempt => {}
        }
    }
    counts
}

/// `None` means the task may start. A reason means it stays queued.
pub fn wait_reason(host: &HostConfig, slot: TaskSlot, counts: &SlotCounts) -> Option<String> {
    match slot {
        TaskSlot::Exempt => None,
        TaskSlot::Testing => full("testing", counts.testing, host.max_testing)
            .or_else(|| full("total", counts.total(), host.max_total)),
        TaskSlot::Coding => full("coding", counts.coding, host.max_coding)
            .or_else(|| full("total", counts.total(), host.max_total)),
        TaskSlot::Research => full("research", counts.research, host.max_research),
    }
}

fn full(name: &str, used: u32, max: u32) -> Option<String> {
    if max > 0 && used >= max {
        Some(format!("{name} slot full ({used}/{max})"))
    } else {
        None
    }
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

/// Count one hub lane the worker has not started yet against its free room.
pub fn reserve_kind(room: &mut SlotRoom, kind: &str) {
    let sub = |n: &mut u32| *n = n.saturating_sub(1);
    match kind {
        "proof" => {
            sub(&mut room.testing);
            sub(&mut room.total);
        }
        "research" => sub(&mut room.research),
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
            classify(&cfg, &task("mini-ab12cd34-ios", "", "reply", "git", false)),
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
        reflect.role = "reflect".into();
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
        assert!(counts.status_suffix(&host).is_none());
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
        let suffix = counts.status_suffix(&cfg.host).unwrap();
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
}

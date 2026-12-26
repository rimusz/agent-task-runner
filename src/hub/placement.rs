//! Compute-aware placement (#185). Pure, except the last-decision memo that
//! `/status` and the dashboard read.
//!
//! Each worker reports its live compute on `/status` (`host.compute`,
//! `host.limits`, `host.heavy`). Before the hub assigns a task it projects
//! every candidate's load per core and free memory after adding the task's
//! estimated cost (`[hub.cost]`) plus the lanes the hub handed it that have
//! not started yet. A worker that would go over its limits is skipped with a
//! reason; the rest are ranked by headroom. A worker that reports no compute
//! (older atr) is not projected and keeps today's behaviour.

use super::policy::{Avail, LaneGap, WorkerView};
use crate::hub_config::{HubConfig, IntakeKind, TaskCost, TaskCosts, LANES};
use crate::slots::SlotNeed;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// What one worker reported about its compute. Integers so views stay `Eq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Compute {
    pub cores: u32,
    /// 1-minute load × 1000.
    pub load_milli: u64,
    pub available_mb: Option<u64>,
    pub total_mb: Option<u64>,
    /// The worker's own `[host] max_load` × 1000 (`None` when gating is off
    /// or not reported: the hub's `placement_max_load` applies).
    pub max_load_milli: Option<u64>,
    pub min_memory_mb: u64,
    pub min_free_pct: u8,
    /// Heavy runs now: atr coding runs plus external markers.
    pub heavy_used: u32,
    pub max_heavy: u32,
}

impl Compute {
    /// `13.1 of 48 GB available (27%)`, or `13.1 GB available` from a worker that does not
    /// report its installed RAM (#484). `None` when memory is not reported.
    pub fn memory_text(&self) -> Option<String> {
        self.available_mb
            .map(|a| crate::host::memory_free_text(a, self.total_mb))
    }
}

/// Lanes handed to a worker that it has not started yet, per kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pending {
    pub coding: u32,
    pub proof: u32,
    pub research: u32,
}

impl Pending {
    pub fn add_kind(&mut self, kind: &str) {
        match kind {
            "proof" => self.proof += 1,
            // A review lane is as light as research (#356).
            "research" | "review" => self.research += 1,
            _ => self.coding += 1,
        }
    }

    fn cost(&self, costs: &TaskCosts) -> (f64, u64) {
        let parts = [
            (self.coding, costs.coding),
            (self.proof, costs.proof),
            (self.research, costs.research),
        ];
        parts.iter().fold((0.0, 0), |(c, m), (n, cost)| {
            (
                c + cost.cores * *n as f64,
                m + cost.memory_mb.saturating_mul(*n as u64),
            )
        })
    }
}

const MEMORY_UNKNOWN: u64 = u64::MAX;

/// Read `host.compute` / `host.limits` / `host.heavy` from a worker `/status`.
/// Older workers report only `host.load` / `host.cores`; those still project
/// CPU. `None` when the worker reports neither.
pub fn compute_from_status(st: &Value) -> Option<Compute> {
    let host = st.get("host")?;
    let num = |a: &str, b: &str| {
        host.pointer(a)
            .and_then(|v| v.as_f64())
            .or_else(|| host.pointer(b).and_then(|v| v.as_f64()))
    };
    let cores = num("/compute/cores", "/cores")? as u32;
    let load = num("/compute/load1", "/load")?;
    if !load.is_finite() || load < 0.0 {
        return None;
    }
    let u = |p: &str| host.pointer(p).and_then(|v| v.as_u64());
    let available_mb = u("/compute/available_memory_mb")
        .or_else(|| u("/available_memory_mb"))
        .filter(|m| *m != MEMORY_UNKNOWN);
    let limits_on = host
        .pointer("/limits/enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let max_load_milli = if limits_on {
        host.pointer("/limits/max_load")
            .and_then(|v| v.as_f64())
            .filter(|l| l.is_finite() && *l > 0.0)
            .map(|l| (l * 1000.0).round() as u64)
    } else {
        None
    };
    let heavy_used = (u("/heavy/atr").unwrap_or(0) + u("/heavy/external").unwrap_or(0)) as u32;
    Some(Compute {
        cores: cores.max(1),
        load_milli: (load * 1000.0).round() as u64,
        available_mb,
        total_mb: u("/compute/total_memory_mb")
            .or_else(|| u("/total_memory_mb"))
            .filter(|m| *m > 0),
        max_load_milli,
        min_memory_mb: if limits_on {
            u("/limits/min_memory_mb").unwrap_or(0)
        } else {
            0
        },
        min_free_pct: if limits_on {
            u("/limits/min_memory_free_pct").unwrap_or(0).min(100) as u8
        } else {
            0
        },
        heavy_used,
        max_heavy: u("/limits/max_heavy").unwrap_or(0) as u32,
    })
}

/// Projected state after placing `n` tasks of `cost` on a worker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Projection {
    pub load_per_core: f64,
    /// `0.0..=1.0`: the smaller of CPU and memory headroom.
    pub headroom: f64,
}

/// `Err(reason)` when the worker would go over a limit.
pub fn project(
    c: &Compute,
    cost: TaskCost,
    n: u32,
    pending: &Pending,
    costs: &TaskCosts,
    heavy: bool,
    fallback_max_load: f64,
) -> Result<Projection, String> {
    let cores = c.cores.max(1) as f64;
    let (pend_cores, pend_mem) = pending.cost(costs);
    let load = c.load_milli as f64 / 1000.0 + pend_cores + cost.cores * n as f64;
    let per_core = load / cores;
    let max_load = c
        .max_load_milli
        .map(|m| m as f64 / 1000.0)
        .unwrap_or(fallback_max_load);
    if max_load > 0.0 && per_core > max_load + 1e-9 {
        return Err(format!("projected load {per_core:.2}/core > {max_load:.2}"));
    }
    let cpu_h = if max_load > 0.0 {
        1.0 - per_core / max_load
    } else {
        1.0 - per_core.min(1.0)
    };
    let mut mem_h = 1.0;
    if let Some(avail) = c.available_mb {
        let after = avail as i64 - pend_mem as i64 - (cost.memory_mb * n as u64) as i64;
        if c.min_memory_mb > 0 && after < c.min_memory_mb as i64 {
            return Err(format!(
                "projected memory {} MiB < {} MiB",
                after.max(0),
                c.min_memory_mb
            ));
        }
        if let Some(total) = c.total_mb {
            let pct = after.max(0) * 100 / total as i64;
            if c.min_free_pct > 0 && pct < c.min_free_pct as i64 {
                return Err(format!(
                    "projected available memory {pct}% < {}%",
                    c.min_free_pct
                ));
            }
            mem_h = after.max(0) as f64 / total as f64;
        } else if after < 0 {
            return Err("projected memory below 0 MiB".into());
        }
    }
    // Handed-over heavy work not started yet: coding, and proof lanes that
    // boot a simulator or emulator (#508), as the worker counts them.
    let pending_heavy = pending.coding + pending.proof;
    if heavy && c.max_heavy > 0 && c.heavy_used + pending_heavy + n > c.max_heavy {
        return Err(format!(
            "heavy runs full ({}/{})",
            c.heavy_used + pending_heavy,
            c.max_heavy
        ));
    }
    Ok(Projection {
        load_per_core: per_core,
        headroom: cpu_h.min(mem_h).clamp(0.0, 1.0),
    })
}

/// Headroom as a rank key: 5% buckets, so near ties fall back to the
/// existing tie-breakers (fewer running tasks, then config order).
fn bucket(h: f64) -> i64 {
    (h * 20.0).floor() as i64
}

/// Apply allowed-worker sets and projected limits to `views` for one task of
/// `kind` from `repo`. A worker that fails becomes `Blocked(reason)`; the rest
/// get a `headroom` rank. `names[i]` is the worker behind `views[i]`.
pub fn constrain(
    views: &mut [WorkerView],
    names: &[&str],
    repo: &str,
    kind: &IntakeKind,
    hub: &HubConfig,
) {
    let kind_s = kind_str(kind);
    let allowed = hub.allowed_for(repo, kind_s);
    for (i, v) in views.iter_mut().enumerate() {
        let name = names.get(i).copied().unwrap_or("");
        // Before anything else, also for a worker that is already out
        // (draining, GitHub intake off, unreachable): a worker this repo may
        // never use is not why the task waits, whatever state it is in (#253).
        if let Some(a) = &allowed {
            if !a.iter().any(|w| w == name) {
                v.avail = Avail::Blocked(format!("{NOT_ALLOWED}{repo} {kind_s}"));
                continue;
            }
        }
        if matches!(v.avail, Avail::Blocked(_)) {
            continue;
        }
        if !hub.placement {
            continue;
        }
        let Some(c) = v.compute else {
            continue;
        };
        let cost = hub.costs.for_kind(kind);
        // A proof lane boots a simulator or emulator: heavy on the worker too.
        let heavy = matches!(kind, IntakeKind::Coding | IntakeKind::Proof);
        match project(
            &c,
            cost,
            1,
            &v.pending,
            &hub.costs,
            heavy,
            hub.placement_max_load,
        ) {
            Err(r) => v.avail = Avail::Blocked(r),
            Ok(p) => {
                v.headroom = bucket(p.headroom);
                // Proof and review put both lanes on one worker when it fits two.
                if matches!(kind, IntakeKind::Proof | IntakeKind::Review) {
                    let two = project(
                        &c,
                        cost,
                        2,
                        &v.pending,
                        &hub.costs,
                        heavy,
                        hub.placement_max_load,
                    );
                    v.fits_two = two.is_ok();
                    v.two_why = two.err().unwrap_or_default();
                }
            }
        }
    }
}

pub fn kind_str(kind: &IntakeKind) -> &'static str {
    match kind {
        IntakeKind::Coding => "coding",
        IntakeKind::Proof => "proof",
        IntakeKind::Research => "research",
        IntakeKind::Review => "review",
    }
}

pub fn kind_from_lane(kind: &str) -> IntakeKind {
    match kind {
        "proof" => IntakeKind::Proof,
        "research" => IntakeKind::Research,
        "review" => IntakeKind::Review,
        _ => IntakeKind::Coding,
    }
}

/// How a worker that `[hub.allowed_workers]` keeps off a repo is marked.
const NOT_ALLOWED: &str = "not allowed for ";

/// True for a worker [`constrain`] took out because `[hub.allowed_workers]`
/// keeps it off the repo.
pub fn is_not_allowed(avail: &Avail) -> bool {
    matches!(avail, Avail::Blocked(r) if r.starts_with(NOT_ALLOWED))
}

/// The states the hub's own config puts a worker in. They hold until an
/// operator ends them, and a wait reason always names them (#306).
const OPERATOR_STATES: [&str; 2] = ["disabled", "draining"];

/// The reason of a worker that would not start the task whatever state it is
/// in: `gap` is why (it has no `[[repo]]` for the repo, or does not watch its
/// label there).
///
/// A state that passes (over a limit, GitHub intake off, outside its hours)
/// gives way to `gap`, so a line never reads as if waiting ended it (#253).
/// A worker the operator took out keeps its state in front, `draining (does
/// not watch atr:rhost:ios on owner/repo)`: `draining` is what the worker
/// list and the dashboard show for that machine, and the reason must not
/// contradict them (#306).
pub fn with_gap(avail: &Avail, gap: String) -> String {
    match avail {
        Avail::Blocked(state) if OPERATOR_STATES.contains(&state.as_str()) => {
            format!("{state} ({gap})")
        }
        _ => gap,
    }
}

/// One reason for a worker that watches neither proof lane label:
/// `does not watch atr:m1:ios or atr:m1:android on owner/repo` when the two
/// gaps differ only in the label, else the first (`has no [[repo]] for …`
/// is the same text for both). Two missing GitHub labels (#369) read
/// `labels atr:m1:ios and atr:m1:android do not exist on owner/repo`.
pub fn both_gaps(ios: &str, android: &str) -> String {
    const LEAD: &str = "does not watch ";
    let watch = |s: &str| {
        s.strip_prefix(LEAD)
            .and_then(|r| r.split_once(" on "))
            .map(|(label, repo)| (label.to_string(), repo.to_string()))
    };
    let missing = |s: &str| {
        s.strip_prefix("label ")
            .and_then(|r| r.split_once(" does not exist on "))
            .map(|(label, repo)| (label.to_string(), repo.to_string()))
    };
    if let (Some((a, repo)), Some((b, repo_b))) = (watch(ios), watch(android)) {
        if repo == repo_b && a != b {
            return format!("{LEAD}{a} or {b} on {repo}");
        }
    }
    if let (Some((a, repo)), Some((b, repo_b))) = (missing(ios), missing(android)) {
        if repo == repo_b && a != b {
            return format!("labels {a} and {b} do not exist on {repo}");
        }
    }
    ios.to_string()
}

/// `0 of 2 free`, with the lanes the hub handed over that the worker has not
/// started yet: they hold a slot the worker's own count does not show.
fn free_of(room: u32, max: u32, total: bool, handed: u32) -> String {
    let mut s = if max == u32::MAX {
        format!("{room} free")
    } else {
        format!("{room} of {max} free")
    };
    if total {
        s.push_str(" in total");
    }
    if handed > 0 {
        s.push_str(&format!(", {handed} handed over and not started yet"));
    }
    s
}

/// The task cap that leaves no room for `n` more tasks of `need` on this
/// worker, with its numbers: `no free testing slot (0 of 1 free)`. `None`
/// when they fit. Research does not use the total cap.
fn slot_why(v: &WorkerView, need: SlotNeed, n: u32) -> Option<String> {
    let p = &v.pending;
    let (name, room, max, handed) = match need {
        SlotNeed::Testing => ("testing", v.slots.testing, v.slot_max.testing, p.proof),
        SlotNeed::Coding => ("coding", v.slots.coding, v.slot_max.coding, p.coding),
        SlotNeed::Research => (
            "research",
            v.slots.research,
            v.slot_max.research,
            p.research,
        ),
    };
    let one = |text: String| {
        if n > 1 {
            // Asked for two proof lanes: one may still fit.
            format!("room for one proof lane only ({text})")
        } else {
            text
        }
    };
    if room < n {
        let free = free_of(room, max, false, handed);
        return Some(if n > 1 && room > 0 {
            one(format!("{name} slots: {free}"))
        } else {
            format!("no free {name} slot ({free})")
        });
    }
    if need != SlotNeed::Research && v.slots.total < n {
        let free = free_of(v.slots.total, v.slot_max.total, true, p.proof + p.coding);
        return Some(if n > 1 && v.slots.total > 0 {
            one(format!("slots: {free}"))
        } else {
            format!("no free slot ({free})")
        });
    }
    None
}

/// How a coding-only worker (`[[worker]] proof = false`, #466) reads in a
/// proof's wait reason.
pub const PROOF_OFF: &str = "coding only (proof = false), takes no proof lane";

/// Why this worker takes no lane of one platform: `needs android, this
/// worker has none`.
fn lane_why(lane: &str, gap: Option<&LaneGap>) -> String {
    match gap {
        Some(LaneGap::ProofOff) => PROOF_OFF.to_string(),
        Some(LaneGap::NotReported) => format!("needs {lane}, this worker has none"),
        Some(LaneGap::NotConfigured) => {
            format!("needs {lane}, which is not in this worker's capabilities")
        }
        Some(LaneGap::Unwatched(why)) => why.clone(),
        None => format!("takes no {lane} lane"),
    }
}

/// How a worker reads that is free and still was not given the task. No
/// rule of [`super::policy::decide`] leaves such a worker out, so this is
/// not expected to show.
const NOT_CHOSEN: &str = "not chosen";

/// Why a worker that is up takes neither proof lane, or not the one the
/// proof still needs a worker for (#306). A proof needs an iOS lane and an
/// Android lane, on one worker or on two; a worker that is idle with free
/// slots can still be no help when it lacks the platform nobody else has.
fn proof_why(v: &WorkerView) -> String {
    let gaps: Vec<usize> = (0..LANES.len())
        .filter(|i| !v.can(Some(LANES[*i])))
        .collect();
    let gap = |i: usize| v.lane_gap[i].as_ref();
    match gaps[..] {
        [] => slot_why(v, SlotNeed::Testing, 1)
            .or_else(|| slot_why(v, SlotNeed::Testing, 2))
            .or_else(|| {
                (!v.fits_two).then(|| {
                    if v.two_why.is_empty() {
                        "room for one proof lane only".to_string()
                    } else {
                        format!("room for one proof lane only (both: {})", v.two_why)
                    }
                })
            })
            .unwrap_or_else(|| NOT_CHOSEN.to_string()),
        [i] => {
            // It could take the other lane: say so when it has no room for
            // that one either.
            let lane = lane_why(LANES[i], gap(i));
            match slot_why(v, SlotNeed::Testing, 1) {
                Some(slot) => format!("{lane}, and {slot}"),
                None => lane,
            }
        }
        _ => match (gap(0), gap(1)) {
            (Some(LaneGap::ProofOff), _) | (_, Some(LaneGap::ProofOff)) => PROOF_OFF.to_string(),
            (Some(LaneGap::NotReported), Some(LaneGap::NotReported)) => {
                "needs ios and android, this worker has neither".to_string()
            }
            (Some(LaneGap::NotConfigured), Some(LaneGap::NotConfigured)) => {
                "needs ios and android, neither is in this worker's capabilities".to_string()
            }
            (Some(LaneGap::Unwatched(a)), Some(LaneGap::Unwatched(b))) => both_gaps(a, b),
            (a, b) => format!("{} and {}", lane_why(LANES[0], a), lane_why(LANES[1], b)),
        },
    }
}

/// Why one worker does not take a task of `kind` now, as
/// [`super::policy::decide`] sees it (#306).
///
/// A worker that is out says its state. A worker that is up says the one
/// condition of `decide` it fails, with the numbers: a platform it does not
/// have, a full task cap, a lane it runs. `busy (coding)` is the reason only
/// for coding work (a proof lane and research go to a worker that codes), and
/// `busy (proof lane)` is not a reason for research (it runs beside a proof).
fn worker_why(v: &WorkerView, kind: &IntakeKind) -> String {
    match (&v.avail, kind) {
        (Avail::Blocked(r), _) => r.clone(),
        (Avail::ProofBusy, IntakeKind::Coding | IntakeKind::Proof) => "busy (proof lane)".into(),
        (Avail::CodingBusy, IntakeKind::Coding) => "busy (coding)".into(),
        (_, IntakeKind::Coding) => {
            slot_why(v, SlotNeed::Coding, 1).unwrap_or_else(|| NOT_CHOSEN.into())
        }
        (_, IntakeKind::Research) => {
            slot_why(v, SlotNeed::Research, 1).unwrap_or_else(|| NOT_CHOSEN.into())
        }
        // A review takes two lanes: on this worker alone, or with another.
        (_, IntakeKind::Review) => slot_why(v, SlotNeed::Research, 1)
            .or_else(|| {
                slot_why(v, SlotNeed::Research, 2).map(|why| {
                    format!(
                        "{}; needs a second worker",
                        why.replace("one proof lane only", "one review lane only")
                    )
                })
            })
            .or_else(|| {
                (!v.fits_two).then(|| {
                    format!(
                        "room for one review lane only ({}); needs a second worker",
                        if v.two_why.is_empty() {
                            "load"
                        } else {
                            v.two_why.as_str()
                        }
                    )
                })
            })
            .unwrap_or_else(|| NOT_CHOSEN.into()),
        (_, IntakeKind::Proof) => proof_why(v),
    }
}

/// `no worker under limits (mhost: projected load 1.10/core > 0.85; mbp: …)`
/// for a task of `kind`.
///
/// Only the workers that may take the task are listed, each with its own
/// reason ([`worker_why`]): those are what it waits for. Workers
/// `[hub.allowed_workers]` keeps off the repo follow in one closing part,
/// `not allowed for owner/repo coding: a, b`, so their passing state
/// (draining, busy) never reads as the cause (#253).
pub fn wait_reason(views: &[WorkerView], names: &[&str], kind: &IntakeKind) -> String {
    if views.is_empty() {
        return "no worker under limits (no workers)".into();
    }
    let mut parts: Vec<String> = Vec::new();
    // "not allowed for owner/repo kind" -> the workers it holds off.
    let mut not_allowed: Vec<(&str, Vec<&str>)> = Vec::new();
    for (i, v) in views.iter().enumerate() {
        let name = names.get(i).copied().unwrap_or("?");
        if let Avail::Blocked(r) = &v.avail {
            if is_not_allowed(&v.avail) {
                match not_allowed.iter_mut().find(|(k, _)| *k == r.as_str()) {
                    Some((_, ws)) => ws.push(name),
                    None => not_allowed.push((r.as_str(), vec![name])),
                }
                continue;
            }
        }
        parts.push(format!("{name}: {}", worker_why(v, kind)));
    }
    for (why, ws) in not_allowed {
        parts.push(format!("{why}: {}", ws.join(", ")));
    }
    format!("no worker under limits ({})", parts.join("; "))
}

/// One worker's placement facts for `/status` and the dashboard.
pub fn worker_json(w: &crate::hub_config::WorkerEntry, v: &WorkerView, hub: &HubConfig) -> Value {
    let (state, reason) = match &v.avail {
        Avail::Free => ("free", None),
        Avail::CodingBusy => ("coding_busy", None),
        Avail::ProofBusy => ("proof_busy", None),
        Avail::Blocked(r) => ("blocked", Some(r.clone())),
    };
    let compute = v.compute.map(|c| {
        let cores = c.cores.max(1) as f64;
        let max_load = c
            .max_load_milli
            .map(|m| m as f64 / 1000.0)
            .unwrap_or(hub.placement_max_load);
        json!({
            "cores": c.cores,
            "load_per_core": (c.load_milli as f64 / 1000.0 / cores * 100.0).round() / 100.0,
            "max_load": max_load,
            "available_memory_mb": c.available_mb,
            "total_memory_mb": c.total_mb,
            "heavy": c.heavy_used,
            "max_heavy": c.max_heavy,
            "coding_headroom": project(&c, hub.costs.coding, 1, &v.pending, &hub.costs, true, hub.placement_max_load)
                .map(|p| (p.headroom * 100.0).round() / 100.0)
                .ok(),
        })
    });
    json!({
        "name": w.name,
        "state": state,
        "reason": reason,
        "running": v.load,
        "compute": compute,
        // #466: `false` for a coding-only worker; `capabilities` is then empty.
        "proof": w.proof,
        "capabilities": w.capabilities,
        // #663: the soft per-platform preference (empty = none).
        "preferred_capabilities": w.preferred_capabilities,
    })
}

/// How a wait reason starts when workers are only busy or over their limits.
const UNDER_LIMITS: &str = "no worker under limits";

/// How a wait reason starts when waiting will not end it (#254): every worker
/// is out for a reason that needs a person (a setting, a label list, a drain,
/// a machine that is down).
pub const NO_TAKER: &str = "no worker can take it";

/// True for a reason a worker is out that does not pass by itself. Being
/// busy, over a load or memory limit, behind a runner lock, short on provider
/// quota or outside working hours all pass; these do not.
fn needs_a_person(reason: &str) -> bool {
    const EXACT: [&str; 6] = [
        "disabled",
        "draining",
        "unreachable",
        "GitHub auth failing",
        "GitHub intake off",
        "intake paused",
    ];
    const STARTS: [&str; 6] = [
        "not allowed for ",
        "has no [[repo]] for ",
        "its [[repo]] for ",
        "does not watch ",
        // `label atr:<name> does not exist on owner/repo` and the proof form
        // `labels … and … do not exist on …` (#369): only `gh label create`
        // ends it.
        "label ",
        "labels ",
    ];
    // `draining (does not watch …)`: see [`with_gap`].
    let operator = |r: &str| {
        OPERATOR_STATES
            .iter()
            .any(|s| r.strip_prefix(s).is_some_and(|rest| rest.starts_with(" (")))
    };
    EXACT.contains(&reason) || STARTS.iter().any(|p| reason.starts_with(p)) || operator(reason)
}

/// True when a worker is out for a reason that needs a person.
fn out_for_good(v: &WorkerView) -> bool {
    matches!(&v.avail, Avail::Blocked(r) if needs_a_person(r))
}

/// True when no worker could take a task of `kind` even with every machine
/// idle: what keeps each one out needs a person.
///
/// For coding and research that is every worker being out for such a
/// reason. A proof needs a worker for each platform, so it is also true when
/// one platform has no worker left: every worker is out for good or does not
/// have it (not configured, not reported by the worker, lane label not
/// watched), however free the others are (#306).
pub fn nobody_can_take(views: &[WorkerView], kind: &IntakeKind) -> bool {
    match kind {
        IntakeKind::Proof => LANES
            .iter()
            .any(|lane| views.iter().all(|v| out_for_good(v) || !v.can(Some(lane)))),
        _ => views.iter().all(out_for_good),
    }
}

/// [`wait_reason`], starting with [`NO_TAKER`] instead of "no worker under
/// limits" when [`nobody_can_take`] the task. `atr status`, `/status` and the
/// hub dashboard tell the two apart by that start.
pub fn wait_line(views: &[WorkerView], names: &[&str], kind: &IntakeKind) -> String {
    let why = wait_reason(views, names, kind);
    match why.strip_prefix(UNDER_LIMITS) {
        Some(rest) if nobody_can_take(views, kind) => format!("{NO_TAKER}{rest}"),
        _ => why,
    }
}

/// `atr status` lines for a `hub_placement` object.
pub fn status_lines(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let workers: Vec<String> = v
        .get("workers")
        .and_then(|w| w.as_array())
        .map(|a| {
            a.iter()
                .map(|w| {
                    let name = w.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                    let state = w.get("state").and_then(|x| x.as_str()).unwrap_or("?");
                    let mut s = format!("{name} {state}");
                    if w.get("proof").and_then(Value::as_bool) == Some(false) {
                        s.push_str(" coding-only");
                    }
                    if let Some(c) = w.get("compute").filter(|c| !c.is_null()) {
                        let lpc = c
                            .get("load_per_core")
                            .and_then(|x| x.as_f64())
                            .unwrap_or(0.0);
                        let max = c.get("max_load").and_then(|x| x.as_f64()).unwrap_or(0.0);
                        s.push_str(&format!(" load {lpc:.2}/{max:.2} per core"));
                        if let Some(h) = c.get("coding_headroom").and_then(|x| x.as_f64()) {
                            s.push_str(&format!(", headroom {h:.2}"));
                        }
                        if let Some(avail) = c.get("available_memory_mb").and_then(Value::as_u64) {
                            let total = c.get("total_memory_mb").and_then(Value::as_u64);
                            s.push_str(&format!(
                                ", {}",
                                crate::host::memory_free_text(avail, total)
                            ));
                        }
                    }
                    if let Some(r) = w.get("reason").and_then(|x| x.as_str()) {
                        s.push_str(&format!(" ({r})"));
                    }
                    s
                })
                .collect()
        })
        .unwrap_or_default();
    if !workers.is_empty() {
        out.push(format!("hub workers: {}", workers.join(" · ")));
    }
    if let Some(a) = v.get("waiting").and_then(|w| w.as_array()) {
        for w in a {
            out.push(format!(
                "hub waiting: {} — {}",
                w.get("issue").and_then(|x| x.as_str()).unwrap_or("?"),
                w.get("reason").and_then(|x| x.as_str()).unwrap_or("?")
            ));
        }
    }
    out
}

/// How long an unchanged wait stays out of the INFO log before the hub says
/// it again (#255).
pub const WAIT_REMIND: Duration = Duration::from_secs(600);

/// What the hub log says about one wait on this pass (#255).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitSay {
    /// First pass with a wait for this issue: INFO.
    Started,
    /// Same issue, another reason: INFO.
    Changed,
    /// Unchanged for another [`WAIT_REMIND`]: INFO, with how long this reason
    /// has held.
    Reminder(Duration),
    /// Said before and unchanged: DEBUG.
    Quiet,
}

/// One wait the hub log has already reported.
struct Said {
    reason: String,
    /// When this reason started.
    since: Instant,
    /// Last INFO line for it.
    last: Instant,
    /// Seen again since the last [`Memo::retain_waits`].
    fresh: bool,
}

#[derive(Default)]
struct MemoState {
    workers: Vec<Value>,
    /// `owner/repo#N` → reason.
    waiting: BTreeMap<String, String>,
    /// `owner/repo#N` → what the log last said about its wait.
    said: BTreeMap<String, Said>,
    /// Added to the clock, so a test can let ten minutes pass.
    #[cfg(test)]
    skew: Duration,
}

/// Process-local (or per-test) memo of the hub's last placement pass, read by
/// `/status` and the dashboard.
pub struct Memo {
    inner: Mutex<MemoState>,
}

impl Default for Memo {
    fn default() -> Self {
        Self::new()
    }
}

impl Memo {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(MemoState {
                workers: Vec::new(),
                waiting: BTreeMap::new(),
                said: BTreeMap::new(),
                #[cfg(test)]
                skew: Duration::ZERO,
            }),
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut MemoState) -> R) -> R {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    pub fn note_workers(&self, workers: Vec<Value>) {
        self.with_state(|m| m.workers = workers);
    }

    pub fn note_wait(&self, repo: &str, issue: i64, reason: &str) {
        self.with_state(|m| {
            m.waiting
                .insert(format!("{repo}#{issue}"), reason.to_string());
        });
    }

    pub fn clear_wait(&self, repo: &str, issue: i64) {
        self.with_state(|m| {
            let key = format!("{repo}#{issue}");
            m.waiting.remove(&key);
            m.said.remove(&key);
        });
    }

    /// Whether the log should say this wait now (#255). The hub meets the same
    /// wait on every intake poll; only its start, a change of reason and one
    /// reminder per [`WAIT_REMIND`] are worth an INFO line.
    pub fn say_wait(&self, repo: &str, issue: i64, reason: &str) -> WaitSay {
        #[cfg(test)]
        let now = Instant::now() + self.with_state(|m| m.skew);
        #[cfg(not(test))]
        let now = Instant::now();
        self.say_wait_at(repo, issue, reason, now)
    }

    /// Move this memo's clock forward.
    #[cfg(test)]
    pub fn advance(&self, by: Duration) {
        self.with_state(|m| m.skew += by);
    }

    /// [`Memo::say_wait`] with the clock passed in.
    pub fn say_wait_at(&self, repo: &str, issue: i64, reason: &str, now: Instant) -> WaitSay {
        self.with_state(|m| {
            let key = format!("{repo}#{issue}");
            let Some(e) = m.said.get_mut(&key) else {
                m.said.insert(
                    key,
                    Said {
                        reason: reason.to_string(),
                        since: now,
                        last: now,
                        fresh: true,
                    },
                );
                return WaitSay::Started;
            };
            e.fresh = true;
            if e.reason != reason {
                e.reason = reason.to_string();
                e.since = now;
                e.last = now;
                return WaitSay::Changed;
            }
            if now.saturating_duration_since(e.last) >= WAIT_REMIND {
                e.last = now;
                return WaitSay::Reminder(now.saturating_duration_since(e.since));
            }
            WaitSay::Quiet
        })
    }

    /// Drop waits for issues of a `watched` repo that the last intake pass no
    /// longer saw (claimed elsewhere, label removed, closed). A wait the log
    /// reported goes once a whole pass did not meet it again, so the next one
    /// for that issue is said as new.
    pub fn retain_waits(
        &self,
        watched: &std::collections::HashSet<String>,
        seen: &std::collections::HashSet<(String, i64)>,
    ) {
        self.with_state(|m| {
            m.waiting.retain(|k, _| {
                let Some((repo, n)) = k.rsplit_once('#') else {
                    return false;
                };
                if !watched.contains(repo) {
                    return true;
                }
                n.parse::<i64>()
                    .is_ok_and(|n| seen.contains(&(repo.to_string(), n)))
            });
            m.said.retain(|k, e| {
                let Some((repo, _)) = k.rsplit_once('#') else {
                    return false;
                };
                if !watched.contains(repo) {
                    return true;
                }
                std::mem::take(&mut e.fresh)
            });
        });
    }

    /// `/status` `hub_placement`: per-worker headroom and issues held by placement.
    pub fn status_json(&self) -> Value {
        self.with_state(|m| {
            json!({
                "workers": m.workers,
                "waiting": m
                    .waiting
                    .iter()
                    .map(|(k, v)| json!({"issue": k, "reason": v}))
                    .collect::<Vec<_>>(),
            })
        })
    }
}

static GLOBAL_MEMO: Memo = Memo::new();

/// Process-wide placement memo read by `/status` and the dashboard.
pub fn global() -> &'static Memo {
    &GLOBAL_MEMO
}

/// `/status` `hub_placement`: per-worker headroom and issues held by placement.
pub fn status_json() -> Value {
    global().status_json()
}

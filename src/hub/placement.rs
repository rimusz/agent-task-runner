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

use super::policy::{Avail, WorkerView};
use crate::hub_config::{HubConfig, IntakeKind, TaskCost, TaskCosts};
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
            "research" => self.research += 1,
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
        total_mb: u("/compute/total_memory_mb").filter(|m| *m > 0),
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
                    "projected memory free {pct}% < {}%",
                    c.min_free_pct
                ));
            }
            mem_h = after.max(0) as f64 / total as f64;
        } else if after < 0 {
            return Err("projected memory below 0 MiB".into());
        }
    }
    if heavy && c.max_heavy > 0 && c.heavy_used + pending.coding + n > c.max_heavy {
        return Err(format!(
            "heavy runs full ({}/{})",
            c.heavy_used + pending.coding,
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
        let heavy = matches!(kind, IntakeKind::Coding);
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
                if matches!(kind, IntakeKind::Proof) {
                    v.fits_two = project(
                        &c,
                        cost,
                        2,
                        &v.pending,
                        &hub.costs,
                        false,
                        hub.placement_max_load,
                    )
                    .is_ok();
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
    }
}

pub fn kind_from_lane(kind: &str) -> IntakeKind {
    match kind {
        "proof" => IntakeKind::Proof,
        "research" => IntakeKind::Research,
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

/// `no worker under limits (mini: projected load 1.10/core > 0.85; mbp: …)`.
///
/// Only the workers that may take the task are listed with their own reason:
/// those are what it waits for. Workers `[hub.allowed_workers]` keeps off the
/// repo follow in one closing part, `not allowed for owner/repo coding: a, b`,
/// so their passing state (draining, busy) never reads as the cause (#253).
pub fn wait_reason(views: &[WorkerView], names: &[&str]) -> String {
    if views.is_empty() {
        return "no worker under limits (no workers)".into();
    }
    let mut parts: Vec<String> = Vec::new();
    // "not allowed for owner/repo kind" -> the workers it holds off.
    let mut not_allowed: Vec<(&str, Vec<&str>)> = Vec::new();
    for (i, v) in views.iter().enumerate() {
        let name = names.get(i).copied().unwrap_or("?");
        let why = match &v.avail {
            Avail::Blocked(r) if is_not_allowed(&v.avail) => {
                match not_allowed.iter_mut().find(|(k, _)| *k == r.as_str()) {
                    Some((_, ws)) => ws.push(name),
                    None => not_allowed.push((r.as_str(), vec![name])),
                }
                continue;
            }
            Avail::Blocked(r) => r.clone(),
            Avail::ProofBusy => "busy (proof lane)".into(),
            Avail::CodingBusy => "busy (coding)".into(),
            Avail::Free => "no free slot or lane".into(),
        };
        parts.push(format!("{name}: {why}"));
    }
    for (why, ws) in not_allowed {
        parts.push(format!("{why}: {}", ws.join(", ")));
    }
    format!("no worker under limits ({})", parts.join("; "))
}

/// One worker's placement facts for `/status` and the dashboard.
pub fn worker_json(name: &str, v: &WorkerView, hub: &HubConfig) -> Value {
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
        "name": name,
        "state": state,
        "reason": reason,
        "running": v.load,
        "compute": compute,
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
    const STARTS: [&str; 4] = [
        "not allowed for ",
        "has no [[repo]] for ",
        "its [[repo]] for ",
        "does not watch ",
    ];
    EXACT.contains(&reason) || STARTS.iter().any(|p| reason.starts_with(p))
}

/// True when no worker could take the task even with every machine idle:
/// each one is out for a reason that needs a person.
pub fn nobody_can_take(views: &[WorkerView]) -> bool {
    views
        .iter()
        .all(|v| matches!(&v.avail, Avail::Blocked(r) if needs_a_person(r)))
}

/// [`wait_reason`], starting with [`NO_TAKER`] instead of "no worker under
/// limits" when [`nobody_can_take`] the task. `atr status`, `/status` and the
/// hub dashboard tell the two apart by that start.
pub fn wait_line(views: &[WorkerView], names: &[&str]) -> String {
    let why = wait_reason(views, names);
    match why.strip_prefix(UNDER_LIMITS) {
        Some(rest) if nobody_can_take(views) => format!("{NO_TAKER}{rest}"),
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

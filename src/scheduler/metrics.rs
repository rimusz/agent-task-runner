//! Counters and phase timings of the task runs this process made (#557).
//!
//! In memory only: they start at zero when the process starts and are not
//! written to the state db. `/status` reports them as `run_metrics`, so an
//! operator can see how many runs started, how many ended with an error, and
//! where a run's time goes (worktree, prompt, the CLI turn, checks).

use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A step of `run_claimed`, in the order a run goes through them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    /// Read the task and its messages, pick the model.
    Prepare,
    /// Resolve the repo, branch and pull request target; host preflight.
    Preflight,
    /// Take or create the task's worktree.
    Worktree,
    /// Finish the worktree: start commit, hardening, skills.
    Workspace,
    /// Open the run row and pick or fork the session.
    Session,
    /// Render the prompt.
    Prompt,
    /// The agent CLI turn, with its launch (simulator or emulator, proof
    /// build probes) and what an early end of the turn does (fail over,
    /// deliver).
    Cli,
    /// Usage, cost and cache bookkeeping.
    Usage,
    /// Post-run checks: noop, protected tests, verify.
    Checks,
    /// Act on the outcome: deliver, retry, fail over, notify.
    Outcome,
    /// Settle the task status and release what the run held.
    Finalize,
}

impl Phase {
    pub const ALL: [Phase; 11] = [
        Phase::Prepare,
        Phase::Preflight,
        Phase::Worktree,
        Phase::Workspace,
        Phase::Session,
        Phase::Prompt,
        Phase::Cli,
        Phase::Usage,
        Phase::Checks,
        Phase::Outcome,
        Phase::Finalize,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Phase::Prepare => "prepare",
            Phase::Preflight => "preflight",
            Phase::Worktree => "worktree",
            Phase::Workspace => "workspace",
            Phase::Session => "session",
            Phase::Prompt => "prompt",
            Phase::Cli => "cli",
            Phase::Usage => "usage",
            Phase::Checks => "checks",
            Phase::Outcome => "outcome",
            Phase::Finalize => "finalize",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PhaseStat {
    count: u64,
    total_ms: u64,
    max_ms: u64,
    last_ms: u64,
}

#[derive(Default)]
struct Detail {
    /// Runs started, ended without an error, ended with one. Kept under the
    /// same lock as the rest so `/status` reads one consistent snapshot.
    started: u64,
    finished: u64,
    failed: u64,
    phases: BTreeMap<Phase, PhaseStat>,
    /// Final outcome of each run that reached its post-run checks
    /// (`success`, `verify_failed`, `limit`, ...), by count.
    outcomes: BTreeMap<String, u64>,
    /// Runs started, by lane (`code`, `proof`, `review`, ...).
    lanes: BTreeMap<&'static str, u64>,
}

/// The run counters of this process. Lives in [`crate::app::RunState`].
pub struct RunMetrics {
    since: Timestamp,
    detail: Mutex<Detail>,
}

impl Default for RunMetrics {
    fn default() -> Self {
        Self {
            since: Timestamp::now(),
            detail: Mutex::new(Detail::default()),
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl RunMetrics {
    /// A run began (`run_claimed` was called for a claimed task).
    pub fn run_started(&self) {
        crate::util::lock_or_recover(&self.detail).started += 1;
    }

    /// The lane of a run that started, once the task was read.
    pub fn run_lane(&self, lane: &'static str) {
        let mut d = crate::util::lock_or_recover(&self.detail);
        *d.lanes.entry(lane).or_default() += 1;
    }

    /// A run ended. `ok` is true when it returned without an error: also a
    /// run that had nothing to do, or whose CLI was interrupted or cancelled.
    /// False when it returned an error or its task was aborted. A stop of
    /// `atr serve` can count a run either way, whichever comes first.
    pub fn run_ended(&self, ok: bool) {
        let mut d = crate::util::lock_or_recover(&self.detail);
        if ok {
            d.finished += 1;
        } else {
            d.failed += 1;
        }
    }

    /// The final outcome of a run that reached its post-run checks.
    pub fn outcome(&self, outcome: &str) {
        let mut d = crate::util::lock_or_recover(&self.detail);
        *d.outcomes.entry(outcome.to_string()).or_default() += 1;
    }

    /// One pass of `phase` that took `took`.
    pub fn record_phase(&self, phase: Phase, took: Duration) {
        let ms = millis(took);
        let mut d = crate::util::lock_or_recover(&self.detail);
        let s = d.phases.entry(phase).or_default();
        s.count += 1;
        s.total_ms = s.total_ms.saturating_add(ms);
        s.max_ms = s.max_ms.max(ms);
        s.last_ms = ms;
    }

    /// Times `phase` until the returned guard drops, so an early return or
    /// an error out of the phase is timed too.
    pub fn phase(&self, phase: Phase) -> PhaseTimer<'_> {
        PhaseTimer {
            metrics: self,
            phase,
            start: Instant::now(),
        }
    }

    /// The `run_metrics` field of `/status`.
    pub fn to_json(&self) -> Value {
        let d = crate::util::lock_or_recover(&self.detail);
        let (started, finished, failed) = (d.started, d.finished, d.failed);
        // A list in run order (an object would sort by name).
        let mut phases = Vec::new();
        for p in Phase::ALL {
            let Some(s) = d.phases.get(&p) else {
                continue;
            };
            phases.push(json!({
                    "phase": p.name(),
                    "count": s.count,
                    "total_ms": s.total_ms,
                    "avg_ms": s.total_ms.checked_div(s.count).unwrap_or(0),
                    "max_ms": s.max_ms,
                    "last_ms": s.last_ms,
            }));
        }
        json!({
            "since": self.since.to_string(),
            "runs": {
                "started": started,
                "finished": finished,
                "failed": failed,
                "in_progress": started.saturating_sub(finished + failed),
            },
            "lanes": d.lanes,
            "outcomes": d.outcomes,
            "phases": phases,
        })
    }
}

/// A phase time for the status text: `40ms`, `1.2s`, `4m 2s`.
pub(crate) fn ms_human(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        crate::dashboard::secs_human(ms / 1000)
    }
}

/// `name n · name n` for a `{name: count}` object, or `None` when empty.
fn counts_text(v: &Value) -> Option<String> {
    let parts: Vec<String> = v
        .as_object()?
        .iter()
        .map(|(k, n)| format!("{k} {}", n.as_u64().unwrap_or(0)))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// `atr status` lines for a `run_metrics` object: the run counters, lanes,
/// outcomes and phase times of the serving process, or one line saying they
/// could not be read. `fmt_time` shows `since` in the display time zone.
pub fn status_lines(v: &Value, fmt_time: &dyn Fn(Timestamp) -> String) -> Vec<String> {
    if let Some(why) = v.get("unread").and_then(Value::as_str) {
        return vec![format!("runs: unknown ({why})")];
    }
    let Some(runs) = v.get("runs") else {
        return Vec::new();
    };
    let n = |k: &str| runs.get(k).and_then(Value::as_u64).unwrap_or(0);
    let since = v
        .get("since")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Timestamp>().ok())
        .map(fmt_time)
        .unwrap_or_else(|| "-".into());
    let mut out = vec![format!(
        "runs since {since}: {} started · {} finished · {} failed · {} in progress",
        n("started"),
        n("finished"),
        n("failed"),
        n("in_progress"),
    )];
    if let Some(t) = v.get("lanes").and_then(counts_text) {
        out.push(format!("run lanes: {t}"));
    }
    if let Some(t) = v.get("outcomes").and_then(counts_text) {
        out.push(format!("run outcomes: {t}"));
    }
    let phases: Vec<String> = v
        .get("phases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|p| {
            let ms = |k: &str| ms_human(p.get(k).and_then(Value::as_u64).unwrap_or(0));
            format!(
                "{} {} / {}",
                p.get("phase").and_then(Value::as_str).unwrap_or("?"),
                ms("avg_ms"),
                ms("max_ms"),
            )
        })
        .collect();
    if !phases.is_empty() {
        out.push(format!("run phases (avg / max): {}", phases.join(" · ")));
    }
    out
}

/// Records the time since it was made as one pass of its phase when it
/// drops. Made by [`RunMetrics::phase`].
pub struct PhaseTimer<'a> {
    metrics: &'a RunMetrics,
    phase: Phase,
    start: Instant,
}

impl Drop for PhaseTimer<'_> {
    fn drop(&mut self) {
        self.metrics.record_phase(self.phase, self.start.elapsed());
    }
}

/// The lane a run belongs to, for the run span and the `lanes` counter.
pub(crate) fn lane_of(cfg: &crate::config::Config, task: &crate::db::Task) -> &'static str {
    if crate::telegram::is_assistant_key(&task.key) {
        "assistant"
    } else if crate::tui::is_tui_key(&task.key) {
        "tui"
    } else if crate::slots::is_review_lane(task) {
        "review"
    } else if crate::slots::is_proof_lane(cfg, task) {
        "proof"
    } else if task.role == "plan" {
        "plan"
    } else {
        "code"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_process_reports_zero_runs_and_no_phases() {
        let m = RunMetrics::default();
        let v = m.to_json();
        assert_eq!(v["runs"]["started"], 0);
        assert_eq!(v["runs"]["finished"], 0);
        assert_eq!(v["runs"]["failed"], 0);
        assert_eq!(v["runs"]["in_progress"], 0);
        assert_eq!(v["phases"], json!([]));
        assert_eq!(v["outcomes"], json!({}));
        assert!(v["since"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[test]
    fn runs_count_started_finished_failed_and_in_progress() {
        let m = RunMetrics::default();
        for _ in 0..4 {
            m.run_started();
        }
        m.run_ended(true);
        m.run_ended(true);
        m.run_ended(false);
        let v = m.to_json();
        assert_eq!(v["runs"]["started"], 4);
        assert_eq!(v["runs"]["finished"], 2);
        assert_eq!(v["runs"]["failed"], 1);
        assert_eq!(v["runs"]["in_progress"], 1);
    }

    #[test]
    fn phase_timings_keep_count_total_avg_max_and_last() {
        let m = RunMetrics::default();
        m.record_phase(Phase::Cli, Duration::from_millis(300));
        m.record_phase(Phase::Cli, Duration::from_millis(100));
        m.record_phase(Phase::Worktree, Duration::from_millis(40));
        let v = m.to_json();
        let phases = v["phases"].as_array().unwrap();
        // In run order, not by name; unused phases are left out.
        let names: Vec<&str> = phases
            .iter()
            .map(|p| p["phase"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["worktree", "cli"]);
        let cli = &phases[1];
        assert_eq!(cli["count"], 2);
        assert_eq!(cli["total_ms"], 400);
        assert_eq!(cli["avg_ms"], 200);
        assert_eq!(cli["max_ms"], 300);
        assert_eq!(cli["last_ms"], 100);
        assert_eq!(phases[0]["count"], 1);
    }

    #[test]
    fn a_phase_timer_records_when_it_drops() {
        let m = RunMetrics::default();
        {
            let _t = m.phase(Phase::Prompt);
            std::thread::sleep(Duration::from_millis(5));
        }
        let v = m.to_json();
        let prompt = &v["phases"][0];
        assert_eq!(prompt["phase"], "prompt");
        assert_eq!(prompt["count"], 1);
        assert!(prompt["last_ms"].as_u64().unwrap() >= 5);
    }

    #[test]
    fn outcomes_and_lanes_are_counted_by_name() {
        let m = RunMetrics::default();
        m.outcome("success");
        m.outcome("success");
        m.outcome("verify_failed");
        m.run_lane("code");
        m.run_lane("proof");
        m.run_lane("code");
        let v = m.to_json();
        assert_eq!(v["outcomes"], json!({"success": 2, "verify_failed": 1}));
        assert_eq!(v["lanes"], json!({"code": 2, "proof": 1}));
    }

    #[test]
    fn status_lines_show_counts_lanes_outcomes_and_phase_times() {
        let m = RunMetrics::default();
        for _ in 0..3 {
            m.run_started();
        }
        m.run_ended(true);
        m.run_ended(false);
        m.run_lane("code");
        m.run_lane("proof");
        m.outcome("success");
        m.record_phase(Phase::Worktree, Duration::from_millis(40));
        m.record_phase(Phase::Cli, Duration::from_millis(1_200));
        m.record_phase(Phase::Cli, Duration::from_millis(242_000));
        let lines = status_lines(&m.to_json(), &|_| "T".into());
        assert_eq!(
            lines,
            [
                "runs since T: 3 started · 1 finished · 1 failed · 1 in progress",
                "run lanes: code 1 · proof 1",
                "run outcomes: success 1",
                "run phases (avg / max): worktree 40ms / 40ms · cli 2m 1s / 4m 2s",
            ]
        );
    }

    #[test]
    fn status_lines_of_a_fresh_process_and_of_an_unread_one() {
        let m = RunMetrics::default();
        let lines = status_lines(&m.to_json(), &|_| "T".into());
        assert_eq!(
            lines,
            ["runs since T: 0 started · 0 finished · 0 failed · 0 in progress"]
        );
        let unread = json!({"unread": "atr serve does not answer on 127.0.0.1:1: refused"});
        assert_eq!(
            status_lines(&unread, &|_| "T".into()),
            ["runs: unknown (atr serve does not answer on 127.0.0.1:1: refused)"]
        );
        assert!(status_lines(&Value::Null, &|_| "T".into()).is_empty());
    }

    #[test]
    fn ms_human_reads_like_the_rest_of_the_status() {
        assert_eq!(ms_human(40), "40ms");
        assert_eq!(ms_human(1_240), "1.2s");
        assert_eq!(ms_human(242_000), "4m 2s");
    }
}

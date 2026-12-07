//! Live per-run state (#331): `working | waiting_for_input | idle | done`.
//!
//! Derived on read from what atr already stores: the run's `last_event_at`
//! (touched on every output line) and a "waiting" marker a Claude or Grok
//! hook sets. Output newer than the marker clears it, so nothing needs to
//! un-set it. Providers without hooks fall back to working/idle/done.

use crate::db::{Db, RunRow};
use jiff::Timestamp;
use serde_json::{json, Value};

/// No output for this long is `idle` (below the stall cap, which only the
/// self-check acts on). A constant, not a knob.
pub const IDLE_AFTER_SECS: i64 = 120;

const META_PREFIX: &str = "live_waiting:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    Working,
    WaitingForInput,
    Idle,
    Done,
}

impl LiveState {
    pub fn as_str(self) -> &'static str {
        match self {
            LiveState::Working => "working",
            LiveState::WaitingForInput => "waiting_for_input",
            LiveState::Idle => "idle",
            LiveState::Done => "done",
        }
    }
}

/// A Grok `streaming-json` line (one ACP session update) that says the
/// agent is blocked on a permission or question. Any later output line
/// clears it, so nothing else needs to mark the end of the wait.
pub fn grok_waiting(v: &Value) -> bool {
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let method = v.get("method").and_then(|t| t.as_str()).unwrap_or("");
    if ty.contains("permission") || method.contains("request_permission") {
        return true;
    }
    matches!(ty, "tool_call" | "tool_call_update")
        && matches!(
            v.get("status").and_then(|s| s.as_str()),
            Some("awaiting_permission" | "pending_permission" | "waiting_for_input")
        )
}

/// A task status that means the run is over.
pub fn is_done_status(status: &str) -> bool {
    matches!(status, "waiting" | "done" | "failed" | "needs_attention")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Live {
    pub state: LiveState,
    /// Seconds since the last output line; `None` when the run is over.
    pub last_output_age: Option<u64>,
}

impl Live {
    pub fn to_json(&self) -> Value {
        json!({
            "live_state": self.state.as_str(),
            "last_output_age": self.last_output_age,
        })
    }
}

/// Pure derivation. `run` is the open run of a running task; `waiting_at`
/// the time a hook last reported the agent blocked on a human.
pub fn derive(
    task_status: &str,
    run: Option<&RunRow>,
    waiting_at: Option<Timestamp>,
    now: Timestamp,
) -> Option<Live> {
    if is_done_status(task_status) {
        return Some(Live {
            state: LiveState::Done,
            last_output_age: None,
        });
    }
    if task_status != "running" {
        return None;
    }
    let run = run?;
    let last = run
        .last_event_at
        .as_deref()
        .and_then(crate::rfc3339::parse)
        .or_else(|| crate::rfc3339::parse(&run.started))?;
    let age = now.duration_since(last).as_secs().max(0);
    let state = if waiting_at.is_some_and(|w| w > last) {
        LiveState::WaitingForInput
    } else if age >= IDLE_AFTER_SECS {
        LiveState::Idle
    } else {
        LiveState::Working
    };
    Some(Live {
        state,
        last_output_age: Some(age as u64),
    })
}

fn marker_key(task: &str) -> String {
    format!("{META_PREFIX}{task}")
}

/// The waiting marker for `run_id`, if the stored one belongs to that run.
pub fn waiting_at(db: &Db, task: &str, run_id: i64) -> Option<Timestamp> {
    let v = db.meta_get(&marker_key(task)).ok().flatten()?;
    let (id, at) = v.split_once(' ')?;
    if id.parse::<i64>().ok()? != run_id {
        return None;
    }
    crate::rfc3339::parse(at)
}

/// A hook says the run is blocked on a human. True only on the transition
/// into waiting (no output since the previous marker): the caller notifies
/// then and not again until output clears it.
pub fn mark_waiting(db: &Db, run: &RunRow) -> bool {
    let last = run
        .last_event_at
        .as_deref()
        .and_then(crate::rfc3339::parse)
        .or_else(|| crate::rfc3339::parse(&run.started));
    if let (Some(w), Some(l)) = (waiting_at(db, &run.task_key, run.id), last) {
        if w > l {
            return false;
        }
    }
    let at = crate::db::now_rfc3339();
    db.meta_set(&marker_key(&run.task_key), &format!("{} {at}", run.id))
        .is_ok()
}

/// Live state of one task from the DB.
pub fn for_task(
    db: &Db,
    task: &str,
    status: &str,
    open: Option<&RunRow>,
    now: Timestamp,
) -> Option<Live> {
    let waiting = open.and_then(|r| waiting_at(db, task, r.id));
    derive(status, open, waiting, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(started: &str, last: Option<&str>) -> RunRow {
        RunRow {
            id: 7,
            task_key: "t-1".into(),
            provider: "claude".into(),
            started: started.into(),
            last_event_at: last.map(String::from),
            ..RunRow::default()
        }
    }

    fn ts(s: &str) -> Timestamp {
        crate::rfc3339::parse(s).unwrap()
    }

    #[test]
    fn working_idle_thresholds() {
        let r = run("2026-12-07T10:00:00.000Z", Some("2026-12-07T10:00:00.000Z"));
        let l = derive("running", Some(&r), None, ts("2026-12-07T10:01:59.000Z")).unwrap();
        assert_eq!(l.state, LiveState::Working);
        assert_eq!(l.last_output_age, Some(119));
        let l = derive("running", Some(&r), None, ts("2026-12-07T10:02:00.000Z")).unwrap();
        assert_eq!(l.state, LiveState::Idle);
        // Past any stall cap it is still idle; the self-check owns the stall.
        let l = derive("running", Some(&r), None, ts("2026-12-07T14:00:00.000Z")).unwrap();
        assert_eq!(l.state, LiveState::Idle);
    }

    #[test]
    fn no_output_yet_counts_from_start() {
        let r = run("2026-12-07T10:00:00.000Z", None);
        let l = derive("running", Some(&r), None, ts("2026-12-07T10:00:05.000Z")).unwrap();
        assert_eq!((l.state, l.last_output_age), (LiveState::Working, Some(5)));
    }

    #[test]
    fn waiting_set_by_hook_and_cleared_by_output() {
        let now = ts("2026-12-07T10:00:30.000Z");
        let w = Some(ts("2026-12-07T10:00:20.000Z"));
        let before = run("2026-12-07T10:00:00.000Z", Some("2026-12-07T10:00:10.000Z"));
        let l = derive("running", Some(&before), w, now).unwrap();
        assert_eq!(l.state, LiveState::WaitingForInput);
        let after = run("2026-12-07T10:00:00.000Z", Some("2026-12-07T10:00:25.000Z"));
        let l = derive("running", Some(&after), w, now).unwrap();
        assert_eq!(l.state, LiveState::Working);
    }

    #[test]
    fn grok_streaming_json_fixture() {
        let lines = [
            r#"{"type":"text","data":"reading"}"#,
            r#"{"type":"tool_call","kind":"read","status":"in_progress"}"#,
            r#"{"type":"tool_call_update","status":"awaiting_permission"}"#,
            r#"{"type":"permission_request","options":[]}"#,
            r#"{"method":"session/request_permission","params":{}}"#,
            r#"{"type":"tool_call_update","status":"completed"}"#,
            r#"{"type":"end","usage":{"input_tokens":1}}"#,
        ];
        let got: Vec<bool> = lines
            .iter()
            .map(|l| grok_waiting(&serde_json::from_str(l).unwrap()))
            .collect();
        assert_eq!(got, [false, false, true, true, true, false, false]);
    }

    #[test]
    fn finished_and_non_running() {
        let now = ts("2026-12-07T10:00:30.000Z");
        for s in ["waiting", "done", "failed", "needs_attention"] {
            let l = derive(s, None, None, now).unwrap();
            assert_eq!((l.state, l.last_output_age), (LiveState::Done, None));
        }
        assert!(derive("queued", None, None, now).is_none());
        assert!(derive("running", None, None, now).is_none());
    }

    #[test]
    fn mark_waiting_dedupes_until_output() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("t-1", "", None).unwrap();
        let id = db.start_run("t-1", "claude", "m").unwrap();
        let row = db.run_by_id(id).unwrap().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(mark_waiting(&db, &row));
        assert!(!mark_waiting(&db, &row), "second hook is a duplicate");
        std::thread::sleep(std::time::Duration::from_millis(5));
        db.touch_run(id).unwrap();
        let row = db.run_by_id(id).unwrap().unwrap();
        assert!(
            mark_waiting(&db, &row),
            "output cleared it; a new prompt notifies"
        );
    }
}

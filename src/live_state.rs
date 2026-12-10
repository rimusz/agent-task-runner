//! Live per-run state (#331): `working | waiting_for_input | idle | done`.
//!
//! Derived, not stored: output age comes from the run's `last_event_at`
//! (touched by every stream line), and `waiting_for_input` is a marker set by
//! a CLI hook (`PermissionRequest` / `Notification`) or a grok stream update.
//! The next output line makes `last_event_at` newer than the marker, which
//! clears it. Providers with neither fall back to working / idle / done.

use crate::config::Config;
use crate::db::{Db, RunRow, Task};
use serde_json::{json, Value};
use std::sync::Mutex;

/// No output for this long = `idle`. Below `[selfcheck] stall_after`, which
/// is what flags a stall; no new knob.
pub const IDLE_AFTER_SECS: u64 = 120;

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
            Self::Working => "working",
            Self::WaitingForInput => "waiting_for_input",
            Self::Idle => "idle",
            Self::Done => "done",
        }
    }
}

/// The pure rule. `age` is seconds since the last output (None = unknown).
pub fn derive(running: bool, age: Option<u64>, waiting: bool, idle_after: u64) -> LiveState {
    if !running {
        LiveState::Done
    } else if waiting {
        LiveState::WaitingForInput
    } else if age.is_some_and(|a| a >= idle_after) {
        LiveState::Idle
    } else {
        LiveState::Working
    }
}

fn wait_key(task: &str) -> String {
    format!("live_wait:{task}")
}

/// Serializes check-and-set so two hooks at once emit one event.
static MARK: Mutex<()> = Mutex::new(());

fn last_output(run: &RunRow) -> &str {
    run.last_event_at.as_deref().unwrap_or(&run.started)
}

/// True when a waiting marker for this run is newer than its last output.
pub fn is_waiting(db: &Db, run: &RunRow) -> bool {
    let Some(v) = db.meta_get(&wait_key(&run.task_key)).ok().flatten() else {
        return false;
    };
    let Some((id, at)) = v.split_once(' ') else {
        return false;
    };
    id == run.id.to_string() && at >= last_output(run)
}

/// Record that the run waits for a human. True only on the transition into
/// the state (not while it already waits), so the notify fires once.
pub fn mark_waiting(db: &Db, task: &str, run_id: i64) -> bool {
    let _g = crate::util::lock_or_recover(&MARK);
    let Ok(Some(run)) = db.run_by_id(run_id) else {
        return false;
    };
    if run.task_key != task || run.ended.is_some() || is_waiting(db, &run) {
        return false;
    }
    db.meta_set(
        &wait_key(task),
        &format!("{run_id} {}", crate::db::now_rfc3339()),
    )
    .is_ok()
}

/// Telegram / Slack / Tincan `waiting_for_input` event.
pub fn emit_waiting(cfg: &Config, task: Option<&Task>, key: &str) {
    let shadow = task.is_some_and(|t| t.shadow);
    let msg = format!("{key} is waiting for input (permission prompt or question)");
    crate::notify::emit(
        cfg,
        crate::notify::Event::WaitingForInput,
        &msg,
        shadow,
        task,
    );
}

/// Hook kinds that mean the agent is blocked on a human.
pub fn hook_means_waiting(kind: &str) -> bool {
    matches!(kind, "PermissionRequest" | "Notification")
}

/// A grok `streaming-json` (ACP) line that asks a human for input.
pub fn stream_line_waits(kind: &str, line: &str) -> bool {
    if kind != "grok" || !line.contains("ermission") && !line.contains("input") {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return false;
    };
    ["type", "sessionUpdate", "method", "event", "kind"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_str))
        .any(|s| {
            let s = s.to_ascii_lowercase();
            s.contains("request_permission")
                || s.contains("permission_request")
                || s.contains("input_required")
                || s.contains("awaiting_input")
        })
}

/// `live_state` + `last_output_age_secs` for one task, as JSON fields.
/// `run` is its open run; resting tasks are `done`; others (queued, held)
/// have no live state.
pub fn fields(db: &Db, cfg: &Config, status: &str, run: Option<&RunRow>) -> Value {
    let idle_after = IDLE_AFTER_SECS.min(cfg.selfcheck.stall_after.as_secs().max(1));
    match (status, run) {
        ("running", Some(r)) => {
            let age = crate::status::elapsed_secs(last_output(r)).map(|a| a as u64);
            let st = derive(true, age, is_waiting(db, r), idle_after);
            json!({"live_state": st.as_str(), "last_output_age_secs": age})
        }
        ("waiting" | "done" | "failed" | "needs_attention", _) => {
            json!({"live_state": "done", "last_output_age_secs": null})
        }
        _ => json!({"live_state": null, "last_output_age_secs": null}),
    }
}

/// Loopback `/hooks` URL for the CLI's own hook scripts, whatever `listen` is.
pub fn loopback_hook_url(listen: &str) -> String {
    let port = listen.trim().rsplit(':').next().unwrap_or("7420");
    format!("http://127.0.0.1:{port}/hooks")
}

/// `--settings` JSON that wires Claude's `PermissionRequest` and
/// `Notification` hooks to the atr hook script. Holds no token: the script
/// reads it from the run's environment.
pub fn claude_settings(script: &std::path::Path) -> String {
    let cmd = format!(
        "sh '{}'",
        script.display().to_string().replace('\'', "'\\''")
    );
    let one = json!([{"hooks": [{"type": "command", "command": cmd}]}]);
    json!({"hooks": {"PermissionRequest": one, "Notification": one}}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_thresholds_and_priority() {
        assert_eq!(derive(true, Some(5), false, 120), LiveState::Working);
        assert_eq!(derive(true, None, false, 120), LiveState::Working);
        assert_eq!(derive(true, Some(120), false, 120), LiveState::Idle);
        assert_eq!(derive(true, Some(5), true, 120), LiveState::WaitingForInput);
        assert_eq!(
            derive(true, Some(999), true, 120),
            LiveState::WaitingForInput
        );
        assert_eq!(derive(false, Some(5), true, 120), LiveState::Done);
    }

    fn test_cfg() -> Config {
        let raw: crate::config::RawConfig = toml::from_str(
            "listen = \"127.0.0.1:0\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap();
        Config::from_raw(raw).unwrap()
    }

    fn db_with_run() -> (tempfile::TempDir, Db, i64) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("t1", "", None).unwrap();
        let run = db.start_run("t1", "claude", "m").unwrap();
        (dir, db, run)
    }

    #[test]
    fn waiting_is_set_once_and_cleared_by_output() {
        let (_d, db, run) = db_with_run();
        assert!(mark_waiting(&db, "t1", run), "first mark is the transition");
        assert!(!mark_waiting(&db, "t1", run), "second mark is deduped");
        let row = db.run_by_id(run).unwrap().unwrap();
        assert!(is_waiting(&db, &row));
        std::thread::sleep(std::time::Duration::from_millis(5));
        db.touch_run(run).unwrap();
        let row = db.run_by_id(run).unwrap().unwrap();
        assert!(!is_waiting(&db, &row), "output clears waiting");
        assert!(mark_waiting(&db, "t1", run), "a new prompt fires again");
    }

    #[test]
    fn mark_ignores_unknown_wrong_task_and_ended_runs() {
        let (_d, db, run) = db_with_run();
        assert!(!mark_waiting(&db, "t1", run + 99));
        assert!(!mark_waiting(&db, "other", run));
        db.finish_run(run, "ok", Some(0)).unwrap();
        assert!(!mark_waiting(&db, "t1", run));
    }

    #[test]
    fn fields_for_each_status() {
        let (_d, db, run) = db_with_run();
        let cfg = test_cfg();
        let row = db.run_by_id(run).unwrap().unwrap();
        let f = fields(&db, &cfg, "running", Some(&row));
        assert_eq!(f["live_state"], "working");
        assert!(f["last_output_age_secs"].is_u64());
        mark_waiting(&db, "t1", run);
        let row = db.run_by_id(run).unwrap().unwrap();
        assert_eq!(
            fields(&db, &cfg, "running", Some(&row))["live_state"],
            "waiting_for_input"
        );
        assert_eq!(fields(&db, &cfg, "done", None)["live_state"], "done");
        assert_eq!(fields(&db, &cfg, "failed", None)["live_state"], "done");
        assert!(fields(&db, &cfg, "queued", None)["live_state"].is_null());
        let mut old = row.clone();
        old.id += 100; // another run: the marker is not its own
        old.last_event_at = Some("2020-01-01T00:00:00.000Z".into());
        assert_eq!(
            fields(&db, &cfg, "running", Some(&old))["live_state"],
            "idle"
        );
    }

    #[test]
    fn grok_streaming_json_fixture() {
        let fixture = [
            r#"{"type":"text","data":"working on it"}"#,
            r#"{"sessionUpdate":"tool_call","toolCallId":"1","title":"Edit file"}"#,
            r#"{"method":"session/request_permission","params":{"toolCall":{"toolCallId":"2"}}}"#,
            r#"{"type":"end_turn","stopReason":"end_turn"}"#,
        ];
        let waits: Vec<bool> = fixture
            .iter()
            .map(|l| stream_line_waits("grok", l))
            .collect();
        assert_eq!(waits, [false, false, true, false]);
        assert!(!stream_line_waits("claude", fixture[2]));
        assert!(!stream_line_waits("grok", "not json permission"));
    }

    #[test]
    fn hooks_and_settings() {
        assert!(hook_means_waiting("PermissionRequest"));
        assert!(hook_means_waiting("Notification"));
        assert!(!hook_means_waiting("PostToolUse"));
        assert_eq!(
            loopback_hook_url("0.0.0.0:7421"),
            "http://127.0.0.1:7421/hooks"
        );
        let s = claude_settings(std::path::Path::new("/a b/hook.sh"));
        assert!(s.contains("PermissionRequest") && s.contains("Notification"));
        assert!(!s.to_lowercase().contains("token"));
    }
}

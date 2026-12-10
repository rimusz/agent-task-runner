//! #363: the ack-timeout never moves a lane off a worker that already holds
//! its task. A run counts for a cycle only when it started after the lane
//! was handed over (`policy::cycle_time`), and a re-label does not run a
//! task again, so before this a lane re-assigned after a failure timed out
//! and was moved to another host, which re-ran it against the same cause.

use super::wait_log::logged;
use super::*;

/// A task row with its times, `secs_ago` before now.
fn task_at(key: &str, issue: i64, st: &str, outcome: &str, secs_ago: i64) -> Value {
    let at = crate::rfc3339::millis(
        jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_secs(secs_ago))
            .unwrap(),
    );
    let mut t = task(key, issue, st, outcome);
    t["updated"] = json!(at);
    // A task that ran: its latest run started then too.
    if !matches!(st, "queued" | "held") {
        t["run_started_at"] = json!(at);
    }
    if matches!(
        st,
        "done" | "waiting" | "failed" | "needs_attention" | "cancelled"
    ) {
        t["finished_at"] = json!(at);
    }
    t
}

fn android(r: &Rig, n: i64) -> HubLane {
    r.lanes(n)
        .into_iter()
        .find(|l| l.lane == "android")
        .expect("android lane")
}

/// mhost runs its ios lane; m1 shows `m1_tasks` for the android lane.
fn set_m1(r: &Rig, n: i64, m1_tasks: Vec<Value>) {
    let ios = format!("nixer-app-{n}-ios");
    r.st.set(
        "mhost",
        Some(status(&[&ios], vec![task(&ios, n, "running", "")])),
    );
    r.st.set("m1", Some(status(&[], m1_tasks)));
}

fn kinds(r: &Rig, n: i64) -> Vec<String> {
    r.db.hub_events_for(REPO, n)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

#[test]
fn a_unacked_lane_never_started_is_reassigned_and_the_log_says_why() {
    let r = rig("");
    two_lane_issue(&r, 501);
    set_m1(&r, 501, vec![]);
    // mhost is busy with ios, so make it free for the move.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("nixer-app-501-ios", 501, "waiting", "success")],
        )),
    );
    backdate(&r, 501, "android", 400);
    let lines = logged(|| r.hub().outcome_tick().unwrap());
    let a = android(&r, 501);
    assert_eq!((a.worker.as_str(), a.tries), ("mhost", 1));
    assert!(kinds(&r, 501).contains(&"ack_timeout_reassigned".to_string()));
    let line = lines
        .iter()
        .find(|l| l.contains("hub: reassigned unacked lane"))
        .expect("reassign line");
    assert!(
        line.contains("no start, finish or fail") && line.contains("waited 4"),
        "{line}"
    );
}

#[test]
fn b_started_then_failed_after_the_assignment_is_not_reassigned() {
    let r = rig("retry_once = false");
    two_lane_issue(&r, 502);
    backdate(&r, 502, "android", 400);
    set_m1(
        &r,
        502,
        vec![task_at(
            "nixer-app-502-android",
            502,
            "failed",
            "failed",
            30,
        )],
    );
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 502);
    assert_eq!(
        (a.worker.as_str(), a.state.as_str(), a.tries),
        ("m1", "failed", 0)
    );
    assert!(!a.detail.contains("no ack"), "{}", a.detail);
    assert!(!kinds(&r, 502).iter().any(|k| k.starts_with("ack_")));
    assert!(!r.gh.labels(502).contains(&"atr:mhost:android".to_string()));
}

#[test]
fn c_finished_after_the_assignment_is_not_reassigned() {
    let r = rig("");
    two_lane_issue(&r, 503);
    backdate(&r, 503, "android", 400);
    set_m1(
        &r,
        503,
        vec![task_at("nixer-app-503-android", 503, "done", "success", 30)],
    );
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 503);
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "passed"));
    assert!(!kinds(&r, 503).iter().any(|k| k.starts_with("ack_")));
}

#[test]
fn d_assignment_after_a_prior_failure_ends_with_that_failure_on_the_same_worker() {
    let mut r = rig("");
    r.cfg.repos[0].notify_agent = "operator".into();
    two_lane_issue(&r, 504);
    // m1 failed this task 10 minutes ago; the lane was assigned after that.
    backdate(&r, 504, "android", 60);
    let mut failed = task_at("nixer-app-504-android", 504, "failed", "failed", 600);
    failed["why"] = json!("agy quota");
    set_m1(&r, 504, vec![failed]);
    // Inside the ack window the worker may still run it again: no decision.
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r, 504).state, "assigned");
    assert!(kinds(&r, 504).is_empty());

    backdate(&r, 504, "android", 400);
    let lines = logged(|| r.hub().outcome_tick().unwrap());
    let a = android(&r, 504);
    assert_eq!(
        (a.worker.as_str(), a.state.as_str(), a.tries),
        ("m1", "failed", 0),
        "never moved to another host"
    );
    assert_eq!(a.task_key, "nixer-app-504-android");
    assert!(
        a.detail.starts_with(
            "not run in this cycle: m1 ran nixer-app-504-android before this assignment"
        ) && a.detail.contains("it ended without a pass: agy quota")
            && a.detail.contains("`atr retry nixer-app-504-android` on m1"),
        "{}",
        a.detail
    );
    let labels = r.gh.labels(504);
    assert!(labels.contains(&"atr:m1:android".to_string()), "{labels:?}");
    assert!(
        !labels.contains(&"atr:mhost:android".to_string()),
        "{labels:?}"
    );
    let k = kinds(&r, 504);
    assert!(k.contains(&"ack_prior_outcome".to_string()), "{k:?}");
    assert!(!k.contains(&"ack_timeout_reassigned".to_string()), "{k:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("hub: unacked lane not reassigned")
                && l.contains("ended failed, not run in this cycle")
                && l.contains("waited_secs=")),
        "{lines:?}"
    );
    // The cycle is over once ios ends: one failed end-wake names the reason.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("nixer-app-504-ios", 504, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(
        wakes[0].1.contains("failed") && wakes[0].1.contains("agy quota"),
        "{}",
        wakes[0].1
    );
}

/// Fail closed: an earlier pass never closes a new cycle green. A new head
/// commit supersedes the cycle, and the worker does not run a finished task
/// again for it, so the lane ends failed with "not run" and nobody is told
/// it passed.
#[test]
fn d_assignment_after_a_prior_pass_ends_failed_not_passed() {
    let r = rig("");
    two_lane_issue(&r, 505);
    backdate(&r, 505, "android", 400);
    set_m1(
        &r,
        505,
        vec![task_at(
            "nixer-app-505-android",
            505,
            "done",
            "success",
            600,
        )],
    );
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 505);
    assert_eq!(
        (a.worker.as_str(), a.state.as_str(), a.tries),
        ("m1", "failed", 0)
    );
    assert!(
        a.detail
            .starts_with("not run in this cycle: m1 ran nixer-app-505-android")
            && a.detail.contains("it passed"),
        "{}",
        a.detail
    );
    assert!(kinds(&r, 505).contains(&"ack_prior_outcome".to_string()));
    assert!(!r.gh.labels(505).contains(&"atr:mhost:android".to_string()));
    assert!(r.act.retries.lock().unwrap().is_empty());
}

/// A task queued before the assignment (never ran) holds the lane on its
/// worker: no move, no event. When it starts, that run is this cycle's ack,
/// and its finish ends the lane as usual.
#[test]
fn a_task_queued_before_the_assignment_holds_the_lane_until_it_runs() {
    let r = rig("");
    two_lane_issue(&r, 506);
    backdate(&r, 506, "android", 400);
    set_m1(
        &r,
        506,
        vec![task_at("nixer-app-506-android", 506, "queued", "", 600)],
    );
    for _ in 0..2 {
        r.hub().outcome_tick().unwrap();
        let a = android(&r, 506);
        assert_eq!(
            (a.worker.as_str(), a.state.as_str(), a.tries),
            ("m1", "assigned", 0)
        );
        assert_eq!(a.task_key, "", "not an ack: it has not run");
        assert!(
            a.detail.starts_with("waiting: m1 already had"),
            "{}",
            a.detail
        );
        assert!(kinds(&r, 506).is_empty());
    }
    // It starts now: a run of this cycle.
    set_m1(
        &r,
        506,
        vec![task_at("nixer-app-506-android", 506, "running", "", 5)],
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r, 506).task_key, "nixer-app-506-android");
    set_m1(
        &r,
        506,
        vec![task_at("nixer-app-506-android", 506, "done", "success", 1)],
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r, 506).state, "passed");
}

/// The review case: a run that started before the assignment, whose
/// `updated` a label poll moved past it. It is not this cycle's ack, the
/// lane waits on its worker while it runs (the hub does not claim it ended),
/// and its pass does not pass the lane.
#[test]
fn a_run_started_before_the_assignment_never_passes_the_lane() {
    let mut r = rig("");
    r.cfg.repos[0].notify_agent = "operator".into();
    two_lane_issue(&r, 507);
    let running = |updated_ago: i64| {
        let mut t = task_at("nixer-app-507-android", 507, "running", "", 600);
        t["updated"] = json!(crate::rfc3339::millis(
            jiff::Timestamp::now()
                .checked_sub(jiff::SignedDuration::from_secs(updated_ago))
                .unwrap()
        ));
        t
    };
    set_m1(&r, 507, vec![running(10)]);
    // Inside the ack window: not an ack, no decision.
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 507);
    assert_eq!((a.state.as_str(), a.task_key.as_str()), ("assigned", ""));
    // Past it: held on m1 while the old run goes on, never moved.
    backdate(&r, 507, "android", 400);
    for _ in 0..2 {
        r.hub().outcome_tick().unwrap();
        let a = android(&r, 507);
        assert_eq!(
            (a.worker.as_str(), a.state.as_str(), a.task_key.as_str()),
            ("m1", "assigned", "")
        );
        assert!(a.detail.starts_with("waiting:"), "{}", a.detail);
    }
    assert!(r.act.wakes.lock().unwrap().is_empty());
    assert!(!r.gh.labels(507).contains(&"atr:mhost:android".to_string()));
    // The old run passes now; its finish is after the assignment.
    let mut done = task_at("nixer-app-507-android", 507, "done", "success", 2);
    done["run_started_at"] = running(10)["run_started_at"].clone();
    set_m1(&r, 507, vec![done]);
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 507);
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "failed"));
    assert!(
        a.detail.starts_with("not run in this cycle:") && a.detail.contains("it passed"),
        "{}",
        a.detail
    );
    assert_eq!(kinds(&r, 507), vec!["ack_prior_outcome".to_string()]);
}

/// Every resting prior status ends the lane the same way; a failure with an
/// automatic retry pending is still live and holds it.
#[test]
fn prior_needs_attention_and_cancelled_end_it_and_a_pending_retry_holds_it() {
    for (n, st) in [(508, "needs_attention"), (509, "cancelled")] {
        let r = rig("");
        two_lane_issue(&r, n);
        backdate(&r, n, "android", 400);
        let mut t = task_at(&format!("nixer-app-{n}-android"), n, st, "", 600);
        t["why"] = json!("tests edited");
        set_m1(&r, n, vec![t]);
        r.hub().outcome_tick().unwrap();
        let a = android(&r, n);
        assert_eq!(
            (a.worker.as_str(), a.state.as_str()),
            ("m1", "failed"),
            "{st}"
        );
        assert!(
            a.detail.starts_with("not run in this cycle:"),
            "{st}: {}",
            a.detail
        );
    }
    let r = rig("");
    two_lane_issue(&r, 510);
    backdate(&r, 510, "android", 400);
    let mut t = task_at("nixer-app-510-android", 510, "failed", "failed", 600);
    t["retry_next_at"] = json!("2099-01-01T00:00:00Z");
    set_m1(&r, 510, vec![t]);
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 510);
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "assigned"));
    assert!(a.detail.starts_with("waiting:"), "{}", a.detail);
}

/// A worker older than #363 sends no `run_started_at`: the cutoff falls
/// back to the finish time, as before.
#[test]
fn a_worker_without_run_start_times_is_read_as_before() {
    let r = rig("");
    two_lane_issue(&r, 511);
    backdate(&r, 511, "android", 400);
    let mut t = task_at("nixer-app-511-android", 511, "done", "success", 30);
    t.as_object_mut().unwrap().remove("run_started_at");
    set_m1(&r, 511, vec![t]);
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r, 511).state, "passed");
}

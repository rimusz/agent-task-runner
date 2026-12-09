//! #363: the ack-timeout never moves a lane off a worker that already holds
//! its task. A worker's `/status` hides a task that last moved before the
//! lane was assigned, and a re-label does not run a finished task again, so
//! before this a lane re-assigned after a failure timed out and was moved to
//! another host, which re-ran it against the same cause.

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

/// mini runs its ios lane; m1 shows `m1_tasks` for the android lane.
fn set_m1(r: &Rig, n: i64, m1_tasks: Vec<Value>) {
    let ios = format!("nixer-app-{n}-ios");
    r.st.set(
        "mini",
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
    // mini is busy with ios, so make it free for the move.
    r.st.set(
        "mini",
        Some(status(
            &[],
            vec![task("nixer-app-501-ios", 501, "waiting", "success")],
        )),
    );
    backdate(&r, 501, "android", 400);
    let lines = logged(|| r.hub().outcome_tick().unwrap());
    let a = android(&r, 501);
    assert_eq!((a.worker.as_str(), a.tries), ("mini", 1));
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
    assert!(!r.gh.labels(502).contains(&"atr:mini:android".to_string()));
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
    r.cfg.repos[0].notify_agent = "termo".into();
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
        a.detail
            .contains("m1 already ended nixer-app-504-android without a pass")
            && a.detail.contains("agy quota"),
        "{}",
        a.detail
    );
    let labels = r.gh.labels(504);
    assert!(labels.contains(&"atr:m1:android".to_string()), "{labels:?}");
    assert!(
        !labels.contains(&"atr:mini:android".to_string()),
        "{labels:?}"
    );
    let k = kinds(&r, 504);
    assert!(k.contains(&"ack_prior_outcome".to_string()), "{k:?}");
    assert!(!k.contains(&"ack_timeout_reassigned".to_string()), "{k:?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("hub: unacked lane not reassigned")
                && l.contains("ended with the worker's earlier failure")
                && l.contains("waited_secs=")),
        "{lines:?}"
    );
    // The cycle is over once ios ends: one failed end-wake names the reason.
    r.st.set(
        "mini",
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
            .starts_with("not run: m1 already finished nixer-app-505-android")
            && a.detail.contains("no result of its own"),
        "{}",
        a.detail
    );
    assert!(kinds(&r, 505).contains(&"ack_prior_outcome".to_string()));
    assert!(!r.gh.labels(505).contains(&"atr:mini:android".to_string()));
    assert!(r.act.retries.lock().unwrap().is_empty());
}

#[test]
fn a_live_task_from_before_the_assignment_is_the_ack() {
    let r = rig("");
    two_lane_issue(&r, 506);
    backdate(&r, 506, "android", 400);
    // Queued before the lane was assigned (its `updated` is older).
    set_m1(
        &r,
        506,
        vec![task_at("nixer-app-506-android", 506, "queued", "", 600)],
    );
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 506);
    assert_eq!(
        (a.worker.as_str(), a.state.as_str(), a.tries),
        ("m1", "assigned", 0)
    );
    assert_eq!(a.task_key, "nixer-app-506-android");
    assert_eq!(kinds(&r, 506), vec!["ack_existing_task".to_string()]);
    // Acked: later passes leave it alone, and its finish ends the lane.
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r, 506).worker, "m1");
    assert_eq!(kinds(&r, 506).len(), 1);
    set_m1(
        &r,
        506,
        vec![task_at("nixer-app-506-android", 506, "done", "success", 5)],
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r, 506).state, "passed");
}

#[test]
fn a_running_task_from_before_the_assignment_fails_closed() {
    let r = rig("");
    two_lane_issue(&r, 507);
    backdate(&r, 507, "android", 400);
    set_m1(
        &r,
        507,
        vec![task_at("nixer-app-507-android", 507, "running", "", 600)],
    );
    r.hub().outcome_tick().unwrap();
    let a = android(&r, 507);
    assert_eq!(a.state, "failed");
    assert!(a.detail.starts_with("not run:"), "{}", a.detail);
    assert!(kinds(&r, 507).contains(&"ack_prior_outcome".to_string()));
    assert!(!kinds(&r, 507).contains(&"ack_existing_task".to_string()));
}

//! #363: the ack timeout moved a lane to another worker although its worker
//! already had the task (nixer-app #410: started and failed on the Mini,
//! labelled again, moved to the M1 after 4 minutes with no reason given).
//!
//! The issue below has its android lane on `m1` (remote) and its ios lane on
//! `mini`. Each test gives `m1` a timeline in its `/status` and checks what
//! the hub does with the android lane.

use super::*;

const N: i64 = 410;
const KEY: &str = "nixer-app-410-android";

/// RFC 3339 for `secs` seconds ago.
fn ago(secs: i64) -> String {
    crate::rfc3339::millis(
        jiff::Timestamp::now()
            .checked_sub(jiff::SignedDuration::from_secs(secs))
            .unwrap(),
    )
}

/// The android task on m1 as `/status` shows it, last written or finished
/// `secs` ago.
fn m1_task(st: &str, outcome: &str, secs: i64) -> Value {
    let mut t = task(KEY, N, st, outcome);
    t["updated"] = json!(ago(secs));
    if matches!(
        st,
        "done" | "waiting" | "failed" | "cancelled" | "needs_attention"
    ) {
        t["finished_at"] = json!(ago(secs));
    }
    t
}

fn setup() -> Rig {
    let r = rig("");
    two_lane_issue(&r, N);
    // mini passed its ios lane and is free, so it could take android.
    r.st.set(
        "mini",
        Some(status(
            &[],
            vec![task("nixer-app-410-ios", N, "waiting", "success")],
        )),
    );
    r
}

fn android(r: &Rig) -> HubLane {
    r.lanes(N)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap()
}

fn events(r: &Rig) -> Vec<String> {
    r.db.hub_events_for(REPO, N)
        .unwrap()
        .into_iter()
        .map(|e| format!("{} {}", e.kind, e.detail))
        .collect()
}

fn moved_to_mini(r: &Rig) -> bool {
    r.gh.labels(N).contains(&"atr:mini:android".to_string())
}

#[test]
fn a_lane_whose_worker_shows_nothing_is_reassigned_and_says_why() {
    // (a) unacked and never started.
    let r = setup();
    r.st.set("m1", Some(status(&[], vec![])));
    backdate(&r, N, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!((a.worker.as_str(), a.tries), ("mini", 1));
    assert!(moved_to_mini(&r));
    assert!(
        a.detail
            .contains("m1 showed no task for this lane (no start, finish or fail) within 180s"),
        "{}",
        a.detail
    );
    assert!(a.detail.contains("waited 40"), "{}", a.detail);
}

#[test]
fn a_task_that_started_and_failed_before_the_assignment_is_not_reassigned() {
    // (b) the #410 timeline: start and fail on m1, then the hub assigns the
    // lane to m1 again and m1 starts nothing (a worker older than #363).
    let r = setup();
    r.st.set(
        "m1",
        Some(status(&[], vec![m1_task("failed", "agent_error", 3600)])),
    );
    // Inside the window: the hub waits for m1, the old fail is not the outcome.
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r).state, "assigned");
    // Past the ack timeout: kept on m1 and ended with m1's recorded fail.
    backdate(&r, N, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!(
        (
            a.worker.as_str(),
            a.state.as_str(),
            a.tries,
            a.task_key.as_str()
        ),
        ("m1", "failed", 0, KEY)
    );
    assert!(!moved_to_mini(&r), "{:?}", r.gh.labels(N));
    assert!(
        a.detail
            .contains("m1 has nixer-app-410-android failed from before this assignment")
            && a.detail
                .contains("its last outcome stands (failed: agent_error)"),
        "{}",
        a.detail
    );
    let ev = events(&r);
    assert!(
        ev.iter()
            .any(|e| e.starts_with("ack_kept_on_worker m1 has")),
        "{ev:?}"
    );
    assert!(!ev.iter().any(|e| e.starts_with("ack_timeout")), "{ev:?}");
}

#[test]
fn a_task_that_finished_before_the_assignment_is_not_reassigned() {
    // (c) finished green on m1 before the assignment.
    let r = setup();
    r.st.set(
        "m1",
        Some(status(&[], vec![m1_task("done", "success", 3600)])),
    );
    backdate(&r, N, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "passed"));
    assert!(!moved_to_mini(&r));
    assert!(
        a.detail
            .contains("its last outcome stands (passed: success)"),
        "{}",
        a.detail
    );
}

#[test]
fn a_task_still_running_from_before_the_assignment_is_the_ack() {
    let r = setup();
    r.st.set(
        "m1",
        Some(status(&[KEY], vec![m1_task("running", "", 3600)])),
    );
    backdate(&r, N, "android", 400);
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!(
        (a.worker.as_str(), a.state.as_str(), a.task_key.as_str()),
        ("m1", "assigned", KEY)
    );
    assert!(!moved_to_mini(&r));
    // Its finish after the assignment is the lane's outcome.
    r.st.set(
        "m1",
        Some(status(&[], vec![m1_task("waiting", "success", 0)])),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r).state, "passed");
}

#[test]
fn an_assignment_after_a_prior_failure_acks_on_the_worker_s_new_run() {
    // (d) a worker with #363 queues the failed task again when the hub
    // assigns it: the new run is the ack and its result is the outcome.
    let r = setup();
    r.st.set(
        "m1",
        Some(status(&[], vec![m1_task("failed", "agent_error", 3600)])),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r).task_key, "");
    r.st.set("m1", Some(status(&[KEY], vec![m1_task("running", "", 0)])));
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!((a.state.as_str(), a.task_key.as_str()), ("assigned", KEY));
    // Far past the ack timeout it stays on m1: it was acked.
    backdate(&r, N, "android", 4000);
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r).worker, "m1");
    r.st.set(
        "m1",
        Some(status(&[], vec![m1_task("waiting", "success", 0)])),
    );
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "passed"));
    assert!(!moved_to_mini(&r));
}

#[test]
fn a_worker_that_will_not_run_it_again_ends_the_lane_at_once() {
    // (d) the worker says why it does not start the task (`hub_skip` for
    // this claim): the hub ends the lane with the recorded outcome now,
    // without waiting out the ack timeout.
    let r = setup();
    let claimed = android(&r).created;
    let mut t = m1_task("needs_attention", "", 3600);
    t["hub_skip"] = json!({"claimed_at": claimed, "reason": "it needs attention"});
    r.st.set("m1", Some(status(&[], vec![t])));
    r.hub().outcome_tick().unwrap();
    let a = android(&r);
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "failed"));
    assert!(!moved_to_mini(&r));
    assert!(
        a.detail
            .contains("m1 did not run nixer-app-410-android again: it needs attention"),
        "{}",
        a.detail
    );

    // A skip for an earlier assignment is not an answer to this one.
    let r = setup();
    let mut t = m1_task("needs_attention", "", 3600);
    t["hub_skip"] = json!({"claimed_at": ago(7200), "reason": "old"});
    r.st.set("m1", Some(status(&[], vec![t])));
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r).state, "assigned");
}

#[test]
fn an_owner_reassign_request_still_moves_a_lane_with_an_old_task() {
    let r = setup();
    r.st.set(
        "m1",
        Some(status(&[], vec![m1_task("failed", "agent_error", 3600)])),
    );
    let mut a = android(&r);
    a.detail = crate::db::HUB_REASSIGN_MARK.into();
    r.db.hub_update_lane(&a).unwrap();
    r.hub().outcome_tick().unwrap();
    assert_eq!(android(&r).worker, "mini");
}

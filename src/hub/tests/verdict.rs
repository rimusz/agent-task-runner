//! #362: a proof lane passes only on its own `VERDICT: PASS`. an app repo issue
//! (iOS): the lane agent ended "still NOT PROVEN", the task rested green on
//! the hub host, and the hub sent `verdict="passed"`.

use super::*;
use policy::NOT_PROVEN;

/// A resting proof task with the verdict a worker shows for it: `Some(None)`
/// is a null verdict (no line), `None` no field (a worker older than #362).
fn proof(key: &str, issue: i64, st: &str, verdict: Option<Option<&str>>) -> Value {
    let mut t = json!({"key": key, "issue": issue, "repo": "app-repo", "role": "worker",
                       "parent": null, "status": st, "last_outcome": "success", "why": ""});
    match verdict {
        None => {}
        Some(None) => {
            t["verdict"] = Value::Null;
            t["verdict_line"] = Value::Null;
        }
        Some(Some(w)) => {
            t["verdict"] = json!(w);
            t["verdict_line"] = json!(format!("VERDICT: {w} — see the run log"));
        }
    }
    t
}

fn outcome(t: Value, lane: Option<&str>, kind: &str) -> LaneOutcome {
    lane_outcome_kind(&json!({"tasks": [t]}), &["app-repo"], 432, lane, None, kind).1
}

#[test]
fn a_proof_lane_passes_only_on_pass() {
    let ios = |v| {
        outcome(
            proof("app-repo-432-ios", 432, "waiting", v),
            Some("ios"),
            "proof",
        )
    };
    assert_eq!(
        ios(Some(Some("PASS"))),
        LaneOutcome::Passed("VERDICT: PASS — see the run log".into())
    );
    assert_eq!(
        ios(Some(Some("NOT PROVEN"))),
        LaneOutcome::NotProven("VERDICT: NOT PROVEN — see the run log".into())
    );
    assert_eq!(
        ios(Some(Some("FLAKY"))),
        LaneOutcome::NotProven("VERDICT: FLAKY — see the run log".into())
    );
    assert_eq!(
        ios(Some(Some("FAIL"))),
        LaneOutcome::ProofFailed("VERDICT: FAIL — see the run log".into())
    );
    match ios(Some(None)) {
        LaneOutcome::NotProven(d) => assert!(d.contains("no VERDICT line"), "{d}"),
        other => panic!("{other:?}"),
    }
    match ios(None) {
        LaneOutcome::NotProven(d) => assert!(d.contains("upgrade"), "{d}"),
        other => panic!("{other:?}"),
    }
    // A whole-issue proof lane (`atr:test` on one worker) is held to it too.
    let whole = outcome(
        proof("app-repo-432", 432, "done", Some(Some("NOT PROVEN"))),
        None,
        "proof",
    );
    assert!(matches!(whole, LaneOutcome::NotProven(_)), "{whole:?}");
    // A failed run is a failure whatever the text says.
    let mut failed = proof("app-repo-432-ios", 432, "done", Some(Some("PASS")));
    failed["last_outcome"] = json!("failed");
    assert!(matches!(
        outcome(failed, Some("ios"), "proof"),
        LaneOutcome::Failed(_)
    ));
    // Still running: pending, whatever an earlier turn said.
    let running = proof("app-repo-432-ios", 432, "running", Some(Some("FAIL")));
    assert_eq!(outcome(running, Some("ios"), "proof"), LaneOutcome::Pending);
}

#[test]
fn coding_and_research_lanes_have_no_verdict_contract() {
    for kind in ["coding", "research"] {
        let t = proof("app-repo-432", 432, "waiting", None);
        assert!(
            matches!(outcome(t, None, kind), LaneOutcome::Passed(_)),
            "{kind}"
        );
    }
    let t = proof("app-repo-432", 432, "waiting", Some(Some("NOT PROVEN")));
    assert!(matches!(
        outcome(t, None, "research"),
        LaneOutcome::Passed(_)
    ));
}

/// #528: a worker shows a `verdict` on a coding task only when it targets an
/// existing pull request (#512). Its commits are pushed, but the lane passes
/// only on `PASS`, like a proof lane.
#[test]
fn a_pr_code_lane_passes_only_on_pass() {
    let code = |v| outcome(proof("app-repo-432", 432, "waiting", v), None, "coding");
    assert_eq!(
        code(Some(Some("PASS"))),
        LaneOutcome::Passed("VERDICT: PASS — see the run log".into())
    );
    assert_eq!(
        code(Some(Some("NOT PROVEN"))),
        LaneOutcome::NotProven("VERDICT: NOT PROVEN — see the run log".into())
    );
    assert_eq!(
        code(Some(Some("FLAKY"))),
        LaneOutcome::NotProven("VERDICT: FLAKY — see the run log".into())
    );
    match code(Some(None)) {
        LaneOutcome::NotProven(d) => assert!(d.contains("no VERDICT line"), "{d}"),
        other => panic!("{other:?}"),
    }
    // A plain coding task (no `verdict` field) passes on delivery.
    assert!(matches!(code(None), LaneOutcome::Passed(_)));
}

fn lane_of(state: &str, name: &str) -> HubLane {
    HubLane {
        repo: REPO.into(),
        issue: 432,
        lane: name.into(),
        kind: "proof".into(),
        worker: if name == "ios" { "mhost" } else { "m1" }.into(),
        state: state.into(),
        ..HubLane::default()
    }
}

#[test]
fn the_cycle_verdict_is_not_proven_once_every_lane_has_ended() {
    let v = |a: &str, b: &str| verdict(&[lane_of(a, "ios"), lane_of(b, "android")]);
    assert_eq!(v("passed", "passed"), Some("passed"));
    assert_eq!(v(NOT_PROVEN, "passed"), Some(NOT_PROVEN));
    assert_eq!(v(NOT_PROVEN, NOT_PROVEN), Some(NOT_PROVEN));
    // It waits for the other lane, as a pass does.
    assert_eq!(v(NOT_PROVEN, "assigned"), None);
    // A final failure or an expiry still wins at once.
    assert_eq!(v(NOT_PROVEN, "failed"), Some("failed"));
    assert_eq!(v("failed", "assigned"), Some("failed"));
    assert_eq!(v(NOT_PROVEN, "expired"), Some("expired"));
}

#[test]
fn the_end_wake_names_the_verdict_and_the_lane() {
    let mut ios = lane_of(NOT_PROVEN, "ios");
    ios.task_key = "app-repo-432-ios".into();
    ios.detail = "VERDICT: NOT PROVEN — fixtures not reset".into();
    let android = lane_of("passed", "android");
    let msg = wake_message(REPO, 432, NOT_PROVEN, &[ios, android.clone()]);
    let first = msg.lines().next().unwrap();
    assert_eq!(
        first,
        format!("atr-hub: {REPO}#432 not_proven (ios not_proven)")
    );
    assert!(
        msg.contains(
            "ios: mhost not_proven (app-repo-432-ios): VERDICT: NOT PROVEN — fixtures not reset"
        ),
        "{msg}"
    );
    assert!(msg.contains("android: m1 passed"), "{msg}");
    // A pass reads as before.
    let msg = wake_message(REPO, 432, "passed", &[lane_of("passed", "ios"), android]);
    assert_eq!(
        msg.lines().next().unwrap(),
        format!("atr-hub: {REPO}#432 passed")
    );
}

/// The hub with a fake worker for each lane: mhost (local) runs ios, m1
/// (remote) runs android. Each ends green with `ios` as the iOS verdict.
fn cycle(n: i64, ios: Option<Option<&str>>) -> Rig {
    let r = rig("");
    two_lane_issue(&r, n);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![proof(&format!("app-repo-{n}-ios"), n, "waiting", ios)],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![proof(
                &format!("app-repo-{n}-android"),
                n,
                "done",
                Some(Some("PASS")),
            )],
        )),
    );
    r.hub().outcome_tick().unwrap();
    r
}

fn state_of(r: &Rig, n: i64, lane: &str) -> HubLane {
    r.lanes(n).into_iter().find(|l| l.lane == lane).unwrap()
}

#[test]
fn a_green_run_ends_the_cycle_by_its_verdict() {
    // (verdict on the iOS lane, ios lane state, cycle verdict)
    let cases: [(Option<Option<&str>>, &str, &str); 6] = [
        (Some(Some("PASS")), "passed", "passed"),
        (Some(Some("NOT PROVEN")), NOT_PROVEN, NOT_PROVEN),
        (Some(Some("FLAKY")), NOT_PROVEN, NOT_PROVEN),
        (Some(Some("FAIL")), "failed", "failed"),
        (Some(None), NOT_PROVEN, NOT_PROVEN),
        (None, NOT_PROVEN, NOT_PROVEN),
    ];
    for (i, (v, lane_state, cycle_verdict)) in cases.into_iter().enumerate() {
        let n = 600 + i as i64;
        let r = cycle(n, v);
        let ios = state_of(&r, n, "ios");
        assert_eq!(ios.state, lane_state, "{v:?}: {}", ios.detail);
        assert_eq!(ios.worker, "mhost", "{v:?}: never moved");
        assert_eq!(ios.tries, 0, "{v:?}: never retried");
        assert!(r.act.retries.lock().unwrap().is_empty(), "{v:?}");
        assert_eq!(state_of(&r, n, "android").state, "passed");
        let wakes = r.act.wakes.lock().unwrap().clone();
        assert_eq!(wakes.len(), 1, "{v:?}: {wakes:?}");
        let (_, text, urgent) = &wakes[0];
        assert!(
            text.starts_with(&format!("atr-hub: {REPO}#{n} {cycle_verdict}")),
            "{v:?}: {text}"
        );
        assert_eq!(*urgent, cycle_verdict != "passed", "{v:?}");
        if cycle_verdict != "passed" {
            assert!(text.contains(&format!("ios {lane_state}")), "{text}");
        }
        assert_eq!(
            r.db.hub_wake_record(REPO, n).unwrap().map(|w| w.0),
            Some(cycle_verdict.to_string()),
            "{v:?}"
        );
        // Later passes change nothing and wake nobody again.
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.act.wakes.lock().unwrap().len(), 1, "{v:?}");
        assert_eq!(state_of(&r, n, "ios").state, lane_state);
    }
}

/// #356 with #362: a review lane has its own PASS/CHANGES comment and no
/// proof verdict; a finished review task ends its lane as before.
#[test]
fn a_review_lane_is_not_held_to_the_proof_verdict() {
    assert!(!policy::needs_verdict("review", Some("review-cli")));
    assert!(!policy::needs_verdict("", Some("review-agy")));
    assert!(policy::needs_verdict("", Some("ios")));
    let t = proof("app-repo-432-review-cli", 432, "waiting", None);
    let o = outcome(t, Some("review-cli"), "review");
    assert!(matches!(o, LaneOutcome::Passed(_)), "{o:?}");
}

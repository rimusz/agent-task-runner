//! #299: a coding lane is over when its work is on GitHub. A task that only
//! replies ends green with its edits still in the worktree, and the hub used
//! to send `passed` for it: the worker's `waiting` was the whole evidence.

use super::*;

/// A whole-issue task row as a worker's `/status` shows it.
fn coding_task(n: i64, st: &str, output: &str) -> Value {
    let mut t = task(&format!("nixer-app-{n}"), n, st, "");
    t["output"] = json!(output);
    t["check_only"] = json!(false);
    t
}

/// The row of nixer-app#381: parked green, output `reply`, the agent's
/// edits uncommitted in the worktree.
fn left_in_tree(n: i64, st: &str) -> Value {
    let mut t = coding_task(n, st, "reply");
    t["undelivered"] = json!("3 uncommitted files");
    t
}

fn outcome(t: Value, kind: &str) -> LaneOutcome {
    let n = t["issue"].as_i64().unwrap();
    lane_outcome_kind(&status(&[], vec![t]), &["nixer-app"], n, None, None, kind).1
}

fn failed_why(o: LaneOutcome) -> String {
    match o {
        LaneOutcome::Failed(why) => why,
        other => panic!("expected a failed lane, got {other:?}"),
    }
}

#[test]
fn a_coding_lane_with_uncommitted_edits_is_not_passed() {
    for st in ["waiting", "done"] {
        assert_eq!(
            failed_why(outcome(left_in_tree(381, st), "coding")),
            "passed with nothing delivered: 3 uncommitted files in the worktree \
             (the task's output is reply)"
        );
    }
    let mut unpushed = coding_task(1, "waiting", "text");
    unpushed["undelivered"] = json!("1 unpushed commit");
    assert_eq!(
        failed_why(outcome(unpushed, "coding")),
        "passed with nothing delivered: 1 unpushed commit in the worktree \
         (the task's output is text)"
    );
    // Other kinds of lane are over when the task has answered, as before.
    for kind in ["proof", "research", ""] {
        assert!(
            matches!(
                outcome(left_in_tree(1, "waiting"), kind),
                LaneOutcome::Passed(_)
            ),
            "kind {kind:?}"
        );
    }
    assert!(matches!(
        lane_outcome_any(
            &status(&[], vec![left_in_tree(1, "waiting")]),
            &["nixer-app"],
            1,
            None,
            None
        )
        .1,
        LaneOutcome::Passed(_)
    ));
    // Still running or queued: pending, whatever an earlier turn left.
    assert_eq!(
        outcome(left_in_tree(1, "running"), "coding"),
        LaneOutcome::Pending
    );
}

#[test]
fn a_coding_lane_passes_on_delivery_and_on_a_clean_tree() {
    // A pull request on the task is delivery.
    let mut with_pr = left_in_tree(2, "waiting");
    with_pr["pr_url"] = json!("https://github.com/acme/nixer-app/pull/9");
    assert!(matches!(outcome(with_pr, "coding"), LaneOutcome::Passed(_)));
    // The worker ends a `pr` or `branch` task `needs_attention` itself when
    // nothing was delivered: one that rests green was checked there.
    for output in ["pr", "branch"] {
        assert!(
            matches!(
                outcome(coding_task(2, "waiting", output), "coding"),
                LaneOutcome::Passed(_)
            ),
            "{output}"
        );
    }
    // A task that only replies and left nothing behind (an answer, a worker
    // set to `coding_output = "reply"` whose run changed no file).
    assert!(matches!(
        outcome(coding_task(2, "waiting", "reply"), "coding"),
        LaneOutcome::Passed(_)
    ));
    // Check-only changes nothing by design.
    let mut check = left_in_tree(2, "done");
    check["check_only"] = json!(true);
    assert!(matches!(outcome(check, "coding"), LaneOutcome::Passed(_)));
    // A worker older than this rule reports no `undelivered`.
    let bare = task("nixer-app-2", 2, "waiting", "success");
    assert!(matches!(outcome(bare, "coding"), LaneOutcome::Passed(_)));
}

#[test]
fn the_workers_own_verdict_reaches_the_lane_in_its_words() {
    // What a worker shows for a `pr` task whose edits were never committed:
    // the row in `tasks[]` has no reason, the grouped view has it.
    let said = "passed with nothing delivered: 2 uncommitted files in the worktree";
    let mut st = status(&[], vec![coding_task(3, "needs_attention", "pr")]);
    st["groups"] = json!({"failing": [
        {"key": "other-1", "status": "failed", "why": "boom"},
        {"key": "nixer-app-3", "status": "needs_attention", "why": said},
    ]});
    let (key, o) = lane_outcome_kind(&st, &["nixer-app"], 3, None, None, "coding");
    assert_eq!(key.as_deref(), Some("nixer-app-3"));
    assert_eq!(failed_why(o), said);
    // No grouped view: the status is the reason, as before.
    assert_eq!(
        failed_why(outcome(coding_task(3, "needs_attention", "pr"), "coding")),
        "needs_attention"
    );
    // A reason on the row itself still wins.
    let mut t = coding_task(3, "failed", "pr");
    t["why"] = json!("own words");
    assert_eq!(failed_why(outcome(t, "coding")), "own words");
}

#[test]
fn the_hub_sends_failed_not_passed_for_a_coding_lane_with_nothing_delivered() {
    let r = rig("");
    r.gh.issue(REPO, 381, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    let lane = r.lanes(381).remove(0);
    assert_eq!(lane.kind, "coding");
    // The first look retries or moves the lane once; it never passes.
    for _ in 0..3 {
        r.st.set(
            &r.lanes(381)[0].worker,
            Some(status(&[], vec![left_in_tree(381, "waiting")])),
        );
        r.hub().outcome_tick().unwrap();
        assert_ne!(r.lanes(381)[0].state, "passed");
    }
    let lane = r.lanes(381).remove(0);
    assert_eq!(lane.state, "failed");
    assert!(lane.detail.contains(NOTHING_DELIVERED), "{}", lane.detail);
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0].1.contains("#381 failed"), "{}", wakes[0].1);
    assert!(
        wakes[0]
            .1
            .contains("passed with nothing delivered: 3 uncommitted files in the worktree"),
        "{}",
        wakes[0].1
    );

    // The same lane with a pull request on the task passes.
    let r = rig("");
    r.gh.issue(REPO, 382, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    let mut done = coding_task(382, "waiting", "pr");
    done["pr_url"] = json!("https://github.com/acme/nixer-app/pull/12");
    r.st.set(&r.lanes(382)[0].worker, Some(status(&[], vec![done])));
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(382)[0].state, "passed");
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert!(wakes[0].1.contains("#382 passed"), "{}", wakes[0].1);
}

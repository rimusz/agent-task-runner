//! #233: the hub leaves merged and closed GitHub issues/PRs alone. It does not
//! claim, adopt, retry, move, expire or end-wake them, and an open cycle whose
//! issue is merged or closed later is dropped without a word.

use super::*;

/// Kinds of the hub events recorded for one issue.
fn event_kinds(r: &Rig, n: i64) -> Vec<String> {
    r.db.hub_events_for(REPO, n)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

/// Make the "GitHub has it closed" answer for one issue `mins` old.
fn age_closed_note(r: &Rig, n: i64, mins: i64) {
    let at = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_mins(mins))
        .unwrap();
    let conn = rusqlite::Connection::open(r._dir.path().join("s.db")).unwrap();
    let changed = conn
        .execute(
            "UPDATE hub_notes SET at = ?1 WHERE repo = ?2 AND issue = ?3 AND kind = 'gh_closed'",
            rusqlite::params![crate::rfc3339::millis(at), REPO, n],
        )
        .unwrap();
    assert_eq!(changed, 1, "no closed note for #{n}");
}

fn fresh(mut t: Value) -> Value {
    t["updated"] = json!(crate::rfc3339::millis(jiff::Timestamp::now()));
    t
}

/// Nothing happened: no row, no wake (sent or recorded), no retry, no edit.
fn assert_untouched(r: &Rig, n: i64, edits: usize) {
    assert!(r.lanes(n).is_empty(), "{:?}", r.lanes(n));
    assert!(
        r.act.wakes.lock().unwrap().is_empty(),
        "{:?}",
        r.act.wakes.lock().unwrap()
    );
    assert_eq!(r.db.hub_wake(REPO, n).unwrap(), None);
    assert!(r.act.retries.lock().unwrap().is_empty());
    assert_eq!(r.gh.edits.lock().unwrap().len(), edits, "GitHub was edited");
    assert!(r.gh.comments.lock().unwrap().is_empty());
}

#[test]
fn a_task_left_on_a_worker_for_a_merged_or_closed_pr_is_not_adopted_and_wakes_nobody() {
    for state in [GhState::Merged, GhState::Closed] {
        let r = rig("");
        // The #363 shape: the PR is merged, a worker label and an intake
        // label are still on it, and the worker's task for it started hours
        // later and went `needs_attention`.
        r.gh.pr(REPO, 363, &["atr:m1:android", "atr:go"], "710ff767");
        r.gh.close(363, state);
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task("app-repo-363-android", 363, "needs_attention", "")],
            )),
        );
        for _ in 0..3 {
            r.hub().outcome_tick().unwrap();
            r.hub().outcome_tick_pushed().unwrap();
            assert_eq!(r.hub().intake_tick().unwrap(), 0, "{state:?}: claimed");
        }
        assert_untouched(&r, 363, 0);
        assert_eq!(
            r.gh.labels(363),
            vec!["atr:go", "atr:m1:android"],
            "labels of a closed PR are left alone"
        );
        assert!(event_kinds(&r, 363).is_empty(), "nothing was open to drop");
        assert_eq!(
            r.gh.state_calls(363),
            1,
            "{state:?}: GitHub is asked once, then the answer is remembered"
        );

        // After the recheck window GitHub is asked again. Still not open:
        // still nothing.
        age_closed_note(&r, 363, CLOSED_RECHECK_MINS + 1);
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.gh.state_calls(363), 2);
        assert_untouched(&r, 363, 0);

        // Reopened: once the window has passed the task is followed like any
        // other, and its end-wake goes out.
        r.gh.reopen(363);
        r.hub().outcome_tick().unwrap();
        assert!(r.lanes(363).is_empty(), "inside the window: not asked");
        age_closed_note(&r, 363, CLOSED_RECHECK_MINS + 1);
        r.hub().outcome_tick().unwrap();
        let lanes = r.lanes(363);
        assert_eq!(lanes.len(), 1, "{lanes:?}");
        assert_eq!(lanes[0].state, "failed");
        let wakes = r.act.wakes.lock().unwrap().clone();
        assert_eq!(wakes.len(), 1);
        assert!(wakes[0].1.contains("#363 failed"), "{}", wakes[0].1);
    }
}

#[test]
fn fresh_failed_proof_lanes_of_a_merged_pr_do_not_wake() {
    // The #343..#347 shape: both lanes finished (one failed) inside the
    // freshness window, and the PR has merged since.
    let r = rig("");
    r.gh.pr(REPO, 345, &["atr:mhost:ios"], "abc1234");
    r.gh.close(345, GhState::Merged);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![fresh(cli_task(
                "mhost-345-abc1234-ios",
                "app-repo",
                "failed",
                "failed",
            ))],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![fresh(cli_task(
                "m1-345-abc1234-android",
                "app-repo",
                "waiting",
                "success",
            ))],
        )),
    );
    for _ in 0..3 {
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick_pushed().unwrap();
    }
    assert_untouched(&r, 345, 0);
    assert_eq!(r.gh.state_calls(345), 1);

    // The same two tasks on an open PR are adopted and wake once.
    let r = rig("");
    r.gh.pr(REPO, 345, &["atr:mhost:ios"], "abc1234");
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![fresh(cli_task(
                "mhost-345-abc1234-ios",
                "app-repo",
                "failed",
                "failed",
            ))],
        )),
    );
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    assert_eq!(
        r.gh.state_calls(345),
        1,
        "adopt, the open-cycle sweep, the fail step and the wake share one read"
    );
}

#[test]
fn an_open_cycle_whose_pr_merges_is_dropped_without_retry_move_or_wake() {
    let r = rig("");
    two_lane_issue(&r, 11);
    // ios on mhost (local), android on m1 (remote), both running.
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-11-ios"],
            vec![task("app-repo-11-ios", 11, "running", "")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-11-android"],
            vec![task("app-repo-11-android", 11, "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(11).len(), 2);
    assert!(event_kinds(&r, 11).is_empty());
    let edits = r.gh.edits.lock().unwrap().len();
    let labels = r.gh.labels(11);

    // The PR merges. Both tasks then fail on the workers: a local retry and
    // a move off m1 would be due, and after them the end-wake.
    r.gh.close(11, GhState::Merged);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-11-ios", 11, "failed", "failed")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-11-android", 11, "needs_attention", "")],
        )),
    );
    let asked = r.gh.state_calls(11);
    r.hub().outcome_tick().unwrap();
    assert_untouched(&r, 11, edits);
    assert_eq!(r.gh.labels(11), labels, "labels of a merged PR stay");
    let events = r.db.hub_events_for(REPO, 11).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (events[0].kind.as_str(), events[0].detail.as_str()),
        ("issue_closed", "merged")
    );
    assert_eq!(r.gh.state_calls(11), asked + 1);

    // Nothing comes back: the task still on m1 is not adopted, the leftover
    // worker labels start no claim, and GitHub is not asked again.
    for _ in 0..3 {
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick_pushed().unwrap();
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
    }
    assert_untouched(&r, 11, edits);
    assert_eq!(event_kinds(&r, 11), vec!["issue_closed"]);
    assert_eq!(r.gh.state_calls(11), asked + 1);
    // The workers are free for the next issue.
    r.gh.issue(REPO, 12, &["atr:code"]);
    r.st.set("mhost", Some(status(&[], vec![])));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
}

#[test]
fn a_closed_issue_is_not_retried_or_moved_between_scheduled_polls() {
    // A worker's pushed report starts a pass that does not sweep open cycles;
    // the retry/move step asks GitHub itself.
    let r = rig("");
    two_lane_issue(&r, 13);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-13-ios", 13, "failed", "failed")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-13-android", 13, "failed", "failed")],
        )),
    );
    let edits = r.gh.edits.lock().unwrap().len();
    r.gh.close(13, GhState::Closed);
    r.hub().outcome_tick_pushed().unwrap();
    assert_untouched(&r, 13, edits);
    let events = r.db.hub_events_for(REPO, 13).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (events[0].kind.as_str(), events[0].detail.as_str()),
        ("issue_closed", "closed")
    );
}

#[test]
fn an_unacked_lane_of_a_closed_issue_is_not_reassigned_and_nobody_is_told() {
    let r = rig("");
    two_lane_issue(&r, 21);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-21-ios", 21, "waiting", "success")],
        )),
    );
    // m1 never shows a task for android; past the ack timeout the lane would
    // move to mhost and the notify agent would be told.
    backdate(&r, 21, "android", 400);
    let edits = r.gh.edits.lock().unwrap().len();
    r.gh.close(21, GhState::Closed);
    r.hub().outcome_tick_pushed().unwrap();
    assert_untouched(&r, 21, edits);
    assert_eq!(event_kinds(&r, 21), vec!["issue_closed"]);
}

#[test]
fn a_stale_cycle_of_a_merged_pr_is_dropped_not_expired() {
    let r = rig("cycle_max_age = \"1h\"");
    two_lane_issue(&r, 353);
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-353-ios"],
            vec![task("app-repo-353-ios", 353, "running", "")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &["app-repo-353-android"],
            vec![task("app-repo-353-android", 353, "running", "")],
        )),
    );
    backdate(&r, 353, "ios", 3700);
    backdate(&r, 353, "android", 3700);
    let edits = r.gh.edits.lock().unwrap().len();
    let labels = r.gh.labels(353);
    r.gh.close(353, GhState::Merged);
    // A pushed pass: only the expiry step itself can notice.
    r.hub().outcome_tick_pushed().unwrap();
    assert_untouched(&r, 353, edits);
    assert_eq!(r.gh.labels(353), labels, "expiry must not take labels off");
    assert_eq!(event_kinds(&r, 353), vec!["issue_closed"]);
}

#[test]
fn a_wake_still_owed_when_the_pr_merges_is_never_sent() {
    // The #363 wake record: the cycle had its verdict, tincan kept failing,
    // and the PR was merged before a send got through.
    let r = rig("");
    r.gh.issue(REPO, 15, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-15", 15, "needs_attention", "")],
        )),
    );
    *r.act.fail_wake.lock().unwrap() = true;
    // First pass: the local retry. Second: finally failed, one send fails.
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        r.db.hub_wake(REPO, 15).unwrap(),
        Some(("pending".to_string(), 1))
    );
    let edits = r.gh.edits.lock().unwrap().len();

    r.gh.close(15, GhState::Merged);
    *r.act.fail_wake.lock().unwrap() = false;
    for _ in 0..3 {
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick_pushed().unwrap();
    }
    assert!(r.act.wakes.lock().unwrap().is_empty());
    assert_eq!(r.db.hub_wake(REPO, 15).unwrap(), None);
    assert!(r.lanes(15).is_empty());
    assert_eq!(r.gh.edits.lock().unwrap().len(), edits);
    assert_eq!(event_kinds(&r, 15), vec!["issue_closed"]);
}

#[test]
fn a_finished_cycle_stays_as_history_when_its_issue_closes_afterwards() {
    let r = rig("");
    r.gh.issue(REPO, 16, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-16", 16, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    let asked = r.gh.state_calls(16);

    r.gh.close(16, GhState::Closed);
    for _ in 0..3 {
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.hub().intake_tick().unwrap(), 0);
    }
    assert_eq!(r.lanes(16).len(), 1, "the finished row is kept");
    assert_eq!(r.db.hub_wake(REPO, 16).unwrap().unwrap().0, "sent");
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
    assert_eq!(
        r.gh.state_calls(16),
        asked,
        "a settled cycle costs no GitHub read"
    );
    assert!(event_kinds(&r, 16).is_empty());
}

#[test]
fn when_github_does_not_answer_nothing_is_adopted_and_no_claimed_wake_is_lost() {
    let r = rig("");
    *r.gh.fail_state.lock().unwrap() = true;
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-347-android", 347, "needs_attention", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert_untouched(&r, 347, 0);
    assert_eq!(r.gh.state_calls(347), 2, "asked again on every pass");
    assert!(
        r.db.hub_note_at(REPO, 347, "gh_closed", "")
            .unwrap()
            .is_none(),
        "no answer is not a closed answer"
    );

    // A cycle the hub claimed itself goes on as before: retried once, then
    // its end-wake is sent.
    r.gh.issue(REPO, 15, &["atr:code"]);
    r.hub().intake_tick().unwrap();
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-15", 15, "failed", "failed")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(*r.act.retries.lock().unwrap(), vec!["app-repo-15"]);
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0].1.contains("#15 failed"), "{}", wakes[0].1);
    assert_eq!(r.lanes(15).len(), 1);

    // GitHub answers again: the waiting task is adopted on the next pass.
    *r.gh.fail_state.lock().unwrap() = false;
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.lanes(347).len(), 1);
    assert_eq!(r.act.wakes.lock().unwrap().len(), 2);
}

#[test]
fn real_gh_tells_open_closed_and_merged_apart_in_one_call() {
    use super::super::io::{gh_state_args, parse_gh_state};
    assert_eq!(
        gh_state_args("acme/app-repo", 363),
        [
            "issue",
            "view",
            "363",
            "--repo",
            "acme/app-repo",
            "--json",
            "number,state"
        ]
    );
    let parse = |s: &str| parse_gh_state(s.as_bytes());
    assert_eq!(
        parse(r#"{"number":1,"state":"OPEN"}"#).unwrap(),
        GhState::Open
    );
    assert_eq!(
        parse(r#"{"number":1,"state":"CLOSED"}"#).unwrap(),
        GhState::Closed
    );
    assert_eq!(
        parse(r#"{"number":1,"state":"merged"}"#).unwrap(),
        GhState::Merged
    );
    assert!(parse(r#"{"number":1}"#).is_err(), "no state is not open");
    assert!(parse(r#"{"number":1,"state":"DRAFT"}"#).is_err());
    assert!(parse("not json").is_err());

    // Through the real `gh` wrapper: a pull request number is answered by
    // `issue view` too, and a failing gh is an error, never "closed".
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    std::fs::write(
        &gh,
        r#"#!/bin/sh
case "$1 $2 $3" in
  "issue view 350") printf '%s\n' '{"number":350,"state":"OPEN"}' ;;
  "issue view 351") printf '%s\n' '{"number":351,"state":"MERGED"}' ;;
  "issue view 352") printf '%s\n' '{"number":352,"state":"CLOSED"}' ;;
  *) echo "HTTP 502" >&2; exit 1 ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&gh).unwrap().permissions();
        p.set_mode(0o755);
        std::fs::set_permissions(&gh, p).unwrap();
    }
    let cfg = crate::config::parse_config_toml(
        "[[provider]]\nname=\"claude\"\nkind=\"claude\"\ncli=\"/bin/true\"\n",
    )
    .unwrap();
    let api = RealGh {
        cfg: &cfg,
        config_path: &dir.path().join("config.toml"),
        gh: gh.display().to_string(),
    };
    assert_eq!(api.state("acme/app-repo", 350).unwrap(), GhState::Open);
    assert_eq!(api.state("acme/app-repo", 351).unwrap(), GhState::Merged);
    assert_eq!(api.state("acme/app-repo", 352).unwrap(), GhState::Closed);
    assert!(api.state("acme/app-repo", 353).is_err());
}

#[test]
fn a_touched_note_keeps_one_row_and_moves_its_time() {
    let r = rig("");
    assert_eq!(r.db.hub_note_at(REPO, 9, "gh_closed", "").unwrap(), None);
    r.db.hub_note_touch(REPO, 9, "gh_closed", "").unwrap();
    age_closed_note(&r, 9, 30);
    let old = r.db.hub_note_at(REPO, 9, "gh_closed", "").unwrap().unwrap();
    r.db.hub_note_touch(REPO, 9, "gh_closed", "").unwrap();
    let new = r.db.hub_note_at(REPO, 9, "gh_closed", "").unwrap().unwrap();
    assert!(new > old, "{old} -> {new}");
    // Another issue, kind or signature is another note.
    assert_eq!(r.db.hub_note_at(REPO, 10, "gh_closed", "").unwrap(), None);
    assert_eq!(
        r.db.hub_note_at(REPO, 9, "class_release", "").unwrap(),
        None
    );
    assert!(r.db.hub_noted(REPO, 9, "gh_closed", "").unwrap());
}

#[test]
fn a_closed_issue_with_only_a_passed_lane_loses_its_cycle() {
    // #295: one passed proof lane, no second lane, so no verdict and no wake.
    for state in [GhState::Closed, GhState::Merged] {
        let r = rig("");
        r.gh.pr(REPO, 295, &[], "abc1234");
        let lane = HubLane {
            repo: REPO.into(),
            issue: 295,
            lane: "ios".into(),
            intake: String::new(),
            kind: "proof".into(),
            worker: "mhost".into(),
            label: String::new(),
            state: "passed".into(),
            tries: 0,
            misses: 0,
            task_key: "mhost-295-abc1234-ios".into(),
            detail: String::new(),
            created: crate::rfc3339::millis(jiff::Timestamp::now()),
            head_sha: "abc1234".into(),
            labels_sig: String::new(),
            route_reason: String::new(),
            seen_detail: String::new(),
        };
        r.db.hub_insert_lane_if_absent(&lane).unwrap();
        // Open: the cycle stays.
        r.hub().outcome_tick().unwrap();
        assert_eq!(r.lanes(295).len(), 1);
        r.gh.close(295, state);
        r.hub().outcome_tick().unwrap();
        assert_untouched(&r, 295, 0);
        assert_eq!(event_kinds(&r, 295), vec!["issue_closed"], "{state:?}");
    }
}

/// What GitHub says about the item of each needs_attention task, as the
/// dashboard reads it.
fn attention_notes(r: &Rig) -> HashMap<(String, i64), String> {
    super::dash::gh_ended_of(&r.db.hub_notes_kind(NOTE_ATTENTION_GH).unwrap())
}

/// Make every needs_attention answer `mins` old.
fn age_attention_notes(r: &Rig, mins: i64) {
    let at = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_mins(mins))
        .unwrap();
    let conn = rusqlite::Connection::open(r._dir.path().join("s.db")).unwrap();
    conn.execute(
        "UPDATE hub_notes SET at = ?1 WHERE kind = ?2",
        rusqlite::params![crate::rfc3339::millis(at), NOTE_ATTENTION_GH],
    )
    .unwrap();
}

/// A task that ended needs_attention in the last day: the hub asks GitHub
/// about its pull request (else its issue), once per recheck window, only
/// for a repo it has a `[[repo]]` for, and keeps the answer so the dashboard
/// does not count a merged or closed one as stuck. A reopened one counts
/// again after the window. Nothing is edited or woken.
#[test]
fn the_hub_keeps_whether_a_needs_attention_pull_request_is_merged() {
    let r = rig("");
    r.gh.close(41, GhState::Merged);
    let mut a = fresh(task("app-repo-40", 40, "needs_attention", ""));
    a["pr_url"] = json!(format!("https://github.com/{REPO}/pull/41"));
    let mut b = fresh(task("app-repo-50", 50, "needs_attention", ""));
    b["issue_url"] = json!(format!("https://github.com/{REPO}/issues/50"));
    // A repo this hub has no [[repo]] for.
    let mut c = fresh(task("other-60", 60, "needs_attention", ""));
    c["pr_url"] = json!("https://github.com/example/other-repo/pull/61");
    // Older than a day: history.
    let mut d = task("app-repo-70", 70, "needs_attention", "");
    d["updated"] = json!("2026-01-01T00:00:00Z");
    d["pr_url"] = json!(format!("https://github.com/{REPO}/pull/71"));
    // Not needs_attention.
    let mut e = fresh(task("app-repo-80", 80, "failed", ""));
    e["pr_url"] = json!(format!("https://github.com/{REPO}/pull/81"));
    r.st.set("m1", Some(status(&[], vec![a, b, c, d, e])));
    // A pushed report never asks GitHub, also before any scheduled poll.
    r.hub().outcome_tick_pushed().unwrap();
    assert_eq!(r.gh.state_calls(41), 0);
    assert!(attention_notes(&r).is_empty());
    for _ in 0..2 {
        r.hub().outcome_tick().unwrap();
        r.hub().outcome_tick_pushed().unwrap();
    }
    let merged: HashMap<(String, i64), String> =
        [((REPO.to_string(), 41), "merged".to_string())].into();
    assert_eq!(attention_notes(&r), merged);
    assert_eq!(r.gh.state_calls(41), 1, "asked once in the window");
    assert_eq!(r.gh.state_calls(50), 1);
    for n in [61, 71, 81] {
        assert_eq!(r.gh.state_calls(n), 0, "#{n} asked");
    }
    assert!(r.act.wakes.lock().unwrap().is_empty());
    assert!(r.gh.edits.lock().unwrap().is_empty());

    // Reopened: after the window the next answer replaces the old one.
    r.gh.reopen(41);
    r.gh.close(50, GhState::Closed);
    age_attention_notes(&r, CLOSED_RECHECK_MINS + 1);
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.gh.state_calls(41), 2);
    let closed: HashMap<(String, i64), String> =
        [((REPO.to_string(), 50), "closed".to_string())].into();
    assert_eq!(attention_notes(&r), closed);
}

/// Make one needs_attention answer `mins` old.
fn age_attention_note(r: &Rig, n: i64, mins: i64) {
    let at = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_mins(mins))
        .unwrap();
    let conn = rusqlite::Connection::open(r._dir.path().join("s.db")).unwrap();
    let changed = conn
        .execute(
            "UPDATE hub_notes SET at = ?1 WHERE repo = ?2 AND issue = ?3 AND kind = ?4",
            rusqlite::params![crate::rfc3339::millis(at), REPO, n, NOTE_ATTENTION_GH],
        )
        .unwrap();
    assert_eq!(changed, 1, "no attention note for #{n}");
}

/// A needs_attention answer is kept as long as the Failed tab reaches back
/// (30 days), so an older merged row there does not read "needs a look" again;
/// past that it is pruned. No task asks GitHub here, so the poll only prunes.
#[test]
fn needs_attention_answers_are_kept_as_long_as_the_failed_tab_reaches_back() {
    let r = rig("");
    let day = 24 * 60;
    for (n, mins) in [
        (3, 3 * day),
        (29, 29 * day),
        (31, 31 * day),
        (30, 30 * day + 60),
    ] {
        r.db.hub_note(REPO, n, NOTE_ATTENTION_GH, "merged").unwrap();
        age_attention_note(&r, n, mins);
    }
    r.hub().outcome_tick().unwrap();
    let mut kept: Vec<i64> = attention_notes(&r).into_keys().map(|(_, n)| n).collect();
    kept.sort();
    assert_eq!(kept, [3, 29], "kept 30 days, not two");
    assert_eq!(
        crate::hub::dash::FAILED_KEEP_DAYS,
        30,
        "the Failed tab's longest window"
    );
    for n in [3, 29, 30, 31] {
        assert_eq!(r.gh.state_calls(n), 0, "#{n} asked");
    }
}

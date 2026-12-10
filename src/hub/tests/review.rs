//! The review intake kind (#356): `[hub] review_labels` puts a read-only CLI
//! review lane and a read-only agy review lane on a pull request.

use super::*;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn review_rig(extra: &str) -> Rig {
    let r = rig_with_hub(&format!(
        "intake_labels = [\"atr:go\", \"atr:code\", \"atr:review\"]\n\
         coding_labels = [\"atr:code\"]\n\
         review_labels = [\"atr:review\"]\n{extra}"
    ));
    super::super::import_history(&r.db, &r.cfg).unwrap();
    r
}

#[test]
fn a_review_takes_research_slots_on_one_worker_or_two_and_never_a_testing_slot() {
    // Room for two research tasks: both lanes on the best worker.
    let d = decide(&IntakeKind::Review, &[v(Avail::Free, 0), v(Avail::Free, 0)]);
    assert_eq!(
        lanes_of(&d),
        vec![(Some("review-cli"), 0), (Some("review-agy"), 0)]
    );
    // One research slot each: one lane per worker.
    let a = with_room(v(Avail::Free, 0), 0, 0, 1, 0);
    let b = with_room(v(Avail::ProofBusy, 2), 0, 0, 1, 0);
    let d = decide(&IntakeKind::Review, &[a.clone(), b]);
    assert_eq!(
        lanes_of(&d),
        vec![(Some("review-cli"), 0), (Some("review-agy"), 1)]
    );
    // A testing slot is no help, and one research slot is not two lanes.
    let testing_only = with_room(v(Avail::Free, 0), 2, 2, 0, 2);
    assert_eq!(
        decide(&IntakeKind::Review, &[testing_only, a]),
        Decision::Wait
    );
    assert_eq!(
        decide(&IntakeKind::Review, &[v(Avail::Blocked("x".into()), 0)]),
        Decision::Wait
    );
}

#[test]
fn a_review_needs_room_for_two_projected_tasks_to_put_both_lanes_on_one_worker() {
    let mut tight = v(Avail::Free, 0);
    tight.fits_two = false;
    let d = decide(&IntakeKind::Review, &[tight, v(Avail::Free, 0)]);
    assert_eq!(
        lanes_of(&d),
        vec![(Some("review-cli"), 1), (Some("review-agy"), 1)]
    );
}

#[test]
fn a_review_label_on_a_plain_issue_is_not_claimed() {
    let r = review_rig("");
    r.gh.issue(REPO, 26, &["atr:review"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(26).is_empty());
    assert!(r.gh.edits.lock().unwrap().is_empty());
}

#[test]
fn a_review_label_listed_first_does_not_block_a_proof_on_a_plain_issue() {
    let r = rig_with_hub(
        "intake_labels = [\"atr:review\", \"atr:go\"]\n\
         review_labels = [\"atr:review\"]\n",
    );
    super::super::import_history(&r.db, &r.cfg).unwrap();
    r.gh.issue(REPO, 39, &["atr:review", "atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(39);
    assert!(
        !lanes.is_empty()
            && lanes
                .iter()
                .all(|l| l.kind != "review" && l.intake == "atr:go"),
        "{lanes:?}"
    );
    assert!(r.gh.labels(39).contains(&"atr:review".to_string()));
}

#[test]
fn review_labels_are_off_by_default_and_must_be_intake_labels() {
    let r = rig("");
    assert!(r.cfg.hub.review_labels.is_empty());
    assert_eq!(r.cfg.hub.kind_of("atr:go"), IntakeKind::Proof);
    let bad = crate::config::parse_config_toml(
        "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n[hub]\nenabled=true\nreview_labels=[\"atr:review\"]\n",
    );
    assert!(
        format!("{:#}", bad.unwrap_err()).contains("not in intake_labels"),
        "a review label must be an intake label"
    );
    let r = review_rig("");
    assert_eq!(r.cfg.hub.kind_of("atr:review"), IntakeKind::Review);
}

#[test]
fn labelling_a_pr_for_review_queues_one_cli_and_one_agy_lane_on_its_head() {
    let r = review_rig("audit_comment = true");
    r.gh.pr(REPO, 20, &["atr:review", "bug"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let edits = r.gh.edits.lock().unwrap().clone();
    assert_eq!(edits.len(), 1, "one edit per claim");
    assert_eq!(
        edits[0].1,
        vec![
            "atr:mhost:review-cli".to_string(),
            "atr:mhost:review-agy".to_string()
        ]
    );
    assert_eq!(edits[0].2, vec!["atr:review".to_string()]);
    let lanes = r.lanes(20);
    assert_eq!(lanes.len(), 2, "exactly two lanes and nothing else");
    for l in &lanes {
        assert_eq!(l.kind, "review");
        assert_eq!(l.head_sha, SHA);
        assert_eq!(l.state, "assigned");
        assert_eq!(l.intake, "atr:review");
    }
    let mut names: Vec<&str> = lanes.iter().map(|l| l.lane.as_str()).collect();
    names.sort();
    assert_eq!(names, ["review-agy", "review-cli"]);
    // Polled again: nothing new.
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(r.gh.edits.lock().unwrap().len(), 1);
}

#[test]
fn a_review_passes_when_both_lanes_answered_and_wakes_once() {
    let r = review_rig("");
    r.gh.pr(REPO, 21, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // One lane answered: still open, no wake.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-21-review-cli", 21, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().is_empty());
    assert_eq!(verdict(&r.lanes(21)), None);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                task("app-repo-21-review-agy", 21, "waiting", "success"),
                task("app-repo-21-review-cli", 21, "waiting", "success"),
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(verdict(&r.lanes(21)), Some("passed"));
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert!(wakes[0].1.contains("review-cli"), "{}", wakes[0].1);
    assert!(wakes[0].1.contains("review-agy"), "{}", wakes[0].1);
}

#[test]
fn a_review_lane_task_is_not_read_as_the_issue_s_coding_task() {
    let st = status(
        &[],
        vec![task("app-repo-5-review-cli", 5, "waiting", "success")],
    );
    let (key, o) = lane_outcome(&st, "app-repo", 5, None);
    assert_eq!((key, o), (None, LaneOutcome::Pending));
    let (key, o) = lane_outcome(&st, "app-repo", 5, Some("review-cli"));
    assert_eq!(key.as_deref(), Some("app-repo-5-review-cli"));
    assert!(matches!(o, LaneOutcome::Passed(_)));
    // A running review does not make the worker coding-busy.
    let w = worker("mhost", "local = true");
    let busy = view_for(
        &w,
        Some(&status(&["app-repo-5-review-cli"], vec![])),
        &[],
        (12, 0),
    );
    assert_eq!(busy.avail, Avail::Free);
}

#[test]
fn a_proof_label_waits_for_an_open_review_cycle_and_neither_side_drops_the_other() {
    let r = review_rig("review_class_label = \"atr:reviewing\"");
    r.gh.pr(REPO, 27, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert!(r.lanes(27).iter().all(|l| l.kind == "review"));
    // A proof is asked for while the review runs: it waits.
    let mut labels = r.gh.labels(27);
    labels.push("atr:go".into());
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    r.gh.set_labels(27, &refs);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(27).iter().all(|l| l.kind == "review"));
    assert!(r.gh.comments.lock().unwrap().is_empty());
    let labels = r.gh.labels(27);
    assert!(labels.contains(&"atr:go".to_string()), "{labels:?}");
    assert!(labels.contains(&"atr:reviewing".to_string()), "{labels:?}");
    // The review ends; the proof is claimed next and leaves review labels be.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                task("app-repo-27-review-agy", 27, "waiting", "success"),
                task("app-repo-27-review-cli", 27, "waiting", "success"),
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(verdict(&r.lanes(27)), Some("passed"));
    r.st.set("mhost", Some(status(&[], vec![])));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert!(r.lanes(27).iter().all(|l| l.kind == "proof"));
    let labels = r.gh.labels(27);
    assert!(!labels.contains(&"atr:go".to_string()), "{labels:?}");
    // The review's own end took its lane labels off (part 3).
    assert!(
        !labels.contains(&"atr:mhost:review-cli".to_string()),
        "{labels:?}"
    );
}

#[test]
fn a_review_label_waits_for_an_open_proof_cycle_and_neither_side_drops_the_other() {
    let r = review_rig("proof_class_label = \"atr:test\"");
    r.gh.pr(REPO, 22, &["atr:go"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.lanes(22)[0].kind, "proof");
    // The author asks for a review while the proof runs: no supersede, no
    // "more than one class label" comment, the proof lanes stay.
    let mut labels = r.gh.labels(22);
    labels.push("atr:review".into());
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    r.gh.set_labels(22, &refs);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(22).iter().all(|l| l.kind == "proof"));
    assert!(r.gh.comments.lock().unwrap().is_empty());
    assert!(r.gh.labels(22).contains(&"atr:review".to_string()));
    // The proof passes; the review is claimed next, and its claim leaves the
    // kept proof class label alone.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-22-ios", 22, "waiting", "success")],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-22-android", 22, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(verdict(&r.lanes(22)), Some("passed"));
    r.st.set("mhost", Some(status(&[], vec![])));
    r.st.set("m1", Some(status(&[], vec![])));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert!(r.lanes(22).iter().all(|l| l.kind == "review"));
    let labels = r.gh.labels(22);
    assert!(labels.contains(&"atr:test".to_string()), "{labels:?}");
    assert!(!labels.contains(&"atr:review".to_string()), "{labels:?}");
    assert!(
        labels.contains(&"atr:mhost:review-cli".to_string()),
        "{labels:?}"
    );
}

#[test]
fn a_new_head_sha_supersedes_an_open_review_cycle() {
    // Hub side only: the lanes are handed out again on the new head. The
    // worker reviewing that head again (a finished task under the same key)
    // is part 3 of #356.
    let r = review_rig("");
    r.gh.pr(REPO, 23, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.gh.set_head_sha(23, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    let lanes = r.lanes(23);
    assert_eq!(lanes.len(), 2);
    assert!(lanes
        .iter()
        .all(|l| l.kind == "review" && l.head_sha.starts_with("fedcba")));
}

/// A review lane task row with a finish time.
fn review_task(key: &str, n: i64, st: &str, finished_at: &str) -> Value {
    let mut t = task(key, n, st, if st == "running" { "" } else { "success" });
    t["updated"] = json!(finished_at);
    if st != "running" {
        t["finished_at"] = json!(finished_at);
    }
    t
}

#[test]
fn a_review_still_running_at_a_new_head_does_not_pass_the_new_cycle() {
    let r = review_rig("");
    // One worker, so the restart lands where the old runs are.
    r.st.set("m1", None);
    r.gh.pr(REPO, 41, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let at =
        |secs: i64| (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(secs)).to_string();
    let both = |st: &str, when: &str| {
        Some(status(
            &[],
            vec![
                review_task("app-repo-41-review-cli", 41, st, when),
                review_task("app-repo-41-review-agy", 41, st, when),
            ],
        ))
    };
    // Both lanes are reviewing the first head when a new commit lands.
    r.st.set("mhost", both("running", &at(0)));
    r.hub().outcome_tick().unwrap();
    r.gh.set_head_sha(41, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    let lanes = r.lanes(41);
    assert!(
        lanes.iter().all(|l| l.head_sha.starts_with("fedcba")),
        "{lanes:?}"
    );
    // Those runs end after the new lanes were claimed: they reviewed the old
    // head, so the new cycle stays open and nobody is woken.
    r.st.set("mhost", both("waiting", &at(5)));
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert_eq!(verdict(&r.lanes(41)), None, "{:?}", r.lanes(41));
    assert!(r.act.wakes.lock().unwrap().is_empty());
    // A stale failure does not fail the new cycle either.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                review_task("app-repo-41-review-cli", 41, "waiting", &at(5)),
                {
                    let mut t = review_task("app-repo-41-review-agy", 41, "failed", &at(5));
                    t["last_outcome"] = json!("error");
                    t
                },
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(verdict(&r.lanes(41)), None, "{:?}", r.lanes(41));
    // A later run of each lane (a follow-up on the new head) closes it.
    r.st.set("mhost", both("waiting", &at(60)));
    r.hub().outcome_tick().unwrap();
    assert_eq!(verdict(&r.lanes(41)), Some("passed"), "{:?}", r.lanes(41));
}

#[test]
fn a_review_that_ended_before_the_new_head_is_not_held_back() {
    let r = review_rig("");
    // One worker, so the restart lands where the old runs are.
    r.st.set("m1", None);
    r.gh.pr(REPO, 42, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // Only the CLI lane is still running at the push; agy answered already.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                review_task(
                    "app-repo-42-review-cli",
                    42,
                    "running",
                    "2020-01-01T00:00:00Z",
                ),
                review_task(
                    "app-repo-42-review-agy",
                    42,
                    "waiting",
                    "2020-01-01T00:00:00Z",
                ),
            ],
        )),
    );
    r.gh.set_head_sha(42, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    let later = (jiff::Timestamp::now() + jiff::SignedDuration::from_secs(60)).to_string();
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                review_task("app-repo-42-review-cli", 42, "waiting", &later),
                review_task("app-repo-42-review-agy", 42, "waiting", &later),
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    // The agy lane's next run counts; the CLI lane's first finish is the old run.
    let lanes = r.lanes(42);
    let state = |n: &str| lanes.iter().find(|l| l.lane == n).unwrap().state.clone();
    assert_eq!(state("review-agy"), "passed", "{lanes:?}");
    assert_ne!(state("review-cli"), "passed", "{lanes:?}");
}

/// Add `label` to issue `n`'s labels on the mock GitHub.
fn add_label(r: &Rig, n: i64, label: &str) {
    let mut labels = r.gh.labels(n);
    labels.push(label.into());
    let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    r.gh.set_labels(n, &refs);
}

#[test]
fn a_new_head_restarts_an_open_review_as_a_review_and_a_waiting_proof_keeps_waiting() {
    let r = review_rig("");
    r.gh.pr(REPO, 28, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    add_label(&r, 28, "atr:go");
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    r.gh.set_head_sha(28, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    let lanes = r.lanes(28);
    assert_eq!(lanes.len(), 2, "{lanes:?}");
    assert!(
        lanes
            .iter()
            .all(|l| l.kind == "review" && l.head_sha.starts_with("fedcba")),
        "{lanes:?}"
    );
    assert!(lanes.iter().all(|l| l.intake == "atr:review"), "{lanes:?}");
    assert!(r.gh.labels(28).contains(&"atr:go".to_string()));
}

/// Every worker of the rig stops answering, or answers again (idle).
fn workers_up(r: &Rig, up: bool) {
    for w in ["mhost", "m1"] {
        r.st.set(w, up.then(|| status(&[], vec![])));
    }
}

#[test]
fn a_restart_that_has_to_wait_stays_a_review_and_the_waiting_proof_keeps_waiting() {
    let r = review_rig("");
    r.gh.pr(REPO, 37, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    add_label(&r, 37, "atr:go");
    // A push while no worker can take the restart: it waits.
    workers_up(&r, false);
    r.gh.set_head_sha(37, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    assert!(r.lanes(37).is_empty(), "{:?}", r.lanes(37));
    let labels = r.gh.labels(37);
    assert!(labels.contains(&"atr:review".to_string()), "{labels:?}");
    assert!(labels.contains(&"atr:go".to_string()), "{labels:?}");
    assert!(!labels.iter().any(|l| l.contains(":review-")), "{labels:?}");
    // Still nobody: nothing else starts.
    r.hub().intake_tick().unwrap();
    assert!(r.lanes(37).is_empty());
    // Workers back: the review restarts on the new head, the proof waits.
    workers_up(&r, true);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(37);
    assert!(
        lanes
            .iter()
            .all(|l| l.kind == "review" && l.head_sha.starts_with("fedcba")),
        "{lanes:?}"
    );
    assert!(r.gh.labels(37).contains(&"atr:go".to_string()));
}

#[test]
fn a_restart_that_has_to_wait_stays_a_proof_and_the_waiting_review_keeps_waiting() {
    let r = review_rig("");
    r.gh.pr(REPO, 38, &["atr:go"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    add_label(&r, 38, "atr:review");
    workers_up(&r, false);
    r.gh.set_head_sha(38, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    assert!(r.lanes(38).is_empty(), "{:?}", r.lanes(38));
    let labels = r.gh.labels(38);
    assert!(labels.contains(&"atr:go".to_string()), "{labels:?}");
    assert!(labels.contains(&"atr:review".to_string()), "{labels:?}");
    r.hub().intake_tick().unwrap();
    assert!(r.lanes(38).is_empty());
    workers_up(&r, true);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(38);
    assert!(
        !lanes.is_empty()
            && lanes
                .iter()
                .all(|l| l.kind != "review" && l.head_sha.starts_with("fedcba")),
        "{lanes:?}"
    );
    assert!(r.gh.labels(38).contains(&"atr:review".to_string()));
}

#[test]
fn a_new_head_restarts_an_open_proof_as_a_proof_and_a_waiting_review_keeps_waiting() {
    let r = review_rig("");
    r.gh.pr(REPO, 29, &["atr:go"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    add_label(&r, 29, "atr:review");
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    r.gh.set_head_sha(29, "fedcba9876543210fedcba9876543210fedcba98");
    r.hub().intake_tick().unwrap();
    let lanes = r.lanes(29);
    assert!(!lanes.is_empty());
    assert!(
        lanes
            .iter()
            .all(|l| l.kind != "review" && l.head_sha.starts_with("fedcba")),
        "{lanes:?}"
    );
    assert!(lanes.iter().all(|l| l.intake == "atr:go"), "{lanes:?}");
    assert!(r.gh.labels(29).contains(&"atr:review".to_string()));
}

#[test]
fn a_worker_with_room_for_one_review_lane_says_it_needs_a_second_worker() {
    let mut tight = v(Avail::Free, 0);
    tight.fits_two = false;
    tight.two_why = "projected load 0.90/core > 0.85".into();
    let why = placement::wait_reason(&[tight], &["mhost"], &IntakeKind::Review);
    assert!(
        why.contains("room for one review lane only (projected load"),
        "{why}"
    );
    assert!(why.contains("needs a second worker"), "{why}");
    let one_slot = with_room(v(Avail::Free, 0), 0, 0, 1, 0);
    let why = placement::wait_reason(&[one_slot], &["mhost"], &IntakeKind::Review);
    assert!(why.contains("one review lane only"), "{why}");
}

#[test]
fn the_router_ignores_the_pull_request_s_provider_pin_for_a_review() {
    let labels = vec!["provider:claude".to_string()];
    assert!(Hub::strict_pin_for(&labels, &IntakeKind::Review).is_none());
    assert!(Hub::strict_pin_for(&labels, &IntakeKind::Proof).is_some());
    let r = review_rig("");
    let list = r
        .hub()
        .class_list_for(&["atr:test".to_string()], &IntakeKind::Review);
    let all: Vec<String> = r.cfg.providers.iter().map(|p| p.name.clone()).collect();
    assert_eq!(list, all);
}

#[test]
fn a_worker_that_watches_only_one_review_lane_label_is_skipped() {
    let r = review_rig("");
    let watching = |w: &str, label: &str| {
        let mut st = status(&[], vec![]);
        st["repos"] = json!([
            {"name": "app-repo", "enabled": true, "mode": "direct", "github": REPO, "label": label},
        ]);
        r.st.set(w, Some(st));
    };
    watching("mhost", "atr:mhost:review-cli");
    watching("m1", "atr:m1:review-cli,atr:m1:review-agy");
    r.gh.pr(REPO, 46, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lanes = r.lanes(46);
    assert_eq!(lanes.len(), 2);
    assert!(lanes.iter().all(|l| l.worker == "m1"), "{lanes:?}");
    // Nobody watches both: the review waits.
    watching("m1", "atr:m1:review-agy");
    r.gh.pr(REPO, 47, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(47).is_empty());
}

// ---- commit statuses (#356, part 2) -----------------------------------

fn with_verdict(mut t: Value, v: Value) -> Value {
    t["lane_result"] = v;
    t
}

#[test]
fn a_review_claim_sets_both_review_statuses_pending_on_the_head() {
    let r = review_rig("");
    r.gh.pr(REPO, 30, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    for ctx in ["atr/review-cli", "atr/review-agy"] {
        let (state, desc) = r.gh.status_of(SHA, ctx).expect(ctx);
        assert_eq!(state, "pending", "{ctx}");
        // Commit statuses are public: no worker (host) name (#408).
        assert_eq!(desc, "review on a worker", "{ctx}");
    }
    assert!(r.gh.status_of(SHA, "atr/ios").is_none());
    // Polled again: no second write of the same state.
    let n = r.gh.statuses.lock().unwrap().len();
    r.hub().intake_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.gh.statuses.lock().unwrap().len(), n);
}

#[test]
fn each_review_lane_sets_its_status_from_the_worker_s_verdict() {
    let r = review_rig("");
    r.gh.pr(REPO, 31, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                with_verdict(
                    task("app-repo-31-review-agy", 31, "waiting", "success"),
                    json!({"lane":"review-agy","sha":SHA,"verdict":"CHANGES"}),
                ),
                with_verdict(
                    task("app-repo-31-review-cli", 31, "waiting", "success"),
                    json!({"lane":"review-cli","sha":SHA,"verdict":"PASS"}),
                ),
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        r.gh.status_of(SHA, "atr/review-cli"),
        Some(("success".into(), "PASS".into()))
    );
    assert_eq!(
        r.gh.status_of(SHA, "atr/review-agy"),
        Some(("failure".into(), "CHANGES".into()))
    );
}

#[test]
fn a_review_lane_on_a_worker_that_went_away_is_error_never_failure() {
    let r = review_rig("retry_once = false");
    r.gh.pr(REPO, 32, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.st.set("mhost", None);
    for _ in 0..MISS_LIMIT {
        r.hub().outcome_tick().unwrap();
    }
    for ctx in ["atr/review-cli", "atr/review-agy"] {
        let (state, desc) = r.gh.status_of(SHA, ctx).expect(ctx);
        assert_eq!(state, "error", "{ctx}: {desc}");
        assert!(desc.contains("unreachable"), "{desc}");
        assert!(!desc.contains("mhost"), "{desc}");
        assert!(desc.contains("<worker>"), "{desc}");
    }
    assert!(!r
        .gh
        .statuses
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.state == "failure"));
}

#[test]
fn proof_lanes_mirror_pass_and_flaky_into_atr_ios_and_atr_android() {
    let r = review_rig("");
    r.gh.pr(REPO, 33, &["atr:go"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    assert_eq!(r.gh.status_of(SHA, "atr/ios").unwrap().0, "pending");
    assert_eq!(r.gh.status_of(SHA, "atr/android").unwrap().0, "pending");
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![with_verdict(
                task("app-repo-33-ios", 33, "waiting", "success"),
                json!({"lane":"ios","sha":SHA,"verdict":"PASS","passes":5,"of":5}),
            )],
        )),
    );
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![with_verdict(
                task("app-repo-33-android", 33, "waiting", "success"),
                json!({"lane":"android","sha":SHA,"verdict":"FLAKY","passes":3,"of":5}),
            )],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        r.gh.status_of(SHA, "atr/ios"),
        Some(("success".into(), "PASS 5/5".into()))
    );
    assert_eq!(
        r.gh.status_of(SHA, "atr/android"),
        Some(("failure".into(), "flaky 3/5".into()))
    );
}

#[test]
fn a_proof_lane_that_ran_on_another_commit_reports_there_and_errors_the_head() {
    let r = review_rig("");
    r.gh.pr(REPO, 34, &["atr:go"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let other = "1111111111111111111111111111111111111111";
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![with_verdict(
                task("app-repo-34-ios", 34, "waiting", "success"),
                json!({"lane":"ios","sha":other,"verdict":"PASS","passes":5,"of":5}),
            )],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.gh.status_of(other, "atr/ios").unwrap().0, "success");
    let (state, desc) = r.gh.status_of(SHA, "atr/ios").unwrap();
    assert_eq!(state, "error");
    assert!(desc.contains("ran on 1111111"), "{desc}");
}

#[test]
fn a_review_answer_about_another_commit_waits_for_the_answer_on_the_head() {
    let r = review_rig("");
    r.gh.pr(REPO, 35, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // The task still rests with its answer on an older head: not this lane's.
    answer_review(
        &r,
        35,
        "1111111111111111111111111111111111111111",
        "PASS",
        "PASS",
    );
    r.hub().outcome_tick().unwrap();
    assert!(r.lanes(35).iter().all(|l| l.state == "assigned"));
    assert!(r.lanes(35).iter().all(|l| !l.task_key.is_empty()), "acked");
    assert_eq!(r.gh.status_of(SHA, "atr/review-cli").unwrap().0, "pending");
    assert!(r.act.wakes.lock().unwrap().is_empty());
    // The rerun answers on the head, even one that started before the lane
    // was handed out again: the lane passes.
    answer_review(&r, 35, SHA, "PASS", "CHANGES");
    r.hub().outcome_tick().unwrap();
    assert!(r.lanes(35).iter().all(|l| l.state == "passed"));
    assert_eq!(
        r.gh.status_of(SHA, "atr/review-agy"),
        Some(("failure".into(), "CHANGES".into()))
    );
}

#[test]
fn a_stale_review_failure_does_not_fail_a_new_lane() {
    let r = review_rig("");
    r.gh.pr(REPO, 36, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let mut old = task("app-repo-36-review-cli", 36, "failed", "failed");
    old["finished_at"] = json!("2020-01-01T00:00:00Z");
    r.st.set("mhost", Some(status(&[], vec![old])));
    r.hub().outcome_tick().unwrap();
    assert!(r.act.retries.lock().unwrap().is_empty());
    let cli = r
        .lanes(36)
        .into_iter()
        .find(|l| l.lane == "review-cli")
        .unwrap();
    assert_eq!(cli.state, "assigned");
    assert!(cli.task_key.is_empty(), "a stale failure is not an ack");
}

#[test]
fn without_review_labels_the_hub_writes_no_status() {
    let r = rig("");
    r.gh.pr(REPO, 35, &["atr:go"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![task("app-repo-35-ios", 35, "waiting", "success")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert!(r.gh.statuses.lock().unwrap().is_empty());
}

// ---- author wake and superseded statuses (#356, part 3) ----------------

const NEW_SHA: &str = "fedcba9876543210fedcba9876543210fedcba98";

/// Both review lanes of `n` answered on `sha` with these verdicts.
fn answer_review(r: &Rig, n: i64, sha: &str, cli: &str, agy: &str) {
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                with_verdict(
                    task(&format!("app-repo-{n}-review-agy"), n, "waiting", "success"),
                    json!({"lane":"review-agy","sha":sha,"verdict":agy}),
                ),
                with_verdict(
                    task(&format!("app-repo-{n}-review-cli"), n, "waiting", "success"),
                    json!({"lane":"review-cli","sha":sha,"verdict":cli}),
                ),
            ],
        )),
    );
}

#[test]
fn a_review_pass_wakes_the_author_s_agent_once_with_every_status() {
    let r = review_rig("[hub.author_agents]\n\"Codex-Bot\" = \"codex-win\"\n");
    r.gh.pr(REPO, 40, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // Handed out and polled: no wake on start.
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().is_empty());
    answer_review(&r, 40, SHA, "PASS", "PASS");
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    let (agent, msg, urgent) = &wakes[0];
    assert_eq!(agent, "codex-win");
    assert!(!urgent);
    assert!(
        msg.starts_with(&format!("atr review: {REPO}#40 PASS")),
        "{msg}"
    );
    assert!(msg.contains(&format!("pull/40\nhead: {SHA}")), "{msg}");
    assert!(msg.contains("atr/review-cli: success PASS"), "{msg}");
    assert!(msg.contains("atr/review-agy: success PASS"), "{msg}");
    assert!(msg.contains("atr/ios: none"), "{msg}");
    assert!(msg.contains("atr/android: none"), "{msg}");
    // The lane labels come off once, so a later push starts no review.
    let edits = r.gh.edits.lock().unwrap().clone();
    let last = edits.last().unwrap();
    assert!(last.1.is_empty(), "{edits:?}");
    assert_eq!(
        last.2,
        vec![
            "atr:mhost:review-agy".to_string(),
            "atr:mhost:review-cli".into()
        ]
    );
    let n = edits.len();
    r.hub().outcome_tick().unwrap();
    r.hub().intake_tick().unwrap();
    assert_eq!(r.gh.edits.lock().unwrap().len(), n);
    r.gh.set_head_sha(40, NEW_SHA);
    r.hub().intake_tick().unwrap();
    assert!(r.gh.status_of(NEW_SHA, "atr/review-cli").is_none());
}

#[test]
fn a_review_with_changes_wakes_once_as_fail_and_an_unlisted_author_gets_notify_agent() {
    let r = review_rig("");
    r.gh.pr(REPO, 41, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    answer_review(&r, 41, SHA, "PASS", "CHANGES");
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    let wakes = r.act.wakes.lock().unwrap().clone();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    let (agent, msg, urgent) = &wakes[0];
    assert_eq!(agent, "app-team");
    assert!(urgent);
    assert!(
        msg.starts_with(&format!("atr review: {REPO}#41 FAIL")),
        "{msg}"
    );
    assert!(msg.contains("atr/review-agy: failure CHANGES"), "{msg}");
}

#[test]
fn a_review_lane_retried_after_a_failed_task_does_not_wake_until_it_ends() {
    let r = review_rig("");
    r.gh.pr(REPO, 42, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // The CLI review task failed on the worker (the agent crashed): retried.
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-42-review-agy"],
            vec![
                task("app-repo-42-review-cli", 42, "failed", "failed"),
                task("app-repo-42-review-agy", 42, "running", ""),
            ],
        )),
    );
    r.hub().outcome_tick().unwrap();
    assert_eq!(
        *r.act.retries.lock().unwrap(),
        vec!["app-repo-42-review-cli"]
    );
    assert!(r.act.wakes.lock().unwrap().is_empty(), "no wake mid-retry");
    assert_eq!(r.gh.status_of(SHA, "atr/review-cli").unwrap().0, "pending");
    // Both answer: one wake.
    answer_review(&r, 42, SHA, "PASS", "PASS");
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert_eq!(r.act.wakes.lock().unwrap().len(), 1);
}

#[test]
fn a_merged_review_pr_wakes_nobody() {
    let r = review_rig("");
    r.gh.pr(REPO, 43, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.gh.close(43, GhState::Merged);
    answer_review(&r, 43, SHA, "PASS", "PASS");
    r.hub().outcome_tick().unwrap();
    r.hub().outcome_tick().unwrap();
    assert!(r.act.wakes.lock().unwrap().is_empty());
}

#[test]
fn a_new_head_errors_the_old_head_s_pending_statuses_as_superseded() {
    let r = review_rig("");
    r.gh.pr(REPO, 44, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    // The CLI lane is done on the old head; the agy lane is still pending.
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![with_verdict(
                task("app-repo-44-review-cli", 44, "waiting", "success"),
                json!({"lane":"review-cli","sha":SHA,"verdict":"PASS"}),
            )],
        )),
    );
    r.hub().outcome_tick().unwrap();
    r.gh.set_head_sha(44, NEW_SHA);
    r.hub().intake_tick().unwrap();
    assert_eq!(
        r.gh.status_of(SHA, "atr/review-agy"),
        Some(("error".into(), "superseded".into()))
    );
    assert_eq!(
        r.gh.status_of(SHA, "atr/review-cli"),
        Some(("success".into(), "PASS".into()))
    );
    for ctx in ["atr/review-cli", "atr/review-agy"] {
        assert_eq!(r.gh.status_of(NEW_SHA, ctx).expect(ctx).0, "pending");
    }
    assert!(r.act.wakes.lock().unwrap().is_empty());
}

#[test]
fn pending_after_an_error_on_the_same_commit_is_written_again() {
    let r = review_rig("retry_once = false");
    r.gh.pr(REPO, 45, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.st.set("mhost", None);
    for _ in 0..MISS_LIMIT {
        r.hub().outcome_tick().unwrap();
    }
    assert_eq!(r.gh.status_of(SHA, "atr/review-cli").unwrap().0, "error");
    // The author labels the PR again: a new cycle on the same head.
    r.st.set("mhost", Some(status(&[], vec![])));
    r.gh.pr(REPO, 45, &["atr:review"], SHA);
    r.hub().intake_tick().unwrap();
    r.hub().intake_tick().unwrap();
    assert!(r.lanes(45).iter().all(|l| l.state == "assigned"));
    assert_eq!(r.gh.status_of(SHA, "atr/review-cli").unwrap().0, "pending");
}

#[test]
fn a_status_detail_split_by_escapes_is_scrubbed_before_it_is_posted() {
    // #408: a failure line is model text. An escape inside a rule id or a
    // tailnet name is removed first, then the line is scrubbed, then cut.
    let r = review_rig("");
    r.gh.pr(REPO, 31, &["atr:review"], SHA);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let lane = r.lanes(31).remove(0);
    let tail = ["tail", "9q8w"].concat();
    let detail = format!(
        "E-{}\u{1b}[0m{}-{} on host-q.{}\u{1b}[1m{}.ts.net failed",
        "OPS", "GATE", 1234, "tail", "9q8w"
    );
    r.hub().put_status(&lane, SHA, "failure", &detail);
    let ctx = format!("atr/{}", lane.lane);
    let (state, desc) = r.gh.status_of(SHA, &ctx).expect("status");
    assert_eq!(state, "failure");
    assert!(
        desc.contains("<rule-id>") && desc.contains("<host>"),
        "{desc}"
    );
    assert!(!desc.contains(&tail) && !desc.contains('\u{1b}'), "{desc}");
    // The same through the gh arguments of a status write.
    let args = super::super::io::gh_status_args(REPO, SHA, &ctx, "failure", &detail);
    let d = args.iter().find(|a| a.starts_with("description=")).unwrap();
    assert!(d.contains("<rule-id>") && d.contains("<host>"), "{d}");
}

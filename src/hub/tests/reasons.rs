//! #306: the reason an issue waits names, for each worker, the condition
//! that keeps it out, with its numbers. Before, every worker that was up and
//! idle but could not take the task read `no free slot or lane`, beside a
//! worker list that said `2 of 2 slots free`.

use super::*;
use crate::slots::SlotRoom;

const PROOF: &IntakeKind = &IntakeKind::Proof;
const CODING: &IntakeKind = &IntakeKind::Coding;
const RESEARCH: &IntakeKind = &IntakeKind::Research;

/// `host.slots` as a worker reports it: (inflight, max) per cap.
fn slots(
    testing: (u32, u32),
    coding: (u32, u32),
    research: (u32, u32),
    total: (u32, u32),
) -> Value {
    let d = |(inflight, max): (u32, u32)| json!({"inflight": inflight, "max": max});
    json!({"testing": d(testing), "coding": d(coding), "research": d(research), "total": d(total)})
}

/// An idle fleet host: nothing running, 2 of 2 slots free, and the
/// platforms it reports.
fn idle(worker: &str, ios: bool, android: bool) -> Value {
    let mut st = fleet_status(worker, vec![]);
    st["capabilities"] = json!({"ios": ios, "android": android});
    st["host"]["slots"] = slots((0, 2), (0, 2), (0, 2), (0, 2));
    st
}

fn recorded(r: &Rig, issue: &str) -> String {
    let memo = r.memo.status_json();
    memo["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["issue"] == issue)
        .and_then(|w| w["reason"].as_str())
        .unwrap_or_else(|| panic!("no wait for {issue} in {memo}"))
        .to_string()
}

/// A worker that lacks one platform, for the reason given.
fn without(lane: usize, why: LaneGap, avail: Avail) -> WorkerView {
    let mut view = v(avail, 0);
    view.close_lane(lane, why);
    view
}

/// `room` free of `max`, for each of testing, coding, research and total.
fn capped(mut view: WorkerView, room: [u32; 4], max: [u32; 4]) -> WorkerView {
    let of = |n: [u32; 4]| SlotRoom {
        testing: n[0],
        coding: n[1],
        research: n[2],
        total: n[3],
    };
    view.slots = of(room);
    view.slot_max = of(max);
    view
}

fn line(views: &[WorkerView], kind: &IntakeKind) -> String {
    let names: Vec<String> = (0..views.len()).map(|i| format!("w{i}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(decide(kind, views), Decision::Wait, "{views:?}");
    let line = placement::wait_line(views, &names, kind);
    assert!(!line.contains("no free slot or lane"), "{line}");
    assert!(!line.contains("not chosen"), "{line}");
    line
}

/// The wait of an app repo issue (2026-12-05): an iOS + Android proof, `mhost`
/// and `m1` up and idle with 2 of 2 slots free, both reporting
/// `capabilities.android = false`, and `rhost` draining with only its coding
/// label on the repo.
#[test]
fn an_idle_worker_without_android_says_so_and_a_draining_one_says_draining() {
    let r = fleet_rig("");
    let mut cfg = r.cfg.clone();
    cfg.workers[2].drain = true;
    let r = Rig { cfg, ..r };
    r.st.set("mhost", Some(idle("mhost", true, false)));
    r.st.set("m1", Some(idle("m1", true, false)));
    let mut rhost = idle("rhost", true, true);
    rhost["repos"] = json!([
        {"name": "nixer-app", "enabled": true, "mode": "direct", "github": REPO, "label": "atr:rhost"},
    ]);
    r.st.set("rhost", Some(rhost));
    r.gh.issue(REPO, 399, &["atr:go"]);

    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(399).is_empty());
    assert_eq!(r.gh.labels(399), vec!["atr:go"]);
    // Nobody has Android, so waiting ends nothing: it starts "no worker can
    // take it", which is what puts the issue in the dashboard's top line.
    assert_eq!(
        recorded(&r, "acme/nixer-app#399"),
        "no worker can take it (mhost: needs android, this worker has none; \
         m1: needs android, this worker has none; \
         rhost: draining (does not watch atr:rhost:ios or atr:rhost:android on acme/nixer-app))"
    );
    // `atr status` prints the same line, beside workers it shows as free.
    let memo = r.memo.status_json();
    let lines = placement::status_lines(&memo);
    assert!(
        lines[0].contains("mhost free") && lines[0].contains("m1 free"),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with(
            "hub waiting: acme/nixer-app#399 — no worker can take it (mhost: needs android, this worker has none; "
        )),
        "{lines:?}"
    );

    // The placement itself was right: once one worker reports Android, the
    // lanes go to two hosts, iOS on the one that has only that.
    r.st.set("m1", Some(idle("m1", true, true)));
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let mut got: Vec<(String, String)> = r
        .lanes(399)
        .iter()
        .map(|l| (l.lane.clone(), l.worker.clone()))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("android".to_string(), "m1".to_string()),
            ("ios".to_string(), "mhost".to_string())
        ]
    );
    assert!(r.memo.status_json()["waiting"]
        .as_array()
        .unwrap()
        .is_empty());
}

/// A worker `[hub.allowed_workers]` keeps off the class closes the line; the
/// two that may take it say what they lack.
#[test]
fn a_worker_not_allowed_for_the_class_closes_the_line() {
    let r = fleet_rig("[hub.allowed_workers]\nproof = [\"mhost\", \"m1\"]\n");
    r.st.set("mhost", Some(idle("mhost", true, false)));
    r.st.set("m1", Some(idle("m1", false, false)));
    r.gh.issue(REPO, 7, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(
        recorded(&r, "acme/nixer-app#7"),
        "no worker can take it (mhost: needs android, this worker has none; \
         m1: needs ios and android, this worker has neither; \
         not allowed for acme/nixer-app proof: rhost)"
    );
}

/// The label a lane would be handed over with is not in the worker's
/// `[[repo]] label` list: it keeps the other lane and says which label.
#[test]
fn a_lane_label_that_is_not_watched_is_named() {
    let r = fleet_rig("");
    // mhost runs a proof lane of another issue. m1 watches only its iOS label.
    r.st.set(
        "mhost",
        Some(fleet_status(
            "mhost",
            vec![cli_task("nixer-app-5-ios", "nixer-app", "running", "")],
        )),
    );
    let mut m1 = idle("m1", true, true);
    m1["repos"][0]["label"] = json!("atr:m1,atr:m1:ios");
    r.st.set("m1", Some(m1));
    r.gh.issue(REPO, 8, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    // It ends by itself: mhost has Android and is only busy.
    assert_eq!(
        recorded(&r, "acme/nixer-app#8"),
        "no worker under limits (mhost: busy (proof lane); \
         m1: does not watch atr:m1:android on acme/nixer-app; \
         rhost: has no [[repo]] for acme/nixer-app)"
    );
    // A coding issue of a repo whose label the worker does not watch.
    r.gh.issue(ATR_REPO, 9, &["atr:code"]);
    r.st.set(
        "rhost",
        Some(fleet_status(
            "rhost",
            vec![cli_task("x-1", "scratch", "running", "")],
        )),
    );
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert_eq!(
        recorded(&r, "acme/agent-task-runner#9"),
        "no worker under limits (mhost: does not watch atr:mhost on acme/agent-task-runner; \
         m1: has no [[repo]] for acme/agent-task-runner; rhost: busy (coding))"
    );
}

/// A full task cap is named with its numbers, read from the worker's own
/// `host.slots`.
#[test]
fn a_full_slot_is_named_with_its_numbers() {
    let w = worker("m1", "");
    let view = |st: &Value, lanes: &[HubLane]| view_for(&w, Some(st), lanes, (12, 0));
    let mut st = status(&[], vec![]);

    // Testing: 2 of 2 in use (verify runs hold a testing slot without a
    // proof key in the running list).
    st["host"]["slots"] = slots((2, 2), (0, 3), (0, 2), (2, 4));
    assert_eq!(
        line(&[view(&st, &[])], PROOF),
        "no worker under limits (w0: no free testing slot (0 of 2 free))"
    );
    // The testing cap has room, the total cap has none.
    st["host"]["slots"] = slots((0, 2), (0, 3), (0, 2), (2, 2));
    assert_eq!(
        line(&[view(&st, &[])], PROOF),
        "no worker under limits (w0: no free slot (0 of 2 free in total))"
    );
    assert_eq!(
        line(&[view(&st, &[])], CODING),
        "no worker under limits (w0: no free slot (0 of 2 free in total))"
    );
    // One testing slot left of two: one lane fits, a proof needs two here.
    st["host"]["slots"] = slots((1, 2), (0, 3), (0, 2), (1, 4));
    assert_eq!(
        line(&[view(&st, &[])], PROOF),
        "no worker under limits (w0: room for one proof lane only (testing slots: 1 of 2 free))"
    );
    // Coding and research caps.
    st["host"]["slots"] = slots((0, 2), (1, 1), (1, 1), (1, 4));
    assert_eq!(
        line(&[view(&st, &[])], CODING),
        "no worker under limits (w0: no free coding slot (0 of 1 free))"
    );
    assert_eq!(
        line(&[view(&st, &[])], RESEARCH),
        "no worker under limits (w0: no free research slot (0 of 1 free))"
    );

    // A lane the hub handed over and the worker has not started holds a
    // slot the worker's own count does not show yet: the line says so.
    let handed = |kind: &str| HubLane {
        repo: REPO.into(),
        issue: 70,
        kind: kind.into(),
        worker: "m1".into(),
        state: "assigned".into(),
        ..HubLane::default()
    };
    st["host"]["slots"] = slots((0, 2), (0, 3), (0, 1), (0, 4));
    assert_eq!(
        line(&[view(&st, &[handed("research")])], RESEARCH),
        "no worker under limits (w0: no free research slot \
         (0 of 1 free, 1 handed over and not started yet))"
    );
    // A coding lane on its way and a coding task running fill a total of 2:
    // the worker codes, which a proof lane does not mind, but has no slot.
    let mut st = status(&["other-1"], vec![]);
    st["host"]["slots"] = slots((0, 2), (1, 3), (0, 2), (1, 2));
    let v = view(&st, &[handed("coding")]);
    assert_eq!(v.avail, Avail::CodingBusy);
    assert_eq!(
        line(&[v], PROOF),
        "no worker under limits (w0: no free slot \
         (0 of 2 free in total, 1 handed over and not started yet))"
    );
}

/// Every reason a worker that is up can have for a proof, from views.
#[test]
fn a_proof_wait_names_the_platform_each_worker_lacks() {
    let ios_only = || without(1, LaneGap::NotReported, Avail::Free);
    let android_only = || without(0, LaneGap::NotReported, Avail::Free);

    // The platform is not reported by the worker, or not in the hub's
    // `[[worker]] capabilities`.
    assert_eq!(
        line(&[ios_only()], PROOF),
        "no worker can take it (w0: needs android, this worker has none)"
    );
    assert_eq!(
        line(&[android_only()], PROOF),
        "no worker can take it (w0: needs ios, this worker has none)"
    );
    assert_eq!(
        line(&[without(1, LaneGap::NotConfigured, Avail::Free)], PROOF),
        "no worker can take it (w0: needs android, which is not in this worker's capabilities)"
    );
    let mut neither = ios_only();
    neither.close_lane(0, LaneGap::NotConfigured);
    assert_eq!(
        line(&[neither], PROOF),
        "no worker can take it (w0: needs ios, which is not in this worker's capabilities \
         and needs android, this worker has none)"
    );

    // A worker that codes can take a proof lane: its reason is the platform,
    // not `busy (coding)`.
    assert_eq!(
        line(
            &[without(1, LaneGap::NotReported, Avail::CodingBusy)],
            PROOF
        ),
        "no worker can take it (w0: needs android, this worker has none)"
    );
    // It has the one platform and no room for it either.
    let full = capped(ios_only(), [0, 3, 2, 3], [1, 3, 2, 4]);
    assert_eq!(
        line(&[full], PROOF),
        "no worker can take it (w0: needs android, this worker has none, \
         and no free testing slot (0 of 1 free))"
    );

    // Each platform has a worker, one of them busy: that wait ends by itself.
    assert_eq!(
        line(
            &[
                ios_only(),
                without(0, LaneGap::NotReported, Avail::ProofBusy)
            ],
            PROOF
        ),
        "no worker under limits (w0: needs android, this worker has none; w1: busy (proof lane))"
    );
    let full = capped(android_only(), [0, 3, 2, 3], [1, 3, 2, 4]);
    assert_eq!(
        line(&[ios_only(), full], PROOF),
        "no worker under limits (w0: needs android, this worker has none; \
         w1: needs ios, this worker has none, and no free testing slot (0 of 1 free))"
    );
    // The only Android worker is draining: nobody can take it until a
    // person ends the drain.
    let mut draining = android_only();
    draining.avail = Avail::Blocked("draining".into());
    assert_eq!(
        line(&[ios_only(), draining], PROOF),
        "no worker can take it (w0: needs android, this worker has none; w1: draining)"
    );
    // Over a limit is not for good.
    let mut loaded = android_only();
    loaded.avail = Avail::Blocked("projected load 1.10/core > 0.85".into());
    assert!(!placement::nobody_can_take(&[ios_only(), loaded], PROOF));
    // For coding and research a missing platform changes nothing.
    assert!(!placement::nobody_can_take(&[ios_only()], CODING));
    assert!(!placement::nobody_can_take(&[ios_only()], RESEARCH));
}

/// One host with both platforms and room for one lane's load only.
#[test]
fn a_host_with_compute_for_one_lane_says_which_limit_two_would_break() {
    let hub = hub_cfg("");
    let mut views = placed_views(&[status_compute(3.0, 10, 30_000)]);
    placement::constrain(&mut views, &["solo"], REPO, PROOF, &hub);
    assert_eq!(decide(PROOF, &views), Decision::Wait);
    assert_eq!(
        placement::wait_line(&views, &["solo"], PROOF),
        "no worker under limits (solo: room for one proof lane only \
         (both: projected load 0.90/core > 0.85))"
    );
}

/// `busy (coding)` and `busy (proof lane)` are reasons only for the work
/// they really keep out.
#[test]
fn busy_is_the_reason_only_for_work_it_keeps_out() {
    assert_eq!(
        line(&[v(Avail::CodingBusy, 1), v(Avail::ProofBusy, 1)], CODING),
        "no worker under limits (w0: busy (coding); w1: busy (proof lane))"
    );
    // Research runs beside a proof lane; only its own cap keeps it out.
    let proof_busy = capped(v(Avail::ProofBusy, 1), [1, 3, 0, 3], [2, 3, 1, 4]);
    assert_eq!(
        line(&[proof_busy], RESEARCH),
        "no worker under limits (w0: no free research slot (0 of 1 free))"
    );
}

/// A worker the operator took out says so first; what it would not take
/// anyway follows in brackets. A state that passes still gives way (#253).
#[test]
fn a_draining_worker_reads_draining_also_for_a_repo_it_does_not_watch() {
    let gap = || "does not watch atr:rhost on acme/nixer-app".to_string();
    let blocked = |why: &str| Avail::Blocked(why.into());
    assert_eq!(
        placement::with_gap(&blocked("draining"), gap()),
        "draining (does not watch atr:rhost on acme/nixer-app)"
    );
    assert_eq!(
        placement::with_gap(&blocked("disabled"), gap()),
        "disabled (does not watch atr:rhost on acme/nixer-app)"
    );
    for passing in ["GitHub intake off", "projected load 1.10/core > 0.85"] {
        assert_eq!(placement::with_gap(&blocked(passing), gap()), gap());
    }
    assert_eq!(placement::with_gap(&Avail::Free, gap()), gap());
    // Both forms need a person.
    for why in [
        "draining".to_string(),
        placement::with_gap(&blocked("draining"), gap()),
        gap(),
    ] {
        assert!(
            placement::nobody_can_take(&[v(blocked(&why), 0)], CODING),
            "{why}"
        );
    }
    assert!(!placement::nobody_can_take(
        &[v(blocked("busy (coding)"), 0)],
        CODING
    ));

    // The two lane labels in one part, when only the label differs.
    assert_eq!(
        placement::both_gaps(
            "does not watch atr:m1:ios on acme/app",
            "does not watch atr:m1:android on acme/app"
        ),
        "does not watch atr:m1:ios or atr:m1:android on acme/app"
    );
    assert_eq!(
        placement::both_gaps(
            "has no [[repo]] for acme/app",
            "has no [[repo]] for acme/app"
        ),
        "has no [[repo]] for acme/app"
    );
}

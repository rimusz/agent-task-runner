//! #663: `[[worker]] preferred_capabilities` is a soft rank for platform
//! lanes. Free workers that prefer a lane take it before headroom decides;
//! a busy, locked, draining or offline preferred worker never holds a lane
//! back, and a failed lane still moves to another eligible worker.

use super::*;

/// A free view with this compute headroom and these preferences.
fn pv(headroom: i64, ios: bool, android: bool) -> WorkerView {
    WorkerView {
        headroom,
        prefers: [ios, android],
        ..v(Avail::Free, 0)
    }
}

#[test]
fn opposite_preferences_split_lanes_even_against_headroom() {
    // Worker 1 has a bit more headroom, so without preferences it would
    // take ios. Worker 0 prefers ios and worker 1 android.
    let views = [pv(60, true, false), pv(65, false, true)];
    let d = decide(&IntakeKind::Proof, &views);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 1)]);
    // The other way round, the split follows the preference again.
    let views = [pv(65, false, true), pv(60, true, false)];
    let d = decide(&IntakeKind::Proof, &views);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 1), (Some("android"), 0)]);
    // Only one side set: the roomier worker prefers android, so it gets
    // android although it would rank first for ios.
    let views = [pv(60, false, false), pv(65, false, true)];
    let d = decide(&IntakeKind::Proof, &views);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 1)]);
    // Deterministic: the same views always give the same split.
    let views = [pv(60, true, false), pv(65, false, true)];
    for _ in 0..5 {
        assert_eq!(
            lanes_of(&decide(&IntakeKind::Proof, &views)),
            vec![(Some("ios"), 0), (Some("android"), 1)]
        );
    }
}

#[test]
fn unset_preferences_keep_headroom_ranking() {
    let views = [pv(60, false, false), pv(65, false, false)];
    let d = decide(&IntakeKind::Proof, &views);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 1), (Some("android"), 0)]);
    // Equal headroom: lighter load, then config order, as before.
    let d = decide(&IntakeKind::Proof, &[v(Avail::Free, 0), v(Avail::Free, 0)]);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 1)]);
}

#[test]
fn a_preferred_worker_that_cannot_take_work_leaves_both_lanes_to_the_other() {
    for other in [
        Avail::Blocked("unreachable".into()),
        Avail::Blocked("runner lock held".into()),
        Avail::Blocked("draining".into()),
        Avail::ProofBusy,
        Avail::CodingBusy,
    ] {
        // Worker 0 prefers ios but cannot take it now; worker 1 prefers
        // android and is free, so it runs both lanes.
        let busy = WorkerView {
            avail: other.clone(),
            ..pv(90, true, false)
        };
        let d = decide(&IntakeKind::Proof, &[busy, pv(10, false, true)]);
        assert_eq!(
            lanes_of(&d),
            vec![(Some("ios"), 1), (Some("android"), 1)],
            "{other:?}"
        );
    }
}

#[test]
fn per_lane_fallback_still_honours_preferences_within_a_tier() {
    // No worker fits two lanes, and only worker 1 is free: the pair is the
    // same two workers either way, and each gets the lane it prefers.
    let free = WorkerView {
        fits_two: false,
        ..pv(10, false, true)
    };
    let busy = WorkerView {
        avail: Avail::CodingBusy,
        fits_two: false,
        ..pv(90, true, false)
    };
    let d = decide(&IntakeKind::Proof, &[busy, free]);
    assert_eq!(lanes_of(&d), vec![(Some("ios"), 0), (Some("android"), 1)]);
}

#[test]
fn a_failed_lane_moves_off_the_preferred_worker() {
    // The ios lane failed on worker 0 (which prefers ios): it moves to the
    // other eligible worker.
    let views = [pv(90, true, false), pv(10, false, true)];
    assert_eq!(
        pick_other(&views, Some("ios"), 0, SlotNeed::Testing),
        Some(1)
    );
    // With two candidates, the one that prefers the lane is picked first.
    let views = [
        pv(90, true, false),
        pv(80, false, false),
        pv(10, true, false),
    ];
    assert_eq!(
        pick_other(&views, Some("ios"), 0, SlotNeed::Testing),
        Some(2)
    );
    // A coding move ignores platform preferences.
    assert_eq!(pick_other(&views, None, 0, SlotNeed::Coding), Some(1));
}

/// The setting reaches the views through `view_for` and `placement`, with
/// real compute numbers where the non-preferred worker has more room.
#[test]
fn config_preferences_reach_decide_through_placement() {
    let hub = hub_cfg("");
    let noon = (12, 0);
    let a = worker("host-a", "preferred_capabilities = [\"ios\"]");
    let b = worker("host-b", "preferred_capabilities = [\"android\"]");
    let none = worker("host-c", "");
    let place = |ws: [&WorkerEntry; 2]| {
        // The second worker always has a little more headroom.
        let sts = [
            status_compute(2.0, 14, 18_000),
            status_compute(2.0, 14, 20_000),
        ];
        let mut views: Vec<WorkerView> = ws
            .iter()
            .zip(sts.iter())
            .map(|(w, st)| view_for(w, Some(st), &[], noon))
            .collect();
        placement::constrain(
            &mut views,
            &["first", "second"],
            REPO,
            &IntakeKind::Proof,
            &hub,
        );
        assert!(views[1].headroom > views[0].headroom, "{views:?}");
        lanes_of(&decide(&IntakeKind::Proof, &views))
    };
    assert_eq!(
        place([&a, &b]),
        vec![(Some("ios"), 0), (Some("android"), 1)]
    );
    assert_eq!(
        place([&b, &a]),
        vec![(Some("ios"), 1), (Some("android"), 0)]
    );
    // Unset: the roomier second worker takes ios, as before.
    assert_eq!(
        place([&none, &none]),
        vec![(Some("ios"), 1), (Some("android"), 0)]
    );
    // Offline preferred worker: the other takes both lanes. The blocked
    // view still says what it prefers.
    let views = [
        view_for(&a, None, &[], noon),
        view_for(&b, Some(&status(&[], vec![])), &[], noon),
    ];
    assert_eq!(views[0].prefers, [true, false]);
    assert_eq!(
        lanes_of(&decide(&IntakeKind::Proof, &views)),
        vec![(Some("ios"), 1), (Some("android"), 1)]
    );
}

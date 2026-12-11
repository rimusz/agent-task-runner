//! #466: a coding-only worker (`[[worker]] proof = false`) takes no `ios` or
//! `android` lane, at the first placement or as the target of a failed
//! lane's move, and still takes coding. Omitted and explicit empty
//! `capabilities` keep meaning both platforms.

use super::*;
use policy::NOT_PROVEN;

/// Each way to set a worker's proof lanes, with the lanes it may take.
const SETTINGS: [(&str, &str, bool, bool); 5] = [
    ("omitted", "", true, true),
    ("explicit empty", "capabilities = []", true, true),
    ("ios only", "capabilities = [\"ios\"]", true, false),
    ("both", "capabilities = [\"ios\", \"android\"]", true, true),
    ("opt-out", "proof = false", false, false),
];

/// `decide` and `pick_other` (the move of a failed lane) give a lane only to
/// a worker that may take it, and coding to every one of them.
#[test]
fn every_setting_steers_first_placement_and_failover() {
    let noon = (12, 0);
    let idle = status(&[], vec![]);
    // The lane's worker so far: it can do anything, and it is the one a
    // move leaves.
    let from = view_for(&worker("host-a", ""), Some(&idle), &[], noon);
    for (what, extra, ios, android) in SETTINGS {
        let w = worker("host-b", extra);
        let v = view_for(&w, Some(&idle), &[], noon);
        assert_eq!(v.avail, Avail::Free, "{what}");
        assert_eq!((v.ios, v.android), (ios, android), "{what}");

        // First placement, with this worker as the only one.
        let alone = std::slice::from_ref(&v);
        let proof = decide(&IntakeKind::Proof, alone);
        if ios && android {
            assert_eq!(
                lanes_of(&proof),
                vec![(Some("ios"), 0), (Some("android"), 0)],
                "{what}"
            );
        } else {
            assert_eq!(proof, Decision::Wait, "{what}: half a proof is not claimed");
        }
        assert_eq!(
            lanes_of(&decide(&IntakeKind::Coding, alone)),
            vec![(None, 0)],
            "{what}: coding is unchanged"
        );

        // Failover: the lane leaves worker 0; this worker is the only other.
        let views = [from.clone(), v.clone()];
        for (lane, can) in [("ios", ios), ("android", android)] {
            assert_eq!(
                pick_other(&views, Some(lane), 0, SlotNeed::Testing),
                can.then_some(1),
                "{what}: move of a failed {lane} lane"
            );
        }
        assert_eq!(
            pick_other(&views, None, 0, SlotNeed::Coding),
            Some(1),
            "{what}: a coding move is unchanged"
        );
    }
}

/// A rig of three: `mhost` (local), `m1` and `coder` (remote). `coder` has
/// the setting under test.
fn rig3(coder: &str) -> Rig {
    rig_with_workers(
        "notify_agent = \"app-team\"\nintake_labels = [\"atr:go\", \"atr:code\"]\ncoding_labels = [\"atr:code\"]",
        &format!(
            "{RIG_WORKERS}[[worker]]\nname = \"coder\"\nstatus_url = \"https://coder.example/status\"\n{coder}\n"
        ),
    )
}

#[test]
fn a_coding_only_worker_that_is_the_only_free_one_gets_coding_and_no_proof() {
    let r = rig3("proof = false");
    // The two proof hosts each run a proof lane of another issue.
    for (w, key) in [("mhost", "app-repo-1-ios"), ("m1", "app-repo-2-android")] {
        r.st.set(w, Some(status(&[key], vec![task(key, 1, "running", "")])));
    }
    r.gh.issue(REPO, 30, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(30).is_empty(), "never on the coding-only worker");
    assert_eq!(r.gh.labels(30), vec!["atr:go"]);
    let memo = r.memo.status_json();
    let why = memo["waiting"][0]["reason"].as_str().unwrap_or_default();
    assert!(
        why.contains(&format!("coder: {}", placement::PROOF_OFF)),
        "{why}"
    );
    // `/status` and `atr status` say it takes no proof lane.
    let coder = memo["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "coder")
        .unwrap();
    assert_eq!(coder["proof"], false);
    assert_eq!(coder["capabilities"], json!([]));
    let lines = placement::status_lines(&memo);
    assert!(lines[0].contains("coder free coding-only"), "{lines:?}");
    assert!(lines[0].contains("m1 proof_busy"), "{lines:?}");

    // A coding issue goes to it.
    r.gh.issue(REPO, 31, &["atr:code"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    let l = r.lanes(31);
    assert_eq!((l.len(), l[0].worker.as_str()), (1, "coder"));
    assert!(r.gh.labels(31).contains(&"atr:coder".to_string()));
}

/// The android lane fails on `m1` while `mhost` runs the iOS lane, so the
/// only free worker is `coder`. Whether the lane moves there follows its
/// setting.
#[test]
fn a_failed_lane_moves_only_to_a_worker_that_may_take_it() {
    for (what, extra, _, android) in SETTINGS {
        let r = rig3(extra);
        // Make `coder` busy for the claim so the lanes land on mhost and m1.
        r.st.set("coder", None);
        two_lane_issue(&r, 40);
        let l = r.lanes(40);
        assert_eq!(
            (l[0].worker.as_str(), l[1].worker.as_str()),
            ("m1", "mhost"),
            "{what}"
        );
        r.st.set("coder", Some(status(&[], vec![])));
        r.st.set(
            "m1",
            Some(status(
                &[],
                vec![task("app-repo-40-android", 40, "failed", "failed")],
            )),
        );
        r.st.set(
            "mhost",
            Some(status(
                &["app-repo-40-ios"],
                vec![task("app-repo-40-ios", 40, "running", "")],
            )),
        );
        r.hub().outcome_tick().unwrap();
        let a = r
            .lanes(40)
            .into_iter()
            .find(|l| l.lane == "android")
            .unwrap();
        if android {
            assert_eq!(
                (a.worker.as_str(), a.state.as_str(), a.label.as_str()),
                ("coder", "assigned", "atr:coder:android"),
                "{what}"
            );
        } else {
            assert_eq!(
                (a.worker.as_str(), a.state.as_str()),
                ("m1", "failed"),
                "{what}: no move onto a worker that cannot take it"
            );
            assert!(
                !r.gh.labels(40).iter().any(|l| l.starts_with("atr:coder")),
                "{what}: {:?}",
                r.gh.labels(40)
            );
        }
    }
}

/// The second half of #466: a lane that ended `NOT PROVEN` on a worker is
/// final for the cycle, so nothing places it on that worker (or any other)
/// again until a new cycle: no retry, no move with a free peer, and an
/// owner's `/hub reassign` does not mark it.
#[test]
fn a_not_proven_lane_is_never_placed_again_in_its_cycle() {
    let r = rig("");
    two_lane_issue(&r, 50);
    r.st.set(
        "mhost",
        Some(status(
            &[],
            vec![
                json!({"key": "app-repo-50-ios", "issue": 50, "repo": "app-repo",
                "role": "worker", "parent": null, "status": "waiting",
                "last_outcome": "success", "why": "", "verdict": "NOT PROVEN",
                "verdict_line": "VERDICT: NOT PROVEN — no simulator fixtures on this host"}),
            ],
        )),
    );
    r.st.set("m1", Some(status(&[], vec![])));
    r.hub().outcome_tick().unwrap();
    let ios = || r.lanes(50).into_iter().find(|l| l.lane == "ios").unwrap();
    assert_eq!(
        (ios().state.as_str(), ios().worker.as_str()),
        (NOT_PROVEN, "mhost")
    );
    assert_eq!(
        r.db.hub_request_reassign(REPO, 50).unwrap(),
        1,
        "android only"
    );
    for _ in 0..3 {
        r.hub().outcome_tick().unwrap();
    }
    assert_eq!(
        (ios().state.as_str(), ios().worker.as_str()),
        (NOT_PROVEN, "mhost")
    );
    assert!(r.act.retries.lock().unwrap().is_empty());
    assert!(r.gh.labels(50).contains(&"atr:mhost:ios".to_string()));
}

/// What a live hub sees: the coding-only worker's `/status` lists its
/// `[[repo]]` with only `atr:coder`, and GitHub has no `atr:coder:*` lane
/// labels. Its wait reason stays the coding-only one, not a missing or
/// unwatched lane label, and no proof lane is claimed or moved there.
#[test]
fn a_coding_only_worker_without_lane_labels_still_reads_coding_only() {
    let r = rig3("proof = false");
    *r.gh.repo_labels.lock().unwrap() = Some(
        [
            "atr:go",
            "atr:code",
            "atr:mhost",
            "atr:mhost:ios",
            "atr:mhost:android",
            "atr:m1",
            "atr:m1:ios",
            "atr:m1:android",
            "atr:coder",
        ]
        .map(String::from)
        .to_vec(),
    );
    let mut coder = status(&[], vec![]);
    coder["repos"] = json!([{"name": "app-repo", "enabled": true, "mode": "direct",
                             "github": REPO, "label": "atr:coder"}]);
    r.st.set("coder", Some(coder.clone()));
    for (w, key) in [("mhost", "app-repo-1-ios"), ("m1", "app-repo-2-android")] {
        r.st.set(w, Some(status(&[key], vec![task(key, 1, "running", "")])));
    }
    r.gh.issue(REPO, 60, &["atr:go"]);
    assert_eq!(r.hub().intake_tick().unwrap(), 0);
    assert!(r.lanes(60).is_empty());
    let memo = r.memo.status_json();
    let why = memo["waiting"][0]["reason"].as_str().unwrap_or_default();
    assert!(
        why.contains(&format!("coder: {}", placement::PROOF_OFF)),
        "{why}"
    );
    assert!(!why.contains("atr:coder:"), "{why}");
    let coder_row = memo["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "coder")
        .unwrap();
    assert_eq!(coder_row["state"], "free", "{coder_row}");

    // A proof claimed on the other two: the failed android lane does not
    // move to `coder`, the only free worker.
    for w in ["mhost", "m1"] {
        r.st.set(w, Some(status(&[], vec![])));
    }
    r.gh.issue(REPO, 61, &["atr:go"]);
    r.st.set("coder", None);
    assert_eq!(r.hub().intake_tick().unwrap(), 1);
    r.st.set("coder", Some(coder));
    r.st.set(
        "m1",
        Some(status(
            &[],
            vec![task("app-repo-61-android", 61, "failed", "failed")],
        )),
    );
    r.st.set(
        "mhost",
        Some(status(
            &["app-repo-61-ios"],
            vec![task("app-repo-61-ios", 61, "running", "")],
        )),
    );
    r.hub().outcome_tick().unwrap();
    let a = r
        .lanes(61)
        .into_iter()
        .find(|l| l.lane == "android")
        .unwrap();
    assert_eq!((a.worker.as_str(), a.state.as_str()), ("m1", "failed"));
}

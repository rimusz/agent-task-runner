//! #362: a proof lane passes only on its own `VERDICT: PASS`. Through the
//! real scheduler: a fake agent ends a proof lane green with each verdict,
//! the worker shows it on `/status`, and the hub reads the lane from there.
//! an app repo issue ended "still NOT PROVEN" and the hub woke `passed`.
#[allow(dead_code)]
mod common;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

use atr::hub::LaneOutcome;
use common::Harness;

async fn settled(h: &Harness, key: &str) {
    h.wait_until(key, common::PATIENT_MS, |h| {
        let at_rest = h
            .shared
            .db
            .get_task(key)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "waiting");
        let all_ended = h
            .shared
            .db
            .list_runs(Some(key))
            .is_ok_and(|r| !r.is_empty() && r.iter().all(|r| r.outcome.is_some()));
        at_rest && all_ended && !h.shared.run.inflight.lock().unwrap().contains_key(key)
    })
    .await;
}

fn status_row(h: &Harness, key: &str) -> serde_json::Value {
    h.shared.status_json()["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .cloned()
        .unwrap_or_else(|| panic!("no {key} in /status"))
}

/// One iOS proof lane of `issue` that ends its turn with `text`.
async fn run_lane(h: &Harness, issue: i64, text: &str) -> String {
    std::fs::write(h.fake_dir.join("assistant.txt"), text).unwrap();
    let key = format!("demo-{issue}-ios");
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            &key,
            "# Prove the iOS flow\n\nrun the dev-client suite",
            "test",
            Some(&repo),
            Some(issue),
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("reply".into()),
                source_kind: Some("cli".into()),
                title: Some("Prove the iOS flow".into()),
                ..Default::default()
            },
        )
        .unwrap();
    settled(h, &key).await;
    key
}

/// What the hub makes of this worker's `/status` for the iOS lane.
fn hub_outcome(h: &Harness, issue: i64) -> LaneOutcome {
    atr::hub::lane_outcome_kind(
        &h.shared.status_json(),
        &["demo"],
        issue,
        Some("ios"),
        None,
        "proof",
    )
    .1
}

#[tokio::test]
async fn a_green_proof_lane_is_read_by_its_verdict() {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);

    // an app repo issue: prose, then the verdict line in markdown.
    let key = run_lane(
        &h,
        432,
        "The dev-client suite did not reset its Preview fixtures.\n\
         The iOS proof lane is still NOT PROVEN.\n\n**VERDICT: NOT PROVEN**",
    )
    .await;
    let row = status_row(&h, &key);
    assert_eq!(row["status"], "waiting", "the run itself was green");
    assert_eq!(row["verdict"], "NOT PROVEN");
    assert_eq!(row["verdict_line"], "VERDICT: NOT PROVEN");
    assert_eq!(
        hub_outcome(&h, 432),
        LaneOutcome::NotProven("VERDICT: NOT PROVEN".into())
    );

    let key = run_lane(&h, 433, "VERDICT: PASS\nre-ran it\nVERDICT: FLAKY 3 of 5").await;
    assert_eq!(
        status_row(&h, &key)["verdict"],
        "FLAKY",
        "the last line wins"
    );
    assert_eq!(
        hub_outcome(&h, 433),
        LaneOutcome::NotProven("VERDICT: FLAKY 3 of 5".into())
    );

    let key = run_lane(&h, 434, "Sign-in crashes on launch.\nVERDICT: FAIL").await;
    assert_eq!(status_row(&h, &key)["verdict"], "FAIL");
    assert_eq!(
        hub_outcome(&h, 434),
        LaneOutcome::ProofFailed("VERDICT: FAIL".into())
    );

    // No verdict line at all: not a pass either.
    let key = run_lane(&h, 435, "The iOS proof lane is still NOT PROVEN").await;
    let row = status_row(&h, &key);
    assert!(row["verdict"].is_null(), "{row}");
    assert!(
        matches!(hub_outcome(&h, 435), LaneOutcome::NotProven(ref d) if d.contains("no VERDICT line"))
    );

    let key = run_lane(&h, 436, "48 of 48 passed.\nVERDICT: PASS 48/48").await;
    assert_eq!(status_row(&h, &key)["verdict"], "PASS");
    assert_eq!(
        hub_outcome(&h, 436),
        LaneOutcome::Passed("VERDICT: PASS 48/48".into())
    );

    // A task that is not a proof lane shows no verdict and passes as before.
    std::fs::write(h.fake_dir.join("assistant.txt"), "done, nothing to prove").unwrap();
    let repo = h.repo.display().to_string();
    h.shared
        .submit_with(
            "demo-437",
            "answer a question",
            "test",
            Some(&repo),
            Some(437),
            false,
            false,
            atr::SubmitOpts {
                workspace_kind: Some("git".into()),
                output_kind: Some("reply".into()),
                source_kind: Some("cli".into()),
                ..Default::default()
            },
        )
        .unwrap();
    settled(&h, "demo-437").await;
    let row = status_row(&h, "demo-437");
    assert!(row.get("verdict").is_none(), "{row}");
    let research = atr::hub::lane_outcome_kind(
        &h.shared.status_json(),
        &["demo"],
        437,
        None,
        None,
        "research",
    )
    .1;
    assert!(matches!(research, LaneOutcome::Passed(_)), "{research:?}");
}

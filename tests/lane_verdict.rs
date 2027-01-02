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

/// The outcome the last run of `key` is stored under, checked against the
/// grouped `/status` row the listings are drawn from.
fn shown_outcome(h: &Harness, key: &str) -> String {
    let runs = h.shared.db.list_runs(Some(key)).unwrap();
    let stored = runs.last().unwrap().outcome.clone().unwrap();
    let status = h.shared.status_json();
    let done = status["groups"]["done"].as_array().unwrap();
    let row = done.iter().find(|t| t["key"] == key).unwrap();
    assert_eq!(row["last_outcome"], stored.as_str(), "{row}");
    stored
}

/// One iOS proof lane of `issue` that ends its turn with `text`.
async fn run_lane(h: &Harness, issue: i64, text: &str) -> String {
    run_lane_as(h, issue, text, false).await
}

async fn run_lane_as(h: &Harness, issue: i64, text: &str, check_only: bool) -> String {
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
                check_only,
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

/// #685: the run outcome of a proof lane says what it proved, not that the
/// CLI exited 0; any other task keeps `success`.
#[tokio::test]
async fn a_proof_lane_run_is_stored_under_its_verdict() {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);
    for (issue, text, want) in [
        (501, "VERDICT: PASS 5/5", "success"),
        (
            502,
            "one flow failed in loop 3\nVERDICT: FLAKY 2/3",
            "proof_flaky",
        ),
        (503, "VERDICT: FAIL", "proof_failed"),
        (504, "VERDICT: NOT PROVEN - no simulator", "not_proven"),
        (505, "the suite is done", "not_proven"),
    ] {
        let key = run_lane(&h, issue, text).await;
        assert_eq!(shown_outcome(&h, &key), want, "{text}");
        assert_eq!(
            matches!(hub_outcome(&h, issue), LaneOutcome::Passed(_)),
            want == "success",
            "the hub agrees: {text}"
        );
    }

    // Check-only: `checked` only with a PASS.
    let key = run_lane_as(&h, 506, "VERDICT: PASS", true).await;
    assert_eq!(shown_outcome(&h, &key), "checked");
    let key = run_lane_as(&h, 507, "VERDICT: FLAKY 4/5", true).await;
    assert_eq!(shown_outcome(&h, &key), "proof_flaky");

    // Not a proof lane: exit 0 is a success, whatever the text says.
    std::fs::write(h.fake_dir.join("assistant.txt"), "VERDICT: FLAKY 2/3").unwrap();
    h.submit("demo-508", "answer a question");
    settled(&h, "demo-508").await;
    assert_eq!(shown_outcome(&h, "demo-508"), "success");
}

/// #685: a retry that exits 0 and only repeats the earlier attempt's verdict
/// line is judged by that line; a later PASS makes it a success.
#[tokio::test]
async fn a_retry_that_repeats_a_verdict_is_judged_by_it() {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);
    let key = run_lane(&h, 511, "VERDICT: FLAKY 2/3").await;
    for (n, text, want) in [
        (2, "Nothing new to run.\nVERDICT: FLAKY 2/3", "proof_flaky"),
        (3, "VERDICT: PASS 3/3", "success"),
    ] {
        std::fs::write(h.fake_dir.join("assistant.txt"), text).unwrap();
        h.shared
            .db
            .enqueue_message(&key, "try again", "cli")
            .unwrap();
        h.shared.db.set_status(&key, "queued").unwrap();
        h.shared.run.kick.notify_waiters();
        h.wait_until(&key, common::PATIENT_MS, |h| {
            h.shared.db.list_runs(Some(&key)).unwrap().len() == n
        })
        .await;
        settled(&h, &key).await;
        assert_eq!(shown_outcome(&h, &key), want);
    }
    let runs = h.shared.db.list_runs(Some(&key)).unwrap();
    let all: Vec<_> = runs.iter().map(|r| r.outcome.as_deref().unwrap()).collect();
    assert_eq!(all, ["proof_flaky", "proof_flaky", "success"]);
}

/// #685: the built-in review adds a run to a task. On a proof lane that run
/// would replace the lane's verdict and show its own `success`, so it is
/// not started there; a coding task is still reviewed.
#[tokio::test]
async fn a_proof_lane_is_not_reviewed() {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);
    h.shared.config.write().review.enabled = true;
    let key = run_lane(&h, 521, "VERDICT: FLAKY 2/3").await;
    assert_eq!(shown_outcome(&h, &key), "proof_flaky");
    assert_eq!(status_row(&h, &key)["verdict"], "FLAKY");
    assert_eq!(h.shared.db.list_runs(Some(&key)).unwrap().len(), 1);

    h.submit("demo-522", "answer a question");
    settled(&h, "demo-522").await;
    assert_eq!(h.shared.db.list_runs(Some("demo-522")).unwrap().len(), 2);
}

/// #703: a flow that failed and passed only on its clean rerun makes the
/// lane FLAKY, whatever verdict the agent wrote; atr derives the lane from
/// the `FLOW:` lines, says so in the verdict line, and the run outcome and
/// the hub follow it.
#[tokio::test]
async fn flow_attempts_decide_the_lane_verdict() {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    h.patient(common::Stall::Never);
    for (issue, text, verdict, outcome, overridden) in [
        // Fail, then pass on the rerun: FLAKY, not the PASS the agent wrote.
        (
            531,
            "FLOW: customer.smoke PASS\nFLOW: provider.smoke FAIL PASS\nVERDICT: PASS 2/2",
            "FLAKY",
            "proof_flaky",
            true,
        ),
        // All pass: the PASS stands.
        (
            532,
            "FLOW: customer.smoke PASS\nFLOW: provider.smoke PASS\nVERDICT: PASS 2/2",
            "PASS",
            "success",
            false,
        ),
        // Fail on every attempt: FAIL.
        (
            533,
            "FLOW: customer.smoke PASS\nFLOW: provider.smoke FAIL FAIL\nVERDICT: PASS",
            "FAIL",
            "proof_failed",
            true,
        ),
        // Mixed: the worst flow decides.
        (
            534,
            "FLOW: a PASS\nFLOW: b FAIL PASS\nFLOW: c FAIL FAIL\nVERDICT: FLAKY",
            "FAIL",
            "proof_failed",
            true,
        ),
        // A written FLAKY over a flaky flow stands as written.
        (
            535,
            "FLOW: a PASS\nFLOW: b FAIL PASS\nVERDICT: FLAKY b",
            "FLAKY",
            "proof_flaky",
            false,
        ),
        // #707: first run passes, then 0 of 3 repeat loops pass -> FAIL,
        // overriding FLAKY.
        (
            536,
            "FLOW: a PASS\nFLOW: b PASS FAIL FAIL FAIL\nVERDICT: FLAKY",
            "FAIL",
            "proof_failed",
            true,
        ),
        // #707: first run passes, then 0 of 3 loops pass, written FAIL stands.
        (
            537,
            "FLOW: a PASS\nFLOW: b PASS FAIL FAIL FAIL\nVERDICT: FAIL 0/3",
            "FAIL",
            "proof_failed",
            false,
        ),
        // #707: first run passes, then some loops pass -> FLAKY, overriding PASS.
        (
            538,
            "FLOW: a PASS\nFLOW: b PASS FAIL PASS FAIL\nVERDICT: PASS",
            "FLAKY",
            "proof_flaky",
            true,
        ),
        // #707: first run passes, then some loops pass, written FLAKY stands.
        (
            539,
            "FLOW: a PASS\nFLOW: b PASS PASS FAIL FAIL\nVERDICT: FLAKY 1/3",
            "FLAKY",
            "proof_flaky",
            false,
        ),
        // #707: earlier rerun passed, then 0 of 3 marked loops pass -> FAIL.
        (
            540,
            "FLOW: a PASS\nFLOW: b full FAIL rerun PASS loop1 FAIL loop2 FAIL loop3 FAIL\nVERDICT: FLAKY",
            "FAIL",
            "proof_failed",
            true,
        ),
    ] {
        let key = run_lane(&h, issue, text).await;
        let row = status_row(&h, &key);
        assert_eq!(row["verdict"], verdict, "{text}: {row}");
        assert_eq!(shown_outcome(&h, &key), outcome, "{text}");
        let line = row["verdict_line"].as_str().unwrap().to_string();
        assert_eq!(line.contains("atr override"), overridden, "{row}");
        let want = match verdict {
            "PASS" => LaneOutcome::Passed(line),
            "FAIL" => LaneOutcome::ProofFailed(line),
            _ => LaneOutcome::NotProven(line),
        };
        assert_eq!(hub_outcome(&h, issue), want, "the hub agrees: {text}");
    }
}

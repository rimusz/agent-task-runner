//! #361: agy's quota error (`error: Individual quota reached. … Resets in
//! 1h27m34s.` on stderr, exit 3, nothing on stdout) cools agy until the
//! stated reset and fails the task over to the next provider. It never ends
//! the task `failed`, never walks agy's model chain, and a task whose session
//! is on agy starts the next provider with a fresh session.
#[allow(dead_code)]
mod common;

use common::{Harness, Stall};
use jiff::{SignedDuration, Timestamp};

async fn harness(agy: &str, grok: &str) -> Harness {
    let h = Harness::with_providers(
        &[
            ("agy", true, agy),
            ("grok", true, grok),
            ("claude", false, "success"),
            ("cursor", false, "success"),
            ("codex", false, "success"),
        ],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    h
}

/// agy's cooldown ends at the stated reset (1h27m34s after the run), not
/// after the harness's `cooldown_after_limit` of 2s.
fn assert_cooling_until_stated_reset(h: &Harness, before: Timestamp) {
    let until = h
        .shared
        .db
        .cooldown_until("agy")
        .unwrap()
        .expect("agy cooldown");
    let until = atr::rfc3339::parse(&until).unwrap();
    let stated = SignedDuration::from_secs(87 * 60 + 34);
    let lo = before + stated - SignedDuration::from_secs(5);
    let hi = Timestamp::now() + stated + SignedDuration::from_secs(5);
    assert!(
        until >= lo && until <= hi,
        "cooldown {until} not near {lo}..{hi}"
    );
    let reset = h
        .shared
        .db
        .quota_reset_at("agy")
        .unwrap()
        .expect("agy reset");
    let reset = atr::rfc3339::parse(&reset).unwrap();
    assert!(reset >= lo && reset <= hi, "quota reset {reset}");
    let status = h.shared.status_json();
    let agy = status["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "agy")
        .unwrap()
        .clone();
    assert_eq!(agy["skip_new"], true, "{agy}");
    assert!(agy["quota_reset"].is_string(), "{agy}");
}

fn agy_runs(h: &Harness, key: &str) -> Vec<Option<String>> {
    h.shared
        .db
        .list_runs(Some(key))
        .unwrap()
        .into_iter()
        .filter(|r| r.provider == "agy")
        .map(|r| r.outcome)
        .collect()
}

#[tokio::test]
async fn agy_quota_error_fails_over_to_the_next_provider_and_cools_agy() {
    let h = harness("quota_exit3", "success").await;
    let before = Timestamp::now();
    h.submit("demo-361", "please fix");
    h.wait_status("demo-361", &["waiting"], 20_000).await;

    let task = h.shared.db.get_task("demo-361").unwrap().unwrap();
    assert_eq!(task.provider.as_deref(), Some("grok"));
    // One agy run, ended `limit`: no retry on agy, no walk of its model chain.
    assert_eq!(agy_runs(&h, "demo-361"), vec![Some("limit".to_string())]);
    let agy_calls = h
        .invocations()
        .iter()
        .filter(|i| i["kind"] == "agy")
        .count();
    assert_eq!(agy_calls, 1, "{:?}", h.invocations());
    assert_cooling_until_stated_reset(&h, before);
}

#[tokio::test]
async fn a_task_with_an_agy_session_restarts_fresh_on_the_next_provider() {
    let h = harness("success", "success").await;
    h.submit("demo-362", "first turn");
    h.wait_status("demo-362", &["waiting"], 20_000).await;
    let task = h.shared.db.get_task("demo-362").unwrap().unwrap();
    assert_eq!(task.provider.as_deref(), Some("agy"));
    let sid = task.session_id.clone().expect("agy session");

    std::fs::write(h.fake_dir.join("agy.behavior"), "quota_exit3").unwrap();
    let before = Timestamp::now();
    h.submit("demo-362", "second turn");
    h.wait_until("demo-362", 20_000, |h| {
        h.shared
            .db
            .list_runs(Some("demo-362"))
            .unwrap()
            .iter()
            .any(|r| r.provider == "grok" && r.outcome.as_deref() == Some("success"))
    })
    .await;
    h.wait_status("demo-362", &["waiting"], 20_000).await;

    let calls = h.invocations();
    let agy: Vec<_> = calls.iter().filter(|i| i["kind"] == "agy").collect();
    assert_eq!(agy.len(), 2, "{calls:?}");
    let resumed = agy[1]["args"].as_array().unwrap();
    assert!(
        resumed
            .windows(2)
            .any(|w| w[0] == "--conversation" && w[1] == sid.as_str()),
        "the second agy turn resumes its conversation: {resumed:?}"
    );
    // `grok usage <sid>` is a lookup after the run, not a run.
    let grok: Vec<_> = calls
        .iter()
        .filter(|i| i["kind"] == "grok" && i["args"][0] != "usage")
        .collect();
    assert_eq!(grok.len(), 1, "{calls:?}");
    let args = grok[0]["args"].as_array().unwrap();
    assert!(
        !args.iter().any(|a| a == "--resume" || a == sid.as_str()),
        "grok starts a fresh session: {args:?}"
    );
    assert_eq!(
        agy_runs(&h, "demo-362"),
        vec![Some("success".to_string()), Some("limit".to_string())]
    );
    assert_cooling_until_stated_reset(&h, before);

    // The task's session pointer is on grok now. Even a task still bound to
    // agy would not go back while agy's stated reset holds.
    let task = h.shared.db.get_task("demo-362").unwrap().unwrap();
    assert_eq!(task.provider.as_deref(), Some("grok"));
}

#[tokio::test]
async fn when_every_provider_is_cooling_the_task_waits_with_a_reason() {
    let h = harness("quota_exit3", "quota_exit3").await;
    h.submit("demo-363", "please fix");
    h.wait_until("demo-363", 20_000, |h| {
        let runs = h.shared.db.list_runs(Some("demo-363")).unwrap();
        runs.len() == 2 && runs.iter().all(|r| r.outcome.as_deref() == Some("limit"))
    })
    .await;
    // Both are cooling for 1h27m: the task stays queued, never `failed`.
    h.wait_scheduler_pass("demo-363").await;
    let task = h.shared.db.get_task("demo-363").unwrap().unwrap();
    assert_eq!(task.status, "queued", "{task:?}");
    assert_eq!(h.shared.db.list_runs(Some("demo-363")).unwrap().len(), 2);

    let status = h.shared.status_json();
    let row = status["groups"]["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "demo-363")
        .unwrap_or_else(|| panic!("demo-363 not waiting: {status}"))
        .clone();
    let why = row["why"].as_str().unwrap();
    assert!(why.starts_with("providers cooling: "), "{why}");
    assert!(why.contains("agy until "), "{why}");
    assert!(why.contains("grok until "), "{why}");
}

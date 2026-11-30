//! `[labels.<name>] providers`: a class list picks the first usable name,
//! waits while those names are only busy or cooling, falls through to the
//! global order when the list is not strict and nothing on it can run, and
//! stays queued (with a status reason) when the list is strict.
#[allow(dead_code)]
mod common;

use atr::config::LabelPolicy;
use atr::SubmitOpts;
use common::Harness;
use jiff::{SignedDuration, Timestamp};
use std::time::Duration;

async fn harness(grok: &str) -> Harness {
    Harness::with_providers(
        &[
            ("claude", true, "success"),
            ("grok", true, grok),
            ("cursor", true, "success"),
        ],
        "127.0.0.1:0",
    )
    .await
}

fn class_list(h: &Harness, name: &str, providers: &[&str], strict: bool, priority: i32) {
    let mut cfg = h.shared.config.write().unwrap();
    cfg.labels.insert(
        name.to_string(),
        LabelPolicy {
            providers: Some(providers.iter().map(|s| (*s).to_string()).collect()),
            strict: Some(strict),
            priority: Some(priority),
            ..LabelPolicy::default()
        },
    );
}

fn submit(h: &Harness, key: &str, labels: &str) {
    let opts = SubmitOpts {
        labels: labels.to_string(),
        ..SubmitOpts::default()
    };
    h.shared
        .submit_with(
            key,
            "say ok",
            "test",
            Some(&h.repo.display().to_string()),
            Some(1),
            false,
            false,
            opts,
        )
        .unwrap();
}

fn runs(h: &Harness, key: &str) -> Vec<String> {
    h.shared
        .db
        .list_runs(Some(key))
        .unwrap()
        .into_iter()
        .map(|r| r.provider)
        .collect()
}

fn cool(h: &Harness, provider: &str) {
    let until = atr::rfc3339::auto(Timestamp::now() + SignedDuration::from_mins(10));
    h.shared.db.set_cooldown(provider, &until).unwrap();
}

fn why(h: &Harness, key: &str) -> String {
    let v = h.shared.status_json();
    for bucket in ["waiting", "failing", "running", "other"] {
        let Some(rows) = v["groups"].get(bucket).and_then(|a| a.as_array()) else {
            continue;
        };
        for row in rows {
            if row["key"].as_str() == Some(key) {
                return row["why"].as_str().unwrap_or("").to_string();
            }
        }
    }
    String::new()
}

#[tokio::test]
async fn class_list_picks_before_the_global_order() {
    let h = harness("success").await;
    class_list(&h, "atr:test", &["grok", "claude"], false, 0);
    submit(&h, "t1", "atr:test");
    h.wait_status("t1", &["waiting"], 12000).await;
    assert_eq!(runs(&h, "t1"), vec!["grok"]);
    let lines = h.shared.status_json()["class_lists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["line"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(lines, vec!["class atr:test: grok > claude"]);
}

#[tokio::test]
async fn cooling_listed_provider_does_not_use_an_unlisted_one() {
    let h = harness("success").await;
    class_list(&h, "atr:test", &["grok"], false, 0);
    cool(&h, "grok");
    submit(&h, "t1", "atr:test");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let task = h.shared.db.get_task("t1").unwrap().unwrap();
    assert_eq!(task.status, "queued");
    assert!(runs(&h, "t1").is_empty(), "claude is not on the class list");
    let past = atr::rfc3339::auto(Timestamp::now() - SignedDuration::from_mins(1));
    h.shared.db.set_cooldown("grok", &past).unwrap();
    h.shared.kick.notify_waiters();
    h.wait_status("t1", &["waiting"], 12000).await;
    assert_eq!(runs(&h, "t1"), vec!["grok"]);
}

#[tokio::test]
async fn non_strict_disabled_list_falls_through_to_global() {
    let h = harness("success").await;
    class_list(&h, "atr:test", &["grok"], false, 0);
    h.shared.db.set_enabled_override("grok", false).unwrap();
    submit(&h, "t1", "atr:test");
    h.wait_status("t1", &["waiting"], 12000).await;
    assert_eq!(runs(&h, "t1"), vec!["claude"]);
}

#[tokio::test]
async fn strict_disabled_list_stays_queued_and_status_names_it() {
    let h = harness("success").await;
    class_list(&h, "atr:code", &["grok"], true, 10);
    h.shared.db.set_enabled_override("grok", false).unwrap();
    submit(&h, "t1", "atr:code");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let task = h.shared.db.get_task("t1").unwrap().unwrap();
    assert_eq!(task.status, "queued");
    assert!(runs(&h, "t1").is_empty());
    let why = why(&h, "t1");
    assert!(why.contains("no provider left"), "{why}");
    assert!(why.contains("atr:code"), "{why}");
    assert!(why.contains("strict"), "{why}");
}

#[tokio::test]
async fn rate_limit_moves_down_the_class_list() {
    let h = harness("rate_limit").await;
    class_list(&h, "atr:test", &["grok", "cursor"], false, 0);
    submit(&h, "t1", "atr:test");
    h.wait_status("t1", &["waiting"], 15000).await;
    assert_eq!(
        runs(&h, "t1"),
        vec!["grok".to_string(), "cursor".to_string()],
        "claude is earlier in the global order but not on the class list"
    );
}

#[tokio::test]
async fn needs_browser_skips_an_incapable_class_provider() {
    let h = harness("success").await;
    {
        let mut cfg = h.shared.config.write().unwrap();
        for p in &mut cfg.providers {
            if p.name == "claude" {
                p.capabilities.push("browser".into());
            }
        }
    }
    class_list(&h, "atr:test", &["grok", "claude"], true, 0);
    submit(&h, "t1", "atr:test,needs:browser");
    h.wait_status("t1", &["waiting"], 12000).await;
    assert_eq!(runs(&h, "t1"), vec!["claude"]);
}

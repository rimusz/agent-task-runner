//! The per-task spend and loop kill-switch (#665) against the fake CLIs: a
//! streaming provider is stopped mid-run, a provider that reports usage only
//! at the end is refused at the next start, and a repeating failure trips the
//! loop cutoff. Each records its own outcome, says why in the task result and
//! sends a `failed` notification, with no resume, retry or failover.

mod common;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

use atr::kill_switch::Limits;
use common::{Harness, Stall, PATIENT_MS};
use std::path::PathBuf;

/// Point `[notify.tincan]` at the fake `tincan`; its argv lands in the
/// returned log.
fn fake_tincan(h: &Harness) -> PathBuf {
    let bin = h.dir.path().join("tincan-bin").join("tincan");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    test_exec::copy_exec(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &bin,
    );
    let mut cfg = h.shared.config.write();
    cfg.notify.tincan.enabled = true;
    cfg.notify.tincan.bin = bin.display().to_string();
    cfg.notify.tincan.default_agent = "app-team".into();
    bin.with_file_name("tincan.log")
}

fn submit_with_limits(h: &Harness, key: &str, limits: Limits) {
    h.shared
        .submit_with(
            key,
            "do the work",
            "test",
            Some(&h.repo.display().to_string()),
            Some(1),
            false,
            false,
            atr::SubmitOpts {
                kill_switch: limits,
                ..Default::default()
            },
        )
        .unwrap();
}

/// Agent runs of `kind`, leaving out `grok usage` lookups.
fn runs_of(h: &Harness, kind: &str) -> usize {
    h.invocations()
        .iter()
        .filter(|v| v["kind"] == kind)
        .filter(|v| v["args"].get(0).and_then(|a| a.as_str()) != Some("usage"))
        .count()
}

fn event_kinds(h: &Harness, run_id: i64) -> Vec<String> {
    h.shared
        .db
        .events_for_run(run_id)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

async fn wait_notified(h: &Harness, key: &str, log: &std::path::Path, needle: &str) -> String {
    h.wait_until(key, PATIENT_MS, |_| {
        std::fs::read_to_string(log).is_ok_and(|t| t.contains(needle))
    })
    .await;
    std::fs::read_to_string(log).unwrap()
}

#[tokio::test]
async fn a_streaming_provider_is_stopped_mid_run_at_the_token_budget() {
    let h = Harness::with_providers(
        &[("agy", true, "burn"), ("codex", true, "success")],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    let log = fake_tincan(&h);
    submit_with_limits(
        &h,
        "demo-665a",
        Limits {
            max_tokens: Some(400),
            ..Default::default()
        },
    );
    h.wait_status("demo-665a", &["failed"], PATIENT_MS).await;

    let runs = h.shared.db.list_runs(Some("demo-665a")).unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    let run = &runs[0];
    assert_eq!(run.provider, "agy");
    assert_eq!(run.outcome.as_deref(), Some("budget_exceeded"), "{run:?}");
    assert!(event_kinds(&h, run.id).contains(&"budget_exceeded".to_string()));
    // Stopped at the third 150-token turn, long before the CLI would end.
    let spent = h.shared.db.task_spend("demo-665a").unwrap();
    assert!(spent.tokens >= 400 && spent.tokens < 1200, "{spent:?}");
    // The process group is gone.
    let pids = std::fs::read_to_string(h.fake_dir.join("agy.burn.pids")).unwrap();
    for line in pids.lines() {
        let pid: i64 = line.trim().parse().unwrap();
        assert!(
            !atr::db::pid_alive(pid),
            "burning CLI {pid} must be stopped"
        );
    }
    // No resume, retry or failover.
    assert_eq!(runs_of(&h, "agy"), 1);
    assert_eq!(runs_of(&h, "codex"), 0);
    let t = h.shared.db.get_task("demo-665a").unwrap().unwrap();
    assert!(
        t.result_text
            .starts_with("budget_exceeded: max_tokens = 400 reached")
            && t.result_text.contains("on provider agy"),
        "{}",
        t.result_text
    );
    let sent = wait_notified(&h, "demo-665a", &log, "budget_exceeded").await;
    assert!(sent.contains("max_tokens"), "{sent}");
}

/// A CLI that goes over the budget and then closes stdout but keeps running
/// is still stopped when the grace runs out.
#[tokio::test]
async fn a_stop_armed_before_stdout_closes_still_ends_the_cli() {
    let h = Harness::with_providers(
        &[("agy", true, "burn_quiet"), ("codex", true, "success")],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    let started = std::time::Instant::now();
    submit_with_limits(
        &h,
        "demo-665q",
        Limits {
            max_tokens: Some(400),
            ..Default::default()
        },
    );
    h.wait_status("demo-665q", &["failed"], PATIENT_MS).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(40),
        "the quiet CLI sleeps 60s: {:?}",
        started.elapsed()
    );
    let runs = h.shared.db.list_runs(Some("demo-665q")).unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].outcome.as_deref(), Some("budget_exceeded"));
    let pids = std::fs::read_to_string(h.fake_dir.join("agy.burn.pids")).unwrap();
    for line in pids.lines() {
        let pid: i64 = line.trim().parse().unwrap();
        assert!(!atr::db::pid_alive(pid), "quiet CLI {pid} must be stopped");
    }
    assert_eq!(runs_of(&h, "codex"), 0);
}

#[tokio::test]
async fn usage_reported_at_the_end_refuses_the_next_start() {
    let h = Harness::with_providers(
        &[
            ("grok", true, "fail_usage_at_end"),
            ("codex", true, "success"),
        ],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    let log = fake_tincan(&h);
    // A provider default this time: `grok usage` reports 10 + 12 tokens.
    h.shared
        .config
        .write()
        .providers
        .iter_mut()
        .find(|p| p.name == "grok")
        .unwrap()
        .kill_switch = Limits {
        max_tokens: Some(20),
        ..Default::default()
    };
    h.submit("demo-665b", "do the work");
    h.wait_status("demo-665b", &["failed"], PATIENT_MS).await;

    let runs = h.shared.db.list_runs(Some("demo-665b")).unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].outcome.as_deref(), Some("budget_exceeded"));
    // An unavailable run would retry or fail over to codex: not after a stop.
    assert_eq!(runs_of(&h, "grok"), 1);
    assert_eq!(runs_of(&h, "codex"), 0);
    let t = h.shared.db.get_task("demo-665b").unwrap().unwrap();
    assert!(
        t.result_text
            .contains("max_tokens = 20 reached (22 tokens) on provider grok"),
        "{}",
        t.result_text
    );
    wait_notified(&h, "demo-665b", &log, "budget_exceeded").await;

    // Queued again without a new turn (as a restart of atr does): the
    // start is refused, recorded as a marker run, and no CLI runs.
    h.shared.db.unconsume_run(runs[0].id).unwrap();
    h.shared.db.set_status("demo-665b", "queued").unwrap();
    h.shared.run.kick.notify_waiters();
    h.wait_until("demo-665b", PATIENT_MS, |h| {
        let t = h.shared.db.get_task("demo-665b").unwrap().unwrap();
        t.status == "failed" && h.shared.db.list_runs(Some("demo-665b")).unwrap().len() == 2
    })
    .await;
    let runs = h.shared.db.list_runs(Some("demo-665b")).unwrap();
    let marker = runs.iter().max_by_key(|r| r.id).unwrap();
    assert_eq!(marker.outcome.as_deref(), Some("budget_exceeded"));
    assert!(marker.pid.is_none(), "no CLI was started: {marker:?}");
    assert!(event_kinds(&h, marker.id).contains(&"budget_exceeded".to_string()));
    assert_eq!(runs_of(&h, "grok"), 1);
    assert_eq!(runs_of(&h, "codex"), 0);
}

#[tokio::test]
async fn a_repeating_failure_trips_the_loop_cutoff() {
    // The CLI stalls on purpose: keep the harness's short heartbeat.
    let h = Harness::with_providers(
        &[("claude", true, "stall"), ("codex", true, "success")],
        "127.0.0.1:0",
    )
    .await;
    let log = fake_tincan(&h);
    submit_with_limits(
        &h,
        "demo-665c",
        Limits {
            max_repeated_failures: Some(2),
            ..Default::default()
        },
    );
    h.wait_status("demo-665c", &["failed"], PATIENT_MS).await;

    let mut runs = h.shared.db.list_runs(Some("demo-665c")).unwrap();
    runs.sort_by_key(|r| r.id);
    assert_eq!(runs.len(), 2, "a stall, then its resume: {runs:?}");
    assert_eq!(runs[0].outcome.as_deref(), Some("stalled"));
    assert_eq!(runs[1].outcome.as_deref(), Some("loop_detected"));
    assert!(event_kinds(&h, runs[1].id).contains(&"loop_detected".to_string()));
    // Without the cutoff the second stall would fail over to codex.
    assert_eq!(runs_of(&h, "codex"), 0);
    let t = h.shared.db.get_task("demo-665c").unwrap().unwrap();
    assert!(
        t.result_text.starts_with("loop_detected:")
            && t.result_text.contains("max_repeated_failures = 2")
            && t.result_text.contains("on provider claude"),
        "{}",
        t.result_text
    );
    wait_notified(&h, "demo-665c", &log, "loop_detected").await;
}

#[tokio::test]
async fn without_limits_a_stall_still_fails_over() {
    // Behaviour unchanged when nothing is set: the same stall fails over.
    let h = Harness::with_providers(
        &[("claude", true, "stall"), ("codex", true, "success")],
        "127.0.0.1:0",
    )
    .await;
    h.submit("demo-665d", "do the work");
    h.wait_until("demo-665d", PATIENT_MS, |h| runs_of(h, "codex") >= 1)
        .await;
    let runs = h.shared.db.list_runs(Some("demo-665d")).unwrap();
    assert!(runs.iter().all(|r| !matches!(
        r.outcome.as_deref(),
        Some("budget_exceeded" | "loop_detected")
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_create_and_message_store_the_task_limits() {
    let h = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    h.patient(Stall::Never);
    let auth = format!("Bearer {}", common::HTTP_TOKEN);
    let created: serde_json::Value = ureq::post(&format!("http://{}/tasks", h.addr))
        .set("Authorization", &auth)
        .send_json(serde_json::json!({
            "body": "do the work",
            "repo": h.repo.display().to_string(),
            "workspace": "git",
            "output": "text",
            "max_tokens": 5000,
            "max_cost_usd": 2,
            "max_repeated_failures": 3,
        }))
        .unwrap()
        .into_json()
        .unwrap();
    let key = created["key"].as_str().unwrap().to_string();
    let t = h.shared.db.get_task(&key).unwrap().unwrap();
    assert_eq!(
        t.kill_switch,
        Limits {
            max_tokens: Some(5000),
            max_cost_usd: Some(2.0),
            max_turns_total: None,
            max_repeated_failures: Some(3),
        }
    );
    h.wait_status(&key, &["waiting"], PATIENT_MS).await;
    // A follow-up message can set a key of its own; the others stay.
    let resp = ureq::post(&format!("http://{}/tasks/{key}/messages", h.addr))
        .set("Authorization", &auth)
        .send_json(serde_json::json!({"body": "more", "max_turns_total": 40}))
        .unwrap();
    assert!(matches!(resp.status(), 200 | 202));
    let t = h.shared.db.get_task(&key).unwrap().unwrap();
    assert_eq!(t.kill_switch.max_turns_total, Some(40));
    assert_eq!(t.kill_switch.max_tokens, Some(5000));
    assert_eq!(t.kill_switch.max_repeated_failures, Some(3));
}

#[tokio::test]
async fn a_final_result_over_the_limit_is_delivered_and_the_next_start_refused() {
    let h = Harness::with_providers(
        &[("claude", true, "success"), ("codex", true, "success")],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    // The one success result carries 100 + 50 tokens.
    submit_with_limits(
        &h,
        "demo-665e",
        Limits {
            max_tokens: Some(100),
            ..Default::default()
        },
    );
    h.wait_status("demo-665e", &["waiting"], PATIENT_MS).await;
    let runs = h.shared.db.list_runs(Some("demo-665e")).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome.as_deref(), Some("success"), "{runs:?}");
    let t = h.shared.db.get_task("demo-665e").unwrap().unwrap();
    assert!(
        !t.result_text.contains("budget_exceeded"),
        "{}",
        t.result_text
    );

    // Queued again in the same clock window: refused, no second CLI.
    h.shared.db.unconsume_run(runs[0].id).unwrap();
    h.shared.db.set_status("demo-665e", "queued").unwrap();
    h.shared.run.kick.notify_waiters();
    h.wait_until("demo-665e", PATIENT_MS, |h| {
        let t = h.shared.db.get_task("demo-665e").unwrap().unwrap();
        t.status == "failed" && h.shared.db.list_runs(Some("demo-665e")).unwrap().len() == 2
    })
    .await;
    let runs = h.shared.db.list_runs(Some("demo-665e")).unwrap();
    let marker = runs.iter().max_by_key(|r| r.id).unwrap();
    assert_eq!(marker.outcome.as_deref(), Some("budget_exceeded"));
    assert!(marker.pid.is_none(), "{marker:?}");
    assert_eq!(runs_of(&h, "claude"), 1);
    assert_eq!(runs_of(&h, "codex"), 0);
}

#[tokio::test]
async fn turns_are_counted_per_codex_turn_and_once_for_a_grok_usage_record() {
    let h = Harness::with_providers(
        &[("codex", true, "multi_turn"), ("grok", false, "success")],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    h.submit("demo-665f", "do the work");
    h.wait_status("demo-665f", &["waiting"], PATIENT_MS).await;
    assert_eq!(h.shared.db.task_spend("demo-665f").unwrap().turns, 3);

    // Grok's only usage is the `grok usage` record read after the run.
    {
        let mut cfg = h.shared.config.write();
        for p in &mut cfg.providers {
            p.enabled = p.name == "grok";
        }
    }
    h.submit("demo-665g", "do the work");
    h.wait_status("demo-665g", &["waiting"], PATIENT_MS).await;
    let runs = h.shared.db.list_runs(Some("demo-665g")).unwrap();
    assert_eq!(runs[0].provider, "grok");
    assert_eq!(h.shared.db.task_spend("demo-665g").unwrap().turns, 1);
}

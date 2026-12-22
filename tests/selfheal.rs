mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use common::Harness;
use std::time::Duration;

#[tokio::test]
async fn fake_provider_that_dies_mid_run_is_not_left_running() {
    let h = Harness::with_providers(&[("claude", true, "die")], "127.0.0.1:0").await;
    // The fake CLI prints and exits by itself, so every timer of the run
    // gets a long budget: on a loaded host a 2s startup budget could end the
    // run as `unavailable` before the script had started, and then no CLI
    // died mid-run (#276). The harness has long ones by default now (#285);
    // the heartbeat is lifted here too.
    let long = Duration::from_secs(120);
    {
        let mut cfg = h.shared.config.write().unwrap();
        for p in &mut cfg.providers {
            p.heartbeat_timeout = long;
            p.run_timeout = long;
            p.health.heartbeat_timeout = long;
            p.health.startup_timeout = long;
        }
    }
    assert_eq!(
        h.submit("demo-die", "do the work"),
        atr::SubmitOutcome::Accepted
    );
    // Wait for the run itself to be closed and the task to be out of
    // `running`. A status alone does not say that: `queued` is also what the
    // task is before its first run, so the old wait returned at once and the
    // verdict came from a fixed sleep, which a loaded host outlasted with the
    // first run still going. A task that is left running fails this wait.
    h.wait_until("demo-die", 60_000, |h| {
        let runs = h.shared.db.list_runs(Some("demo-die")).unwrap();
        let task = h.shared.db.get_task("demo-die").unwrap().unwrap();
        !runs.is_empty()
            && runs.iter().all(|r| r.outcome.is_some())
            && task.status != "running"
            && !h
                .shared
                .run
                .inflight
                .lock()
                .unwrap()
                .contains_key("demo-die")
    })
    .await;
    let outcomes: Vec<Option<String>> = h
        .shared
        .db
        .list_runs(Some("demo-die"))
        .unwrap()
        .into_iter()
        .map(|r| r.outcome)
        .collect();
    assert!(
        outcomes.iter().any(|o| o.as_deref() == Some("failed")),
        "the CLI's own exit must end the run, not a timer: {outcomes:?}"
    );
}

#[tokio::test]
async fn serve_requeues_a_dead_running_task_once() {
    let h = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    h.shared
        .db
        .upsert_task("demo-stuck", "/repo", None)
        .unwrap();
    h.shared.db.set_status("demo-stuck", "running").unwrap();
    let run = h.shared.db.start_run("demo-stuck", "claude", "").unwrap();
    h.shared.db.set_run_pid(run, 1_999_999_991).unwrap();
    h.shared.db.set_run_owner(run, None).unwrap();
    h.shared.db.set_task_owner("demo-stuck", None).unwrap();
    let mid = h
        .shared
        .db
        .enqueue_message("demo-stuck", "do work", "test")
        .unwrap();
    h.shared.db.mark_consumed(&[mid], run).unwrap();

    h.wait_until("demo-stuck", 8000, |h| {
        h.shared
            .db
            .list_runs(Some("demo-stuck"))
            .unwrap()
            .iter()
            .any(|r| r.id == run && r.outcome.as_deref() == Some("reaped"))
    })
    .await;
}

#[tokio::test]
async fn hanging_live_cli_is_not_reaped() {
    let h = Harness::with_providers(&[("claude", true, "hold")], "127.0.0.1:0").await;
    assert_eq!(
        h.submit("demo-hang", "do the work"),
        atr::SubmitOutcome::Accepted
    );
    h.wait_status("demo-hang", &["running"], 8000).await;
    // Proof the reaper looked at the hanging run, not a fixed sleep (#348).
    h.wait_selfheal_tick("demo-hang").await;
    assert_eq!(
        h.shared.db.get_task("demo-hang").unwrap().unwrap().status,
        "running"
    );
    assert!(
        h.shared
            .run
            .inflight
            .lock()
            .unwrap()
            .contains_key("demo-hang"),
        "live hang must stay in-flight"
    );
    std::fs::write(h.fake_dir.join("claude.release"), "ok\n").unwrap();
    h.wait_status("demo-hang", &["waiting", "done"], 8000).await;
}

#[tokio::test]
async fn selfheal_status_cli_prints_health_path() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let cfg = dir.path().join("config.toml");
    let health = dir.path().join("health");
    std::fs::write(
        &cfg,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}/work"
repo_path = "{root}/repo"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[selfheal]
health_dir = "{health}"
check = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            health = health.display(),
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_atr"))
        .args(["selfheal", "status"])
        .env("ATR_CONFIG", &cfg)
        .env("HOME", dir.path().join("home"))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    assert!(text.contains("selfheal enabled="), "{text}");
    assert!(text.contains("health.json"), "{text}");
}

#[tokio::test]
async fn in_serve_health_check_does_not_fail_listen() {
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let h = Harness::with_providers(&[("claude", true, "success")], &addr.to_string()).await;
    assert_eq!(h.addr.port(), addr.port());
    h.shared.db.meta_set("selfheal_alert", "fail").unwrap();
    let snap = atr::selfheal::check_and_write(&h.shared).await.unwrap();
    let checks = snap["checks"].as_array().expect("checks");
    let listen = checks
        .iter()
        .find(|c| c["name"].as_str() == Some("listen"))
        .expect("listen check");
    assert_eq!(
        listen["status"].as_str(),
        Some("ok"),
        "in-serve health must not FAIL listen: {listen}"
    );
    assert!(
        !listen["detail"].as_str().unwrap_or("").contains("in use"),
        "{listen}"
    );
    let fails: Vec<&str> = checks
        .iter()
        .filter(|c| c["status"].as_str() == Some("fail"))
        .filter_map(|c| c["name"].as_str())
        .collect();
    assert!(
        fails.is_empty(),
        "listen must not keep health FAIL so recovery can fire: {fails:?} {snap}"
    );
    assert_ne!(snap["status"].as_str(), Some("fail"), "{snap}");
    let health_log =
        std::fs::read_to_string(h.dir.path().join("health").join("health.log")).unwrap();
    assert!(
        health_log.contains("selfheal_recovered"),
        "recovery alert must fire once listen is not FAIL: {health_log}"
    );
}

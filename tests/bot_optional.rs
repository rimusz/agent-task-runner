//! Chat ("bot") features are optional (#400): with all of them off atr runs a
//! task exactly as before, and with them on but broken (Telegram and Slack
//! unreachable, a shared brain that cannot be cloned) the same task is not
//! delayed or changed.
#[allow(dead_code)]
mod common;

use common::Harness;
use std::time::{Duration, Instant};

async fn run_one(h: &Harness, key: &str) -> (Duration, String, Vec<String>) {
    let start = Instant::now();
    h.submit(key, "add a line to README");
    let status = h
        .wait_status(
            key,
            &["waiting", "done", "failed", "needs_attention"],
            60_000,
        )
        .await;
    let outcomes = h
        .shared
        .db
        .list_runs(Some(key))
        .unwrap()
        .into_iter()
        .map(|r| r.outcome.unwrap_or_default())
        .collect();
    (start.elapsed(), status, outcomes)
}

fn no_chat_tasks(h: &Harness) {
    let tasks = h.shared.db.list_tasks().unwrap();
    assert!(
        tasks
            .iter()
            .all(|t| !atr::telegram::is_assistant_key(&t.key)),
        "no assistant work: {:?}",
        tasks.iter().map(|t| &t.key).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn core_task_is_the_same_with_bot_features_off_and_on_but_broken() {
    // All off: the default config.
    let off = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    {
        let cfg = off.shared.config.read().unwrap();
        let features = atr::telegram::features::list(&cfg);
        assert!(features.iter().all(|(_, on, _)| !on), "{features:?}");
    }
    let (t_off, status_off, runs_off) = run_one(&off, "core-1").await;
    no_chat_tasks(&off);

    // All on, every outside service broken.
    let on = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    {
        let mut cfg = on.shared.config.write().unwrap();
        cfg.telegram.enabled = true;
        cfg.telegram.api_base = "http://127.0.0.1:9".into();
        cfg.telegram.allowed_chat_ids = vec![42];
        cfg.telegram.report_back = true;
        cfg.telegram.assistant.enabled = true;
        cfg.telegram.agent.enabled = true;
        cfg.telegram.agent.memory.enabled = true;
        cfg.telegram.agent.memory.dir = cfg.worktree_root.join("_src/assistant/memory");
        cfg.telegram.agent.shared_brain.source = "http://127.0.0.1:9/nope.git".into();
        cfg.slack.enabled = true;
        cfg.slack.api_base = "http://127.0.0.1:9".into();
        cfg.slack.allowed_user_ids = vec!["U1".into()];
        let features = atr::telegram::features::list(&cfg);
        assert!(
            features.iter().filter(|(_, on, _)| *on).count() >= 6,
            "{features:?}"
        );
    }
    // The broken shared brain pulls in the background while the task runs.
    atr::tgagent::on_notify_tick(&on.shared);
    let (t_on, status_on, runs_on) = run_one(&on, "core-1").await;
    no_chat_tasks(&on);

    assert_eq!(status_on, status_off, "same end state");
    assert_eq!(runs_on, runs_off, "same runs and outcomes");
    assert!(
        t_on < t_off + Duration::from_secs(20),
        "bot features must not delay a task: off {t_off:?}, on {t_on:?}"
    );
}

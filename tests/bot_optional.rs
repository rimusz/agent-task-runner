//! Chat ("bot") features are optional (#400): with all of them off atr runs a
//! task exactly as before, and with them on but broken (Telegram and Slack
//! unreachable, a shared brain that cannot be cloned) the same task is not
//! delayed or changed. Items (#402) off never create their tables; on, with
//! a broken items table, the task is the same.
#[allow(dead_code)]
mod common;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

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

fn items_tables(h: &Harness) -> i64 {
    let path = h.shared.config.read().state_db.clone();
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('items', 'item_links', 'item_comments')",
        [],
        |r| r.get(0),
    )
    .unwrap()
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
        let cfg = off.shared.config.read();
        let features = atr::telegram::features::list(&cfg);
        assert!(features.iter().all(|(_, on, _)| !on), "{features:?}");
    }
    let (t_off, status_off, runs_off) = run_one(&off, "core-1").await;
    no_chat_tasks(&off);
    assert_eq!(items_tables(&off), 0, "items off: no items tables");

    // All on, every outside service broken.
    let on = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    {
        let mut cfg = on.shared.config.write();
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
        cfg.telegram.items.enabled = true;
        cfg.telegram.automations.enabled = true;
        cfg.telegram.skills.enabled = true;
        cfg.telegram.suggestions.enabled = true;
        cfg.telegram.skills.dir = cfg.worktree_root.join("no-such-skills-dir");
        // A broken items store: a table of that name with none of its columns.
        let conn = rusqlite::Connection::open(&cfg.state_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE items (x TEXT); CREATE TABLE item_links (y TEXT);
             CREATE TABLE item_comments (z TEXT); CREATE TABLE automations (w TEXT)",
        )
        .unwrap();
        let features = atr::telegram::features::list(&cfg);
        assert!(
            features.iter().filter(|(_, on, _)| *on).count() >= 10,
            "{features:?}"
        );
    }
    // The broken shared brain pulls in the background while the task runs.
    atr::tgagent::on_notify_tick(&on.shared.config, &on.shared.db);
    let (t_on, status_on, runs_on) = run_one(&on, "core-1").await;
    no_chat_tasks(&on);

    // The items hook ran on the task's events, failed on the broken store,
    // and only left its error for `atr doctor`.
    assert!(
        on.shared
            .db
            .meta_get(atr::items::LAST_ERROR_KEY)
            .unwrap()
            .is_some(),
        "the items hook saw the task's events"
    );
    assert_eq!(
        off.shared.db.meta_get(atr::items::LAST_ERROR_KEY).unwrap(),
        None
    );
    // The same for the automations task hook ("tell me when" waits).
    assert!(
        on.shared
            .db
            .meta_get(atr::automations::LAST_ERROR_KEY)
            .unwrap()
            .is_some(),
        "the automations hook saw the task's events"
    );
    assert_eq!(
        off.shared
            .db
            .meta_get(atr::automations::LAST_ERROR_KEY)
            .unwrap(),
        None
    );
    assert_eq!(status_on, status_off, "same end state");
    assert_eq!(runs_on, runs_off, "same runs and outcomes");
    assert!(
        t_on < t_off + Duration::from_secs(20),
        "bot features must not delay a task: off {t_off:?}, on {t_on:?}"
    );
}

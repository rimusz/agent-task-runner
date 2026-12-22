//! Chat assistant turn rules (#400): an empty answer is never reported as
//! success (retry on a fresh session, then the next provider, else a plain
//! "empty answer" line), a stale session starts fresh with a short chat
//! summary, and with no `[telegram.assistant]` provider set Grok Build goes
//! first.
#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use common::Harness;
use std::fs;
use std::time::Duration;

const KEY: &str = "tg42";

async fn harness(providers: &[(&str, bool, &str)], list: &[&str]) -> Harness {
    let h = Harness::with_providers(providers, "127.0.0.1:0").await;
    {
        let mut cfg = h.shared.config.write().unwrap();
        cfg.telegram.enabled = true;
        cfg.telegram.allowed_chat_ids = vec![42];
        cfg.telegram.assistant.enabled = true;
        cfg.telegram.assistant.timeout = Duration::from_secs(120);
        cfg.telegram.assistant.providers = list.iter().map(|s| s.to_string()).collect();
        for p in &mut cfg.providers {
            p.run_timeout = Duration::from_secs(120);
            p.heartbeat_timeout = Duration::from_secs(60);
            p.health.startup_timeout = Duration::from_secs(60);
            p.health.heartbeat_timeout = Duration::from_secs(60);
        }
    }
    h
}

fn ask(h: &Harness, text: &str) {
    let upd = serde_json::json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}});
    atr::telegram::handle_update(&h.shared, &upd).unwrap();
}

fn behave(h: &Harness, cli: &str, beh: &str) {
    fs::write(h.fake_dir.join(format!("{cli}.behavior")), beh).unwrap();
}

fn runs(h: &Harness) -> Vec<atr::db::RunRow> {
    h.shared.db.list_runs(Some(KEY)).unwrap()
}

fn run_summary(h: &Harness) -> Vec<(String, String)> {
    runs(h)
        .into_iter()
        .map(|r| (r.provider, r.outcome.unwrap_or_default()))
        .collect()
}

/// Every run ended and the task settled in one of `want`.
async fn settle(h: &Harness, want: &'static [&'static str]) {
    h.wait_until(KEY, 60_000, |h| {
        let done = runs(h).iter().all(|r| r.outcome.is_some());
        let status = h
            .shared
            .db
            .get_task(KEY)
            .ok()
            .flatten()
            .map(|t| t.status)
            .unwrap_or_default();
        done && want.contains(&status.as_str())
    })
    .await;
}

fn reply_text(h: &Harness, run_id: i64, outcome: &str) -> String {
    atr::telegram::assistant_reply(&h.shared, KEY, run_id, outcome)[0]
        .text
        .clone()
}

fn grok_args(h: &Harness) -> Vec<Vec<String>> {
    h.invocations()
        .into_iter()
        .filter(|v| v["kind"] == "grok")
        .map(|v| {
            v["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap_or("").to_string())
                .collect::<Vec<_>>()
        })
        .filter(|a| a.first().map(String::as_str) != Some("usage"))
        .filter(|a| !(a.first().map(String::as_str) == Some("agent")))
        .collect()
}

fn resumes(args: &[String]) -> bool {
    args.iter().any(|a| a == "--resume" || a == "-r")
}

#[tokio::test]
async fn empty_answer_fails_over_to_the_next_provider() {
    let h = harness(
        &[
            ("grok", true, "empty_answer"),
            ("claude", true, "assistant"),
        ],
        &["grok", "claude"],
    )
    .await;
    ask(&h, "hello, what can you do for me");
    settle(&h, &["waiting"]).await;
    let summary = run_summary(&h);
    assert_eq!(
        summary,
        vec![
            ("grok".to_string(), "empty_reply".to_string()),
            ("claude".to_string(), "success".to_string())
        ]
    );
    let last = runs(&h).last().unwrap().id;
    let text = reply_text(&h, last, "success");
    assert!(text.contains("Add Kimi"), "{text}");
    assert_ne!(text.trim(), "success");
}

#[tokio::test]
async fn empty_answer_with_no_other_provider_is_failed_not_success() {
    let h = harness(
        &[
            ("grok", true, "empty_answer"),
            ("claude", false, "assistant"),
        ],
        &["grok"],
    )
    .await;
    ask(&h, "hello, what can you do for me");
    settle(&h, &["failed"]).await;
    let all = runs(&h);
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].outcome.as_deref(), Some("empty_reply"));
    let text = reply_text(&h, all[0].id, "empty_reply");
    assert!(text.contains("empty answer"), "{text}");
    // Even a caller that passes "success" for a run with no text never
    // gets the outcome word back as the answer.
    let text = reply_text(&h, all[0].id, "success");
    assert!(!text.trim().eq_ignore_ascii_case("success"), "{text}");
    assert!(text.contains("empty answer"), "{text}");
}

#[tokio::test]
async fn empty_answer_on_a_resumed_session_retries_fresh_first() {
    let h = harness(
        &[("grok", true, "success"), ("claude", true, "assistant")],
        &["grok", "claude"],
    )
    .await;
    ask(&h, "first question");
    settle(&h, &["waiting"]).await;
    behave(&h, "grok", "empty_answer");
    ask(&h, "second question");
    settle(&h, &["waiting"]).await;
    let summary = run_summary(&h);
    assert_eq!(
        summary,
        vec![
            ("grok".to_string(), "success".to_string()),
            ("grok".to_string(), "empty_reply".to_string()),
            ("grok".to_string(), "empty_reply".to_string()),
            ("claude".to_string(), "success".to_string()),
        ],
        "resumed empty → fresh grok → claude"
    );
    let args = grok_args(&h);
    assert_eq!(args.len(), 3, "{args:?}");
    assert!(resumes(&args[1]), "second turn resumes: {:?}", args[1]);
    assert!(!resumes(&args[2]), "retry starts fresh: {:?}", args[2]);
    // The next provider gets the chat summary, not a worktree brief.
    // (The failed run's own `handoff` holds the failover brief.)
    let all = runs(&h);
    let brief = all[3].handoff.clone().unwrap_or_default();
    assert!(brief.contains("Earlier in this chat"), "{brief}");
    assert!(brief.contains("first question"), "{brief}");
    assert!(!brief.contains("worktree"), "{brief}");
    // The question that got no answer is the one asked again.
    let asked: Vec<String> = h
        .shared
        .db
        .messages_for_run(all[3].id)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect();
    assert_eq!(asked, vec!["second question".to_string()]);
}

#[tokio::test]
async fn session_with_a_changed_prefix_starts_fresh_with_a_summary() {
    let h = harness(&[("grok", true, "success")], &["grok"]).await;
    ask(&h, "what is atr");
    settle(&h, &["waiting"]).await;
    let first = runs(&h)[0].id;
    h.shared
        .db
        .set_run_prefix_hash(first, "old-prefix")
        .unwrap();
    ask(&h, "and the hub?");
    settle(&h, &["waiting"]).await;
    let all = runs(&h);
    assert_eq!(all.len(), 2);
    let args = grok_args(&h);
    assert!(
        !resumes(&args[1]),
        "stale session must not resume: {:?}",
        args[1]
    );
    let brief = all[1].handoff.clone().unwrap_or_default();
    assert!(brief.contains("what is atr"), "{brief}");
    assert!(brief.contains("done"), "{brief}");
}

#[tokio::test]
async fn idle_session_starts_fresh_and_a_recent_one_resumes() {
    let h = harness(&[("grok", true, "success")], &["grok"]).await;
    ask(&h, "one");
    settle(&h, &["waiting"]).await;
    ask(&h, "two");
    settle(&h, &["waiting"]).await;
    // Recent session, same prefix: resumed, no summary.
    let args = grok_args(&h);
    assert!(resumes(&args[1]), "{:?}", args[1]);
    assert!(runs(&h)[1].handoff.is_none());
    h.shared
        .config
        .write()
        .unwrap()
        .telegram
        .assistant
        .session_max_idle = Duration::from_millis(1);
    ask(&h, "three");
    settle(&h, &["waiting"]).await;
    let args = grok_args(&h);
    assert!(!resumes(&args[2]), "{:?}", args[2]);
    let brief = runs(&h)[2].handoff.clone().unwrap_or_default();
    assert!(brief.contains("one") && brief.contains("two"), "{brief}");
}

#[tokio::test]
async fn no_assistant_provider_set_means_grok_first() {
    // claude is first in [[provider]] order; the assistant still asks grok.
    let h = harness(
        &[("claude", true, "assistant"), ("grok", true, "success")],
        &[],
    )
    .await;
    assert_eq!(
        h.shared.config.read().unwrap().assistant_order(),
        vec!["grok".to_string(), "claude".to_string()]
    );
    ask(&h, "hi");
    settle(&h, &["waiting"]).await;
    assert_eq!(
        run_summary(&h),
        vec![("grok".to_string(), "success".to_string())]
    );
}

#[tokio::test]
async fn default_order_fails_over_when_grok_is_limited() {
    let h = harness(
        &[("claude", true, "assistant"), ("grok", true, "rate_limit")],
        &[],
    )
    .await;
    ask(&h, "hi");
    settle(&h, &["waiting"]).await;
    let providers: Vec<String> = runs(&h).into_iter().map(|r| r.provider).collect();
    assert_eq!(providers, vec!["grok", "claude"]);
}

#[tokio::test]
async fn empty_answer_waits_for_a_cooling_next_provider_instead_of_failing() {
    // #400 review: grok answers nothing, claude is only cooling: the
    // question is kept and runs on claude once it is back.
    let h = harness(
        &[
            ("grok", true, "empty_answer"),
            ("claude", true, "assistant"),
        ],
        &["grok", "claude"],
    )
    .await;
    let until = atr::rfc3339::auto(jiff::Timestamp::now() + jiff::SignedDuration::from_mins(10));
    h.shared.db.set_cooldown("claude", &until).unwrap();
    ask(&h, "hello, what can you do for me");
    h.wait_until(KEY, 60_000, |h| {
        let r = runs(h);
        r.len() == 1
            && r[0].outcome.as_deref() == Some("empty_reply")
            && h.shared
                .db
                .get_task(KEY)
                .ok()
                .flatten()
                .is_some_and(|t| t.status == "queued")
    })
    .await;
    h.wait_scheduler_pass(KEY).await;
    let task = h.shared.db.get_task(KEY).unwrap().unwrap();
    assert_eq!(task.status, "queued", "kept, not failed");
    assert!(task.tried.as_deref().unwrap_or("").contains("grok"));
    assert_eq!(runs(&h).len(), 1, "grok is not asked again");
    let past = atr::rfc3339::auto(jiff::Timestamp::now() - jiff::SignedDuration::from_mins(1));
    h.shared.db.set_cooldown("claude", &past).unwrap();
    h.shared.run.kick.notify_waiters();
    settle(&h, &["waiting"]).await;
    let all = runs(&h);
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].provider, "claude");
    let asked: Vec<String> = h
        .shared
        .db
        .messages_for_run(all[1].id)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect();
    assert_eq!(asked, vec!["hello, what can you do for me".to_string()]);
}

#[tokio::test]
async fn after_a_failed_turn_the_next_question_starts_with_grok_again() {
    // #400 review: a failed turn must not leave `tried` behind.
    let h = harness(
        &[
            ("grok", true, "empty_answer"),
            ("claude", true, "empty_answer"),
        ],
        &["grok", "claude"],
    )
    .await;
    ask(&h, "first");
    settle(&h, &["failed"]).await;
    assert_eq!(
        run_summary(&h)
            .into_iter()
            .map(|(p, _)| p)
            .collect::<Vec<_>>(),
        vec!["grok", "claude"]
    );
    let t = h.shared.db.get_task(KEY).unwrap().unwrap();
    assert!(
        t.tried.clone().unwrap_or_default().is_empty(),
        "tried={:?} runs={:?} result={:?}",
        t.tried,
        run_summary(&h),
        t.result_text
    );
    assert_eq!(
        run_summary(&h)[1],
        ("claude".to_string(), "empty_reply".to_string()),
        "the failover run must not be failed as orphaned: {:?}",
        t.result_text
    );
    behave(&h, "grok", "success");
    ask(&h, "second");
    settle(&h, &["waiting"]).await;
    let all = runs(&h);
    assert_eq!(
        all.last().unwrap().provider,
        "grok",
        "{:?}",
        run_summary(&h)
    );
}

fn agent_on(h: &Harness) {
    let mut cfg = h.shared.config.write().unwrap();
    cfg.telegram.agent.enabled = true;
    cfg.telegram.agent.memory.enabled = true;
    cfg.telegram.agent.memory.dir = cfg
        .worktree_root
        .join("_src")
        .join("assistant")
        .join("memory");
}

#[tokio::test]
async fn consecutive_turns_keep_one_prefix_and_a_memory_change_moves_it_once() {
    // #400 prompt caching: same prefix hash turn after turn (the second
    // resumes), a MEMORY.md change moves it once, then it is stable again.
    let h = harness(&[("grok", true, "success")], &["grok"]).await;
    agent_on(&h);
    for (i, q) in ["one", "two"].iter().enumerate() {
        ask(&h, q);
        h.wait_until(KEY, 60_000, |h| runs(h).len() == i + 1).await;
        settle(&h, &["waiting"]).await;
    }
    ask(&h, "/remember the hub runs on host-a");
    for (i, q) in ["three", "four"].iter().enumerate() {
        ask(&h, q);
        h.wait_until(KEY, 60_000, |h| runs(h).len() == i + 3).await;
        settle(&h, &["waiting"]).await;
    }
    let all = runs(&h);
    let hash = |i: usize| {
        h.shared
            .db
            .run_by_id(all[i].id)
            .unwrap()
            .unwrap()
            .prefix_hash
            .unwrap_or_default()
    };
    assert_eq!(hash(0), hash(1), "two turns, one prefix");
    assert_ne!(hash(1), hash(2), "the memory change moves the prefix");
    assert_eq!(hash(2), hash(3), "and only once");
    let args = grok_args(&h);
    assert!(resumes(&args[1]), "turn 2 resumes: {:?}", args[1]);
    assert!(
        !resumes(&args[2]),
        "turn 3 starts fresh on the new prefix: {:?}",
        args[2]
    );
    assert!(resumes(&args[3]), "turn 4 resumes again: {:?}", args[3]);
    // The fresh turn carries the chat summary instead of the cold session.
    assert!(all[2]
        .handoff
        .clone()
        .unwrap_or_default()
        .contains("Earlier in this chat"));
}

#[tokio::test]
async fn a_session_older_than_the_provider_cache_window_starts_fresh() {
    // session_max_idle is 1h, but the provider's prompt cache lasts less.
    let h = harness(&[("grok", true, "success")], &["grok"]).await;
    ask(&h, "one");
    settle(&h, &["waiting"]).await;
    {
        let mut cfg = h.shared.config.write().unwrap();
        assert_eq!(
            cfg.telegram.assistant.session_max_idle,
            Duration::from_secs(3600)
        );
        for p in &mut cfg.providers {
            p.cache_window = Duration::from_millis(1);
        }
    }
    ask(&h, "two");
    h.wait_until(KEY, 60_000, |h| runs(h).len() == 2).await;
    settle(&h, &["waiting"]).await;
    let args = grok_args(&h);
    assert!(
        !resumes(&args[1]),
        "cold session not resumed: {:?}",
        args[1]
    );
}

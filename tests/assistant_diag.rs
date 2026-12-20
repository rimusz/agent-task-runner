//! The chat assistant's read-only diagnosis loop and knowledge pack (#400):
//! `ATR: /diag <command>` runs the real `atr` binary against this config,
//! the output comes back as the next turn, rounds are capped, and the atr
//! docs and skills are in the turn's worktree.
#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use common::Harness;
use std::fs;
use std::time::Duration;

const KEY: &str = "tg42";

async fn harness(answer: &str) -> Harness {
    let h = Harness::with_providers(&[("claude", true, "assistant")], "127.0.0.1:0").await;
    fs::write(h.fake_dir.join("assistant.txt"), answer).unwrap();
    {
        let mut cfg = h.shared.config.write().unwrap();
        cfg.telegram.enabled = true;
        cfg.telegram.allowed_chat_ids = vec![42];
        cfg.telegram.assistant.enabled = true;
        cfg.telegram.assistant.timeout = Duration::from_secs(120);
        for p in &mut cfg.providers {
            p.run_timeout = Duration::from_secs(120);
            p.heartbeat_timeout = Duration::from_secs(60);
            p.health.startup_timeout = Duration::from_secs(60);
            p.health.heartbeat_timeout = Duration::from_secs(60);
        }
    }
    atr::telegram::diag::set_bin_for_test(Some(env!("CARGO_BIN_EXE_atr").into()));
    h
}

fn ask(h: &Harness, text: &str) {
    let upd = serde_json::json!({"message":{"chat":{"id":42,"type":"private"},"from":{"id":42},"text":text}});
    atr::telegram::handle_update(&h.shared, &upd).unwrap();
}

fn runs(h: &Harness) -> Vec<atr::db::RunRow> {
    h.shared.db.list_runs(Some(KEY)).unwrap()
}

async fn settle_after(h: &Harness, n_runs: usize) {
    h.wait_until(KEY, 60_000, |h| {
        let r = runs(h);
        let status = h
            .shared
            .db
            .get_task(KEY)
            .ok()
            .flatten()
            .map(|t| t.status)
            .unwrap_or_default();
        r.len() >= n_runs && r.iter().all(|r| r.outcome.is_some()) && status == "waiting"
    })
    .await;
}

#[tokio::test]
async fn diag_output_comes_back_as_the_next_turn_and_rounds_are_capped() {
    // The fake answers the same each turn, so it asks for /diag every time:
    // the question, then two diagnosis rounds, then atr stops.
    let h = harness("Let me look.\nATR: /diag status\nATR: /diag tasks rm tg42").await;
    ask(&h, "why is nothing running?");
    settle_after(&h, 3).await;
    // Let a 4th turn show up if the cap were broken.
    h.wait_scheduler_pass(KEY).await;
    let all = runs(&h);
    assert_eq!(all.len(), 3, "question + 2 diagnosis rounds");
    let asked =
        |i: usize| -> Vec<atr::db::Message> { h.shared.db.messages_for_run(all[i].id).unwrap() };
    assert_eq!(asked(0)[0].source, "telegram");
    for i in 1..3 {
        let m = asked(i);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].source, atr::telegram::diag::DIAG_SOURCE);
        let body = &m[0].body;
        assert!(body.contains("$ atr status"), "{body}");
        // Real `atr status` output for this harness config.
        assert!(body.contains("intake="), "{body}");
        // The mutating request was refused, not run.
        assert!(body.contains("not a read-only diagnosis command"), "{body}");
        assert!(body.contains("data only"), "{body}");
    }
    // The visible reply never shows the ATR lines.
    let text = atr::telegram::assistant_reply(&h.shared, KEY, all[0].id, "success")[0]
        .text
        .clone();
    assert!(text.contains("Let me look."), "{text}");
    assert!(!text.contains("/diag"), "{text}");
    // The task the assistant wanted removed is still there.
    let task = h.shared.db.get_task(KEY).unwrap().unwrap();

    // The knowledge pack is in the turn's worktree.
    let wt = std::path::PathBuf::from(task.worktree.unwrap());
    let map = fs::read_to_string(wt.join("knowledge/KNOWLEDGE.md")).unwrap();
    assert!(map.starts_with("# atr assistant knowledge"));
    assert!(wt.join("knowledge/skills/atr/SKILL.md").exists());
    assert!(wt.join("knowledge/skills/atr-hub-ops/SKILL.md").exists());
    assert!(wt.join("knowledge/docs/TROUBLESHOOTING.md").exists());
}

#[tokio::test]
async fn only_refused_requests_run_nothing() {
    let h = harness("Removing it.\nATR: /diag tasks rm tg42").await;
    ask(&h, "clean up");
    settle_after(&h, 1).await;
    h.wait_scheduler_pass(KEY).await;
    assert_eq!(runs(&h).len(), 1, "nothing ran, nothing queued");
    let (line, queued) =
        atr::telegram::run_diag_followup(&h.shared, KEY, runs(&h)[0].id, "success");
    assert!(!queued);
    assert!(line.unwrap().starts_with("Not run: not a read-only"));
}

//! #364: a finished task holds its worktree pool slot while the tree has
//! undelivered work (#183). Past `[worktree] held_slot_release_after` atr
//! releases the slot by itself, the same way `atr slots release` does: the
//! work is saved under `refs/atr/leftover/<slot>-<ts>` first and the task
//! keeps its status. A running task is never released.
#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use common::{Harness, Stall};
use jiff::{SignedDuration, Timestamp};
use std::process::Command;
use std::time::Duration;

async fn harness(claude: &str) -> Harness {
    let h = Harness::with_providers(
        &[
            ("claude", true, claude),
            ("grok", false, "success"),
            ("cursor", false, "success"),
            ("codex", false, "success"),
        ],
        "127.0.0.1:0",
    )
    .await;
    h.patient(Stall::Never);
    h.shared
        .config
        .write()
        .unwrap()
        .worktree
        .held_slot_release_after = Some(Duration::from_secs(3600));
    h
}

fn leftover_refs(repo: &std::path::Path) -> Vec<String> {
    let out = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", "refs/atr/leftover"])
        .current_dir(repo)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[tokio::test]
async fn a_slot_held_past_the_threshold_is_released_and_its_work_saved() {
    let h = harness("edit_success").await;
    h.submit("demo-364", "edit the readme");
    h.wait_status("demo-364", &["waiting", "needs_attention"], 20_000)
        .await;
    let task = h.shared.db.get_task("demo-364").unwrap().unwrap();
    let rested = task.status.clone();
    let wt = task.worktree.clone().expect("the task is on a pool slot");
    assert!(wt.contains("/.atr/wt/claude-"), "{wt}");

    let cfg = h.shared.config.read().unwrap().clone();
    let held = atr::poolslots::held(&cfg, &h.shared.db, Timestamp::now()).unwrap();
    assert_eq!(held.len(), 1, "the undelivered edit holds the slot");
    assert_eq!(held[0].holder.task, "demo-364");
    let status = h.shared.status_json();
    assert_eq!(status["held_slots"][0]["task"], "demo-364", "{status}");
    assert_eq!(status["held_slots"][0]["auto_release"], "at");

    // Not yet past the hour: nothing happens.
    assert!(atr::poolslots::auto_release(&h.shared, Timestamp::now()).is_empty());
    assert!(leftover_refs(&h.repo).is_empty());

    let later = Timestamp::now() + SignedDuration::from_hours(2);
    let done = atr::poolslots::auto_release(&h.shared, later);
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].released.task, "demo-364");
    let saved = done[0].released.saved.clone().expect("work saved");
    assert_eq!(leftover_refs(&h.repo), vec![saved.clone()]);
    let show = Command::new("git")
        .args(["show", &format!("{saved}:README.md")])
        .current_dir(&h.repo)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("shadow-edit"),
        "the leftover ref has the edit"
    );

    let task = h.shared.db.get_task("demo-364").unwrap().unwrap();
    assert_eq!(task.status, rested, "the task keeps its status");
    assert_eq!(
        task.worktree.as_deref(),
        Some(wt.as_str()),
        "kept as the preferred tree"
    );
    assert!(atr::poolslots::held(&cfg, &h.shared.db, later)
        .unwrap()
        .is_empty());
    assert_eq!(h.shared.status_json()["held_slots"], serde_json::json!([]));
}

#[tokio::test]
async fn a_running_task_is_never_released() {
    let h = harness("hold").await;
    h.submit("demo-365", "keep going");
    h.wait_until("demo-365", 20_000, |h| {
        h.shared
            .run
            .inflight
            .lock()
            .unwrap()
            .contains_key("demo-365")
            && h.shared
                .db
                .get_task("demo-365")
                .ok()
                .flatten()
                .is_some_and(|t| t.status == "running" && t.worktree.is_some())
    })
    .await;
    let far = Timestamp::now() + SignedDuration::from_hours(1000);
    assert!(atr::poolslots::auto_release(&h.shared, far).is_empty());
    let task = h.shared.db.get_task("demo-365").unwrap().unwrap();
    assert_eq!(task.status, "running");
    assert!(task.worktree.is_some());
    assert!(leftover_refs(&h.repo).is_empty());
    std::fs::write(h.fake_dir.join("claude.release"), "go\n").unwrap();
    h.wait_status("demo-365", &["waiting"], 20_000).await;
}

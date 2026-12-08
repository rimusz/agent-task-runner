//! #363, end to end in process: a hub and a worker over real HTTP and the
//! stateful fake `gh`, the hub's real loop and the worker's real reporter
//! and GitHub poll.
//!
//! The worker already has a task for each issue (failed, cancelled, waiting)
//! and its worker label stays on the issue, as on GitHub after a cycle. Then
//! someone labels the issues for the hub again and the hub assigns them to
//! the same worker. Before #363 the poll found the existing tasks, started
//! nothing and sent no report, and the hub moved or released the lanes after
//! `[hub] ack_timeout`. Now the worker queues the failed and the cancelled
//! task again (a fresh attempt, like `atr retry`), which acks their lanes,
//! and says at once why it does not run the waiting one, which ends that
//! lane with its recorded outcome on that worker.

use atr::Shared;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const REPO: &str = "acme/nixer-app";

fn install(root: &Path, fixture: &str, name: &str) -> PathBuf {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    let dest = root.join(name);
    std::fs::copy(src, &dest).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dest
}

fn gh(bin: &Path, args: &[&str]) -> String {
    let out = Command::new(bin).args(args).output().expect("fake gh");
    assert!(
        out.status.success(),
        "gh {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn labels(bin: &Path, n: i64) -> Vec<String> {
    let raw = gh(
        bin,
        &[
            "issue",
            "view",
            &n.to_string(),
            "--repo",
            REPO,
            "--json",
            "labels",
        ],
    );
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let mut out: Vec<String> = v["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["name"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

/// Write one atr's config in its own directory and return its path.
fn write_config(root: &Path, name: &str, gh: &Path, github: bool, body: &str) -> PathBuf {
    let dir = root.join(name);
    atr::worktree::init_sample_repo(&dir.join("nixer-app")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    let d = dir.display().to_string();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
[github]
enabled = {github}
cli = "{gh}"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{body}
"#,
            gh = gh.display(),
            body = body.replace("{dir}", &d),
        ),
    )
    .unwrap();
    path
}

/// A running atr: its state, and the tasks that serve it (HTTP plus one loop).
struct Node {
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
}

impl Node {
    /// Stop serving and drop every handle on the state db, like a killed process.
    async fn kill(self) {
        for t in &self.tasks {
            t.abort();
        }
        for t in self.tasks {
            let _ = t.await;
        }
        // Aborting the loop does not stop a pass that is already running on
        // the blocking pool, and such a pass could still read the worker and
        // send a wake. A killed process cannot. Wait until nothing but this
        // handle holds the node's state.
        let shared = self.shared;
        let start = Instant::now();
        while Arc::strong_count(&shared) > 1 {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "the stopped node still has work running"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// Open the config, serve HTTP on `listener`, and run `background` (the hub
/// loop or the worker's reporter).
fn start<F, Fut>(cfg_path: &Path, listener: TcpListener, background: F) -> Node
where
    F: FnOnce(Arc<Shared>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let cfg = atr::load_config(cfg_path).unwrap();
    let shared = Shared::from_config(cfg_path.to_path_buf(), cfg).unwrap();
    let http = shared.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(http)).await;
    });
    let bg = tokio::spawn(background(shared.clone()));
    Node {
        shared,
        tasks: vec![serve, bg],
    }
}

/// Poll `cond` until it holds. Panics with `what` after 60 seconds.
async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// The hub's row for the one lane of issue `n`, if claimed.
fn lane(hub: &Shared, n: i64) -> Option<atr::db::HubLane> {
    hub.db.hub_lanes_for(REPO, n).unwrap().into_iter().next()
}

fn heartbeat(hub: &Shared) -> Option<atr::db::HubHeartbeat> {
    hub.db
        .hub_heartbeats()
        .unwrap()
        .into_iter()
        .find(|h| h.worker == "m1")
}

fn status_of(w: &Shared, key: &str) -> String {
    w.db.get_task(key).unwrap().expect(key).status
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_assignment_of_a_task_the_worker_already_has_runs_it_again_or_says_why() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh_bin = install(root.path(), "fake-gh-hub.sh", "gh");
    let tincan = install(root.path(), "fake-tincan.sh", "tincan");
    let hub_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_l.local_addr().unwrap();
    let m1_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let m1_addr = m1_l.local_addr().unwrap();
    let m1_cfg = write_config(
        root.path(),
        "m1",
        &gh_bin,
        true,
        &format!(
            r#"[[repo]]
name = "nixer-app"
path = "{{dir}}/nixer-app"
github = "{REPO}"
label = "atr:m1"
[hub_report]
hub_url = "http://{hub_addr}"
worker = "m1"
heartbeat_interval = "5s"
"#
        ),
    );
    let hub_cfg = write_config(
        root.path(),
        "hub",
        &gh_bin,
        true,
        &format!(
            r#"[[repo]]
name = "nixer-app"
path = "{{dir}}/nixer-app"
github = "{REPO}"
[hub]
enabled = true
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
poll_interval = "5s"
status_poll_interval = "1h"
placement = false
[hub.router]
enabled = false
[notify.tincan]
enabled = true
bin = "{tincan}"
[[worker]]
name = "m1"
status_url = "http://{m1_addr}/status"
"#,
            tincan = tincan.display(),
        ),
    );
    let m1 = start(&m1_cfg, m1_l, |_| std::future::pending());

    // An earlier cycle: m1 took issues 5, 6 and 7, and they came to rest.
    for n in [5, 6, 7] {
        gh(&gh_bin, &["seed", REPO, &n.to_string(), "atr:m1"]);
    }
    atr::github::poll_once(&m1.shared).await.unwrap();
    m1.shared.db.set_status("nixer-app-5", "failed").unwrap();
    m1.shared.db.set_status("nixer-app-6", "cancelled").unwrap();
    m1.shared.db.set_status("nixer-app-7", "waiting").unwrap();
    // Without the hub's assignment the poll leaves them alone.
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(status_of(&m1.shared, "nixer-app-5"), "failed");
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Labelled for the hub again; m1's label is still on each issue.
    for n in [5, 6, 7] {
        gh(
            &gh_bin,
            &[
                "issue",
                "edit",
                &n.to_string(),
                "--repo",
                REPO,
                "--add-label",
                "atr:code",
            ],
        );
    }
    let hub = start(&hub_cfg, hub_l, atr::hub::run_loop);
    let reporter = tokio::spawn(atr::hub_report::report_loop(m1.shared.clone(), false));
    let m1_conf = m1.shared.config.read().unwrap().clone();
    // m1 takes one coding lane at a time, so the hub assigns 5, 6, 7 in turn.
    let assigned = |n: i64| {
        lane(&hub.shared, n).is_some_and(|l| l.worker == "m1" && l.state == "assigned")
            && labels(&gh_bin, n) == ["atr:m1"]
    };
    // m1 hears of the assignment in the hub's answer to its next report.
    let knows = |n: i64| {
        atr::hub_report::delivery(&m1_conf, &m1.shared.db)
            .is_some_and(|l| l.lanes.iter().any(|a| a.issue == n))
    };

    // 5: failed before. Queued again as a fresh attempt; the queue report
    // acks the lane, the start report follows.
    wait_until("the hub assigns 5 to m1", || assigned(5)).await;
    wait_until("m1 learns of lane 5", || knows(5)).await;
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(status_of(&m1.shared, "nixer-app-5"), "queued");
    assert!(m1
        .shared
        .db
        .runnable_keys()
        .unwrap()
        .contains(&"nixer-app-5".to_string()));
    // Not assigned yet: left alone.
    assert_eq!(status_of(&m1.shared, "nixer-app-6"), "cancelled");
    assert_eq!(status_of(&m1.shared, "nixer-app-7"), "waiting");
    wait_until("lane 5 acked", || {
        lane(&hub.shared, 5).is_some_and(|l| l.task_key == "nixer-app-5")
    })
    .await;
    let run = m1
        .shared
        .db
        .start_run("nixer-app-5", "claude", "m")
        .unwrap();
    m1.shared.db.set_status("nixer-app-5", "running").unwrap();
    wait_until("the start report of 5", || {
        heartbeat(&hub.shared).is_some_and(|h| h.last_event == "start nixer-app-5")
    })
    .await;
    // It fails again. Its label stays, and the next poll does not queue it
    // once more: this assignment was answered.
    m1.shared
        .db
        .finish_run(run, "agent_error", Some(1))
        .unwrap();
    m1.shared.db.set_status("nixer-app-5", "failed").unwrap();
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(status_of(&m1.shared, "nixer-app-5"), "failed");
    wait_until("lane 5 fails on m1", || {
        lane(&hub.shared, 5).is_some_and(|l| l.state == "failed")
    })
    .await;
    assert_eq!(lane(&hub.shared, 5).unwrap().worker, "m1");

    // 6: cancelled before. Same as 5.
    wait_until("the hub assigns 6 to m1", || assigned(6)).await;
    wait_until("m1 learns of lane 6", || knows(6)).await;
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(status_of(&m1.shared, "nixer-app-6"), "queued");
    let run = m1
        .shared
        .db
        .start_run("nixer-app-6", "claude", "m")
        .unwrap();
    m1.shared.db.set_status("nixer-app-6", "running").unwrap();
    wait_until("the start report of 6", || {
        heartbeat(&hub.shared).is_some_and(|h| h.last_event == "start nixer-app-6")
    })
    .await;
    wait_until("lane 6 acked", || {
        lane(&hub.shared, 6).is_some_and(|l| l.task_key == "nixer-app-6")
    })
    .await;
    m1.shared.db.finish_run(run, "success", Some(0)).unwrap();
    m1.shared.db.set_status("nixer-app-6", "waiting").unwrap();
    wait_until("lane 6 passes", || {
        lane(&hub.shared, 6).is_some_and(|l| l.state == "passed")
    })
    .await;

    // 7: waiting (passed) before. Not run again; m1 says why at once, and
    // the hub ends the lane on m1 with the recorded outcome: no ack
    // timeout, no move.
    wait_until("the hub assigns 7 to m1", || assigned(7)).await;
    wait_until("m1 learns of lane 7", || knows(7)).await;
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(status_of(&m1.shared, "nixer-app-7"), "waiting");
    let st =
        atr::hub::http_status(&format!("http://{m1_addr}/status"), Duration::from_secs(5)).unwrap();
    let row = st["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "nixer-app-7")
        .unwrap()
        .clone();
    assert!(
        row["hub_skip"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("waits for a follow-up"),
        "{row}"
    );
    wait_until("lane 7 ends on m1", || {
        lane(&hub.shared, 7).is_some_and(|l| l.state == "passed")
    })
    .await;
    let seven = lane(&hub.shared, 7).unwrap();
    assert_eq!(seven.worker, "m1");
    assert!(
        seven.detail.contains("m1 did not run nixer-app-7 again"),
        "{}",
        seven.detail
    );
    assert!(
        heartbeat(&hub.shared).is_some_and(|h| h.last_event == "skip nixer-app-7"),
        "{:?}",
        heartbeat(&hub.shared)
    );
    let kinds: Vec<String> = hub
        .shared
        .db
        .hub_events_for(REPO, 7)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["ack_kept_on_worker"]);
    for n in [5, 6] {
        assert!(
            !hub.shared
                .db
                .hub_events_for(REPO, n)
                .unwrap()
                .iter()
                .any(|e| e.kind.starts_with("ack_")),
            "issue {n}"
        );
    }
    assert_eq!(m1.shared.db.list_tasks().unwrap().len(), 3);

    reporter.abort();
    let _ = reporter.await;
    hub.kill().await;
    m1.kill().await;
}

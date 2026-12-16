//! A hub's first start on an empty state db (#234), in process: a worker atr
//! that already holds finished, failed, parked and idle proof lanes, and a
//! hub-only atr with its own config, state db and port, over real HTTP with
//! the hub's real loop and a fake `tincan`.
//!
//! The hub must not open a cycle or send an end-wake for anything the worker
//! held before the hub existed. It still follows a task that appears later
//! and a recorded task that runs again. A second hub, started the way
//! `atr serve --import-history` starts one, is the control: the same leftover
//! tasks do open cycles and wake there.

use atr::Shared;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const REPO: &str = "acme/app-repo";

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

/// Write one atr's config in its own directory and return its path.
fn write_config(root: &Path, name: &str, gh: &Path, body: &str) -> PathBuf {
    let dir = root.join(name);
    atr::worktree::init_sample_repo(&dir.join("app-repo")).unwrap();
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
enabled = true
cli = "{gh}"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{d}/app-repo"
github = "{REPO}"
{body}
"#,
            gh = gh.display(),
        ),
    )
    .unwrap();
    path
}

fn hub_config(root: &Path, name: &str, gh: &Path, tincan: &Path, m1: &str) -> PathBuf {
    write_config(
        root,
        name,
        gh,
        &format!(
            r#"[hub]
enabled = true
notify_agent = "app-team"
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
poll_interval = "5s"
status_poll_interval = "5s"
placement = false
[hub.router]
enabled = false
[notify.tincan]
enabled = true
bin = "{tincan}"
[[worker]]
name = "m1"
status_url = "http://{m1}/status"
"#,
            tincan = tincan.display(),
        ),
    )
}

/// A running atr: its state, and the tasks that serve it.
struct Node {
    shared: Arc<Shared>,
    /// Stops the HTTP server and closes its open connections: a peer's
    /// client keeps an idle connection for reuse, and its task holds the
    /// node's state (a killed process closes them).
    stop: tokio::sync::oneshot::Sender<()>,
    http: JoinHandle<()>,
    tasks: Vec<JoinHandle<()>>,
}

impl Node {
    /// Stop serving and wait until nothing of it still runs (a pass on the
    /// blocking pool outlives an abort and could still send a wake).
    async fn kill(self) {
        let _ = self.stop.send(());
        let _ = self.http.await;
        for t in &self.tasks {
            t.abort();
        }
        for t in self.tasks {
            let _ = t.await;
        }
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

fn open(cfg_path: &Path) -> Arc<Shared> {
    let cfg = atr::load_config(cfg_path).unwrap();
    Shared::from_config(cfg_path.to_path_buf(), cfg).unwrap()
}

/// Serve HTTP for `shared`, and run the hub loop when `hub` is set.
fn start(shared: Arc<Shared>, listener: TcpListener, hub: bool) -> Node {
    let app = shared.clone();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let http = tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(app))
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await;
    });
    let mut tasks = Vec::new();
    if hub {
        tasks.push(tokio::spawn(atr::hub::run_loop(shared.clone())));
    }
    Node {
        shared,
        stop,
        http,
        tasks,
    }
}

/// Poll `cond` until it holds, asking the hub for a pass each time round.
/// Panics with `what` after 60 seconds.
async fn wait_until(hub: &Node, what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "timed out waiting for: {what}"
        );
        hub.shared.hub_link.push();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn tincan_log(tincan: &Path) -> String {
    std::fs::read_to_string(format!("{}.log", tincan.display())).unwrap_or_default()
}

/// Wakes the fake tincan recorded: one `ask` argv line per call.
fn wakes(tincan: &Path) -> usize {
    tincan_log(tincan).lines().filter(|l| *l == "ask").count()
}

/// Put a task that already ran on the worker, in the state it was left in.
fn leftover(worker: &Shared, key: &str, status: &str, outcome: Option<&str>) {
    worker.db.upsert_task(key, "app-repo", None).unwrap();
    if let Some(outcome) = outcome {
        let run = worker.db.start_run(key, "claude", "m").unwrap();
        worker.db.finish_run(run, outcome, Some(0)).unwrap();
        // A proof lane passes only on its own verdict (#362).
        if outcome == "success" {
            worker
                .db
                .set_task_result(key, "VERDICT: PASS", "", None)
                .unwrap();
        }
    }
    worker.db.set_status(key, status).unwrap();
}

fn lanes(hub: &Shared, issue: i64) -> Vec<atr::db::HubLane> {
    hub.db.hub_lanes_for(REPO, issue).unwrap()
}

/// Make `issue` an open issue on the fake GitHub. The hub adopts a task only
/// once GitHub says its issue is open (#233), and the fake `gh` answers
/// `issue view` only for issues it holds.
fn open_issue(gh: &Path, issue: i64) {
    let out = std::process::Command::new(gh)
        .args(["seed", REPO, &issue.to_string(), "bug"])
        .output()
        .expect("fake gh");
    assert!(
        out.status.success(),
        "gh seed {issue}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hub_on_an_empty_state_db_does_not_wake_for_what_its_worker_already_holds() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh_bin = install(root.path(), "fake-gh-hub.sh", "gh");
    let tincan = install(root.path(), "fake-tincan.sh", "tincan");
    // Every issue a task below belongs to is open on GitHub, so only the
    // first-start record decides what is adopted.
    for issue in [343, 344, 345, 363, 400, 401] {
        open_issue(&gh_bin, issue);
    }

    let m1_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let m1_addr = m1_l.local_addr().unwrap().to_string();
    let m1_cfg = write_config(
        root.path(),
        "m1",
        &gh_bin,
        "label = \"atr:m1,atr:m1:ios,atr:m1:android\"\n",
    );
    let m1 = start(open(&m1_cfg), m1_l, false);

    // What the worker held before any hub existed: a passed pair, a failed
    // lane, one parked on needs_attention and an idle one. All just updated,
    // so only the first-start record keeps them from being adopted.
    leftover(&m1.shared, "m1-343-1111111-ios", "waiting", Some("success"));
    leftover(
        &m1.shared,
        "m1-343-1111111-android",
        "done",
        Some("success"),
    );
    leftover(&m1.shared, "m1-344-2222222-ios", "failed", Some("failed"));
    leftover(
        &m1.shared,
        "m1-363-6666666-android",
        "needs_attention",
        Some("tests_modified"),
    );
    leftover(&m1.shared, "m1-345-4444444-ios", "waiting", None);
    let st =
        atr::hub::http_status(&format!("http://{m1_addr}/status"), Duration::from_secs(5)).unwrap();
    assert_eq!(st["tasks"].as_array().unwrap().len(), 5, "{st}");

    // First start: an empty hub state db.
    let hub_cfg = hub_config(root.path(), "hub", &gh_bin, &tincan, &m1_addr);
    let hub_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = start(open(&hub_cfg), hub_l, true);
    let recorded = |hub: &Shared| {
        hub.db
            .hub_baseline_rows()
            .unwrap()
            .into_iter()
            .filter(|(w, key, _)| w == "m1" && !key.is_empty())
            .count()
    };
    wait_until(&hub, "the hub's first read of m1", || {
        recorded(&hub.shared) == 5
    })
    .await;

    // A task that starts after the first read is followed and woken for.
    // Its wake also proves a whole pass ran after the record was written.
    leftover(
        &m1.shared,
        "m1-400-aaaaaaa-ios",
        "needs_attention",
        Some("tests_modified"),
    );
    wait_until(&hub, "the wake for the new task", || wakes(&tincan) == 1).await;
    assert_eq!(lanes(&hub.shared, 400).len(), 1);
    for old in [343, 344, 345, 363] {
        assert!(
            lanes(&hub.shared, old).is_empty(),
            "no cycle for leftover #{old}"
        );
        assert!(
            !tincan_log(&tincan).contains(&format!("#{old} ")),
            "no wake for leftover #{old}:\n{}",
            tincan_log(&tincan)
        );
    }
    assert!(tincan_log(&tincan).contains("#400 failed"));

    // A recorded task that runs again is followed from then on.
    m1.shared
        .db
        .set_status("m1-363-6666666-android", "running")
        .unwrap();
    wait_until(&hub, "the hub adopts the re-run lane", || {
        lanes(&hub.shared, 363)
            .first()
            .is_some_and(|l| l.state == "assigned")
    })
    .await;
    assert_eq!(wakes(&tincan), 1, "running is not a wake");
    m1.shared
        .db
        .set_status("m1-363-6666666-android", "needs_attention")
        .unwrap();
    wait_until(&hub, "the wake for the re-run lane", || wakes(&tincan) == 2).await;
    assert!(tincan_log(&tincan).contains("#363 failed"));

    // A hub restart on the same state db stays quiet about the rest.
    hub.kill().await;
    let hub_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = start(open(&hub_cfg), hub_l, true);
    leftover(&m1.shared, "m1-401-bbbbbbb-ios", "failed", Some("failed"));
    wait_until(&hub, "the restarted hub wakes for a new task", || {
        wakes(&tincan) == 3
    })
    .await;
    for old in [343, 344, 345] {
        assert!(lanes(&hub.shared, old).is_empty(), "leftover #{old}");
        assert!(!tincan_log(&tincan).contains(&format!("#{old} ")));
    }
    assert_eq!(recorded(&hub.shared), 4, "only the re-run task was dropped");
    hub.kill().await;

    // The control: another hub on its own empty state db, started with
    // `--import-history`. The same leftovers open cycles and wake.
    let old_cfg = hub_config(root.path(), "hub-import", &gh_bin, &tincan, &m1_addr);
    let old_shared = open(&old_cfg);
    {
        let cfg = old_shared.config.read().unwrap().clone();
        assert_eq!(atr::hub::import_history(&old_shared.db, &cfg).unwrap(), 0);
    }
    let old_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let old = start(old_shared, old_l, true);
    wait_until(&old, "the importing hub wakes for the leftovers", || {
        let log = tincan_log(&tincan);
        log.contains("#343 passed") && log.contains("#344 failed")
    })
    .await;
    assert_eq!(lanes(&old.shared, 343).len(), 2);
    assert_eq!(recorded(&old.shared), 0);
    old.kill().await;
    m1.kill().await;
}

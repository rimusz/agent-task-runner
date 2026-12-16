//! Worker -> hub reports end to end (#211), in process: a hub-only atr and a
//! worker atr, each with its own config, state db and port, over real HTTP and
//! a stateful fake `gh`. The hub runs its real loop and the worker its real
//! reporter.
//!
//! The hub's `poll_interval` and `status_poll_interval` are one hour, so after
//! its first pass only a report the worker pushed can make it look at the
//! worker again. The hub is then stopped while the lane runs, the task
//! finishes while it is down, and a new hub over the same state db resumes
//! the lane and sends the one end-wake.

use atr::Shared;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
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
    /// Stops the HTTP server and closes its open connections: a peer's
    /// client keeps an idle connection for reuse, and its task holds the
    /// node's state (a killed process closes them).
    stop: tokio::sync::oneshot::Sender<()>,
    http: JoinHandle<()>,
    tasks: Vec<JoinHandle<()>>,
}

impl Node {
    /// Stop serving and drop every handle on the state db, like a killed process.
    async fn kill(self) {
        let _ = self.stop.send(());
        let _ = self.http.await;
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
    let app = shared.clone();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let http = tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(app))
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await;
    });
    let bg = tokio::spawn(background(shared.clone()));
    Node {
        shared,
        stop,
        http,
        tasks: vec![bg],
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

/// The hub's row for the one lane of issue 5, if claimed.
fn lane(hub: &Shared) -> Option<atr::db::HubLane> {
    hub.db.hub_lanes_for(REPO, 5).unwrap().into_iter().next()
}

fn heartbeat(hub: &Shared) -> Option<atr::db::HubHeartbeat> {
    hub.db
        .hub_heartbeats()
        .unwrap()
        .into_iter()
        .find(|h| h.worker == "m1")
}

/// Wakes the fake tincan recorded: one `ask` argv line per call.
fn wakes(tincan: &Path) -> usize {
    std::fs::read_to_string(format!("{}.log", tincan.display()))
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "ask")
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn worker_reports_drive_the_hub_and_a_restarted_hub_resumes_the_lane() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh_bin = install(root.path(), "fake-gh-hub.sh", "gh");
    let tincan = install(root.path(), "fake-tincan.sh", "tincan");

    // Both ports first: each config names the other side.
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
name = "app-repo"
path = "{{dir}}/app-repo"
github = "{REPO}"
label = "atr:m1"
[hub_report]
hub_url = "http://{hub_addr}"
worker = "m1"
heartbeat_interval = "5s"
"#
        ),
    );
    // A hub-only config: no local worker, timers far away.
    let hub_cfg = write_config(
        root.path(),
        "hub",
        &gh_bin,
        true,
        &format!(
            r#"[[repo]]
name = "app-repo"
path = "{{dir}}/app-repo"
github = "{REPO}"
[hub]
enabled = true
notify_agent = "app-team"
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
poll_interval = "1h"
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

    // The worker serves /status but does not report yet.
    let m1 = start(&m1_cfg, m1_l, |_| std::future::pending());

    // The hub's first pass claims the issue for m1.
    gh(&gh_bin, &["seed", REPO, "5", "atr:code"]);
    let hub = start(&hub_cfg, hub_l, atr::hub::run_loop);
    // The lane row is written before the label edit: wait for the label.
    wait_until("the hub claims issue 5", || {
        lane(&hub.shared).is_some() && labels(&gh_bin, 5) == ["atr:m1"]
    })
    .await;
    let claimed = lane(&hub.shared).unwrap();
    assert_eq!(
        (
            claimed.worker.as_str(),
            claimed.state.as_str(),
            claimed.task_key.as_str()
        ),
        ("m1", "assigned", "")
    );
    assert_eq!(labels(&gh_bin, 5), vec!["atr:m1"]);
    assert!(
        heartbeat(&hub.shared).is_none(),
        "no report before the reporter runs"
    );

    // The worker starts reporting: the hub shows its heartbeat.
    let reporter = tokio::spawn(atr::hub_report::report_loop(m1.shared.clone(), false));
    wait_until("the first heartbeat", || heartbeat(&hub.shared).is_some()).await;
    let hub_view = |shared: &Shared| {
        let cfg = shared.config.read().unwrap().clone();
        let rows = atr::worker_cmd::list_with_heartbeats(
            &cfg,
            Some(&shared.db),
            &|w| atr::hub::http_status(&w.status_url, Duration::from_secs(5)),
            true,
        );
        atr::worker_cmd::list_text(&cfg, &rows)
    };
    let text = hub_view(&hub.shared);
    assert!(text.contains("[up, running 0"), "{text}");
    assert!(
        text.contains("· heartbeat ") && text.contains("s ago"),
        "{text}"
    );
    let st = atr::hub::http_status(&format!("http://{hub_addr}/status"), Duration::from_secs(5))
        .unwrap();
    assert_eq!(st["hub_heartbeats"][0]["worker"], "m1");
    assert_eq!(st["hub_heartbeats"][0]["interval_secs"], 5);
    assert_eq!(st["hub_heartbeats"][0]["stale"], false);
    // The worker's own /status says where it reports and that it got through.
    let st =
        atr::hub::http_status(&format!("http://{m1_addr}/status"), Duration::from_secs(5)).unwrap();
    assert_eq!(
        st["hub_report"]["target"],
        format!("http://{hub_addr}/hub/report")
    );
    assert_eq!(st["hub_report"]["worker"], "m1");
    assert_eq!(st["hub_report"]["last_error"], "");

    // The worker's poller picks its label up. The new task is reported
    // (`queue`), and the hub records the ack without waiting for its timer.
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert!(m1.shared.db.get_task("app-repo-5").unwrap().is_some());
    wait_until("the pushed ack", || {
        lane(&hub.shared).is_some_and(|l| l.task_key == "app-repo-5")
    })
    .await;
    assert_eq!(lane(&hub.shared).unwrap().state, "assigned");

    // The task starts: the hub hears about it.
    let run = m1.shared.db.start_run("app-repo-5", "claude", "m").unwrap();
    m1.shared.db.set_status("app-repo-5", "running").unwrap();
    wait_until("the pushed start report", || {
        heartbeat(&hub.shared).is_some_and(|h| h.last_event == "start app-repo-5")
    })
    .await;
    let reports_before = heartbeat(&hub.shared).unwrap().reports;

    // Kill the hub while the lane is in flight.
    hub.kill().await;
    // The task finishes while the hub is down. The worker keeps the report.
    m1.shared.db.finish_run(run, "success", Some(0)).unwrap();
    m1.shared.db.set_status("app-repo-5", "done").unwrap();
    let m1_conf = m1.shared.config.read().unwrap().clone();
    let delivery = || atr::hub_report::delivery(&m1_conf, &m1.shared.db).unwrap();
    wait_until("the worker notices the hub is down", || {
        let l = delivery();
        l.failures > 0 && l.pending_events > 0
    })
    .await;
    assert_eq!(wakes(&tincan), 0);

    // Start a new hub on the same config, state db and port.
    let hub_l = {
        let start = Instant::now();
        loop {
            match TcpListener::bind(hub_addr).await {
                Ok(l) => break l,
                Err(e) => {
                    assert!(start.elapsed() < Duration::from_secs(30), "rebind: {e}");
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        }
    };
    let hub = start(&hub_cfg, hub_l, atr::hub::run_loop);
    // Its first pass reads the open lane back from the db and follows it to
    // the end: passed, one end-wake, not claimed a second time.
    wait_until("the restarted hub closes the lane", || {
        lane(&hub.shared).is_some_and(|l| l.state == "passed")
    })
    .await;
    let done = lane(&hub.shared).unwrap();
    assert_eq!(
        (
            done.worker.as_str(),
            done.task_key.as_str(),
            done.created.as_str()
        ),
        ("m1", "app-repo-5", claimed.created.as_str())
    );
    wait_until("the end-wake", || wakes(&tincan) >= 1).await;

    // The worker's kept report arrives once the hub answers again.
    wait_until("the kept finish report", || {
        heartbeat(&hub.shared).is_some_and(|h| h.last_event == "finish app-repo-5")
    })
    .await;
    wait_until("the worker sees the hub again", || {
        let l = delivery();
        l.failures == 0 && l.pending_events == 0
    })
    .await;
    assert!(heartbeat(&hub.shared).unwrap().reports > reports_before);
    let text = hub_view(&hub.shared);
    assert!(text.contains("last report finish app-repo-5"), "{text}");

    // Still exactly one wake and one task; the issue was not claimed again.
    let log = std::fs::read_to_string(format!("{}.log", tincan.display())).unwrap();
    assert_eq!(wakes(&tincan), 1, "{log}");
    assert!(
        log.contains("ask\napp-team\n") && log.contains("passed"),
        "{log}"
    );
    assert_eq!(m1.shared.db.list_tasks().unwrap().len(), 1);
    assert_eq!(labels(&gh_bin, 5), vec!["atr:m1"]);
    assert_eq!(hub.shared.db.hub_lanes_for(REPO, 5).unwrap().len(), 1);

    reporter.abort();
    let _ = reporter.await;
    hub.kill().await;
    m1.kill().await;
}

/// The hub route refuses what is not a worker's report, without storing it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_report_route_refuses_strangers_browsers_and_bad_bodies() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh_bin = install(root.path(), "fake-gh-hub.sh", "gh");
    let hub_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_l.local_addr().unwrap();
    let plain_l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_addr = plain_l.local_addr().unwrap();
    let hub_cfg = write_config(
        root.path(),
        "hub",
        &gh_bin,
        false,
        "[hub]\nenabled = true\npoll_interval = \"1h\"\nstatus_poll_interval = \"1h\"\n[[worker]]\nname = \"m1\"\nstatus_url = \"http://127.0.0.1:1/status\"\n",
    );
    let plain_cfg = write_config(root.path(), "plain", &gh_bin, false, "");
    let hub = start(&hub_cfg, hub_l, |_| std::future::pending());
    let plain = start(&plain_cfg, plain_l, |_| std::future::pending());

    let post = move |addr: std::net::SocketAddr, origin: Option<&'static str>, body: String| {
        tokio::task::spawn_blocking(move || {
            let mut req = ureq::post(&format!("http://{addr}/hub/report"))
                .timeout(Duration::from_secs(10))
                .set("content-type", "application/json");
            if let Some(o) = origin {
                req = req.set("origin", o);
            }
            match req.send_string(&body) {
                Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
                Err(e) => panic!("POST failed: {e}"),
            }
        })
    };
    let report = |worker: &str| {
        serde_json::json!({"worker": worker, "interval_secs": 30,
            "events": [{"kind": "finish", "task": "app-repo-5"}]})
        .to_string()
    };

    // A real report from a configured worker: 200, stored, the hub is told.
    let (code, body) = post(hub_addr, None, report("m1")).await.unwrap();
    assert_eq!(code, 200, "{body}");
    assert!(body.contains("\"poll\":true"), "{body}");
    assert!(hub.shared.hub_link.take_pushed());
    assert_eq!(hub.shared.db.hub_heartbeats().unwrap().len(), 1);

    // A worker the hub does not list.
    let (code, body) = post(hub_addr, None, report("stranger")).await.unwrap();
    assert_eq!(code, 404, "{body}");
    assert!(body.contains("unknown worker"), "{body}");
    // An atr that is not a hub.
    let (code, body) = post(plain_addr, None, report("m1")).await.unwrap();
    assert_eq!(code, 404, "{body}");
    assert!(body.contains("not a hub"), "{body}");
    assert!(plain.shared.db.hub_heartbeats().unwrap().is_empty());
    // A page in a browser (foreign Origin).
    let (code, body) = post(hub_addr, Some("https://evil.example"), report("m1"))
        .await
        .unwrap();
    assert_eq!(code, 403, "{body}");
    // Not JSON, and a body over the limit.
    let (code, _) = post(hub_addr, None, "not json".into()).await.unwrap();
    assert_eq!(code, 400);
    let big = format!(
        "{{\"worker\":\"m1\",\"version\":\"{}\"}}",
        "x".repeat(atr::hub_report::MAX_BODY)
    );
    let (code, _) = post(hub_addr, None, big).await.unwrap();
    assert_eq!(code, 413);

    // None of the refused posts stored anything or asked for a poll.
    assert_eq!(hub.shared.db.hub_heartbeats().unwrap()[0].reports, 1);
    assert!(!hub.shared.hub_link.take_pushed());
    // GET is not a route.
    let code = tokio::task::spawn_blocking(move || {
        match ureq::get(&format!("http://{hub_addr}/hub/report")).call() {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(code, _)) => code,
            Err(e) => panic!("GET failed: {e}"),
        }
    })
    .await
    .unwrap();
    assert_eq!(code, 405);

    hub.kill().await;
    plain.kill().await;
}

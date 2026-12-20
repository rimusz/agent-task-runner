//! Hub-owned shared config end to end (#210), in process: a hub atr and a
//! worker atr, each with its own config, state db and port, talking over
//! real HTTP. The worker pulls on start and on change, restarts from its
//! cached copy, and the hub flags the worker while their versions differ.

#[allow(dead_code)]
mod common;
#[path = "../src/test_exec.rs"]
mod test_exec;

use atr::hub::{RealStatus, StatusApi};
use atr::shared_config::{self, Published};
use atr::{load_config, Shared};
use common::Harness;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#;

struct Node {
    shared: Arc<Shared>,
    cfg_path: PathBuf,
}

/// A bound loopback port, kept open until the node serves on it.
async fn port() -> (tokio::net::TcpListener, String) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    (l, url)
}

/// One atr with its own directory. Only HTTP is served; the test drives the
/// pull loop itself.
fn node(root: &Path, name: &str, listener: tokio::net::TcpListener, url: &str, body: &str) -> Node {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    let cfg_path = dir.join("config.toml");
    let d = dir.display().to_string();
    std::fs::write(
        &cfg_path,
        format!(
            "listen = \"{listen}\"\nstate_db = \"{d}/state.db\"\nworktree_root = \"{d}/work\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/prompt.md\"\n[github]\nenabled = false\n[host]\nenabled = false\n{PROVIDERS}{body}",
            listen = url.trim_start_matches("http://"),
            body = body.replace("{dir}", &d),
        ),
    )
    .unwrap();
    let shared = Shared::open(cfg_path.clone()).unwrap();
    // Like `atr serve` once its listener is bound.
    shared
        .http_bound
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let http = shared.clone();
    tokio::spawn(async move {
        axum::serve(listener, atr::http::router(http))
            .await
            .unwrap();
    });
    Node { shared, cfg_path }
}

fn hub_body(worker_status: &str) -> String {
    format!(
        r#"
[shared_config]
serve = true
[hub]
enabled = true
[hub.router]
enabled = false
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "{worker_status}/status"
[labels."atr:code"]
providers = ["claude", "grok"]
strict = true
[labels."atr:test"]
providers = ["grok", "claude"]
[[repo]]
name = "app"
path = "{{dir}}"
github = "acme/app"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
notify_agent = "app-team"
"#
    )
}

fn worker_body(hub: &str) -> String {
    format!(
        r#"
[shared_config]
hub_url = "{hub}"
worker = "m1"
poll_interval = "1s"
[labels."atr:code"]
providers = ["grok"]
[[repo]]
name = "app"
path = "{{dir}}"
github = "acme/app"
label = "atr:stale"
"#
    )
}

fn cfg(n: &Node) -> atr::Config {
    n.shared.config.read().unwrap().clone()
}

fn applied(n: &Node) -> Option<String> {
    cfg(n).shared_applied.map(|a| a.version)
}

fn class_lines(n: &Node) -> Vec<String> {
    cfg(n).class_lists().iter().map(|c| c.line()).collect()
}

async fn until(what: &str, pred: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !pred() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

/// The hub's `atr worker list` rows and text, from live `/status` reads.
async fn worker_list(hub: &Node) -> (Vec<Value>, String) {
    let c = cfg(hub);
    let local = hub.shared.clone();
    blocking(move || {
        let rows = atr::worker_cmd::list(
            &c,
            &|w| {
                if w.local {
                    return Ok(local.status_json());
                }
                atr::hub::http_status(&w.status_url, Duration::from_secs(5))
            },
            true,
        );
        let text = atr::worker_cmd::list_text(&c, &rows);
        (rows, text)
    })
    .await
}

fn hub_version(hub: &Node) -> String {
    Published::from_config(&cfg(hub)).version
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_follows_the_hub_and_the_hub_flags_it_while_it_differs() {
    let root = tempfile::tempdir().unwrap();
    let (hub_l, hub_url) = port().await;
    let (w_l, w_url) = port().await;
    let hub = node(root.path(), "hub", hub_l, &hub_url, &hub_body(&w_url));
    let worker = node(root.path(), "m1", w_l, &w_url, &worker_body(&hub_url));

    // Before the first pull the worker runs on its own file and the hub says so.
    assert_eq!(applied(&worker), None);
    assert_eq!(class_lines(&worker), vec!["class atr:code: grok"]);
    let v1 = hub_version(&hub);
    let (rows, text) = worker_list(&hub).await;
    assert_eq!(rows[0]["shared_config"]["state"], "local");
    assert_eq!(rows[1]["shared_config"]["state"], "drift", "{text}");
    assert!(
        text.contains(&format!("config DRIFT: has nothing yet (hub {v1})")),
        "{text}"
    );
    assert!(text.contains("1 worker(s) differ (m1)"), "{text}");

    // The document itself: read-only JSON, no local settings.
    let u = format!("{hub_url}/shared-config");
    let doc: Value = blocking(move || ureq::get(&u).call().unwrap().into_json().unwrap()).await;
    assert_eq!(doc["version"], v1.as_str());
    assert_eq!(doc["revision"], 1);
    assert_eq!(doc["repos"][0]["github"], "acme/app");
    assert_eq!(doc["workers"][0]["label"], "atr:m1");
    let raw = doc.to_string();
    assert!(!raw.contains(&root.path().display().to_string()), "{raw}");
    assert!(!raw.contains("/bin/true"), "{raw}");
    // A host that does not serve it answers 404, and a pull says why.
    let off = shared_config::Settings {
        hub_url: w_url.clone(),
        ..Default::default()
    };
    let err = blocking(move || shared_config::fetch(&off, Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("404"), "{err:#}");
    assert!(format!("{err:#}").contains("serve = true"), "{err:#}");

    // On start: the loop pulls at once and reloads the worker's config.
    let follow = tokio::spawn(shared_config::pull_loop(worker.shared.clone()));
    until("first pull applied", || {
        applied(&worker).as_deref() == Some(&v1)
    })
    .await;
    assert_eq!(
        class_lines(&worker),
        vec![
            "class atr:code (strict): claude > grok",
            "class atr:test: grok > claude"
        ]
    );
    let wc = cfg(&worker);
    assert_eq!(wc.repos[0].notify_agent, "app-team");
    assert_eq!(
        wc.repos[0].label, "atr:m1,atr:m1:ios,atr:m1:android",
        "this worker's labels come from the hub's [[worker]] m1"
    );
    assert_eq!(wc.repos[0].path, root.path().join("m1"), "paths stay local");
    assert!(shared_config::cache_path(&wc).exists());
    // The worker's own file is never rewritten.
    let on_disk = std::fs::read_to_string(&worker.cfg_path).unwrap();
    assert!(on_disk.contains("providers = [\"grok\"]") && on_disk.contains("atr:stale"));

    // The worker reports what it applied; the hub sees it in sync.
    let (rows, text) = worker_list(&hub).await;
    assert_eq!(rows[1]["shared_config"]["state"], "in sync", "{text}");
    assert_eq!(rows[1]["shared_config"]["version"], v1.as_str());
    assert!(text.contains(" config in sync"), "{text}");
    assert!(
        text.contains(&format!("shared config {v1}: no worker differs")),
        "{text}"
    );
    follow.abort();
    let _ = follow.await;

    // The hub's own status poll feeds /status and the dashboard.
    let h = hub.shared.clone();
    let m1 = cfg(&hub).workers[1].clone();
    blocking(move || RealStatus { shared: h }.fetch(&m1).map(|_| ()))
        .await
        .unwrap();
    let st = hub.shared.status_json();
    assert_eq!(st["shared_config"]["mode"], "hub");
    assert_eq!(st["shared_config"]["workers"][1]["name"], "m1");
    assert_eq!(st["shared_config"]["workers"][1]["state"], "in sync");
    assert_eq!(st["shared_config"]["flagged"], 0);

    // Change a list on the hub. With the worker not polling it is flagged.
    shared_config::set_class(
        &hub.cfg_path,
        "atr:code",
        &["grok".to_string()],
        Some(false),
    )
    .unwrap();
    hub.shared.reload().unwrap();
    let v2 = hub_version(&hub);
    assert_ne!(v1, v2);
    let (rows, text) = worker_list(&hub).await;
    assert_eq!(rows[1]["shared_config"]["state"], "drift", "{text}");
    assert!(
        text.contains(&format!("config DRIFT: has {v1} (hub {v2})")),
        "{text}"
    );
    let h = hub.shared.clone();
    let m1 = cfg(&hub).workers[1].clone();
    blocking(move || RealStatus { shared: h }.fetch(&m1).map(|_| ()))
        .await
        .unwrap();
    let st = hub.shared.status_json();
    assert_eq!(st["shared_config"]["revision"], 2);
    assert_eq!(st["shared_config"]["flagged"], 1);
    assert!(atr::shared_config::status_line(&st["shared_config"])
        .unwrap()
        .contains("1 of 2 worker(s) differ: m1"));

    // On change: the loop picks the new version up without a restart.
    let follow = tokio::spawn(shared_config::pull_loop(worker.shared.clone()));
    until("second version applied", || {
        applied(&worker).as_deref() == Some(&v2)
    })
    .await;
    assert_eq!(class_lines(&worker)[0], "class atr:code: grok");
    let (rows, _) = worker_list(&hub).await;
    assert_eq!(rows[1]["shared_config"]["state"], "in sync");
    follow.abort();
    let _ = follow.await;

    // Restart with no hub in reach: the cached copy is applied at load.
    let again = load_config(&worker.cfg_path).unwrap();
    assert_eq!(again.shared_applied.as_ref().unwrap().version, v2);
    assert_eq!(again.class_lists()[0].line(), "class atr:code: grok");

    // A worker cannot edit the lists it follows.
    let err = shared_config::set_class(&worker.cfg_path, "atr:code", &["claude".to_string()], None)
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("edit the lists on the hub"),
        "{err:#}"
    );
}

fn atr(cfg: &Path, home: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .args(args)
        .env("ATR_CONFIG", cfg)
        .env("HOME", home)
        .env_remove("ATR_ROLE")
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cli_shows_pulls_and_edits_the_shared_config() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (hub_l, hub_url) = port().await;
    let (w_l, w_url) = port().await;
    let hub = node(root.path(), "hub", hub_l, &hub_url, &hub_body(&w_url));
    let worker = node(root.path(), "m1", w_l, &w_url, &worker_body(&hub_url));
    let v1 = hub_version(&hub);
    let run = |cfg: &Path, args: &[&str]| {
        let (cfg, home) = (cfg.to_path_buf(), home.clone());
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        blocking(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            atr(&cfg, &home, &args)
        })
    };

    // Worker: nothing yet, then pull, then the applied copy.
    let (ok, out) = run(&worker.cfg_path, &["config", "shared"]).await;
    assert!(ok && out.contains("nothing pulled yet"), "{out}");
    let (ok, out) = run(&worker.cfg_path, &["config", "pull"]).await;
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!(
            "shared config {v1} pulled from {hub_url} (was nothing)"
        )),
        "{out}"
    );
    let (ok, out) = run(&worker.cfg_path, &["config", "pull"]).await;
    assert!(ok && out.contains("already applied"), "{out}");
    let (ok, out) = run(&worker.cfg_path, &["config", "shared"]).await;
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("shared config rev 1 {v1} from {hub_url}")),
        "{out}"
    );
    assert!(
        out.contains("class atr:code (strict): claude > grok"),
        "{out}"
    );
    assert!(out.contains("this host: follows all of it"), "{out}");
    let (ok, out) = run(&worker.cfg_path, &["config", "shared", "--json"]).await;
    assert!(ok, "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mode"], "worker");
    assert_eq!(v["config"]["version"], v1.as_str());
    // doctor on the worker names the version and where it came from.
    let (_, out) = run(&worker.cfg_path, &["doctor"]).await;
    assert!(out.contains(&format!("rev 1 {v1} from {hub_url}")), "{out}");
    // The worker refuses to edit; the hub edits and says what it now serves.
    let (ok, out) = run(
        &worker.cfg_path,
        &["config", "class", "set", "atr:code", "claude"],
    )
    .await;
    assert!(!ok && out.contains("edit the lists on the hub"), "{out}");

    // The running worker service picks the pulled copy up at its next reload.
    worker.shared.reload().unwrap();
    assert_eq!(applied(&worker).as_deref(), Some(v1.as_str()));

    let (ok, out) = run(&hub.cfg_path, &["config", "shared"]).await;
    assert!(ok, "{out}");
    assert!(out.contains("(this host is the hub)"), "{out}");
    assert!(
        out.contains("  mhost  local\n") && out.contains("  m1  in sync\n"),
        "{out}"
    );
    let (ok, out) = run(
        &hub.cfg_path,
        &[
            "config",
            "class",
            "set",
            "atr:test",
            "claude,grok",
            "--strict",
        ],
    )
    .await;
    assert!(ok, "{out}");
    assert!(
        out.contains("class atr:test grok > claude → claude > grok (strict)"),
        "{out}"
    );
    hub.shared.reload().unwrap();
    let v2 = hub_version(&hub);
    assert!(out.contains(&format!("shared config is now {v2}")), "{out}");
    let (ok, out) = run(&hub.cfg_path, &["worker", "list"]).await;
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("config DRIFT: has {v1} (hub {v2})")),
        "{out}"
    );
    let (ok, out) = run(&hub.cfg_path, &["config", "class", "remove", "atr:test"]).await;
    assert!(ok && out.contains("→ (unset)"), "{out}");
    let (_, out) = run(&hub.cfg_path, &["doctor"]).await;
    assert!(
        out.contains("class list(s), 1 repo(s)) served at /shared-config"),
        "{out}"
    );
}

fn runs(h: &Harness, key: &str) -> Vec<String> {
    h.shared
        .db
        .list_runs(Some(key))
        .unwrap()
        .into_iter()
        .map(|r| r.provider)
        .collect()
}

fn submit(h: &Harness, key: &str) {
    let opts = atr::SubmitOpts {
        labels: "atr:code".to_string(),
        ..atr::SubmitOpts::default()
    };
    h.shared
        .submit_with(
            key,
            "say ok",
            "test",
            Some(&h.repo.display().to_string()),
            Some(1),
            false,
            false,
            opts,
        )
        .unwrap();
}

/// The lists are not only shown: a running worker service starts following
/// after a reload, and its scheduler picks providers from the hub's list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tasks_on_a_following_worker_run_on_the_providers_the_hub_lists() {
    let root = tempfile::tempdir().unwrap();
    let (hub_l, hub_url) = port().await;
    let hub = node(
        root.path(),
        "hub",
        hub_l,
        &hub_url,
        "[shared_config]\nserve = true\n[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
    );
    // A real worker service (scheduler, fake agent CLIs) whose own file says claude.
    let h = Harness::with_providers(
        &[("claude", true, "success"), ("grok", true, "success")],
        "127.0.0.1:0",
    )
    .await;
    let mut text = std::fs::read_to_string(&h.shared.config_path).unwrap();
    text.push_str(&format!(
        "\n[shared_config]\nhub_url = \"{hub_url}\"\npoll_interval = \"1s\"\n[labels.\"atr:code\"]\nproviders = [\"claude\"]\nstrict = true\n"
    ));
    std::fs::write(&h.shared.config_path, text).unwrap();
    h.shared.reload().unwrap();
    assert_eq!(
        h.shared.config.read().unwrap().class_lists()[0].line(),
        "class atr:code (strict): claude"
    );

    let v1 = hub_version(&hub);
    let applied = |h: &Harness| {
        h.shared
            .config
            .read()
            .unwrap()
            .shared_applied
            .as_ref()
            .map(|a| a.version.clone())
    };
    until("the service follows the hub after the reload", || {
        applied(&h).as_deref() == Some(&v1)
    })
    .await;
    submit(&h, "sc-1");
    h.wait_status("sc-1", &["done", "waiting"], 30_000).await;
    assert_eq!(
        runs(&h, "sc-1"),
        vec!["grok"],
        "the hub's list, not the local one"
    );
    assert_eq!(
        h.shared.status_json()["shared_config"]["version"],
        v1.as_str()
    );

    // The hub changes the list; the next task follows it.
    shared_config::set_class(&hub.cfg_path, "atr:code", &["claude".to_string()], None).unwrap();
    hub.shared.reload().unwrap();
    let v2 = hub_version(&hub);
    until("the new list reaches the worker", || {
        applied(&h).as_deref() == Some(&v2)
    })
    .await;
    submit(&h, "sc-2");
    h.wait_status("sc-2", &["done", "waiting"], 30_000).await;
    assert_eq!(runs(&h, "sc-2"), vec!["claude"]);
}

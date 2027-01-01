//! #209: the real `atr serve` in each role, end to end. A worker serves
//! `/status` and no full page; a hub hands it an issue through a fake `gh` and
//! shows machines and tasks on one dashboard built from that `/status`.
//!
//! #242: a worker serves its own small page at `/`, to this machine only,
//! also when its hub runs on the same host.

mod serve_child;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

use serve_child::{Said, WAIT_LIMIT};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = "acme/app";

/// A running `atr serve`, stopped when dropped.
struct Serve {
    child: Child,
    base: String,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A loopback port nothing listens on right now.
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn install(fixture: &str, dest: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(fixture);
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    test_exec::copy_exec(src, dest);
}

/// Write a config under `dir` and start `atr serve --role <role>` on `port`.
/// Every path the process touches is inside `dir` (or the shared fake `gh`):
/// own config, state db, worktrees, log and token file. `gh` is a fake whose
/// issues are files and the agent CLI is the test suite's fake, so nothing
/// reaches GitHub or a vendor.
fn serve(dir: &Path, role: &str, port: u16, gh: &Path, body: &str) -> Serve {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    atr::worktree::init_sample_repo(&dir.join("app")).unwrap();
    install("fake-agent.sh", &dir.join("bin/claude"));
    std::fs::create_dir_all(dir.join("fake")).unwrap();
    let cfg = dir.join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            r#"
listen = "127.0.0.1:{port}"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
repo_default_branch = "main"
display_timezone = "Asia/Dubai"
kill_grace = "200ms"
[github]
enabled = true
cli = "{gh}"
poll_interval = "5s"
coding_output = "reply"
[mcp]
token_file = "{d}/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/atr.log"
[[provider]]
name = "claude"
kind = "claude"
cli = "{d}/bin/claude"
expected_version = "2.1.287"
version_args = ["--version"]
model = "test-model"
max_parallel = 2
args = ["-p", "--output-format", "stream-json"]
resume_flag = "--resume"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = ""
permission_mode = "bypassPermissions"
permission_mode_flag = "--permission-mode"
config_overrides = []
reported_usage = "claude_stream"
{body}
"#,
            d = dir.display(),
            gh = gh.display(),
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(&cfg)
        .args(["serve", "--role", role])
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .env_remove("ATR_FAKE_GH_STATE")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(serve_child::stderr_file(dir))
        .spawn()
        .expect("start atr serve");
    let mut s = Serve {
        child,
        base: format!("http://127.0.0.1:{port}"),
    };
    serve_child::wait_listening(&mut s.child, &s.base, role, &Said::in_dir(dir));
    s
}

/// What a node wrote: the end of its stderr and of its log.
fn said(node: &Path) -> String {
    Said::in_dir(node).tail()
}

/// Poll until `ready`; at the limit fail with what that node wrote.
fn wait(what: &str, node: &Path, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > WAIT_LIMIT {
            panic!("timed out waiting for {what}\n{}", said(node));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn code(url: &str) -> u16 {
    match ureq::get(url).call() {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(c, _)) => c,
        Err(e) => panic!("GET {url}: {e}"),
    }
}

fn json(url: &str) -> serde_json::Value {
    ureq::get(url).call().unwrap().into_json().unwrap()
}

fn text(url: &str) -> String {
    ureq::get(url).call().unwrap().into_string().unwrap()
}

/// The same GET as it arrives through Tailscale Serve (or any proxy): the
/// proxy connects to loopback and adds who asked.
fn proxied_code(url: &str) -> u16 {
    match ureq::get(url)
        .set("X-Forwarded-For", "100.64.0.9")
        .set("Tailscale-User-Login", "a@example.com")
        .call()
    {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(c, _)) => c,
        Err(e) => panic!("GET {url}: {e}"),
    }
}

/// `atr --config <node>/config.toml <args>`, as the operator of that node.
fn atr(node: &Path, args: &[&str]) {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(node.join("config.toml"))
        .args(args)
        .env("HOME", node.join("home"))
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .stdin(Stdio::null())
        .output()
        .expect("run atr");
    assert!(out.status.success(), "atr {args:?}: {out:?}");
}

/// What `atr --config <node>/config.toml <args>` prints, as the operator of
/// that node: its own short process beside the running service.
fn atr_out(node: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(node.join("config.toml"))
        .args(args)
        .env("HOME", node.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .env_remove("ATR_FAKE_GH_STATE")
        .stdin(Stdio::null())
        .output()
        .expect("run atr");
    assert!(out.status.success(), "atr {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn card(v: &serde_json::Value, name: &str) -> serde_json::Value {
    v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .unwrap()
        .clone()
}

/// The first row of `group` whose `field` is `value`.
fn row(v: &serde_json::Value, group: &str, field: &str, value: &str) -> Option<serde_json::Value> {
    v["tasks"][group]["rows"]
        .as_array()?
        .iter()
        .find(|r| r[field] == value)
        .cloned()
}

fn seed(gh: &Path, issue: u32, title: &str) {
    let out = Command::new(gh)
        .args(["seed", REPO, &issue.to_string(), "atr:code", title])
        .env_remove("ATR_FAKE_GH_STATE")
        .output()
        .expect("fake gh");
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn worker_serves_status_only_and_the_hub_shows_every_machine_and_task() {
    let root = tempfile::tempdir().unwrap();
    let gh: PathBuf = root.path().join("gh");
    install("fake-gh-hub.sh", &gh);
    let (wdir, hdir) = (root.path().join("w1"), root.path().join("hub"));
    let (wport, hport, dead) = (free_port(), free_port(), free_port());

    let worker = serve(
        &wdir,
        "worker",
        wport,
        &gh,
        &format!(
            "[[repo]]\nname = \"app\"\npath = \"{}/app\"\ngithub = \"{REPO}\"\nlabel = \"atr:w1\"\n",
            wdir.display()
        ),
    );
    // The agent stays on its task until the test lets it go.
    std::fs::write(wdir.join("fake/claude.behavior"), "hold").unwrap();

    // A worker has no full page; besides its own small page (below), what
    // the hub reads is all it serves.
    for path in ["machine", "dashboard.json", "hub.json"] {
        assert_eq!(code(&format!("{}/{path}", worker.base)), 404, "/{path}");
    }
    let small = || text(&format!("{}/", worker.base));
    let page = small();
    assert!(page.contains("<title>atr worker "), "{page}");
    assert!(page.contains("<span class=\"pill ok\">Up</span>"), "{page}");
    assert!(page.contains("Nothing is running."), "{page}");
    assert!(
        !page.to_ascii_lowercase().contains("http-equiv=\"refresh\""),
        "worker status page must not use meta refresh:\n{page}"
    );
    assert!(page.contains("visibilitychange"), "{page}");
    assert!(page.contains("<a href=\"./\">Refresh</a>"), "{page}");
    let frag_resp = ureq::get(&format!("{}/?fragment=1", worker.base))
        .call()
        .unwrap();
    assert_eq!(frag_resp.header("x-atr-fragment"), Some("1"));
    let frag = frag_resp.into_string().unwrap();
    assert!(frag.contains("<span class=\"pill ok\">Up</span>"), "{frag}");
    assert!(frag.contains("Nothing is running."), "{frag}");
    assert!(!frag.contains("<script"), "{frag}");
    assert_eq!(proxied_code(&format!("{}/", worker.base)), 404);
    assert_eq!(proxied_code(&format!("{}/?fragment=1", worker.base)), 404);
    let st = json(&format!("{}/status", worker.base));
    assert_eq!(st["version"], atr::VERSION);
    assert!(st["tasks"].is_array() && st["running"].is_array(), "{st}");
    assert!(st["host"]["compute"]["cores"].is_number(), "{}", st["host"]);
    assert!(st["host"]["slots"]["total"]["inflight"].is_number());

    let hub = serve(
        &hdir,
        "hub",
        hport,
        &gh,
        &format!(
            r#"[[repo]]
name = "app"
path = "{h}/app"
github = "{REPO}"
label = "atr:hub-host"
[hub]
enabled = true
notify_agent = "app-team"
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
poll_interval = "5s"
status_poll_interval = "5s"
ack_timeout = "60s"
placement = false
[hub.router]
enabled = false
[[worker]]
name = "w1"
status_url = "http://127.0.0.1:{wport}/status"
[[worker]]
name = "gone"
status_url = "http://127.0.0.1:{dead}/status"
"#,
            h = hdir.display()
        ),
    );
    let hub_json = || json(&format!("{}/hub.json", hub.base));
    let page = ureq::get(&format!("{}/", hub.base))
        .call()
        .unwrap()
        .into_string()
        .unwrap();
    assert!(page.contains("<title>atr hub</title>"), "{page}");
    assert!(
        !page.to_ascii_lowercase().contains("http-equiv=\"refresh\""),
        "hub dashboard must not use meta refresh"
    );
    assert!(page.contains("visibilitychange"));
    // #365: the served page turns a headline line with rows behind it into a
    // button that opens their tab, and badges the stuck rows there.
    for want in ["data-goto=", "function startTab(", "class=\"tag stuck\""] {
        assert!(page.contains(want), "missing {want:?} in the hub page");
    }

    let v = hub_json();
    // Nothing failed yet: no problem line points at a tab.
    assert!(
        v["overall"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p.get("tab").is_none()),
        "{v}"
    );
    assert_eq!(card(&v, "w1")["word"], "Up", "{v}");
    assert!(card(&v, "w1")["heartbeat"]["at"]
        .as_str()
        .is_some_and(|t| t.contains(" UTC (") && t.ends_with(" Dubai)")));
    assert_eq!(card(&v, "gone")["word"], "Down");
    assert_eq!(v["overall"]["headline"], "Needs attention");
    assert!(v["overall"]["summary"]
        .as_str()
        .unwrap()
        .starts_with("1 of 2 machines up"));
    // The hub host's own page moved; it answers on the machine itself only.
    assert_eq!(code(&format!("{}/machine", hub.base)), 200);
    let proxied = ureq::get(&format!("{}/machine", hub.base))
        .set("X-Forwarded-For", "100.64.0.9")
        .call();
    assert!(matches!(proxied, Err(ureq::Error::Status(404, _))));

    // An issue the hub hands to the worker shows as running there, with its
    // title, the machine and a link, and no task name in the main text.
    seed(&gh, 7, "Add the widget");
    wait("issue 7 to run on w1", &hdir, || {
        row(&hub_json(), "running", "what", "app #7").is_some()
    });
    let v = hub_json();
    let r = row(&v, "running", "what", "app #7").unwrap();
    assert_eq!(r["title"], "Add the widget", "{r}");
    assert_eq!(r["machine"], "w1");
    assert_eq!(r["links"][0]["url"], "https://github.com/acme/app/issues/7");
    assert!(r["details"].to_string().contains("app-7"), "{r}");
    assert_eq!(card(&v, "w1")["running"][0]["title"], "Add the widget");
    assert_eq!(card(&v, "w1")["note"], "working");
    // The worker's own page and its fragment say the same, in words, without the task name.
    let page = small();
    let frag = text(&format!("{}/?fragment=1", worker.base));
    for body in [&page, &frag] {
        for want in [
            "<span class=\"note\">working</span>",
            "<a href=\"https://github.com/acme/app/issues/7\" rel=\"noreferrer noopener\">Add the widget</a>",
            "<div class=\"sub\">app #7",
        ] {
            assert!(body.contains(want), "missing {want:?} in\n{body}");
        }
        assert!(!body.contains("app-7") && !body.contains("Nothing is running."));
    }

    // A second issue has nowhere to go while w1 is busy: it waits, with why.
    seed(&gh, 8, "Second thing");
    wait("issue 8 to wait for a machine", &hdir, || {
        row(&hub_json(), "waiting", "title", "acme/app #8").is_some()
    });
    let w = row(&hub_json(), "waiting", "title", "acme/app #8").unwrap();
    let reason = w["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("no machine can take it yet: ") && reason.contains("w1: busy"),
        "{reason}"
    );

    // #252: `atr status` on the hub, a process of its own, prints what the
    // serving hub knows: its workers and why issue 8 waits. The reason is the
    // one `/status` carries; before, the command printed neither line.
    let served = json(&format!("{}/status", hub.base));
    let want = served["hub_placement"]["waiting"][0]["reason"]
        .as_str()
        .unwrap_or_else(|| panic!("no wait in {}", served["hub_placement"]))
        .to_string();
    assert!(want.contains("w1: busy"), "{want}");
    let out = atr_out(&hdir, &["status"]);
    assert!(
        out.contains(&format!("hub waiting: acme/app#8 — {want}\n")),
        "{out}"
    );
    let workers = out
        .lines()
        .find(|l| l.starts_with("hub workers: "))
        .unwrap_or_else(|| panic!("no hub workers line in\n{out}"));
    assert!(
        workers.contains("w1 coding_busy") && workers.contains("gone blocked (unreachable)"),
        "{workers}"
    );
    let v: serde_json::Value =
        serde_json::from_str(&atr_out(&hdir, &["status", "--json"])).unwrap();
    assert_eq!(
        v["hub_placement"]["waiting"][0]["issue"], "acme/app#8",
        "{v}"
    );
    assert_eq!(v["hub_placement"]["waiting"][0]["reason"], want.as_str());
    // A worker is not a hub: its `atr status` asks nobody and has no hub line.
    assert!(!atr_out(&wdir, &["status"]).contains("hub workers:"));

    // The agent finishes: the task moves to Done.
    std::fs::write(wdir.join("fake/claude.release"), "").unwrap();
    wait("issue 7 to finish", &hdir, || {
        row(&hub_json(), "done", "what", "app #7").is_some()
    });
    let d = row(&hub_json(), "done", "what", "app #7").unwrap();
    assert_eq!(d["reason"], "finished", "{d}");
    assert!(d["since"].as_str().unwrap().ends_with(" Dubai)"), "{d}");
    // #345: Done follows the range the page asks for.
    let ranged = |q: &str| json(&format!("{}/hub.json?{q}", hub.base));
    let v = ranged("period=24h");
    assert!(row(&v, "done", "what", "app #7").is_some(), "{v}");
    // #366: the page's Failed tab takes the 1 day window for this range.
    assert_eq!(v["tasks"]["failed_1d"]["total"], 0, "{v}");
    assert_eq!(v["tasks"]["done"]["short"], "24 h", "{v}");
    let v = ranged("period=custom&from=2020-01-01&to=2020-01-31");
    assert!(row(&v, "done", "what", "app #7").is_none(), "{v}");
    assert_eq!(v["tasks"]["done"]["total"], 0, "{v}");

    // The worker goes away: the same page says so, in words.
    drop(worker);
    wait("the hub to notice the worker is gone", &hdir, || {
        let v = hub_json();
        card(&v, "w1")["word"] == "Down" && v["overall"]["headline"] == "Down"
    });
    let v = hub_json();
    let note = card(&v, "w1")["note"].as_str().unwrap().to_string();
    assert!(note.starts_with("not answering; last answered "), "{note}");
    assert_eq!(v["overall"]["summary"], "No machine is answering the hub.");

    // #252: the hub service stops. `atr status` still prints the rest, and
    // says that the hub lines are not known instead of leaving them out.
    drop(hub);
    let out = atr_out(&hdir, &["status"]);
    let line = out
        .lines()
        .find(|l| l.starts_with("hub workers: "))
        .unwrap_or_else(|| panic!("no hub workers line in\n{out}"));
    assert!(
        line.starts_with(&format!(
            "hub workers: unknown (atr serve does not answer on 127.0.0.1:{hport}: "
        )),
        "{line}"
    );
    assert!(!out.contains("hub waiting:"), "{out}");
}

/// #242: the layout `atr service install` writes, a hub and its worker on one
/// host. The worker keeps its own small page on its own port, for this
/// machine only; the hub's port has the dashboard; the worker's page tells
/// when the hub last heard from it and when the hub drains it.
#[test]
fn a_worker_beside_its_hub_serves_its_own_small_page_on_loopback_only() {
    let root = tempfile::tempdir().unwrap();
    let gh: PathBuf = root.path().join("gh");
    install("fake-gh-hub.sh", &gh);
    let (wdir, hdir) = (root.path().join("w1"), root.path().join("hub"));
    let (wport, hport) = (free_port(), free_port());

    // The worker starts first, as the installer does: its hub is not up yet.
    let worker = serve(
        &wdir,
        "worker",
        wport,
        &gh,
        &format!(
            r#"[[repo]]
name = "app"
path = "{w}/app"
github = "{REPO}"
label = "atr:w1"
[hub_report]
hub_url = "http://127.0.0.1:{hport}"
worker = "w1"
heartbeat_interval = "5s"
"#,
            w = wdir.display()
        ),
    );
    let small = || text(&format!("{}/", worker.base));
    let hub_cfg = format!(
        r#"[[repo]]
name = "app"
path = "{h}/app"
github = "{REPO}"
label = "atr:hub-host"
[hub]
enabled = true
notify_agent = "app-team"
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
poll_interval = "5s"
status_poll_interval = "5s"
placement = false
[hub.router]
enabled = false
[[worker]]
name = "w1"
status_url = "http://127.0.0.1:{wport}/status"
"#,
        h = hdir.display()
    );
    let hub = serve(&hdir, "hub", hport, &gh, &hub_cfg);

    // The worker's page: its hub name, plain words, UTC with Dubai in
    // brackets, and the heartbeat once the hub has answered.
    wait("the hub to answer the worker's heartbeat", &wdir, || {
        small().contains("<dd class=\"ok\">")
    });
    let page = small();
    for want in [
        "<title>atr worker w1</title>",
        "<h1>w1</h1>",
        "<span class=\"pill ok\">Up</span>",
        "<span class=\"note\">idle</span>",
        &format!("<dt>atr version</dt><dd>{}</dd>", atr::VERSION),
        "<dt>Running since</dt>",
        "<dt>Load</dt>",
        "<dt>Memory</dt>",
        "<dt>Slots</dt>",
        &format!("<dt>Its hub</dt><dd>http://127.0.0.1:{hport}</dd>"),
        "<dt>Last heartbeat to the hub</dt><dd class=\"ok\">",
        "Nothing is running.",
        "The queue, usage and logs are on the hub dashboard.",
    ] {
        assert!(page.contains(want), "missing {want:?} in\n{page}");
    }
    let stamp = page
        .split("As of ")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or_default();
    assert!(
        stamp.contains(" UTC (") && stamp.ends_with(" Dubai)"),
        "{stamp:?} in\n{page}"
    );
    assert!(
        !page.to_ascii_lowercase().contains("http-equiv=\"refresh\"")
            && !page.contains("{\"")
            && !page.contains("/machine"),
        "{page}"
    );
    let frag = text(&format!("{}/?fragment=1", worker.base));
    assert!(
        frag.contains("<span class=\"pill ok\">Up</span>") && !frag.contains("<script"),
        "{frag}"
    );

    // Only this machine reads it: a request that came through Tailscale Serve
    // gets no page, and neither port serves the worker's full page.
    assert_eq!(proxied_code(&format!("{}/", worker.base)), 404);
    for path in ["machine", "dashboard.json", "hub.json"] {
        assert_eq!(code(&format!("{}/{path}", worker.base)), 404, "/{path}");
    }
    // The hub's port keeps the one dashboard, also through the proxy.
    assert!(text(&format!("{}/", hub.base)).contains("<title>atr hub</title>"));
    assert_eq!(proxied_code(&format!("{}/", hub.base)), 200);
    assert_eq!(proxied_code(&format!("{}/hub.json", hub.base)), 200);
    // What the hub reads from the worker still passes a proxy.
    assert_eq!(proxied_code(&format!("{}/status", worker.base)), 200);

    // The operator drains the worker on the hub: its own page says so.
    atr(&hdir, &["worker", "drain", "--name", "w1"]);
    wait("the worker's page to say Draining", &wdir, || {
        small().contains("<span class=\"pill info\">Draining</span>")
    });
    assert!(small().contains("finishing its work; the hub gives it nothing new"));
    atr(&hdir, &["worker", "undrain", "--name", "w1"]);
    wait("the worker's page to say Up again", &wdir, || {
        small().contains("<span class=\"pill ok\">Up</span>")
    });

    // The hub goes away: the page says so, with the last heartbeat it got.
    drop(hub);
    wait("the worker's page to say the hub is gone", &wdir, || {
        small().contains("the hub is not answering; it last answered ")
    });
    let page = small();
    assert!(page.contains("<dd class=\"fail\">"), "{page}");
    assert!(
        page.contains("<span class=\"pill ok\">Up</span>"),
        "the worker itself is still up\n{page}"
    );
}

/// #280: a node that cannot start is reported at once, with its own error.
/// Its stderr used to go to /dev/null, and the test waited 90 s for a
/// process that had already exited and then said only that the node never
/// listened. Here the node's port is taken, which is one such start error.
#[test]
fn a_node_that_cannot_start_is_reported_at_once_with_its_error() {
    let root = tempfile::tempdir().unwrap();
    let gh: PathBuf = root.path().join("gh");
    install("fake-gh-hub.sh", &gh);
    let wdir = root.path().join("w1");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();

    let started = Instant::now();
    let body = format!(
        "[[repo]]\nname = \"app\"\npath = \"{}/app\"\ngithub = \"{REPO}\"\nlabel = \"atr:w1\"\n",
        wdir.display()
    );
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        serve(&wdir, "worker", port, &gh, &body)
    }));
    let Err(panic) = panic else {
        panic!("a second listener on port {port} started");
    };
    let said = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(
        said.starts_with("worker exited before it listened: "),
        "{said}"
    );
    assert!(said.contains("--- stderr ---"), "{said}");
    assert!(
        said.to_lowercase().contains("address already in use"),
        "{said}"
    );
    // It did not wait out the limit for a process that was gone.
    assert!(started.elapsed() < WAIT_LIMIT, "{:?}", started.elapsed());
    drop(taken);
}

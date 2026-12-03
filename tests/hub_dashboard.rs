//! #209: the real `atr serve` in each role, end to end. A worker serves
//! `/status` and no page; a hub hands it an issue through a fake `gh` and
//! shows machines and tasks on one dashboard built from that `/status`.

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
    std::fs::copy(src, dest).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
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
        .stderr(Stdio::null())
        .spawn()
        .expect("start atr serve");
    let s = Serve {
        child,
        base: format!("http://127.0.0.1:{port}"),
    };
    wait(&format!("{role} to listen"), dir, || {
        ureq::get(&format!("{}/health", s.base)).call().is_ok()
    });
    s
}

/// Poll until `ready`; on timeout fail with the tail of that node's log.
fn wait(what: &str, node: &Path, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(90) {
            let log = std::fs::read_to_string(node.join("atr.log")).unwrap_or_default();
            let tail: Vec<&str> = log.lines().rev().take(40).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            panic!("timed out waiting for {what}\n{}", tail.join("\n"));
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

    // A worker has no page of any kind; what the hub reads is all it serves.
    for path in ["", "machine", "dashboard.json", "hub.json"] {
        assert_eq!(code(&format!("{}/{path}", worker.base)), 404, "/{path}");
    }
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

    let v = hub_json();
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

    // The agent finishes: the task moves to Done today.
    std::fs::write(wdir.join("fake/claude.release"), "").unwrap();
    wait("issue 7 to finish", &hdir, || {
        row(&hub_json(), "done", "what", "app #7").is_some()
    });
    let d = row(&hub_json(), "done", "what", "app #7").unwrap();
    assert_eq!(d["reason"], "finished", "{d}");
    assert!(d["since"].as_str().unwrap().ends_with(" Dubai)"), "{d}");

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
}

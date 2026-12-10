//! #254: the hub dashboard's top line with a `Limited` machine and with
//! issues no machine can take. The real `atr serve` in each role, a fake
//! `gh`, and the fleet of the rehearsal that found it: `reh-alpha` may run on
//! `m1` only, whose GitHub intake is off, and `reh-beta` on `mhost` only,
//! which the operator drains.

mod serve_child;

use serve_child::Said;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ALPHA: &str = "acme/reh-alpha";
const BETA: &str = "acme/reh-beta";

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

fn atr_cmd(node: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_atr"));
    c.arg("--config")
        .arg(node.join("config.toml"))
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
        .stdin(Stdio::null());
    c
}

/// Write a config under `dir` and start `atr serve --role <role>` on `port`.
/// Every path the process touches is inside `dir` (or the shared fake `gh`),
/// `gh` is a fake whose issues are files and the agent CLI is the test
/// suite's fake, so nothing reaches GitHub or a vendor. `github` is this
/// node's `[github] enabled`.
fn serve(dir: &Path, role: &str, port: u16, gh: &Path, github: bool, body: &str) -> Serve {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    for repo in ["alpha", "beta"] {
        atr::worktree::init_sample_repo(&dir.join(repo)).unwrap();
    }
    install("fake-agent.sh", &dir.join("bin/claude"));
    std::fs::create_dir_all(dir.join("fake")).unwrap();
    std::fs::write(
        dir.join("config.toml"),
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
enabled = {github}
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
    let child = atr_cmd(dir)
        .args(["serve", "--role", role])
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

/// `atr --config <node>/config.toml <args>`, as the operator of that node.
fn atr(node: &Path, args: &[&str]) {
    let out = atr_cmd(node).args(args).output().expect("run atr");
    assert!(out.status.success(), "atr {args:?}: {out:?}");
}

fn seed(gh: &Path, repo: &str, issue: u32, title: &str) {
    let out = Command::new(gh)
        .args(["seed", repo, &issue.to_string(), "atr:code", title])
        .env_remove("ATR_FAKE_GH_STATE")
        .output()
        .expect("fake gh");
    assert!(out.status.success(), "{out:?}");
}

fn repos(dir: &Path, alpha_label: &str, beta_label: &str) -> String {
    format!(
        r#"[[repo]]
name = "reh-alpha"
path = "{d}/alpha"
github = "{ALPHA}"
label = "{alpha_label}"
[[repo]]
name = "reh-beta"
path = "{d}/beta"
github = "{BETA}"
label = "{beta_label}"
"#,
        d = dir.display()
    )
}

/// The texts under the top line.
fn problems(v: &serde_json::Value) -> Vec<String> {
    v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].as_str().unwrap().to_string())
        .collect()
}

/// The plain reason of the waiting row titled `title`.
fn waiting_reason(v: &serde_json::Value, title: &str) -> Option<String> {
    v["tasks"]["waiting"]["rows"]
        .as_array()?
        .iter()
        .find(|r| r["title"] == title)
        .and_then(|r| r["reason"].as_str().map(str::to_string))
}

#[test]
fn the_top_line_is_not_all_good_with_a_limited_machine_or_issues_nobody_can_take() {
    let root = tempfile::tempdir().unwrap();
    let gh: PathBuf = root.path().join("gh");
    install("fake-gh-hub.sh", &gh);
    let (mdir, m1dir, hdir) = (
        root.path().join("mhost"),
        root.path().join("m1"),
        root.path().join("hub"),
    );
    let (mport, m1port, hport) = (free_port(), free_port(), free_port());

    let _mini = serve(
        &mdir,
        "worker",
        mport,
        &gh,
        true,
        &repos(&mdir, "atr:mhost", "atr:mhost"),
    );
    // m1 has GitHub intake off: it answers, but would never pick up a label.
    let _m1 = serve(
        &m1dir,
        "worker",
        m1port,
        &gh,
        false,
        &repos(&m1dir, "atr:m1", "atr:m1"),
    );
    let hub = serve(
        &hdir,
        "hub",
        hport,
        &gh,
        true,
        &format!(
            r#"{repos}[hub]
enabled = true
intake_labels = ["atr:code"]
coding_labels = ["atr:code"]
poll_interval = "5s"
status_poll_interval = "5s"
ack_timeout = "60s"
placement = false
[hub.router]
enabled = false
[hub.allowed_workers]
"{ALPHA}" = ["m1"]
"{BETA}" = ["mhost"]
[[worker]]
name = "mhost"
status_url = "http://127.0.0.1:{mport}/status"
[[worker]]
name = "m1"
status_url = "http://127.0.0.1:{m1port}/status"
"#,
            repos = repos(&hdir, "atr:hub-host", "atr:hub-host"),
        ),
    );
    let hub_json = || -> serde_json::Value {
        ureq::get(&format!("{}/hub.json", hub.base))
            .call()
            .unwrap()
            .into_json()
            .unwrap()
    };
    let card_word = |v: &serde_json::Value, name: &str| -> String {
        v["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == name)
            .and_then(|w| w["word"].as_str())
            .unwrap_or_default()
            .to_string()
    };

    // Both machines answer; one of them cannot be given work. Not "All good".
    wait("the hub to read both machines", &hdir, || {
        let v = hub_json();
        card_word(&v, "mhost") == "Up" && card_word(&v, "m1") == "Limited"
    });
    let v = hub_json();
    assert_eq!(
        v["overall"]["headline"], "Needs attention",
        "{}",
        v["overall"]
    );
    assert_eq!(v["overall"]["level"], "attention");
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up, 1 limited · 0 tasks running · 0 waiting · 0 stuck"
    );
    assert_eq!(
        problems(&v),
        ["GitHub intake is off on m1, so the hub cannot hand it work"]
    );

    // An issue only m1 may take: no machine can, and waiting will not help.
    seed(&gh, ALPHA, 11, "Alpha thing");
    wait("alpha #11 to be held by the hub", &hdir, || {
        waiting_reason(&hub_json(), "acme/reh-alpha #11").is_some()
    });
    let v = hub_json();
    let reason = waiting_reason(&v, "acme/reh-alpha #11").unwrap();
    assert!(
        reason.starts_with("no machine can take it: ") && reason.contains("m1: GitHub intake off"),
        "{reason}"
    );
    assert_eq!(
        problems(&v),
        [
            "GitHub intake is off on m1, so the hub cannot hand it work",
            "1 issue cannot be taken by any machine: acme/reh-alpha #11",
        ]
    );
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up, 1 limited · 0 tasks running · 1 waiting, 1 cannot be taken · 0 stuck"
    );

    // The operator drains mhost, the only machine beta may run on.
    atr(&hdir, &["worker", "drain", "--name", "mhost"]);
    seed(&gh, BETA, 11, "Beta thing");
    wait("beta #11 to be held by the hub", &hdir, || {
        waiting_reason(&hub_json(), "acme/reh-beta #11").is_some()
    });
    let v = hub_json();
    assert_eq!(card_word(&v, "mhost"), "Draining");
    assert_eq!(v["overall"]["headline"], "Needs attention");
    assert_eq!(
        problems(&v)[1],
        "2 issues cannot be taken by any machine: acme/reh-alpha #11, acme/reh-beta #11",
        "{}",
        v["overall"]
    );
    assert!(
        v["overall"]["summary"]
            .as_str()
            .unwrap()
            .contains("2 waiting, 2 cannot be taken"),
        "{}",
        v["overall"]
    );

    // Undrained, mhost takes beta #11: one issue is left that nobody can take.
    atr(&hdir, &["worker", "undrain", "--name", "mhost"]);
    wait("mhost to take beta #11", &hdir, || {
        let v = hub_json();
        waiting_reason(&v, "acme/reh-beta #11").is_none()
            && problems(&v)
                .iter()
                .any(|p| p == "1 issue cannot be taken by any machine: acme/reh-alpha #11")
    });
    assert_eq!(hub_json()["overall"]["headline"], "Needs attention");
}

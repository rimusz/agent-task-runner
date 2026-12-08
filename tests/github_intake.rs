//! #245: the real `atr serve`, with `[github] enabled` turned off and on
//! again by SIGHUP. The log says when the label poller stops and starts and
//! why, and `atr status`, `/status` and `atr doctor` name the same state.

mod serve_child;

use serve_child::Said;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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

/// Every path is inside `dir`; `gh` and the agent CLI are the suite's fakes.
/// `poll_interval` is a minute, so a poll seconds after a SIGHUP can only
/// come from the reload waking the poller.
fn write_config(dir: &Path, port: u16, github_on: bool) -> PathBuf {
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
display_timezone = "UTC"
kill_grace = "200ms"
[github]
enabled = {github_on}
cli = "{d}/bin/gh"
poll_interval = "60s"
[mcp]
token_file = "{d}/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/atr.log"
[[repo]]
name = "app"
path = "{d}/app"
github = "acme/app"
label = "for:atr"
[[provider]]
name = "claude"
kind = "claude"
cli = "{d}/bin/claude"
enabled = false
"#,
            d = dir.display(),
        ),
    )
    .unwrap();
    cfg
}

fn atr_cmd(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_atr"));
    c.arg("--config")
        .arg(dir.join("config.toml"))
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .env_remove("ATR_FAKE_DIR")
        .stdin(Stdio::null());
    c
}

/// `atr --config <dir>/config.toml <args>`: stdout.
fn atr(dir: &Path, args: &[&str]) -> String {
    let out = atr_cmd(dir).args(args).output().expect("run atr");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("atr.log")).unwrap_or_default()
}

/// The `github poller ...` lines of the log, without time and level.
fn poller_lines(dir: &Path) -> Vec<String> {
    log(dir)
        .lines()
        .filter_map(|l| l.find("github poller").map(|i| l[i..].to_string()))
        .collect()
}

fn wait(what: &str, dir: &Path, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(90) {
            let log = log(dir);
            let tail: Vec<&str> = log.lines().rev().take(40).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            panic!("timed out waiting for {what}\n{}", tail.join("\n"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn sighup(s: &Serve) {
    let ok = Command::new("kill")
        .args(["-HUP", &s.child.id().to_string()])
        .status()
        .expect("kill -HUP")
        .success();
    assert!(ok, "kill -HUP {}", s.child.id());
}

fn status(s: &Serve) -> serde_json::Value {
    ureq::get(&format!("{}/status", s.base))
        .call()
        .unwrap()
        .into_json()
        .unwrap()
}

fn header(dir: &Path) -> String {
    atr(dir, &["status"])
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

const STARTED: &str = "github poller started: [github] enabled = true; watching 1 repo(s) every 1m";
const STOPPED: &str = "github poller stopped: [github] enabled = false";

#[test]
fn a_sighup_that_turns_github_off_and_on_is_logged_and_shown() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("fake")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    atr::worktree::init_sample_repo(&dir.join("app")).unwrap();
    install("fake-agent.sh", &dir.join("bin/claude"));
    install("fake-gh.sh", &dir.join("bin/gh"));
    let port = free_port();
    write_config(dir, port, true);

    let child = atr_cmd(dir)
        .args(["serve"])
        .stdout(Stdio::null())
        .stderr(serve_child::stderr_file(dir))
        .spawn()
        .expect("start atr serve");
    let mut s = Serve {
        child,
        base: format!("http://127.0.0.1:{port}"),
    };
    serve_child::wait_listening(&mut s.child, &s.base, "atr", &Said::in_dir(dir));

    // On: one line at start, and every surface agrees.
    wait("the start line", dir, || poller_lines(dir) == [STARTED]);
    let on = format!("status (UTC)  listen=127.0.0.1:{port}  intake=on  github=on");
    assert_eq!(header(dir), on);
    assert_eq!(status(&s)["github_intake"]["state"], "on");
    let doctor = atr(dir, &["doctor"]);
    assert!(
        doctor.contains("github intake") && doctor.contains("on: [github] enabled = true"),
        "{doctor}"
    );

    // Off by SIGHUP: the stop line comes with the reload, not a minute later.
    write_config(dir, port, false);
    sighup(&s);
    wait("the stop line", dir, || {
        poller_lines(dir) == [STARTED, STOPPED]
    });
    assert_eq!(
        header(dir),
        format!("status (UTC)  listen=127.0.0.1:{port}  intake=on  github=off")
    );
    let text = atr(dir, &["status"]);
    assert!(
        text.contains("github intake: off  ([github] enabled = false)\n"),
        "{text}"
    );
    let v = status(&s);
    assert_eq!(v["github_intake"]["state"], "off", "{v}");
    assert_eq!(v["github_intake"]["reason"], "[github] enabled = false");
    assert_eq!(v["github_auth"]["level"], "off", "{v}");
    let doctor = atr(dir, &["doctor"]);
    assert!(doctor.contains("off: [github] enabled = false"), "{doctor}");
    // A second reload with nothing changed adds no line.
    sighup(&s);
    wait("the second reload", dir, || {
        log(dir).matches("SIGHUP: config reloaded").count() >= 2
    });
    assert_eq!(poller_lines(dir), [STARTED, STOPPED]);

    // On again: logged, and the labelled issue is picked up at once.
    std::fs::write(
        dir.join("fake/gh-issues.json"),
        r#"[{"number":7,"title":"Fix login","body":"x","labels":[{"name":"for:atr"}]}]"#,
    )
    .unwrap();
    write_config(dir, port, true);
    sighup(&s);
    wait("the second start line", dir, || {
        poller_lines(dir) == [STARTED, STOPPED, STARTED]
    });
    wait("the issue to become a task", dir, || {
        atr(dir, &["tasks"]).contains("app-7")
    });
    assert_eq!(header(dir), on);

    // Pause and resume are a stop and a start too.
    atr(dir, &["pause"]);
    wait("the pause line", dir, || {
        poller_lines(dir).last().map(String::as_str)
            == Some("github poller stopped: intake is paused (atr resume starts it again)")
    });
    assert_eq!(
        header(dir),
        format!("status (UTC)  listen=127.0.0.1:{port}  intake=paused  github=paused")
    );
    atr(dir, &["resume"]);
    wait("the resume line", dir, || {
        poller_lines(dir).last().map(String::as_str)
            == Some("github poller started: intake resumed; [github] enabled = true; watching 1 repo(s) every 1m")
    });
    assert_eq!(poller_lines(dir).len(), 5, "{:?}", poller_lines(dir));
}

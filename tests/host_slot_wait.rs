//! #249: the real `atr serve` with `[host] max_testing = 1` and two proof
//! lanes. The second waits behind the first; the log says so once, and
//! `atr status` and `atr tasks <id>`, run as their own processes, name the
//! lane that is in the way.

mod serve_child;

use serve_child::Said;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const IOS: &str = "reh-alpha-40-ios";
const ANDROID: &str = "reh-alpha-41-android";
const BEHIND_IOS: &str = "waiting for a testing slot: 1 of 1 in use by reh-alpha-40-ios";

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

/// The agent CLI of this test: it notes that it started, stays live until
/// `<dir>/release-<task key>` exists, then reports success. Nothing leaves
/// the temp dir and no vendor is reached.
fn write_cli(dir: &Path) {
    let cli = dir.join("bin/claude");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::write(
        &cli,
        format!(
            r#"#!/bin/sh
D='{d}'
case "$1" in --version) echo "2.1.287 (Claude Code)"; exit 0 ;; esac
cat > /dev/null
sid="sess-$ATR_TASK_KEY"
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'"}}'
touch "$D/started-$ATR_TASK_KEY"
i=0
while [ ! -e "$D/release-$ATR_TASK_KEY" ] && [ "$i" -lt 2400 ]; do
  echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working"}}]}}}}'
  sleep 0.05
  i=$((i + 1))
done
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"'"$sid"'","total_cost_usd":0.001,"usage":{{"input_tokens":30,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":9}}}}'
"#,
            d = dir.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn write_config(dir: &Path, port: u16) {
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:{port}"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
repo_path = "{d}/app"
repo_default_branch = "main"
display_timezone = "UTC"
kill_grace = "200ms"
[mcp]
token_file = "{d}/http.token"
[host]
enabled = false
max_testing = 1
[selfheal]
enabled = false
[log]
path = "{d}/atr.log"
[[provider]]
name = "claude"
kind = "claude"
cli = "{d}/bin/claude"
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
"#,
            d = dir.display(),
        ),
    )
    .unwrap();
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
        .stdin(Stdio::null());
    c
}

/// `atr --config <dir>/config.toml <args>`, as its own process: stdout.
fn atr(dir: &Path, args: &[&str]) -> String {
    let out = atr_cmd(dir).args(args).output().expect("run atr");
    assert!(
        out.status.success(),
        "atr {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn log(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("atr.log")).unwrap_or_default()
}

/// The slot-wait lines of the log, from `waiting for a` on.
fn wait_lines(dir: &Path) -> Vec<String> {
    log(dir)
        .lines()
        .filter(|l| l.contains("INFO"))
        .filter_map(|l| l.find("waiting for a ").map(|i| l[i..].to_string()))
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

/// The `atr status` row of `key`.
fn status_row(dir: &Path, key: &str) -> String {
    atr(dir, &["status"])
        .lines()
        .find(|l| l.trim_start().starts_with(key))
        .unwrap_or("")
        .to_string()
}

#[test]
fn a_lane_behind_the_testing_slot_says_which_lane_it_waits_for() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    atr::worktree::init_sample_repo(&dir.join("app")).unwrap();
    write_cli(dir);
    let port = free_port();
    write_config(dir, port);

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

    // The iOS lane takes the one testing slot.
    atr(dir, &["submit", IOS, "--body", "prove ios"]);
    wait("the ios lane to run", dir, || {
        dir.join(format!("started-{IOS}")).exists()
    });

    // The Android lane waits, though the provider has room for it.
    atr(dir, &["submit", ANDROID, "--body", "prove android"]);
    let line = format!(
        "{BEHIND_IOS} ([host] max_testing = 1; it starts when a slot is free, another provider does not help) task={ANDROID}"
    );
    wait("the wait line in the log", dir, || {
        wait_lines(dir).contains(&line)
    });
    assert!(!dir.join(format!("started-{ANDROID}")).exists());

    let row = status_row(dir, ANDROID);
    assert!(row.contains("queued") && row.ends_with(BEHIND_IOS), "{row}");
    let detail = atr(dir, &["tasks", ANDROID]);
    assert!(
        detail.contains(&format!("wait\t{BEHIND_IOS}\n")),
        "{detail}"
    );
    let verbose = atr(dir, &["tasks", ANDROID, "--verbose"]);
    assert!(
        verbose.contains(&format!("wait\t{BEHIND_IOS}\n")),
        "{verbose}"
    );
    let v: serde_json::Value = ureq::get(&format!("{}/status", s.base))
        .call()
        .unwrap()
        .into_json()
        .unwrap();
    assert_eq!(v["host"]["slots"]["testing"]["inflight"], 1, "{v}");
    assert_eq!(v["host"]["slots"]["testing"]["max"], 1, "{v}");

    // The iOS lane ends: the Android lane starts by itself.
    std::fs::write(dir.join(format!("release-{IOS}")), "").unwrap();
    wait("the android lane to run", dir, || {
        dir.join(format!("started-{ANDROID}")).exists()
    });
    assert!(!status_row(dir, ANDROID).contains("waiting for a"));
    assert!(!atr(dir, &["tasks", ANDROID]).contains("wait\t"));
    std::fs::write(dir.join(format!("release-{ANDROID}")), "").unwrap();
    wait("both lanes to end", dir, || {
        let v: serde_json::Value = ureq::get(&format!("{}/status", s.base))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        v["running"].as_array().is_some_and(|r| r.is_empty())
    });

    // One line for the whole wait, however many dispatcher passes it took.
    assert_eq!(wait_lines(dir), vec![line]);
}

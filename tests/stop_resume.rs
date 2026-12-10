//! #292: the real `atr serve`, stopped in the middle of a task.
//!
//! A stop is the SIGTERM launchd or systemd sends. The test sends it to an
//! `atr serve` it started itself, as a plain child process: nothing here
//! loads, unloads or signals a service, and no launchd is asked anything.
//!
//! One task is stopped mid-turn 20 times in a row. After every stop it must
//! be `queued` with the note of the restart, never `failed`, and the next
//! `atr serve` must run it again. Then the same task is taken down with
//! SIGKILL, which no process can handle: the next start has to find it.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const KEY: &str = "stop-292";
const RESULT: &str = "interrupted by atr restart; resuming";
/// What the agent's next turn begins with (`prompt::RESTART_PREAMBLE`).
const PREAMBLE: &str = "Your previous turn was cut off by an atr restart.";

/// A running `atr serve`. Killed when dropped, so a failed assert leaves
/// nothing behind.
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

/// The agent CLI: it keeps its prompt as `<dir>/prompt-<n>`, notes its pid
/// in `<dir>/starts`, and stays live until `<dir>/release` exists. Nothing
/// leaves the temp dir and no vendor is reached.
fn write_cli(dir: &Path) {
    let cli = dir.join("bin/claude");
    std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
    std::fs::write(
        &cli,
        format!(
            r#"#!/bin/sh
D='{d}'
case "$1" in --version) echo "2.1.287 (Claude Code)"; exit 0 ;; esac
n=$(($(wc -l < "$D/starts" 2>/dev/null || echo 0) + 1))
cat > "$D/prompt-$n"
sid="sess-$ATR_TASK_KEY"
echo '{{"type":"system","subtype":"init","session_id":"'"$sid"'"}}'
echo "$$" >> "$D/starts"
i=0
while [ ! -e "$D/release" ] && [ "$i" -lt 6000 ]; do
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

/// The `[host]` load gate is off, as in the other tests that wait for a
/// task to start: on a busy host it keeps a queued task queued.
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
[log]
path = "{d}/atr.log"
[host]
enabled = false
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
heartbeat_timeout = "10m"
run_timeout = "30m"
[provider.health]
startup_timeout = "10m"
heartbeat_timeout = "10m"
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

fn log_tail(dir: &Path) -> String {
    let log = log(dir);
    let tail: Vec<&str> = log.lines().rev().take(60).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    tail.join("\n")
}

fn wait(what: &str, dir: &Path, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(120) {
            panic!("timed out waiting for {what}\n{}", log_tail(dir));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The pids the CLI noted, one per start.
fn starts(dir: &Path) -> Vec<i32> {
    std::fs::read_to_string(dir.join("starts"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

fn pid_gone(pid: i32) -> bool {
    let rc = unsafe { libc::kill(pid, 0) };
    rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The task's status as the running `atr serve` reports it.
fn task_status(base: &str) -> Option<String> {
    let v: serde_json::Value = ureq::get(&format!("{base}/status"))
        .call()
        .ok()?
        .into_json()
        .ok()?;
    v["tasks"]
        .as_array()?
        .iter()
        .find(|t| t["key"] == KEY)
        .and_then(|t| t["status"].as_str().map(str::to_string))
}

/// Where the stderr of `atr serve` goes: a start error is there and nowhere
/// else.
const STDERR_FILE: &str = "serve.stderr";

/// Start `atr serve` on a port that is free right now, and wait until it
/// answers. Each start takes a new port and writes it into the config: a
/// port another test took between two starts must not stop this one. A
/// child that exits before it listens is tried again on another port.
fn start_serve(dir: &Path) -> Serve {
    let probe = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let mut said = String::new();
    for _ in 0..5 {
        let port = free_port();
        write_config(dir, port);
        let child = atr_cmd(dir)
            .args(["serve"])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(dir.join(STDERR_FILE)).unwrap())
            .spawn()
            .expect("start atr serve");
        let mut s = Serve {
            child,
            base: format!("http://127.0.0.1:{port}"),
        };
        let start = Instant::now();
        loop {
            // First the child: an answer on the port is only ours while it
            // lives.
            if let Some(status) = s.child.try_wait().expect("look at atr serve") {
                said = format!(
                    "atr serve exited before it listened: {status}\n{}",
                    std::fs::read_to_string(dir.join(STDERR_FILE)).unwrap_or_default()
                );
                break;
            }
            if probe.get(&format!("{}/health", s.base)).call().is_ok() {
                return s;
            }
            if start.elapsed() > Duration::from_secs(120) {
                panic!(
                    "atr serve is running but did not listen in 120s\n{}\n{}",
                    std::fs::read_to_string(dir.join(STDERR_FILE)).unwrap_or_default(),
                    log_tail(dir)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    panic!("{said}\n{}", log_tail(dir));
}

/// Send `signal` to `atr serve` and wait for it to be gone. Returns how long
/// that took.
fn stop(mut s: Serve, signal: i32, dir: &Path) -> Duration {
    let began = Instant::now();
    assert_eq!(unsafe { libc::kill(s.child.id() as i32, signal) }, 0);
    loop {
        if s.child.try_wait().unwrap().is_some() {
            return began.elapsed();
        }
        // launchd gives a stop 60 seconds at the most. atr itself gives up
        // after `STOP_DEADLINE` (30 s) and exits.
        assert!(
            began.elapsed() < Duration::from_secs(50),
            "atr serve was still running 50s after signal {signal}\n{}",
            log_tail(dir)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The task and its runs, read from the state db while no `atr serve` has
/// it open.
struct Seen {
    status: String,
    result: String,
    /// (outcome, exit code) of each run, oldest first.
    runs: Vec<(String, Option<i64>)>,
    pending: Vec<String>,
}

fn seen(dir: &Path) -> Seen {
    let db = atr::db::Db::open(&dir.join("state.db")).unwrap();
    let task = db.get_task(KEY).unwrap().expect("the task row");
    Seen {
        status: task.status,
        result: task.result_text,
        runs: db
            .list_runs(Some(KEY))
            .unwrap()
            .into_iter()
            .map(|r| (r.outcome.unwrap_or_else(|| "open".into()), r.exit_code))
            .collect(),
        pending: db
            .pending_messages(KEY)
            .unwrap()
            .into_iter()
            .map(|m| m.body)
            .collect(),
    }
}

fn setup(dir: &Path) {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    atr::worktree::init_sample_repo(&dir.join("app")).unwrap();
    write_cli(dir);
}

#[test]
fn a_task_stopped_mid_turn_20_times_is_queued_and_resumed_every_time() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);

    // How many turns the CLI had started before the `atr serve` of this
    // round was started. It is read while no `atr serve` runs: a serve that
    // listens may have started the next turn already, and a count taken
    // then would make the round wait for a turn that never comes.
    let mut before = 0usize;
    let mut s = start_serve(dir);
    atr(dir, &["submit", KEY, "--body", "do the work"]);
    let mut slowest = Duration::ZERO;
    let mut stopped_runs = 0usize;

    for round in 1..=20usize {
        // Where in the turn the stop lands. The stop that failed in the
        // staging came about a second after the CLI had started; others
        // came later. Three kinds of round:
        //  - as soon as the CLI noted its start (its first line is out);
        //  - a little later, with output streaming;
        //  - as soon as the task is claimed (`running`), which can be
        //    before the CLI exists: workspace setup, or the spawn itself.
        match round % 3 {
            0 => wait("the task to be claimed", dir, || {
                task_status(&s.base).as_deref() == Some("running") || starts(dir).len() > before
            }),
            kind => {
                wait("the CLI to start", dir, || starts(dir).len() > before);
                if kind == 2 {
                    // Not a wait for anything: only another moment of the turn.
                    std::thread::sleep(Duration::from_millis(40 * (round as u64 % 7)));
                }
            }
        }

        let took = stop(s, libc::SIGTERM, dir);
        slowest = slowest.max(took);

        let now = seen(dir);
        assert_eq!(
            now.status,
            "queued",
            "round {round}: after the stop the task is {} ({}), runs {:?}\n{}",
            now.status,
            now.result,
            now.runs,
            log_tail(dir)
        );
        assert!(
            now.runs.iter().all(|(o, _)| o == "restarted"),
            "round {round}: {:?}\n{}",
            now.runs,
            log_tail(dir)
        );
        assert!(
            now.runs.iter().all(|(_, code)| *code == Some(-15)),
            "round {round}: a run was not ended by the stop itself: {:?}",
            now.runs
        );
        assert_eq!(now.pending.len(), 1, "round {round}: {:?}", now.pending);
        if now.runs.len() > stopped_runs {
            // A turn was cut: the note is on the task.
            assert_eq!(now.result, RESULT, "round {round}");
            stopped_runs = now.runs.len();
        }
        // No agent process outlives the stop.
        for pid in starts(dir) {
            wait("the agent CLI to be gone", dir, || pid_gone(pid));
        }

        before = starts(dir).len();
        s = start_serve(dir);
    }

    // Every round with a CLI start cut a turn, and each such turn is one
    // `restarted` run. Rounds that stopped before the CLI existed may have
    // cut no turn.
    let n_starts = before;
    assert!(
        n_starts >= 14,
        "only {n_starts} turns were started in 20 rounds"
    );
    assert!(stopped_runs >= 14, "only {stopped_runs} turns were cut");

    // The log names the reason of every interrupted turn, and no run of
    // this task was ever recorded as a failure.
    let log = log(dir);
    let reasons = log
        .lines()
        .filter(|l| l.contains("task interrupted by the stop of atr serve") && l.contains(KEY))
        .count();
    assert!(
        reasons >= stopped_runs,
        "{reasons} reason lines for {stopped_runs} cut turns"
    );
    assert!(!log.contains("CLI run failed"), "{}", log_tail(dir));
    assert!(!log.contains("run failed:"), "{}", log_tail(dir));
    assert_eq!(
        log.matches("shutdown signal received; stopping atr serve")
            .count(),
        20
    );

    // The task is still good: its next turn starts with the restart note,
    // runs to its end, and the task is done with its turn.
    wait("the last resumed turn", dir, || {
        starts(dir).len() > n_starts
    });
    let last = starts(dir).len();
    let prompt = std::fs::read_to_string(dir.join(format!("prompt-{last}"))).unwrap();
    assert!(prompt.contains(PREAMBLE), "{prompt}");
    let first = std::fs::read_to_string(dir.join("prompt-1")).unwrap();
    assert!(first.contains("do the work"), "{first}");
    assert!(!first.contains(PREAMBLE), "{first}");
    std::fs::write(dir.join("release"), "").unwrap();
    wait("the task to end its turn", dir, || {
        task_status(&s.base).as_deref() == Some("waiting")
    });
    let took = stop(s, libc::SIGTERM, dir);
    slowest = slowest.max(took);
    let end = seen(dir);
    assert_eq!(end.status, "waiting", "{} {:?}", end.result, end.runs);
    assert_eq!(end.runs.last().unwrap(), &("success".to_string(), Some(0)));
    assert_eq!(
        end.runs.iter().filter(|(o, _)| o == "failed").count(),
        0,
        "{:?}",
        end.runs
    );

    // A stop is quick: far inside the 60 seconds launchd gives it.
    assert!(
        slowest < Duration::from_secs(20),
        "the slowest stop took {slowest:?}"
    );
    eprintln!(
        "21 stops, the slowest took {slowest:?}; {stopped_runs} turns cut, {n_starts} started"
    );
}

/// SIGKILL cannot be handled: `atr serve` is gone at once and its agent CLI
/// is left behind. This CLI dies of the broken pipe at its next line of
/// output, so the next start finds it alive, exiting (found by `kill -0`,
/// not named by `ps`, #379) or gone; it kills it if needed and resumes the
/// task in each case. A stop after that is no failure either.
#[test]
fn a_task_of_a_killed_atr_serve_is_resumed_by_the_next_start() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    setup(dir);

    let s = start_serve(dir);
    atr(dir, &["submit", KEY, "--body", "do the work"]);
    wait("the CLI to start", dir, || starts(dir).len() == 1);
    let cli = starts(dir)[0];
    stop(s, libc::SIGKILL, dir);

    // Nothing could be written: the run is open and the task `running`.
    let now = seen(dir);
    assert_eq!(now.status, "running");
    assert_eq!(now.runs, vec![("open".to_string(), None)]);

    // The next start kills the left-over CLI and queues the task again,
    // before it listens.
    let s = start_serve(dir);
    wait("the left-over agent CLI to be gone", dir, || pid_gone(cli));
    let log_now = log(dir);
    assert!(
        log_now.contains("resuming task interrupted by atr restart"),
        "{}",
        log_tail(dir)
    );
    wait("the resumed turn", dir, || starts(dir).len() == 2);
    let prompt = std::fs::read_to_string(dir.join("prompt-2")).unwrap();
    assert!(prompt.contains(PREAMBLE), "{prompt}");

    // The resumed turn is stopped the ordinary way: queued again, and the
    // run of the kill keeps the code of a death (-2), the stopped one has
    // the code of a stop (-15).
    stop(s, libc::SIGTERM, dir);
    let now = seen(dir);
    assert_eq!(now.status, "queued", "{} {:?}", now.result, now.runs);
    assert_eq!(now.result, RESULT);
    assert_eq!(
        now.runs,
        vec![
            ("restarted".to_string(), Some(-2)),
            ("restarted".to_string(), Some(-15)),
        ]
    );
    for pid in starts(dir) {
        wait("the agent CLI to be gone", dir, || pid_gone(pid));
    }

    // And it still finishes.
    let s = start_serve(dir);
    wait("the third turn", dir, || starts(dir).len() == 3);
    std::fs::write(dir.join("release"), "").unwrap();
    wait("the task to end its turn", dir, || {
        task_status(&s.base).as_deref() == Some("waiting")
    });
    stop(s, libc::SIGTERM, dir);
    let end = seen(dir);
    assert_eq!(end.status, "waiting", "{} {:?}", end.result, end.runs);
    assert_eq!(end.runs.iter().filter(|(o, _)| o == "failed").count(), 0);
    assert!(!log(dir).contains("CLI run failed"), "{}", log_tail(dir));
}

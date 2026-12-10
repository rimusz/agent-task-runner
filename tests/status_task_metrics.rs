//! #320: worker `/status` finished group rows carry `elapsed_s`, `tokens`,
//! and `cost_usd` from `Db::run_totals(run_id)`, with missing totals as `null`,
//! and the hub dashboard reads them onto `/hub.json`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const REPO: &str = "acme/app";
const WAIT_LIMIT: Duration = Duration::from_secs(300);
const STDERR_FILE: &str = "serve.stderr";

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

fn said(node: &Path) -> String {
    let tail = |file: &str| {
        let text = std::fs::read_to_string(node.join(file)).unwrap_or_default();
        let lines: Vec<&str> = text.lines().rev().take(40).collect();
        let lines: Vec<&str> = lines.into_iter().rev().collect();
        lines.join("\n")
    };
    format!(
        "--- stderr ---\n{}\n--- atr.log ---\n{}",
        tail(STDERR_FILE),
        tail("atr.log")
    )
}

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
        .stderr(std::fs::File::create(dir.join(STDERR_FILE)).unwrap())
        .spawn()
        .expect("start atr serve");
    let mut s = Serve {
        child,
        base: format!("http://127.0.0.1:{port}"),
    };
    let probe = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let start = Instant::now();
    while probe.get(&format!("{}/health", s.base)).call().is_err() {
        if let Some(status) = s.child.try_wait().expect("look at atr serve") {
            panic!("{role} exited before it listened: {status}\n{}", said(dir));
        }
        if start.elapsed() > WAIT_LIMIT {
            panic!(
                "{role} is still running but did not listen in {WAIT_LIMIT:?}\n{}",
                said(dir)
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    s
}

fn wait(what: &str, node: &Path, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > WAIT_LIMIT {
            panic!("timed out waiting for {what}\n{}", said(node));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn json(url: &str) -> serde_json::Value {
    ureq::get(url).call().unwrap().into_json().unwrap()
}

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

fn atr_status_json(dir: &Path) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args(["status", "--json"])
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
        .output()
        .expect("run atr status --json");
    assert!(out.status.success(), "atr status --json: {out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn worker_status_and_hub_json_carry_per_task_elapsed_tokens_and_cost() {
    let root = tempfile::tempdir().unwrap();
    let gh: PathBuf = root.path().join("gh");
    install("fake-gh-hub.sh", &gh);
    let (wdir, hdir) = (root.path().join("w1"), root.path().join("hub"));
    let (wport, hport) = (free_port(), free_port());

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
"#,
            h = hdir.display()
        ),
    );

    seed(&gh, 7, "Add the widget");
    let hub_json = || json(&format!("{}/hub.json", hub.base));
    wait("issue 7 to finish on hub", &hdir, || {
        row(&hub_json(), "done", "what", "app #7").is_some()
    });

    // Worker `/status` reports `elapsed_s`, `tokens`, and `cost_usd` on
    // finished group rows while leaving `tasks[]` slim.
    let st = json(&format!("{}/status", worker.base));
    let done_group = st["groups"]["done"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["issue"] == 7)
        .unwrap_or_else(|| panic!("no issue 7 in groups.done: {st}"))
        .clone();
    assert!(
        done_group["elapsed_s"].as_i64().is_some_and(|s| s >= 0),
        "{done_group}"
    );
    assert!(
        done_group["elapsed"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{done_group}"
    );
    assert_eq!(done_group["tokens"], 970, "{done_group}");
    assert!(
        (done_group["cost_usd"].as_f64().unwrap() - 0.0123).abs() < 1e-9,
        "{done_group}"
    );
    let raw_task = st["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["issue"] == 7)
        .unwrap();
    assert!(raw_task.get("tokens").is_none(), "{raw_task}");
    assert!(raw_task.get("cost_usd").is_none(), "{raw_task}");

    // Hub `/hub.json` carries the numbers in `note`, `details`, and the raw
    // metric fields without changing `reason` or `since`.
    let v = hub_json();
    let d = row(&v, "done", "what", "app #7").unwrap();
    assert_eq!(d["reason"], "finished", "{d}");
    assert!(d["since"].as_str().unwrap().ends_with(" Dubai)"), "{d}");
    assert!(d["elapsed_s"].as_i64().is_some_and(|s| s >= 0), "{d}");
    assert_eq!(d["tokens"], 970, "{d}");
    assert!(
        (d["cost_usd"].as_f64().unwrap() - 0.0123).abs() < 1e-9,
        "{d}"
    );
    let note = d["note"].as_str().unwrap();
    assert!(note.contains("970 tokens") && note.contains("$0.01"), "{d}");
    let details = d["details"].to_string();
    assert!(
        details.contains("\"Duration\"")
            && details.contains("\"Tokens\",\"970 tokens\"")
            && details.contains("\"Cost\",\"$0.01\""),
        "{details}"
    );
}

#[test]
fn status_cli_reports_run_totals_and_null_when_usage_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::create_dir_all(d.join("home")).unwrap();
    std::fs::write(d.join("prompt.md"), "system\n").unwrap();
    std::fs::write(
        d.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/wt"
repo_path = "{d}"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            d = d.display(),
        ),
    )
    .unwrap();

    let db = atr::db::Db::open(&d.join("state.db")).unwrap();

    db.upsert_task("done-with-usage", "", None).unwrap();
    let r1 = db.start_run("done-with-usage", "claude", "opus").unwrap();
    db.finish_run(r1, "success", Some(0)).unwrap();
    db.set_run_times(r1, "2026-12-03T10:00:00Z", "2026-12-03T10:03:20Z")
        .unwrap();
    db.insert_usage(
        r1,
        None,
        "claude",
        300,
        70,
        600,
        30,
        Some(0.05),
        Some("reported"),
        "{}",
    )
    .unwrap();
    db.set_status("done-with-usage", "done").unwrap();

    db.upsert_task("fail-no-usage", "", None).unwrap();
    let r2 = db.start_run("fail-no-usage", "claude", "opus").unwrap();
    db.finish_run(r2, "error", Some(1)).unwrap();
    db.set_run_times(r2, "2026-12-03T10:05:00Z", "2026-12-03T10:05:12Z")
        .unwrap();
    db.set_status("fail-no-usage", "failed").unwrap();

    db.upsert_task("fail-no-run", "", None).unwrap();
    db.set_status("fail-no-run", "needs_attention").unwrap();

    let v = atr_status_json(d);
    let find = |bucket: &str, key: &str| {
        v["groups"][bucket]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == key)
            .unwrap()
            .clone()
    };

    let ok_row = find("done", "done-with-usage");
    assert_eq!(ok_row["elapsed_s"], 200);
    assert_eq!(ok_row["elapsed"], "3m 20s");
    assert_eq!(ok_row["tokens"], 1000);
    assert!((ok_row["cost_usd"].as_f64().unwrap() - 0.05).abs() < 1e-9);

    let fail_ran = find("failing", "fail-no-usage");
    assert_eq!(fail_ran["elapsed_s"], 12);
    assert_eq!(fail_ran["elapsed"], "12s");
    assert!(fail_ran["tokens"].is_null(), "{fail_ran}");
    assert!(fail_ran["cost_usd"].is_null(), "{fail_ran}");

    let fail_unrun = find("failing", "fail-no-run");
    assert!(fail_unrun["elapsed"].is_null(), "{fail_unrun}");
    assert!(fail_unrun["elapsed_s"].is_null(), "{fail_unrun}");
    assert!(fail_unrun["tokens"].is_null(), "{fail_unrun}");
    assert!(fail_unrun["cost_usd"].is_null(), "{fail_unrun}");
}

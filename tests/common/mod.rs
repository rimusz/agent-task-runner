use atr::{serve_background, Shared};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

/// Bearer token for the harness HTTP write routes.
#[allow(dead_code)]
pub const HTTP_TOKEN: &str = "e2e-http-write-token";

/// The shortest deadline of a harness wait ([`Harness::wait_status`],
/// [`Harness::wait_until`]), in milliseconds, and the startup budget and run
/// cap of every harness provider (#280, #285). It is a deadline for a broken
/// test, not a budget: every wait returns the moment its condition holds,
/// and no loaded host should reach this.
#[allow(dead_code)]
pub const PATIENT_MS: u64 = 300_000;

/// How long a harness test may run before the watchdog ends the process:
/// above a few [`PATIENT_MS`] waits in a row.
const WATCHDOG_SECS: u64 = 1200;

struct Watchdog {
    done: Arc<AtomicBool>,
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
    }
}

/// What a test wants from the heartbeat timer ([`Harness::patient`]).
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stall {
    /// No CLI of this test stalls: the heartbeat timer must not end a run.
    Never,
    /// A CLI of this test stalls on purpose: keep the harness's 2s heartbeat
    /// (the default).
    Expected,
}

pub struct Harness {
    #[allow(dead_code)]
    pub dir: TempDir,
    pub shared: Arc<Shared>,
    #[allow(dead_code)]
    pub addr: SocketAddr,
    pub fake_dir: PathBuf,
    pub repo: PathBuf,
    _watchdog: Watchdog,
}

#[allow(dead_code)]
impl Harness {
    pub async fn with_providers(providers: &[(&str, bool, &str)], listen: &str) -> Self {
        // #229: with the real HOME a harness test works on the user's live
        // atr install (pid file, state db, backups).
        assert!(
            !atr::service::home_is_real(),
            "HOME is this user's real home. Run the tests with `cargo test` from the checkout (the runner in .cargo/config.toml gives each test binary an empty HOME), or set HOME to an empty temp dir"
        );
        // Keep plan_usage off the real home session files during e2e.
        std::env::set_var("ATR_PLAN_USAGE", "off");
        let dir = TempDir::new().unwrap();
        let fake_dir = dir.path().join("fake");
        fs::create_dir_all(&fake_dir).unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-agent.sh");
        for name in [
            "claude",
            "grok",
            "cursor-agent",
            "codex",
            "opencode",
            "gemini",
            "agy",
        ] {
            let dest = bin.join(name);
            fs::copy(&script, &dest).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let gh_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh.sh");
        let gh_dest = bin.join("gh");
        fs::copy(&gh_script, &gh_dest).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&gh_dest, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (name, _, beh) in providers {
            let cli = match *name {
                "cursor" => "cursor-agent",
                other => other,
            };
            fs::write(fake_dir.join(format!("{cli}.behavior")), beh).unwrap();
        }

        let repo = dir.path().join("repo");
        atr::worktree::init_sample_repo(&repo).unwrap();
        fs::write(repo.join("AGENTS.md"), "repo agents\n").unwrap();

        let prompt = dir.path().join("system-prompt.md");
        fs::write(&prompt, "STABLE PREFIX\n").unwrap();

        let db = dir.path().join("state.db");
        let wt = dir.path().join("work");
        let cfg_path = dir.path().join("config.toml");
        fs::write(
            &cfg_path,
            render_config(listen, &db, &wt, &repo, &prompt, &bin, providers),
        )
        .unwrap();

        atr::mcp::write_token_file(&db.with_file_name("http.token"), HTTP_TOKEN).unwrap();
        let cfg = atr::load_config(&cfg_path).unwrap();
        let shared = Shared::from_config(cfg_path, cfg).unwrap();
        let addr = serve_background(shared.clone()).await.unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        std::thread::spawn(move || {
            let mut waited = 0;
            while waited < WATCHDOG_SECS {
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
                waited += 1;
            }
            if !flag.load(Ordering::Relaxed) {
                eprintln!("e2e harness watchdog: test exceeded {waited}s");
                std::process::abort();
            }
        });
        Harness {
            dir,
            shared,
            addr,
            fake_dir,
            repo,
            _watchdog: Watchdog { done: stop },
        }
    }

    /// The harness is patient by default (#285): a fake CLI is bash plus two
    /// or three python starts, and on a host with a load average of 50 and
    /// more it can need far longer than a real timer budget (#278, #280).
    /// So a timer a test is not about cannot end a run: every provider gets
    /// [`PATIENT_MS`] as its startup budget and run cap (in the rendered
    /// config, so a reload keeps them), every wait waits at least
    /// [`PATIENT_MS`], and the watchdog allows [`WATCHDOG_SECS`].
    ///
    /// The heartbeat stays at 2s, for the tests whose CLI stalls on purpose;
    /// it counts from a CLI's first line, so a slow start cannot set it off.
    /// [`Stall::Never`] lifts it too, for a test whose CLIs never stall: a
    /// loaded host can leave a running CLI silent for more than 2s.
    /// [`Stall::Expected`] keeps the default. A test that is about the
    /// startup budget or the run cap sets its own on `shared.config`.
    ///
    /// Call it before the first submit.
    pub fn patient(&self, stall: Stall) {
        if stall == Stall::Expected {
            return;
        }
        let long = Duration::from_millis(PATIENT_MS);
        let mut cfg = self.shared.config.write().unwrap();
        for p in &mut cfg.providers {
            p.heartbeat_timeout = long;
            p.health.heartbeat_timeout = long;
        }
    }

    pub fn submit(&self, key: &str, body: &str) -> atr::SubmitOutcome {
        self.shared
            .submit(
                key,
                body,
                "test",
                Some(&self.repo.display().to_string()),
                Some(1),
                false,
                false,
            )
            .unwrap()
    }

    pub fn submit_tests_ok(&self, key: &str, body: &str) -> atr::SubmitOutcome {
        self.shared
            .submit(
                key,
                body,
                "test",
                Some(&self.repo.display().to_string()),
                Some(1),
                false,
                true,
            )
            .unwrap()
    }

    pub fn submit_shadow(&self, key: &str, body: &str) -> atr::SubmitOutcome {
        self.shared
            .submit(
                key,
                body,
                "test",
                Some(&self.repo.display().to_string()),
                Some(1),
                true,
                false,
            )
            .unwrap()
    }

    /// Give the harness repo a bare `origin` that takes its pushes, with
    /// `main` on it. A `branch` or `pr` task needs one: a commit that was
    /// never pushed is not delivered, and such a task ends
    /// `needs_attention` (#299).
    pub fn add_remote(&self) -> PathBuf {
        let remote = self.dir.path().join("remote.git");
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} in {}: {}",
                cwd.display(),
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(self.dir.path(), &["init", "-q", "--bare", "remote.git"]);
        git(
            &self.repo,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        );
        git(&self.repo, &["push", "-q", "origin", "main"]);
        remote
    }

    pub fn install_gh_stub(&self) -> PathBuf {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh.sh");
        let dest = self.dir.path().join("bin").join("gh");
        fs::copy(&script, &dest).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).unwrap();
        }
        dest
    }

    pub fn enable_shadow(&self, max_parallel: u32, gh: &Path) {
        fs::write(
            self.fake_dir.join("clone-src"),
            self.repo.display().to_string(),
        )
        .unwrap();
        let mut cfg = self.shared.config.write().unwrap();
        cfg.shadow.enabled = true;
        cfg.shadow.repo = "example/demo-1".into();
        cfg.shadow.labels = vec!["for:atr".into()];
        cfg.shadow.max_parallel = max_parallel.max(1);
        cfg.shadow.repo_path = self.dir.path().join("shadow-src");
        cfg.github.cli = gh.display().to_string();
    }

    pub fn invocations(&self) -> Vec<serde_json::Value> {
        let path = self.fake_dir.join("invocations.jsonl");
        let Ok(text) = fs::read_to_string(path) else {
            return vec![];
        };
        text.lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Wait until `key` is in one of `want`. `ms` is the deadline the test
    /// names; the harness waits at least [`PATIENT_MS`] (#285), and returns
    /// the moment the status is there.
    pub async fn wait_status(&self, key: &str, want: &[&str], ms: u64) -> String {
        let ms = ms.max(PATIENT_MS);
        let start = std::time::Instant::now();
        loop {
            if let Ok(Some(t)) = self.shared.db.get_task(key) {
                if want.iter().any(|w| t.status == *w) {
                    return t.status;
                }
            }
            if start.elapsed() > std::time::Duration::from_millis(ms) {
                let st = self
                    .shared
                    .db
                    .get_task(key)
                    .ok()
                    .flatten()
                    .map(|t| t.status)
                    .unwrap_or_else(|| "missing".into());
                panic!("timeout waiting for {key} in {want:?}, last={st}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Wait until the scheduler has finished a whole dispatch pass that
    /// began after this call, so a test that checks nothing was started
    /// asserts after the scheduler looked, not after a fixed sleep (#348).
    /// A pass already going at the call may have read the state before the
    /// test's change; the second pass to end began after it.
    pub async fn wait_scheduler_pass(&self, key: &str) {
        let start = self.shared.scheduler_passes.load(Ordering::SeqCst);
        self.wait_until(key, PATIENT_MS, |h| {
            h.shared.scheduler_passes.load(Ordering::SeqCst) >= start + 2
        })
        .await;
    }

    /// Same as [`Harness::wait_scheduler_pass`] for the self-heal sweep
    /// (reaper, settle, cleanup).
    pub async fn wait_selfheal_tick(&self, key: &str) {
        let start = self.shared.selfheal_ticks.load(Ordering::SeqCst);
        self.wait_until(key, PATIENT_MS, |h| {
            h.shared.selfheal_ticks.load(Ordering::SeqCst) >= start + 2
        })
        .await;
    }

    /// Wait until `pred` holds. `ms` is the deadline the test names; the
    /// harness waits at least [`PATIENT_MS`] (#285), and returns the moment
    /// `pred` holds.
    pub async fn wait_until(&self, key: &str, ms: u64, pred: impl Fn(&Self) -> bool) {
        let ms = ms.max(PATIENT_MS);
        let start = std::time::Instant::now();
        loop {
            if pred(self) {
                return;
            }
            if start.elapsed() > std::time::Duration::from_millis(ms) {
                let st = self
                    .shared
                    .db
                    .get_task(key)
                    .ok()
                    .flatten()
                    .map(|t| t.status)
                    .unwrap_or_else(|| "missing".into());
                let runs = self.shared.db.list_runs(Some(key)).unwrap_or_default();
                let runs: Vec<String> = runs
                    .iter()
                    .map(|r| format!("{}:{:?}", r.provider, r.outcome))
                    .collect();
                let task = self.shared.db.get_task(key).ok().flatten();
                panic!(
                    "timeout waiting for {key} predicate, last={st}, runs={runs:?}, provider={:?}, tried={:?}, inflight={:?}",
                    task.as_ref().and_then(|t| t.provider.clone()),
                    task.as_ref().and_then(|t| t.tried.clone()),
                    self.shared.inflight.lock().unwrap().keys().collect::<Vec<_>>()
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

fn render_config(
    listen: &str,
    db: &Path,
    wt: &Path,
    repo: &Path,
    prompt: &Path,
    bin: &Path,
    providers: &[(&str, bool, &str)],
) -> String {
    let mut out = format!(
        r#"
listen = "{listen}"
state_db = "{db}"
worktree_root = "{wt}"
repo_path = "{repo}"
repo_default_branch = "main"
worktree_branch_prefix = "atr"
system_prompt_file = "{prompt}"
cache_hit_warn_threshold = 0.70
shell_command_timeout = "15m"
task_timeout = "4h"
kill_grace = "200ms"
dry_run = false
task_key_prefix = "demo"
display_timezone = "UTC"

[github]
enabled = false
cli = "{gh}"
repo = ""
label = "for:atr"
poll_interval = "60s"

[telegram]
enabled = false
bot_token_env = "ATR_TELEGRAM_TOKEN"
allowed_chat_ids = []
token_file = ""
chat_id_file = ""
prefix = "atr:"
notify_interval = "20s"
daily_summary = ""

[dashboard]
enabled = true
bind = "127.0.0.1"

[mcp]
enabled = true
token_env = "ATR_E2E_HTTP_TOKEN_UNSET"
token_file = "{token}"

[handoff]
max_bytes = 8192
include_diff = true

[selfheal]
enabled = true
interval = "1s"
check = false
disk_min_mb = 0
lock_files = []
prune_dirs = []
health_dir = "{health}"

[host]
enabled = false

[shadow]
enabled = false
repo = ""
labels = []
poll_interval = "60s"
max_parallel = 1
key_prefix = ""
"#,
        listen = listen,
        db = db.display(),
        wt = wt.display(),
        repo = repo.display(),
        prompt = prompt.display(),
        gh = bin.join("gh").display(),
        token = db.with_file_name("http.token").display(),
        health = wt.parent().unwrap_or(wt).join("health").display(),
    );
    for (name, enabled, _) in providers {
        out.push_str(&provider_block(name, *enabled, bin));
    }
    out
}

fn provider_block(name: &str, enabled: bool, bin: &Path) -> String {
    let (kind, cli_name, expected, extra) = match name {
        "claude" => (
            "claude",
            "claude",
            "2.1.287",
            r#"args = ["-p", "--output-format", "stream-json"]
resume_flag = "--resume"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = ""
permission_mode = "bypassPermissions"
permission_mode_flag = "--permission-mode"
config_overrides = []
reported_usage = "claude_stream"
"#,
        ),
        "grok" => (
            "grok",
            "grok",
            "1.0.52",
            r#"args = ["--output-format", "streaming-json", "--always-approve"]
resume_flag = "--resume"
session_id_flag = "--session-id"
model_flag = "--model"
prompt_mode = "file"
prompt_file_prefix = "--prompt-file="
cwd_flag = "--cwd"
config_overrides = []
reported_usage = "grok_billing"
"#,
        ),
        "cursor" => (
            "cursor",
            "cursor-agent",
            "2026.10.01",
            r#"args = ["-p", "--output-format", "stream-json"]
resume_flag = "--resume"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = ""
config_overrides = []
reported_usage = "none"
"#,
        ),
        "codex" => (
            "codex",
            "codex",
            "0.162.1",
            r#"args = []
resume_flag = ""
model_flag = "-m"
prompt_mode = "stdin"
cwd_flag = ""
sandbox = "workspace-write"
config_overrides = ["model_provider=\"openai\""]
"#,
        ),
        "opencode" => (
            "opencode",
            "opencode",
            "1.0.132",
            r#"args = []
resume_flag = "--session"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = "--dir"
config_overrides = []
reported_usage = "none"
"#,
        ),
        "agy" => (
            "agy",
            "agy",
            "1.5.17",
            r#"args = ["--output-format", "stream-json", "--input-format", "stream-json", "--dangerously-skip-permissions"]
resume_flag = "--conversation"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = ""
config_overrides = []
reported_usage = "none"
"#,
        ),
        "gemini" => (
            "gemini",
            "gemini",
            "0.22.0",
            r#"args = ["--output-format", "stream-json", "--skip-trust", "--approval-mode", "yolo"]
resume_flag = "--resume"
model_flag = "--model"
prompt_mode = "stdin"
cwd_flag = ""
config_overrides = []
reported_usage = "none"
"#,
        ),
        _ => panic!("unknown {name}"),
    };
    format!(
        r#"
[[provider]]
name = "{name}"
kind = "{kind}"
enabled = {enabled}
cli = "{cli}"
expected_version = "{expected}"
version_args = ["--version"]
model = "test-model"
max_parallel = 1
cooldown_after_limit = "2s"
degraded_after_stall = "30s"
heartbeat_timeout = "2s"
run_timeout = "{patient}ms"
{extra}
[provider.health]
startup_timeout = "{patient}ms"
heartbeat_timeout = "2s"
stall_resumes = 1
unhealthy_cooldown = "20s"
"#,
        name = name,
        kind = kind,
        enabled = enabled,
        cli = bin.join(cli_name).display(),
        expected = expected,
        extra = extra,
        patient = PATIENT_MS,
    )
}

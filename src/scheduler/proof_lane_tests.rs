//! Host preflight and credit carry-over through the real `run_claimed`
//! (#504): a fake host (`proof_preflight::test_host`), a fake `gh` that is
//! down (the lane starts at the base branch) and a fake `claude` that
//! records its prompt and writes the credit file.

use super::*;
use std::path::{Path, PathBuf};

use crate::proof_preflight::test_host;

fn script(path: &Path, body: &str) {
    crate::test_exec::write_exec(path, body);
}

struct Fixture {
    dir: tempfile::TempDir,
    repo: PathBuf,
    shared: Arc<Shared>,
    cfg: Config,
}

impl Fixture {
    fn new(repo_table: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("app");
        worktree::init_sample_repo(&repo).unwrap();
        let gh = root.join("fake-gh");
        script(
            &gh,
            "#!/bin/sh\necho 'error connecting to api.github.com' >&2\nexit 1\n",
        );
        let cli = root.join("fake-claude");
        script(
            &cli,
            &format!(
                r#"#!/bin/sh
D='{d}'
cat > "$D/prompt.txt"
echo "${{ATR_PROOF_CREDIT_FILE:-none}}" > "$D/credit-env"
echo "${{ATR_LOOP_COUNT_FAST:-}}/${{ATR_LOOP_COUNT_SLOW:-}}" > "$D/loop-env"
if [ -n "$ATR_PROOF_CREDIT_FILE" ] && [ -f "$D/credit-lines" ]; then
  cat "$D/credit-lines" >> "$ATR_PROOF_CREDIT_FILE"
fi
echo run >> "$D/runs"
echo '{{"type":"system","subtype":"init","session_id":"sess-proof-1"}}'
echo '{{"type":"result","subtype":"success","result":"stopped half way","usage":{{"input_tokens":10,"output_tokens":5}}}}'
"#,
                d = root.display()
            ),
        );
        std::fs::write(root.join("p.md"), "sys\n").unwrap();
        let cfg_path = root.join("c.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{wt}"
repo_path = "{repo}"
repo_default_branch = "main"
system_prompt_file = "{pf}"
[host]
enabled = false
[cache]
worktree_pool = false
[github]
poll_interval = "60s"
cli = "{gh}"
[verify]
enabled = false
[proof]
app_repos = ["app"]
{repo_table}
[[repo]]
name = "app"
path = "{repo}"
github = "o/app"
base = "main"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
                db = root.join("s.db").display(),
                wt = root.join("wt").display(),
                repo = repo.display(),
                pf = root.join("p.md").display(),
                gh = gh.display(),
                cli = cli.display(),
            ),
        )
        .unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        let shared = Shared::from_config(cfg_path, cfg.clone()).unwrap();
        Self {
            dir,
            repo,
            shared,
            cfg,
        }
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }

    fn runs(&self) -> usize {
        self.read("runs").lines().count()
    }

    async fn run(&self, key: &str) -> crate::db::Task {
        let db = &self.shared.db;
        db.upsert_task(key, &self.repo.display().to_string(), Some(7))
            .unwrap();
        db.set_loop_flows(key, "customer.smoke", crate::proof_scope::NOTE_EXPLICIT)
            .unwrap();
        db.enqueue_message(key, "prove pull request 7", "github")
            .unwrap();
        db.set_status(key, "running").unwrap();
        let provider = self.cfg.provider("claude").unwrap().clone();
        // Boxed: the whole scheduler future on the test thread's stack
        // overflows it.
        Box::pin(run_claimed(self.shared.clone(), key.into(), provider))
            .await
            .unwrap();
        db.get_task(key).unwrap().unwrap()
    }
}

fn host(androids: &[&str], builds: &[(&str, &str, &str)]) -> test_host::Host {
    test_host::Host {
        sims: None,
        androids: Some(androids.iter().map(|s| s.to_string()).collect()),
        builds: builds
            .iter()
            .map(|(d, i, b)| (d.to_string(), i.to_string(), b.to_string()))
            .collect(),
        ..test_host::Host::default()
    }
}

fn git(repo: &Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?}");
}

/// The fake host is process-wide, so the tests that set it take this lock.
fn host_gate() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// One test: the fake host is process-wide. `current_thread` so the gate
/// can be held across `.await`. The guard is a std lock on purpose: the
/// fake host is not async, and the other test must not replace it mid-run.
#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn preflight_fails_fast_and_credit_carries_over_to_a_retry() {
    let _host = host_gate();
    // --- Preflight: the env file is missing, the lane never starts.
    let fx = Fixture::new(
        "[proof.repo.app]\npreflight = true\nenv_file = \"mobile/.env\"\nandroid_package = \"com.example.app\"\n",
    );
    test_host::set(Some(host(
        &["emulator-5554"],
        &[("emulator-5554", "com.example.app", "android-1")],
    )));
    let t = fx.run("app-7-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    let host_name = crate::telegram::alert::short_hostname();
    assert!(
        t.result_text.starts_with(&format!(
            "PREFLIGHT FAILED app-7-android on {host_name}: env file: "
        )),
        "{}",
        t.result_text
    );
    assert!(t.result_text.contains("mobile/.env is missing"));
    assert_eq!(fx.runs(), 0, "the agent must not start");
    assert!(fx
        .shared
        .db
        .list_runs(Some("app-7-android"))
        .unwrap()
        .is_empty());
    assert!(
        !fx.dir.path().join("wt").exists(),
        "no worktree for a lane that failed preflight"
    );

    // No emulator: the device check comes first and names it.
    test_host::set(Some(host(&[], &[])));
    let t = fx.run("app-8-android").await;
    assert!(
        t.result_text
            .contains(": emulator: no Android emulator or device is up."),
        "{}",
        t.result_text
    );

    // A font_scale that stays at 1.3 after the reset (#697).
    test_host::set(Some(test_host::Host {
        font_scales: vec![("emulator-5554".into(), "1.3".into())],
        ..host(
            &["emulator-5554"],
            &[("emulator-5554", "com.example.app", "android-1")],
        )
    }));
    let t = fx.run("app-10-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text
            .contains(": font scale: font_scale on emulator-5554 reads \"1.3\""),
        "{}",
        t.result_text
    );
    assert_eq!(fx.runs(), 0);

    // The env file appears: the lane runs.
    std::fs::create_dir_all(fx.repo.join("mobile")).unwrap();
    std::fs::write(fx.repo.join("mobile/.env"), "API=x\n").unwrap();
    test_host::set(Some(host(
        &["emulator-5554"],
        &[("emulator-5554", "com.example.app", "android-1")],
    )));
    let _ = fx.run("app-9-android").await;
    assert_eq!(fx.runs(), 1);
    // No carry_over: no credit file for the agent.
    assert_eq!(fx.read("credit-env").trim(), "none");
    assert_eq!(fx.read("loop-env").trim(), "5/3");

    // --- Credit carry-over.
    let fx = Fixture::new(
        "[proof.repo.app]\ncarry_over = true\nandroid_package = \"com.example.app\"\n",
    );
    std::fs::write(
        fx.dir.path().join("credit-lines"),
        "PASS full customer.smoke\nPASS full provider.smoke\nFAIL full customer.account\nLOOPS 5 4\n",
    )
    .unwrap();
    let _ = fx.run("app-7-android").await;
    let prompt = fx.read("prompt.txt");
    assert!(prompt.contains("## Proof credit"), "{prompt}");
    assert!(!prompt.contains("Carried over"), "nothing to carry yet");
    assert!(fx.read("credit-env").trim().ends_with("proof-credit.txt"));
    let record = crate::proof_credit::load(
        &fx.shared.db,
        &crate::proof_credit::record_key("o/app", "android"),
    )
    .expect("the stalled run keeps what passed");
    assert_eq!(
        record.passed,
        vec!["full:customer.smoke", "full:provider.smoke"]
    );
    assert_eq!(record.loops, Some(5));
    assert_eq!(record.build, "android-1");

    // A retry on the same head and build runs only the rest.
    std::fs::write(fx.dir.path().join("credit-lines"), "").unwrap();
    let _ = fx.run("app-7-android-r2").await;
    let prompt = fx.read("prompt.txt");
    assert!(prompt.contains("Carried over from run"), "{prompt}");
    assert!(
        prompt.contains("full:customer.smoke, full:provider.smoke"),
        "{prompt}"
    );
    assert!(
        prompt.contains("loop1..loop5: customer.smoke each"),
        "the loop count stays 5: {prompt}"
    );
    assert_eq!(fx.read("loop-env").trim(), "5/5");
    let used = crate::proof_credit::used(&fx.shared.db, "app-7-android-r2").unwrap();
    assert_eq!(used.count, 2);
    assert_eq!(used.from_task, "app-7-android");
    let status = fx.shared.status_json();
    let all = status["tasks"].as_array().cloned().unwrap_or_default();
    let t = all
        .iter()
        .find(|t| t["key"] == "app-7-android-r2")
        .unwrap_or_else(|| panic!("{status}"));
    assert!(
        t["proof_credit"]
            .as_str()
            .is_some_and(|s| s.starts_with("2 flow runs carried over from run ")),
        "{t}"
    );

    // A new Dev Client build: the credit is gone.
    test_host::set(Some(host(
        &["emulator-5554"],
        &[("emulator-5554", "com.example.app", "android-2")],
    )));
    let _ = fx.run("app-7-android-r3").await;
    let prompt = fx.read("prompt.txt");
    assert!(!prompt.contains("Carried over"), "{prompt}");
    assert!(crate::proof_credit::used(&fx.shared.db, "app-7-android-r3").is_none());
    assert!(crate::proof_credit::load(
        &fx.shared.db,
        &crate::proof_credit::record_key("o/app", "android"),
    )
    .is_none());
    // --- E2E dependencies (#697): installed in the worktree before the run.
    let fx = Fixture::new("[proof.repo.app]\npreflight = true\ne2e_dir = \"qa/e2e\"\n");
    test_host::set(Some(host(&["emulator-5554"], &[])));
    let t = fx.run("app-11-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text.contains(": e2e deps: ")
            && t.result_text.contains("qa/e2e is missing in the worktree"),
        "{}",
        t.result_text
    );
    assert_eq!(fx.runs(), 0, "the agent must not start");
    // The worktree exists by then: it is marked released like a parked one.
    assert!(
        t.worktree
            .as_deref()
            .is_some_and(|w| w.ends_with("app-11-android")),
        "{t:?}"
    );
    assert_eq!(
        fx.shared
            .db
            .meta_get("slot_released:app-11-android")
            .unwrap()
            .as_deref(),
        t.worktree.as_deref()
    );
    std::fs::create_dir_all(fx.repo.join("qa/e2e")).unwrap();
    std::fs::write(fx.repo.join("qa/e2e/package-lock.json"), "{}\n").unwrap();
    git(&fx.repo, &["add", "qa/e2e/package-lock.json"]);
    git(&fx.repo, &["commit", "-qm", "e2e lockfile"]);
    let _ = fx.run("app-12-android").await;
    assert_eq!(fx.runs(), 1);
    assert_eq!(test_host::installs(), 1);
    // The install fails: the lane does not start.
    test_host::set(Some(test_host::Host {
        install_error: Some("exited 1: npm ERR! nope".into()),
        ..host(&["emulator-5554"], &[])
    }));
    let t = fx.run("app-13-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text.contains("`npm ci` in ") && t.result_text.contains("npm ERR! nope"),
        "{}",
        t.result_text
    );
    assert_eq!(fx.runs(), 1);

    // A force-cancel during a long install kills the install's tree, and the
    // agent never starts.
    let pid_file = fx.dir.path().join("install.pid");
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec![
            "sh".into(),
            "-c".into(),
            format!("echo $$ > '{}'; exec sleep 60", pid_file.display()),
        ]),
        ..host(&["emulator-5554"], &[])
    }));
    let canceller = {
        let shared = fx.shared.clone();
        let pid_file = pid_file.clone();
        std::thread::spawn(move || {
            let end = std::time::Instant::now() + Duration::from_secs(30);
            let pid = loop {
                if let Some(pid) = std::fs::read_to_string(&pid_file)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                {
                    break pid;
                }
                assert!(std::time::Instant::now() < end, "the install never started");
                std::thread::sleep(Duration::from_millis(20));
            };
            shared.cancel("app-14-android", true).unwrap();
            pid
        })
    };
    let started = std::time::Instant::now();
    let t = fx.run("app-14-android").await;
    let pid = canceller.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the install was not killed"
    );
    assert_eq!(t.status, "failed", "{t:?}");
    assert_eq!(fx.runs(), 1, "the agent must not start");
    // SAFETY: signal 0 only checks that the pid exists.
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "the install is still running"
    );
    assert!(!crate::util::lock_or_recover(&fx.shared.run.inflight).contains_key("app-14-android"));

    // A cancel that came before the install's pid was published: the
    // install (a long sleep here) kills itself as soon as it starts.
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec!["sleep".into(), "60".into()]),
        ..host(&["emulator-5554"], &[])
    }));
    let cell = Arc::new(Mutex::new(crate::app::KILL_CANCELLED));
    let inst = crate::proof_preflight::HostInstaller {
        kill: Some(cell.clone()),
        stopped: None,
    };
    let started = std::time::Instant::now();
    let e = crate::proof_preflight::Installer::install(&inst, fx.dir.path(), &["npm", "ci"])
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(30), "{e}");
    assert!(inst.cancelled());
    assert_eq!(*cell.lock().unwrap(), crate::app::KILL_CANCELLED);
    // A task that is no longer running when the pid is published (its
    // cancel dropped the entry before this step made a new cell): the
    // install kills itself too.
    let cell = Arc::new(Mutex::new(None));
    let inst = crate::proof_preflight::HostInstaller {
        kill: Some(cell.clone()),
        stopped: Some(Box::new(|| true)),
    };
    let started = std::time::Instant::now();
    let e = crate::proof_preflight::Installer::install(&inst, fx.dir.path(), &["npm", "ci"])
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(30), "{e}");
    assert_eq!(
        *cell.lock().unwrap(),
        None,
        "a killed install publishes no pid"
    );

    // The install runs with its own HOME, not the operator's, and no GitHub
    // token in its environment.
    let seen = fx.dir.path().join("install-env.txt");
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec![
            "sh".into(),
            "-c".into(),
            format!(
                "echo \"$HOME|${{GH_TOKEN:-none}}|$NODE_ENV\" > '{}'; mkdir -p node_modules",
                seen.display()
            ),
        ]),
        ..host(&["emulator-5554"], &[])
    }));
    let _ = fx.run("app-16-android").await;
    let line = std::fs::read_to_string(&seen).unwrap();
    let mut parts = line.trim().split('|');
    let (home, token, node_env) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    assert_eq!(node_env, "development", "devDependencies stay in");
    assert_ne!(Some(home.to_string()), std::env::var("HOME").ok());
    assert!(home.contains("atr-e2e-home-"), "{home}");
    assert!(
        !Path::new(home).exists(),
        "the install's home is removed after it"
    );
    assert_eq!(token, "none");
    assert_eq!(fx.runs(), 2, "that lane starts");

    // An install that edits a tracked file: the agent would be blamed for
    // it, so the lane does not start.
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec![
            "sh".into(),
            "-c".into(),
            "mkdir -p node_modules && echo changed >> ../../README.md".into(),
        ]),
        ..host(&["emulator-5554"], &[])
    }));
    let t = fx.run("app-15-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text
            .contains("changed files in the worktree (README.md)")
            && t.result_text.contains("They were put back."),
        "{}",
        t.result_text
    );
    assert_eq!(fx.runs(), 2);
    let wt15 = PathBuf::from(t.worktree.clone().unwrap());
    assert_eq!(
        std::fs::read_to_string(wt15.join("README.md")).unwrap(),
        "test repo\n"
    );
    assert!(!wt15
        .join("qa/e2e/node_modules")
        .join(crate::proof_preflight::DEPS_STAMP)
        .exists());
    // A retry of the same task on the same tree installs and checks again:
    // the agent still does not start.
    fx.shared.db.set_status("app-15-android", "queued").unwrap();
    let t = fx.run("app-15-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text
            .contains("changed files in the worktree (README.md)"),
        "{}",
        t.result_text
    );
    assert_eq!(fx.runs(), 2, "the agent must not start on a retry either");

    // An install that edits a tracked file and then fails: checked and put
    // back all the same, and a clean retry starts the lane.
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec![
            "sh".into(),
            "-c".into(),
            "echo broken >> ../../README.md; exit 1".into(),
        ]),
        ..host(&["emulator-5554"], &[])
    }));
    let t = fx.run("app-17-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text.contains("failed: exited")
            && t.result_text
                .contains("changed files in the worktree (README.md)")
            && t.result_text.contains("They were put back."),
        "{}",
        t.result_text
    );
    let wt17 = PathBuf::from(t.worktree.clone().unwrap());
    assert_eq!(
        std::fs::read_to_string(wt17.join("README.md")).unwrap(),
        "test repo\n"
    );
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec![
            "sh".into(),
            "-c".into(),
            "mkdir -p node_modules".into(),
        ]),
        ..host(&["emulator-5554"], &[])
    }));
    fx.shared.db.set_status("app-17-android", "queued").unwrap();
    let _ = fx.run("app-17-android").await;
    assert_eq!(fx.runs(), 3, "the clean retry starts the lane");

    // git status cannot be read before the install: nothing is installed
    // and the tree is left as it is.
    let marker = fx.dir.path().join("installed-anyway");
    test_host::set(Some(test_host::Host {
        install_argv: Some(vec![
            "sh".into(),
            "-c".into(),
            format!("touch '{}'; mkdir -p node_modules", marker.display()),
        ]),
        ..host(&["emulator-5554"], &[])
    }));
    let t = fx.run("app-18-android").await;
    assert_eq!(fx.runs(), 4, "a first lane on that tree runs");
    std::fs::remove_file(&marker).unwrap();
    let wt18 = PathBuf::from(t.worktree.clone().unwrap());
    let index = std::process::Command::new("git")
        .args(["rev-parse", "--git-path", "index"])
        .current_dir(&wt18)
        .output()
        .unwrap();
    let index = wt18.join(String::from_utf8_lossy(&index.stdout).trim());
    std::fs::remove_dir_all(wt18.join("qa/e2e/node_modules")).unwrap();
    std::fs::write(&index, "not an index").unwrap();
    fx.shared.db.set_status("app-18-android", "queued").unwrap();
    let t = fx.run("app-18-android").await;
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text
            .contains("cannot read git status before the install, so nothing was installed"),
        "{}",
        t.result_text
    );
    assert!(
        !marker.exists(),
        "nothing may be installed without a snapshot"
    );
    assert_eq!(fx.runs(), 4);

    test_host::set(None);
}

/// A source edit that the kill-switch stops still drops the credit this run
/// recorded. `max_repeated_failures = 1` returns before the source_modified
/// arm, so the drop has to happen first (#701).
#[tokio::test(flavor = "current_thread")]
#[allow(clippy::await_holding_lock)]
async fn a_source_edit_stopped_by_the_kill_switch_drops_its_credit() {
    let _host = host_gate();
    let fx = Fixture::new(
        "[proof.repo.app]\ncarry_over = true\nandroid_package = \"com.example.app\"\n",
    );
    test_host::set(Some(host(
        &["emulator-5554"],
        &[("emulator-5554", "com.example.app", "android-1")],
    )));
    let root = fx.dir.path().display();
    script(
        &fx.dir.path().join("fake-claude"),
        &format!(
            r#"#!/bin/sh
D='{root}'
cat > "$D/prompt.txt"
if [ -n "$ATR_PROOF_CREDIT_FILE" ]; then
  printf 'PASS full customer.smoke\n' >> "$ATR_PROOF_CREDIT_FILE"
fi
printf 'edited\n' >> README.md
echo '{{"type":"system","subtype":"init","session_id":"sess-proof-1"}}'
echo '{{"type":"result","subtype":"success","result":"VERDICT: FLAKY 1/2","usage":{{"input_tokens":10,"output_tokens":5}}}}'
"#
        ),
    );
    let key = "app-7-android";
    let db = &fx.shared.db;
    db.upsert_task(key, &fx.repo.display().to_string(), Some(7))
        .unwrap();
    db.set_loop_flows(key, "customer.smoke", crate::proof_scope::NOTE_EXPLICIT)
        .unwrap();
    db.set_task_kill_switch(
        key,
        &crate::kill_switch::Limits {
            max_repeated_failures: Some(1),
            ..Default::default()
        },
    )
    .unwrap();
    db.enqueue_message(key, "prove pull request 7", "github")
        .unwrap();
    db.set_status(key, "running").unwrap();
    crate::lane_result::record(
        db,
        key,
        &crate::lane_result::LaneVerdict {
            lane: "android".into(),
            sha: "0123456789abcdef".into(),
            verdict: "PASS".into(),
            passes: None,
            of: None,
        },
    );
    let provider = fx.cfg.provider("claude").unwrap().clone();
    run_claimed(fx.shared.clone(), key.into(), provider)
        .await
        .unwrap();
    let t = db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "failed", "{t:?}");
    assert!(
        t.result_text.contains("loop_detected"),
        "the kill-switch must stop the task before the source arm: {}",
        t.result_text
    );
    assert!(
        crate::proof_credit::load(db, &crate::proof_credit::record_key("o/app", "android"))
            .is_none(),
        "a source edit must not leave credit the kill-switch can skip"
    );
    assert!(
        !crate::proof_credit::is_stale(db, key),
        "the credit file was cleared, so the stale marker must not stay"
    );
    assert!(
        !crate::lane_result::all(db).contains_key(key),
        "an older PASS must not stay on a source edit the kill-switch stopped"
    );
    test_host::set(None);
}

/// GitHub is down, so this lane has no pull-request head and the fresh tree
/// clears the start note. The agent commits and says PASS. The next start
/// keeps the worktree: without a stored pin, `HEAD` is that commit, the tree
/// looks clean, and the PASS would count (#701).
#[tokio::test]
async fn a_follow_up_after_an_agent_commit_cannot_pass() {
    let fx = Fixture::new("");
    let root = fx.dir.path().display();
    script(
        &fx.dir.path().join("fake-claude"),
        &format!(
            r#"#!/bin/sh
set -e
D='{root}'
cat > "$D/prompt.txt"
if [ ! -f "$D/runs" ]; then
  printf 'edited\n' >> README.md
  git add README.md
  git -c user.email=atr@example.test -c user.name=atr commit -m 'agent edited source'
fi
echo run >> "$D/runs"
echo '{{"type":"system","subtype":"init","session_id":"sess-proof-1"}}'
echo '{{"type":"result","subtype":"success","result":"VERDICT: PASS proof done","usage":{{"input_tokens":10,"output_tokens":5}}}}'
"#
        ),
    );
    let key = "app-21-android";
    let db = &fx.shared.db;
    db.upsert_task(key, &fx.repo.display().to_string(), Some(21))
        .unwrap();
    db.enqueue_message(key, "prove the issue", "github")
        .unwrap();
    db.set_status(key, "running").unwrap();
    let provider = fx.cfg.provider("claude").unwrap().clone();
    Box::pin(run_claimed(fx.shared.clone(), key.into(), provider.clone()))
        .await
        .unwrap();
    let t = db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text.contains("(source_modified)"),
        "the commit must not pass: {}",
        t.result_text
    );
    assert!(t.result_text.contains("README.md"), "{}", t.result_text);
    assert!(
        !t.result_text.contains("VERDICT: PASS"),
        "the model's PASS must not replace the report: {}",
        t.result_text
    );
    assert!(
        !crate::lane_result::all(db).contains_key(key),
        "the first run must not store a PASS"
    );
    assert_eq!(fx.runs(), 1, "the agent ran once");
    let wt = PathBuf::from(t.worktree.clone().expect("the worktree is kept"));
    let head = git_stdout(&wt, &["rev-parse", "HEAD"]);
    let parent = git_stdout(&wt, &["rev-parse", "HEAD^"]);
    let pin = db
        .meta_get(&crate::proof_tree::pin_meta_key(key))
        .unwrap()
        .expect("the head under test is stored before the agent runs");
    assert_eq!(
        pin, parent,
        "the pin stays on the commit from before the agent"
    );
    assert_ne!(pin, head);
    assert!(
        git_stdout(&wt, &["status", "--porcelain"]).is_empty(),
        "the follow-up hole is a clean commit, not an uncommitted edit"
    );

    db.enqueue_message(key, "a later comment", "github")
        .unwrap();
    db.set_status(key, "running").unwrap();
    Box::pin(run_claimed(fx.shared.clone(), key.into(), provider))
        .await
        .unwrap();
    let t = db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "needs_attention", "{t:?}");
    assert!(
        t.result_text.starts_with("Not started:"),
        "the follow-up must not start: {}",
        t.result_text
    );
    assert!(
        t.result_text.contains("already differs"),
        "{}",
        t.result_text
    );
    assert!(t.result_text.contains("README.md"), "{}", t.result_text);
    assert!(
        !t.result_text.contains("VERDICT: PASS"),
        "a follow-up must not store the model's PASS: {}",
        t.result_text
    );
    assert!(
        !crate::lane_result::all(db).contains_key(key),
        "a follow-up must not store a PASS"
    );
    assert_eq!(fx.runs(), 1, "the agent must not run again");
    let pin_again = db
        .meta_get(&crate::proof_tree::pin_meta_key(key))
        .unwrap()
        .unwrap();
    assert_eq!(pin_again, pin, "a refused start must not move the pin");
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

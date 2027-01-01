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
        run_claimed(self.shared.clone(), key.into(), provider)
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
    }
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

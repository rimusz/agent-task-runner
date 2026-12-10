//! The fake CLIs in `tests/fixtures/` answer like the real ones where atr
//! depends on it (#256, found in the multi-machine hub rehearsal):
//!
//! - `fake-gh-hub.sh` answered `gh api repos/<slug>/issues/<n>` with `[]`, so
//!   every proof lane logged "could not ask GitHub ... unknown issue state"
//!   and a worker never refused a merged or closed one.
//! - the fake `grok` slept (or held, or stalled) a second time on atr's
//!   `grok usage <session>` call after a run.
//! - `fake-tincan.sh` wrote no `---` line under macOS `/bin/sh`.

mod common;

use atr::proof_target::{self, Target};
use common::Harness;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const APP_REPO: &str = "acme/app-repo";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Copy a fixture script to `dest` and make it executable.
fn install(name: &str, dest: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::copy(fixture(name), dest).unwrap();
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Run to the end, however long: for scripts that exit by themselves.
fn run(cmd: &mut Command) -> Output {
    atr::util::retry_exec_busy(|| cmd.stdin(Stdio::null()).output()).expect("spawn fixture")
}

fn ok(cmd: &mut Command) -> String {
    let out = run(cmd);
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The stateful fake `gh`, with its state folder beside it.
struct Gh(PathBuf);

impl Gh {
    fn at(dir: &Path) -> Self {
        let gh = dir.join("gh-hub");
        install("fake-gh-hub.sh", &gh);
        Gh(gh)
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.0);
        c.args(args).env_remove("ATR_FAKE_GH_STATE");
        c
    }

    fn run(&self, args: &[&str]) -> String {
        ok(&mut self.cmd(args))
    }

    fn api(&self, path: &str) -> serde_json::Value {
        let raw = self.run(&["api", path]);
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("gh api {path}: {e}: {raw}"))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.0.with_file_name("gh-state").join("gh.log"))
            .unwrap_or_default()
    }
}

#[test]
fn fake_gh_hub_answers_gh_api_issue_with_an_issue_object_in_its_state() {
    let dir = tempfile::tempdir().unwrap();
    let gh = Gh::at(dir.path());
    gh.run(&["seed", APP_REPO, "33", "atr:m1:ios,bug", "an open one"]);
    gh.run(&["seed", APP_REPO, "32", "atr:go"]);
    gh.run(&["close", APP_REPO, "32"]);
    gh.run(&["seed", APP_REPO, "31", "atr:m1:android", "", "merged"]);

    // Open: the REST shape, lower-case state, the labels of the fixture.
    let open = gh.api(&format!("repos/{APP_REPO}/issues/33"));
    assert_eq!(open["number"], 33);
    assert_eq!(open["state"], "open");
    assert_eq!(open["title"], "an open one");
    assert!(open.get("pull_request").is_none(), "{open}");
    let labels: Vec<&str> = open["labels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["name"].as_str().unwrap())
        .collect();
    assert_eq!(labels, ["atr:m1:ios", "bug"]);
    // Closed: an issue that is closed, never merged.
    let closed = gh.api(&format!("repos/{APP_REPO}/issues/32"));
    assert_eq!(closed["state"], "closed");
    assert!(closed.get("pull_request").is_none(), "{closed}");
    // Merged: GitHub says `closed` and names the merge on `pull_request`.
    let merged = gh.api(&format!("repos/{APP_REPO}/issues/31"));
    assert_eq!(merged["state"], "closed");
    assert!(
        merged["pull_request"]["merged_at"]
            .as_str()
            .is_some_and(|t| !t.is_empty()),
        "{merged}"
    );
    let pull = gh.api(&format!("repos/{APP_REPO}/pulls/31"));
    assert_eq!(pull["merged"], true);
    assert_eq!(pull["state"], "closed");

    // The state follows `close` and `reopen`, and the slug's case is free.
    gh.run(&["close", APP_REPO, "33", "merged"]);
    assert_eq!(gh.api("repos/Acme/App-Repo/issues/33")["state"], "closed");
    gh.run(&["reopen", APP_REPO, "33"]);
    assert_eq!(
        gh.api(&format!("/repos/{APP_REPO}/issues/33"))["state"],
        "open"
    );

    // No such number, and an issue asked for as a pull request: 404, as on
    // GitHub, not an empty answer.
    for path in [
        format!("repos/{APP_REPO}/issues/999"),
        format!("repos/{APP_REPO}/pulls/33"),
        "repos/acme/other/issues/33".to_string(),
    ] {
        let out = run(&mut gh.cmd(&["api", &path]));
        assert!(!out.status.success(), "{path}");
        assert!(out.stdout.is_empty(), "{path}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("HTTP 404"),
            "{path}"
        );
    }
    // Every other `api` path keeps its old answer.
    for args in [
        vec![
            "api",
            "repos/acme/app-repo/issues/33/comments",
            "--paginate",
            "--slurp",
        ],
        vec!["api", "repos/acme/app-repo/pulls/31/files", "--paginate"],
        vec!["pr", "list", "--repo", APP_REPO],
    ] {
        assert_eq!(gh.run(&args).trim(), "[]", "{args:?}");
    }
    // `issue view` still reports gh's own upper-case state.
    let view = gh.run(&["issue", "view", "31", "--repo", APP_REPO, "--json", "state"]);
    assert!(view.contains("\"state\":\"MERGED\""), "{view}");
}

/// What atr itself makes of the fixture's answers: the lookup a worker runs
/// before it starts a proof lane.
#[test]
fn atr_reads_the_issue_state_from_fake_gh_hub() {
    let dir = tempfile::tempdir().unwrap();
    let gh = Gh::at(dir.path());
    gh.run(&["seed", APP_REPO, "33", "atr:m1:ios"]);
    gh.run(&["seed", APP_REPO, "32", "atr:go", "", "closed"]);
    gh.run(&["seed", APP_REPO, "31", "atr:m1:android", "", "merged"]);
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "state_db = \"{d}/state.db\"\n[github]\nenabled = false\ncli = \"{gh}\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            d = dir.path().display(),
            gh = gh.0.display()
        ),
    )
    .unwrap();
    let cfg = atr::load_config(&cfg_path).unwrap();
    let ask = |n: i64| proof_target::lookup(&cfg, &cfg_path, APP_REPO, n);

    assert_eq!(ask(33), Ok(Target::OpenIssue));
    let closed = ask(32).unwrap();
    assert_eq!(
        closed,
        Target::Gone {
            pr: false,
            merged: false
        }
    );
    assert_eq!(
        closed.refusal(APP_REPO, 32).unwrap(),
        "Not started: issue acme/app-repo#32 is already closed."
    );
    let merged = ask(31).unwrap();
    assert_eq!(
        merged,
        Target::Gone {
            pr: true,
            merged: true
        }
    );
    assert_eq!(
        merged.refusal(APP_REPO, 31).unwrap(),
        "Not started: pull request acme/app-repo#31 is already merged."
    );
    // A number the fixture does not have is an error with GitHub's words,
    // never "unknown issue state".
    let missing = ask(999).unwrap_err();
    assert!(missing.contains("Not Found"), "{missing}");
}

/// The worker-side check end to end: a real scheduler, the fake `claude` and
/// the stateful fake `gh`. A proof lane for a merged or closed item is not
/// started; one for an open issue runs.
#[tokio::test]
async fn a_worker_does_not_start_a_proof_lane_fake_gh_hub_reports_merged_or_closed() {
    let h = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    let gh = Gh::at(&h.dir.path().join("hub-gh"));
    gh.run(&["seed", APP_REPO, "31", "atr:m1:android", "", "merged"]);
    gh.run(&["seed", APP_REPO, "32", "atr:m1:android", "", "closed"]);
    gh.run(&["seed", APP_REPO, "33", "atr:m1:android"]);
    {
        let mut cfg = h.shared.config.write().unwrap();
        cfg.github.cli = gh.0.display().to_string();
        cfg.github.repo = APP_REPO.into();
    }
    let submit = |n: i64| {
        let key = format!("demo-{n}-android");
        h.shared
            .submit(
                &key,
                "run the proof",
                "test",
                Some(&h.repo.display().to_string()),
                Some(n),
                false,
                false,
            )
            .unwrap();
        key
    };

    for (n, why) in [
        (
            31,
            "Not started: pull request acme/app-repo#31 is already merged.",
        ),
        (32, "Not started: issue acme/app-repo#32 is already closed."),
    ] {
        let key = submit(n);
        h.wait_status(&key, &["cancelled"], 15_000).await;
        let task = h.shared.db.get_task(&key).unwrap().unwrap();
        assert_eq!(task.result_text, why, "#{n}");
        assert!(
            h.shared.db.list_runs(Some(&key)).unwrap().is_empty(),
            "#{n} ran"
        );
    }
    assert!(h.invocations().is_empty(), "{:?}", h.invocations());

    // Open: asked once, answered, and the lane runs.
    let key = submit(33);
    h.wait_until(&key, 15_000, |h| !h.invocations().is_empty())
        .await;
    let log = gh.log();
    for n in [31, 32, 33] {
        assert!(
            log.lines()
                .any(|l| l == format!("api repos/{APP_REPO}/issues/{n}")),
            "#{n}: {log}"
        );
    }
    // None of them is a pull request that is still open: no second call.
    assert!(!log.contains("/pulls/"), "{log}");
    // Let the run end before the harness goes away.
    h.wait_until(&key, 30_000, |h| {
        h.shared
            .db
            .get_task(&key)
            .unwrap()
            .is_some_and(|t| t.status != "queued" && t.status != "running")
    })
    .await;
    assert_eq!(h.shared.db.list_runs(Some(&key)).unwrap().len(), 1);
}

/// `bin/grok` in a harness-shaped temp dir, with one behaviour.
fn fake_grok(behavior: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let grok = dir.path().join("bin/grok");
    install("fake-agent.sh", &grok);
    std::fs::create_dir_all(dir.path().join("fake")).unwrap();
    std::fs::write(dir.path().join("fake/grok.behavior"), behavior).unwrap();
    (dir, grok)
}

/// Run a command that must exit by itself well inside `limit`. One that is
/// still there at `limit` is killed and the test fails.
fn run_within(cmd: &mut Command, limit: Duration) -> (Output, Duration) {
    let start = Instant::now();
    let mut child = atr::util::retry_exec_busy(|| {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    })
    .expect("spawn fixture");
    loop {
        if child.try_wait().unwrap().is_some() {
            let took = start.elapsed();
            return (child.wait_with_output().unwrap(), took);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{cmd:?} was still running after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn fake_grok_usage_answers_at_once_whatever_the_behaviour_says() {
    // Each of these made the `usage` call take as long as the run itself:
    // a 30s or 60s sleep, a hold nobody releases, a stall that never ends.
    for behavior in [
        "success 30",
        "edit_success 60",
        "hold",
        "stall",
        "rate_limit",
    ] {
        let (dir, grok) = fake_grok(behavior);
        let (out, took) = run_within(
            Command::new(&grok)
                .args(["usage", "sess-9"])
                .current_dir(dir.path()),
            Duration::from_secs(20),
        );
        assert!(
            out.status.success(),
            "{behavior}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(took < Duration::from_secs(20), "{behavior}: {took:?}");
        // One JSON object in the shape of Grok Build's `grok usage`, which
        // atr reads: the totals of the fake run, not a second run's stream.
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{behavior}: {e}: {:?}", out.stdout));
        assert_eq!(v["sessionId"], "sess-9", "{behavior}");
        let u = atr::providers::parse_grok_usage_cli(&v).expect("usage");
        assert_eq!(
            (u.input, u.cache_read, u.cache_write, u.output),
            (10, 90, 5, 12),
            "{behavior}"
        );
        assert!((u.cost_usd.unwrap() - 0.004).abs() < 1e-9, "{behavior}");
        // Nothing of a run happened: no orphan, no edit, and the call is
        // still in the invocation log.
        assert!(!dir.path().join("fake/grok.orphans").exists(), "{behavior}");
        let log = std::fs::read_to_string(dir.path().join("fake/invocations.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1, "{behavior}: {log}");
        assert!(log.contains("\"usage\""), "{behavior}: {log}");
    }
    // Only grok has that command, and only as its first word.
    let (dir, grok) = fake_grok("rate_limit");
    let out = run(Command::new(&grok)
        .args(["-p", "usage"])
        .current_dir(dir.path()));
    assert!(!out.status.success(), "a run still follows the behaviour");
}

/// atr's own `grok usage <session>` call after a run: asked once, answered
/// with one JSON object atr can read, and that answer is what gets stored.
/// (The old answer was a second run's stream, which atr could not read.)
#[tokio::test]
async fn atr_stores_what_the_fake_grok_usage_call_reports() {
    let h = Harness::with_providers(&[("grok", true, "success")], "127.0.0.1:0").await;
    assert_eq!(
        h.submit("demo-usage-1", "do the work"),
        atr::SubmitOutcome::Accepted
    );
    h.wait_status("demo-usage-1", &["waiting"], 15_000).await;
    let task = h.shared.db.get_task("demo-usage-1").unwrap().unwrap();
    let sid = task.session_id.expect("grok session");
    let usage_calls: Vec<serde_json::Value> = h
        .invocations()
        .into_iter()
        .filter(|i| i["kind"] == "grok" && i["args"][0] == "usage")
        .collect();
    assert_eq!(usage_calls.len(), 1, "{:?}", h.invocations());
    assert_eq!(usage_calls[0]["args"][1], sid.as_str());

    let runs = h.shared.db.list_runs(Some("demo-usage-1")).unwrap();
    assert_eq!(runs.len(), 1);
    let rows = h.shared.db.list_usage_for_run(runs[0].id).unwrap();
    assert_eq!(rows.len(), 1, "one usage row");
    assert_eq!(
        (
            rows[0].input,
            rows[0].cache_read,
            rows[0].cache_write,
            rows[0].output
        ),
        (10, 90, 5, 12)
    );
    assert!((rows[0].cost_usd.unwrap() - 0.004).abs() < 1e-9);
    // The stored record is the one atr builds from the `grok usage` answer.
    let conn = rusqlite::Connection::open(h.dir.path().join("state.db")).unwrap();
    let raw: String = conn
        .query_row(
            "SELECT raw_json FROM usage WHERE run_id = ?1",
            [runs[0].id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(raw.contains("\"source\":\"grok usage\""), "{raw}");
    assert!(raw.contains(&sid), "{raw}");
}

#[test]
fn fake_tincan_writes_the_separator_line_under_bin_sh() {
    let dir = tempfile::tempdir().unwrap();
    let tincan = dir.path().join("tincan");
    install("fake-tincan.sh", &tincan);
    let log = dir.path().join("tincan.log");
    // Through its `#!/bin/sh` line, and with `/bin/sh` named: on macOS that
    // shell took `printf '---\n'` for an option and wrote no line.
    let direct = run(Command::new(&tincan).args(["ping", "app-team", "--", "-x"]));
    let named = run(Command::new("/bin/sh")
        .arg(&tincan)
        .args(["ask", "app-team", "hello there"]));
    for out in [&direct, &named] {
        assert!(out.status.success());
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let me = tincan.display().to_string();
    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            me.as_str(),
            "ping",
            "app-team",
            "--",
            "-x",
            "---",
            "NO_ATR_TINCAN_SECRET",
            "NO_TINC_MARKER",
            me.as_str(),
            "ask",
            "app-team",
            "hello there",
            "---",
            "NO_ATR_TINCAN_SECRET",
            "NO_TINC_MARKER",
        ],
        "{text}"
    );
}

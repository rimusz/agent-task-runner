//! #249: a task kept queued by a `[host]` slot cap says why, and who is in
//! the way: in `atr status`, `atr tasks <id>`, the dashboard and one INFO
//! log line when the wait starts.

use super::*;
use std::sync::Arc;

/// claude and grok, both with room: a provider is never the reason here.
fn cfg(dir: &std::path::Path, host: &str, extra: &str) -> Config {
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[host]
enabled = false
{host}
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/sh"
max_parallel = 2
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/sh"
max_parallel = 2
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
    ))
    .unwrap()
}

fn shared(dir: &std::path::Path, host: &str, extra: &str) -> Arc<Shared> {
    Shared::from_config(dir.join("c.toml"), cfg(dir, host, extra)).unwrap()
}

/// A live task: status `running` with an open run this process owns.
fn running(s: &Shared, key: &str) -> i64 {
    s.db.upsert_task(key, "/repo", None).unwrap();
    s.db.set_status(key, "running").unwrap();
    s.db.start_run(key, "claude", "m").unwrap()
}

fn queued(s: &Shared, key: &str) {
    s.db.upsert_task(key, "/repo", None).unwrap();
    s.db.set_status(key, "queued").unwrap();
    s.db.enqueue_message(key, "do it", "test").unwrap();
}

fn finish(s: &Shared, key: &str, run: i64) {
    s.db.finish_run(run, "success", Some(0)).unwrap();
    s.db.set_status(key, "waiting").unwrap();
}

/// `why` of `key` in the waiting group of `/status`.
fn why(s: &Shared, key: &str) -> String {
    let v = s.status_json();
    v["groups"]["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .unwrap_or_else(|| panic!("{key} not in the waiting group: {v}"))["why"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn dash_reason(s: &Shared, key: &str) -> String {
    let snap = crate::dashboard::snapshot(s);
    snap["queued"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .unwrap_or_else(|| panic!("{key} not queued on the dashboard: {snap}"))["reason"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

/// Log lines at INFO and above from here until the guard drops. The tests
/// below run on a current-thread runtime, so the dispatcher logs here too.
#[derive(Clone)]
struct Log(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
    type Writer = Log;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl Log {
    fn start() -> (Log, tracing::subscriber::DefaultGuard) {
        let log = Log(Arc::new(std::sync::Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(log.clone())
            .with_max_level(tracing::Level::INFO)
            .with_target(false)
            .with_ansi(false)
            .compact()
            .finish();
        let guard = crate::test_trace::set_default(subscriber);
        (log, guard)
    }

    /// The `waiting for a ... slot` lines, from that text on.
    fn waits(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|l| l.contains("INFO"))
            .filter_map(|l| l.find("waiting for a ").map(|i| l[i..].to_string()))
            .collect()
    }
}

const IOS: &str = "reh-alpha-40-ios";
const ANDROID: &str = "reh-alpha-41-android";
const BEHIND_IOS: &str = "waiting for a testing slot: 1 of 1 in use by reh-alpha-40-ios";

/// The rehearsal case: `[host] max_testing = 1`, one proof lane running and
/// the next one queued behind it while both providers have room.
#[tokio::test]
async fn a_full_testing_slot_names_the_holder_everywhere_and_logs_the_wait_once() {
    let dir = tempfile::tempdir().unwrap();
    let s = shared(dir.path(), "max_testing = 1\n", "");
    let run = running(&s, IOS);
    queued(&s, ANDROID);
    let (log, _guard) = Log::start();

    // Several dispatcher passes: the task stays queued, one line in the log.
    for _ in 0..3 {
        dispatch_available(&s).await.unwrap();
    }
    let t = s.db.get_task(ANDROID).unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(s.db.list_runs(Some(ANDROID)).unwrap().is_empty());
    assert_eq!(
        log.waits(),
        vec![format!(
            "{BEHIND_IOS} ([host] max_testing = 1; it starts when a slot is free, another provider does not help) task={ANDROID}"
        )]
    );

    // `atr status` (table and JSON), `atr tasks <id>`, the dashboard.
    assert_eq!(why(&s, ANDROID), BEHIND_IOS);
    let table = crate::app::format_status_table(&s, None);
    assert!(
        table.contains(&format!("{ANDROID}  repo  queued  -  {BEHIND_IOS}")),
        "{table}"
    );
    for verbose in [false, true] {
        let detail = crate::app::task_detail_text(&s, ANDROID, verbose).unwrap();
        assert!(
            detail.contains(&format!("wait\t{BEHIND_IOS}\n")),
            "{detail}"
        );
    }
    let holder = crate::app::task_detail_text(&s, IOS, false).unwrap();
    assert!(!holder.contains("wait\t"), "{holder}");
    assert_eq!(dash_reason(&s, ANDROID), BEHIND_IOS);

    // The slot frees: no reason is left anywhere. Both providers are cooling
    // here, so the dispatcher passes the slot check without starting a run.
    finish(&s, IOS, run);
    let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
    s.db.set_cooldown("claude", &until).unwrap();
    s.db.set_cooldown("grok", &until).unwrap();
    dispatch_available(&s).await.unwrap();
    assert_eq!(s.db.get_task(ANDROID).unwrap().unwrap().status, "queued");
    assert_ne!(why(&s, ANDROID), BEHIND_IOS);
    let detail = crate::app::task_detail_text(&s, ANDROID, false).unwrap();
    assert!(!detail.contains("wait\t"), "{detail}");
    assert!(crate::util::lock_or_recover(&s.run.host_slot_wait).is_empty());
    assert_eq!(log.waits().len(), 1, "{:?}", log.waits());

    // Another lane takes the slot first: a new wait, so one more line.
    running(&s, "reh-alpha-42-ios");
    for _ in 0..2 {
        dispatch_available(&s).await.unwrap();
    }
    let waits = log.waits();
    assert_eq!(waits.len(), 2, "{waits:?}");
    assert!(
        waits[1].starts_with(
            "waiting for a testing slot: 1 of 1 in use by reh-alpha-42-ios ([host] max_testing = 1;"
        ),
        "{waits:?}"
    );
}

/// `atr status` runs in its own process: it has no in-flight map. A lane the
/// serve process has claimed and is still preparing (no run yet) holds the
/// slot all the same, and the CLI names it.
#[tokio::test]
async fn a_claimed_holder_without_a_run_yet_is_named_by_another_process() {
    let dir = tempfile::tempdir().unwrap();
    let s = shared(dir.path(), "max_testing = 1\n", "");
    // Claimed by a live process (this one), no run opened yet.
    s.db.upsert_task(IOS, "/repo", None).unwrap();
    s.db.set_status(IOS, "queued").unwrap();
    assert!(s.db.claim_task(IOS).unwrap());
    queued(&s, ANDROID);

    // No in-flight map here, as in the `atr status` process.
    assert!(crate::util::lock_or_recover(&s.run.inflight).is_empty());
    assert_eq!(why(&s, ANDROID), BEHIND_IOS);
    let detail = crate::app::task_detail_text(&s, ANDROID, false).unwrap();
    assert!(
        detail.contains(&format!("wait\t{BEHIND_IOS}\n")),
        "{detail}"
    );
    assert_eq!(s.status_json()["host"]["slots"]["testing"]["inflight"], 1);

    // A `running` row nobody owns (its process is gone) holds nothing.
    s.db.set_task_owner(IOS, None).unwrap();
    assert_eq!(why(&s, ANDROID), "");

    // The dispatcher's own count is unchanged: in-flight map plus live runs.
    let cfg = s.config.read().unwrap().clone();
    assert_eq!(
        crate::slots::live_holders(&cfg, &s.db, []),
        crate::slots::SlotHolders::default()
    );
}

/// The slot cap holds the task before any provider is picked, so it is the
/// reason shown even when the class list has no free provider either.
#[tokio::test]
async fn a_full_slot_is_the_reason_before_a_busy_strict_list() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[labels.\"atr:test\"]\nproviders = [\"claude\"]\nstrict = true\n";
    let s = shared(dir.path(), "max_testing = 1\n", extra);
    s.config.write().unwrap().providers[0].max_parallel = 1;
    let run = running(&s, IOS);
    queued(&s, ANDROID);
    s.db.set_task_labels(ANDROID, "atr:test").unwrap();
    assert_eq!(why(&s, ANDROID), BEHIND_IOS);

    // Without the cap the strict list is the reason, as before.
    s.config.write().unwrap().host.max_testing = 0;
    let strict = why(&s, ANDROID);
    assert!(
        !strict.is_empty() && !strict.contains("slot"),
        "strict-list reason expected, got {strict:?}"
    );
    finish(&s, IOS, run);
}

/// Other classes, the total cap, and a task that is not at the slot check.
#[tokio::test]
async fn coding_total_and_research_waits_and_tasks_waiting_on_something_else() {
    let dir = tempfile::tempdir().unwrap();
    let s = shared(dir.path(), "max_coding = 1\nmax_total = 2\n", "");
    let spec = |key: &str, out: &str| {
        s.db.upsert_task_spec(key, "", None, Some("git"), Some(out), None, None)
            .unwrap();
    };
    // One coding task runs; the next coding task waits for the coding slot.
    spec("code-1", "pr");
    s.db.set_status("code-1", "running").unwrap();
    s.db.start_run("code-1", "claude", "m").unwrap();
    spec("code-2", "pr");
    s.db.set_status("code-2", "queued").unwrap();
    s.db.enqueue_message("code-2", "do it", "test").unwrap();
    let (log, _guard) = Log::start();
    dispatch_available(&s).await.unwrap();
    assert_eq!(
        why(&s, "code-2"),
        "waiting for a coding slot: 1 of 1 in use by code-1"
    );
    assert_eq!(
        log.waits(),
        vec![
            "waiting for a coding slot: 1 of 1 in use by code-1 ([host] max_coding = 1; it starts when a slot is free, another provider does not help) task=code-2"
        ]
    );

    // A testing task has its own class free, but testing plus coding is at
    // `max_total` once a lane runs: the total cap names both holders.
    running(&s, IOS);
    queued(&s, ANDROID);
    dispatch_available(&s).await.unwrap();
    let total = "waiting for a testing or coding slot: 2 of 2 in use by code-1, reh-alpha-40-ios";
    assert_eq!(why(&s, ANDROID), total);
    assert!(
        log.waits()
            .iter()
            .any(|l| l.starts_with(&format!("{total} ([host] max_total = 2;"))),
        "{:?}",
        log.waits()
    );
    // The coding task still names its own cap, and was not logged again.
    assert_eq!(
        why(&s, "code-2"),
        "waiting for a coding slot: 1 of 1 in use by code-1"
    );
    assert_eq!(log.waits().len(), 2, "{:?}", log.waits());

    // A task waiting on `after:` is not at the slot check: that is its reason.
    queued(&s, "reh-alpha-43-android");
    s.db.set_task_deps("reh-alpha-43-android", "code-1")
        .unwrap();
    assert_eq!(why(&s, "reh-alpha-43-android"), "after code-1");
    let detail = crate::app::task_detail_text(&s, "reh-alpha-43-android", false).unwrap();
    assert!(!detail.contains("wait\t"), "{detail}");
}

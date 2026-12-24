//! Run counters, phase timings and the run span through the real
//! `run_claimed` (#557): a fake `claude` that answers at once, on a task
//! with no worktree and a text output.

use super::*;

fn shared_with_fake_claude(dir: &std::path::Path) -> Arc<Shared> {
    let cli = dir.join("fake-claude");
    crate::test_exec::write_exec(
        &cli,
        r#"#!/bin/sh
cat > /dev/null
echo '{"type":"system","subtype":"init","session_id":"sess-m-1"}'
echo '{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
    );
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}/wt"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[host]
enabled = false
[verify]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
        cli = cli.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    Shared::from_config(dir.join("c.toml"), cfg).unwrap()
}

fn queue_text_task(shared: &Shared, key: &str) {
    let db = &shared.db;
    db.upsert_task_spec(key, "", None, Some("none"), Some("text"), None, Some("cli"))
        .unwrap();
    db.enqueue_message(key, "say done", "cli").unwrap();
    db.set_status(key, "running").unwrap();
}

#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
    type Writer = Buf;
    fn make_writer(&'a self) -> Buf {
        self.clone()
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_is_counted_timed_and_logged_with_its_context() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_fake_claude(dir.path());
    let provider = shared.config.read().provider("claude").unwrap().clone();
    queue_text_task(&shared, "metrics-1");

    // The same format `atr serve` logs with (`logrotate::init_tracing`).
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_target(false)
        .compact()
        .finish();
    let guard = crate::test_trace::set_default(subscriber);
    run_claimed(shared.clone(), "metrics-1".into(), provider)
        .await
        .unwrap();
    drop(guard);

    let m = shared.status_json()["run_metrics"].clone();
    assert_eq!(m["runs"]["started"], 1, "{m}");
    assert_eq!(m["runs"]["finished"], 1, "{m}");
    assert_eq!(m["runs"]["failed"], 0, "{m}");
    assert_eq!(m["runs"]["in_progress"], 0, "{m}");
    assert_eq!(m["lanes"], serde_json::json!({"code": 1}), "{m}");
    assert_eq!(m["outcomes"]["success"], 1, "{m}");
    let names: Vec<&str> = m["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["phase"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        crate::scheduler::metrics::Phase::ALL.map(|p| p.name()),
        "every phase of a full run is timed once: {m}"
    );
    assert!(m["phases"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["count"] == 1));

    // A line logged inside the run carries the run's context.
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    // The run's own lines do not repeat the span's fields.
    assert!(
        !text
            .lines()
            .any(|l| l.matches("task=metrics-1").count() > 1),
        "{text}"
    );
    assert!(
        text.lines().any(
            |l| l.contains(" run: ") && l.ends_with("task=metrics-1 provider=claude lane=code")
        ),
        "{text}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_run_that_returns_an_error_is_counted_failed() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_fake_claude(dir.path());
    let provider = shared.config.read().provider("claude").unwrap().clone();
    // No task row: the run fails while it reads the task.
    let err = run_claimed(shared.clone(), "metrics-gone".into(), provider).await;
    assert!(err.is_err());
    let m = shared.status_json()["run_metrics"].clone();
    assert_eq!(m["runs"]["started"], 1, "{m}");
    assert_eq!(m["runs"]["finished"], 0, "{m}");
    assert_eq!(m["runs"]["failed"], 1, "{m}");
    assert_eq!(m["runs"]["in_progress"], 0, "{m}");
    assert_eq!(m["phases"][0]["phase"], "prepare", "{m}");
    assert_eq!(m["outcomes"], serde_json::json!({}), "{m}");
}

#[tokio::test(flavor = "current_thread")]
async fn an_aborted_run_does_not_stay_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_fake_claude(dir.path());
    let provider = shared.config.read().provider("claude").unwrap().clone();
    queue_text_task(&shared, "metrics-abort");
    {
        // Polled once, then dropped, as `stop_runs` aborting the run task
        // does.
        let fut = run_claimed(shared.clone(), "metrics-abort".into(), provider);
        let mut fut = std::pin::pin!(fut);
        futures_poll_once(fut.as_mut()).await;
        let m = shared.status_json()["run_metrics"].clone();
        assert_eq!(m["runs"]["in_progress"], 1, "{m}");
    }
    let m = shared.status_json()["run_metrics"].clone();
    assert_eq!(m["runs"]["started"], 1, "{m}");
    assert_eq!(m["runs"]["finished"], 0, "{m}");
    assert_eq!(m["runs"]["failed"], 1, "{m}");
    assert_eq!(m["runs"]["in_progress"], 0, "{m}");
}

#[test]
fn every_kind_of_task_has_its_lane() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_fake_claude(dir.path());
    let cfg = shared.config.snapshot();
    let review = crate::hub_config::review_lane_task_label("review-cli");
    for (key, role, labels, lane) in [
        ("demo-1", "", "", "code"),
        ("demo-2", "plan", "", "plan"),
        ("demo-3", "", "atr:test", "proof"),
        ("demo-4-ios", "", "", "proof"),
        // A proof lane never plans (#480), whatever its role says.
        ("demo-5-android", "plan", "", "proof"),
        // A reflect run is no proof lane, whatever its key ends with.
        ("demo-6-ios", "reflect", "", "code"),
        ("demo-7-review-cli", "", review.as_str(), "review"),
        ("tg42", "", "", "assistant"),
        ("cli-work", "", "", "tui"),
    ] {
        shared.db.upsert_task(key, "", None).unwrap();
        shared.db.set_task_role(key, role).unwrap();
        shared.db.set_task_labels(key, labels).unwrap();
        let task = shared.db.get_task(key).unwrap().unwrap();
        assert_eq!(
            crate::scheduler::metrics::lane_of(&cfg, &task),
            lane,
            "{key}"
        );
    }
}

async fn futures_poll_once<F: std::future::Future>(f: std::pin::Pin<&mut F>) {
    let mut f = Some(f);
    std::future::poll_fn(|cx| {
        if let Some(f) = f.take() {
            let _ = f.poll(cx);
        }
        std::task::Poll::Ready(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocking_work_spawned_from_a_run_logs_inside_its_span() {
    use tracing::Instrument;
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_target(false)
        .compact()
        .finish();
    let guard = crate::test_trace::set_default(subscriber);
    let span = tracing::info_span!("run", task = "metrics-spawn", provider = "claude");
    async {
        crate::util::spawn_blocking_in_span(|| tracing::info!("from the blocking pool"))
            .await
            .unwrap();
    }
    .instrument(span)
    .await;
    drop(guard);
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert!(
        text.lines()
            .any(|l| l.contains(" run: from the blocking pool")
                && l.ends_with("task=\"metrics-spawn\" provider=\"claude\"")),
        "{text}"
    );
}

/// Built-in review runs a second CLI turn inside the run, on the driver
/// provider. Its lines name the driver, not the run's provider.
#[tokio::test(flavor = "current_thread")]
async fn a_review_turn_inside_a_run_names_its_own_provider() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let coder = root.join("fake-claude");
    crate::test_exec::write_exec(
        &coder,
        r#"#!/bin/sh
cat > /dev/null
echo '{"type":"system","subtype":"init","session_id":"sess-c-1"}'
echo '{"type":"result","subtype":"success","result":"done","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
    );
    let reviewer = root.join("fake-reviewer");
    crate::test_exec::write_exec(
        &reviewer,
        r#"#!/bin/sh
cat > /dev/null
echo '{"type":"system","subtype":"init","session_id":"sess-r-1"}'
echo '{"type":"result","subtype":"success","result":"{\"verdict\":\"approve\"}","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
    );
    std::fs::write(root.join("p.md"), "p\n").unwrap();
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}/wt"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
driver = "reviewer"
[host]
enabled = false
[verify]
enabled = false
[review]
enabled = true
[[provider]]
name = "claude"
kind = "claude"
cli = "{coder}"
[[provider]]
name = "reviewer"
kind = "claude"
cli = "{reviewer}"
"#,
        db = root.join("s.db").display(),
        root = root.display(),
        coder = coder.display(),
        reviewer = reviewer.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = Shared::from_config(root.join("c.toml"), cfg).unwrap();
    let provider = shared.config.read().provider("claude").unwrap().clone();
    queue_text_task(&shared, "metrics-review");

    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_target(false)
        .compact()
        .finish();
    let guard = crate::test_trace::set_default(subscriber);
    run_claimed(shared.clone(), "metrics-review".into(), provider)
        .await
        .unwrap();
    drop(guard);

    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    let starts: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("starting CLI"))
        .collect();
    assert_eq!(
        starts.len(),
        2,
        "the run's turn and the review turn: {text}"
    );
    assert!(
        starts[0].ends_with("task=metrics-review provider=claude lane=code"),
        "{text}"
    );
    assert!(
        starts[1].contains("fake-reviewer")
            && starts[1]
                .ends_with("task=metrics-review provider=claude lane=code provider=reviewer"),
        "the review turn names its own provider last: {text}"
    );
}

/// With a level filter above INFO (`RUST_LOG=warn`), the run and CLI spans
/// stay on, so a warning keeps its task and provider.
#[test]
fn a_warning_keeps_its_context_under_a_warn_filter() {
    let buf = Buf::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_target(false)
        .compact()
        .with_env_filter(tracing_subscriber::EnvFilter::new("warn"))
        .finish();
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_fake_claude(dir.path());
    let mut provider = shared.config.read().provider("claude").unwrap().clone();
    provider.name = "reviewer".into();
    crate::test_trace::with_default(subscriber, || {
        execute::run_span("metrics-warn", "claude").in_scope(|| {
            tracing::info!("left out by the filter");
            tracing::warn!("run warning");
            crate::runner::cli_span("metrics-warn", &provider)
                .in_scope(|| tracing::warn!("review warning"));
        });
        crate::runner::cli_span("metrics-reflect", &provider)
            .in_scope(|| tracing::error!("reflect error"));
    });
    let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    let line = |m: &str| text.lines().find(|l| l.contains(m)).unwrap_or("");
    assert!(!text.contains("left out by the filter"), "{text}");
    assert!(
        line("run warning").ends_with("task=metrics-warn provider=claude"),
        "{text}"
    );
    assert!(
        line("review warning").ends_with("task=metrics-warn provider=claude provider=reviewer"),
        "{text}"
    );
    assert!(
        line("reflect error").ends_with("task=metrics-reflect provider=reviewer"),
        "{text}"
    );
}

/// The run and CLI spans are ERROR level only so filters keep them on. They
/// add no lines of their own, and a line's level is still its event's: an
/// ERROR-only view (`RUST_LOG=error`) shows the run's errors and nothing
/// more, and an INFO line inside a run still reads `INFO`.
#[test]
fn error_level_spans_add_no_lines_and_keep_each_line_level() {
    let errors_only = Buf::default();
    let all = Buf::default();
    let make = |buf: &Buf, filter: &str| {
        tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .with_target(false)
            .compact()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .finish()
    };
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_fake_claude(dir.path());
    let provider = shared.config.read().provider("claude").unwrap().clone();
    let emit = || {
        execute::run_span("metrics-err", "claude").in_scope(|| {
            tracing::info!("run info");
            tracing::warn!("run warning");
            crate::runner::cli_span("metrics-err", &provider).in_scope(|| {
                tracing::info!("cli info");
            });
            tracing::error!("run error");
        });
    };
    crate::test_trace::with_default(make(&errors_only, "error"), emit);
    crate::test_trace::with_default(make(&all, "info"), emit);
    let text = |b: &Buf| String::from_utf8(b.0.lock().unwrap().clone()).unwrap();
    let errors_only = text(&errors_only);
    let lines: Vec<&str> = errors_only.lines().collect();
    assert_eq!(lines.len(), 1, "{errors_only}");
    assert!(
        lines[0].contains(" ERROR run: run error")
            && lines[0].ends_with("task=metrics-err provider=claude"),
        "{errors_only}"
    );
    let all = text(&all);
    assert_eq!(
        all.lines().count(),
        4,
        "one line per event, none per span: {all}"
    );
    assert!(all.contains(" INFO run: run info"), "{all}");
    assert!(all.contains(" WARN run: run warning"), "{all}");
    assert!(all.contains(" INFO run:cli: cli info"), "{all}");
    assert_eq!(all.matches("ERROR").count(), 1, "{all}");
}

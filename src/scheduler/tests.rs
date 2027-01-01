use super::*;
use crate::app::ConfigHandle;
use crate::db::Db;
use crate::providers::extract_usage;

#[test]
fn serve_skips_tui_session_keys() {
    assert!(serve_dispatches("demo-1"));
    assert!(serve_dispatches("tg42"));
    assert!(!serve_dispatches("cli-default"));
    assert!(!serve_dispatches("cli-work"));
    assert!(serve_dispatches("cli-"));
    assert!(serve_dispatches("acme-1"));
}

#[test]
fn record_run_usage_last_event_wins_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-u", "/repo", None).unwrap();
    let run = db.start_run("acme-u", "grok", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let grok = stub_provider("grok", "--session-id");
    let result = runner::RunResult {
        outcome: "success".into(),
        exit_code: Some(0),
        session_id: Some("s".into()),
        usage: crate::providers::UsageNumbers {
            input: 30,
            output: 6,
            cache_read: 270,
            cache_write: 15,
            cost_usd: Some(0.004),
        },
        usage_raw: vec![
            serde_json::json!({"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":5}}),
            serde_json::json!({"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":5}}),
            serde_json::json!({"usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":90,"cache_creation_input_tokens":5},"total_cost_usd":0.004}),
        ],
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };
    record_run_usage(&db, run, Some(1), &grok, &result, false, false).unwrap();
    record_run_usage(&db, run, Some(1), &grok, &result, false, false).unwrap();
    let rows = db.list_usage_for_run(run).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].input, 10);
    assert_eq!(rows[0].output, 2);
    assert_eq!(rows[0].cache_read, 90);
    assert!((rows[0].cost_usd.unwrap() - 0.004).abs() < 1e-9);
    assert_eq!(rows[0].cost_kind.as_deref(), Some("est"));
}

/// Two OpenCode `step_finish` events as a real two-step 2.x run prints
/// them: each holds its own step's tokens and cost (#670).
pub(crate) fn opencode_two_steps() -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({"type":"step_finish","sessionID":"ses_a","part":{"type":"step-finish","reason":"tool-calls","cost":0.25,"tokens":{"input":7455,"output":70,"reasoning":0,"cache":{"read":0,"write":0}}}}),
        serde_json::json!({"type":"step_finish","sessionID":"ses_a","part":{"type":"step-finish","reason":"stop","cost":0.5,"tokens":{"input":200,"output":27,"reasoning":0,"cache":{"read":7424,"write":0}}}}),
    ]
}

#[test]
fn record_run_usage_opencode_adds_up_its_steps() {
    // #670: OpenCode step events are per step, not running totals; storing
    // the last one dropped every earlier step of the run.
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-o", "/repo", None).unwrap();
    let run = db.start_run("acme-o", "opencode", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let opencode = stub_provider("opencode", "");
    let usage_raw = opencode_two_steps();
    let mut usage = crate::providers::UsageNumbers::default();
    for raw in &usage_raw {
        usage.merge(&extract_usage("opencode", raw));
    }
    let result = runner::RunResult {
        outcome: "success".into(),
        exit_code: Some(0),
        session_id: Some("ses_a".into()),
        usage,
        usage_raw,
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };
    let (u, raw) = record_run_usage(&db, run, Some(1), &opencode, &result, false, false)
        .unwrap()
        .unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (7655, 97, 7424));
    assert!((u.cost_usd.unwrap() - 0.75).abs() < 1e-9);
    let rows = db.list_usage_for_run(run).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].input, rows[0].output, rows[0].cache_read),
        (7655, 97, 7424)
    );
    assert!((rows[0].cost_usd.unwrap() - 0.75).abs() < 1e-9);
    assert_eq!(rows[0].cost_kind.as_deref(), Some("est"));
    // The stored raw reads back as the same columns.
    let raw = raw.unwrap();
    assert_eq!(raw["steps"], 2);
    assert_eq!(extract_usage("opencode", &raw), u);
    assert!(crate::cache_miss::usage_has_cache_numbers(&u, Some(&raw)));
    // Steps that reported no cache fields leave them out of the record, so
    // the run stays unknown to the cache classifier.
    let no_cache =
        [serde_json::json!({"type":"step_finish","part":{"tokens":{"input":5,"output":1}}})];
    let u = crate::providers::UsageNumbers {
        input: 5,
        output: 1,
        ..Default::default()
    };
    let record = crate::providers::events_usage_record("opencode", &u, &no_cache);
    assert!(!crate::cache_miss::usage_has_cache_numbers(
        &u,
        Some(&record)
    ));
    assert_eq!(extract_usage("opencode", &record), u);
}

#[test]
fn record_run_usage_agy_stores_the_summed_steps_not_the_conversation_total() {
    // #524: the last raw of an agy run is the stream-json `result`, whose usage
    // is the running total of the whole conversation. The run's own tokens are
    // the finished steps the runner added up.
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-a", "/repo", None).unwrap();
    let run = db.start_run("acme-a", "agy", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let agy = stub_provider("agy", "--conversation");
    let result = runner::RunResult {
        outcome: "success".into(),
        exit_code: Some(0),
        session_id: Some("s".into()),
        usage: crate::providers::UsageNumbers {
            input: 2290,
            output: 22,
            cache_read: 19895,
            cache_write: 0,
            cost_usd: None,
        },
        usage_raw: vec![
            serde_json::json!({"step_index":4,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":2290,"output_tokens":22,"cache_read_tokens":19895}}),
            serde_json::json!({"status":"SUCCESS","num_turns":2,"usage":{"input_tokens":24242,"output_tokens":45,"cache_read_tokens":19895}}),
        ],
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };
    let (u, raw) = record_run_usage(&db, run, Some(1), &agy, &result, true, true)
        .unwrap()
        .unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (2290, 22, 19895));
    assert!(crate::cache_miss::usage_has_cache_numbers(&u, raw.as_ref()));
    let rows = db.list_usage_for_run(run).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].input, rows[0].output, rows[0].cache_read),
        (2290, 22, 19895)
    );
    assert_eq!(rows[0].cost_kind.as_deref(), Some("plan"));
    // The stored raw reads back as the same columns, not the conversation
    // total (a repair that re-derives columns from raw_json must agree).
    let back = extract_usage("agy", raw.as_ref().unwrap());
    assert_eq!(
        (back.input, back.output, back.cache_read),
        (2290, 22, 19895)
    );
}

/// Review note on #524: a stream-json agy run with no finished step must not
/// be stored as a measured run with zero tokens.
#[test]
fn record_run_usage_agy_without_steps_uses_a_one_turn_total_or_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-z", "/repo", None).unwrap();
    let agy = stub_provider("agy", "--conversation");
    let run_with = |raw: serde_json::Value| runner::RunResult {
        outcome: "success".into(),
        exit_code: Some(0),
        session_id: Some("s".into()),
        // What the runner sums when only the result arrived: nothing.
        usage: crate::providers::UsageNumbers::default(),
        usage_raw: vec![raw],
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };

    // A resumed conversation: the total holds earlier runs too. Unknown.
    let run = db.start_run("acme-z", "agy", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let resumed = run_with(
        serde_json::json!({"status":"SUCCESS","num_turns":2,"usage":{"input_tokens":24242,"output_tokens":45,"cache_read_tokens":19895}}),
    );
    assert!(
        record_run_usage(&db, run, Some(1), &agy, &resumed, true, true)
            .unwrap()
            .is_none()
    );
    assert!(db.list_usage_for_run(run).unwrap().is_empty());
    // No usage row: the scheduler then classifies the run with
    // `reports_cache = false`, i.e. `unknown`, out of every hit rate.

    // A one-turn conversation: the total is this run.
    let run = db.start_run("acme-z", "agy", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let first = run_with(
        serde_json::json!({"status":"SUCCESS","num_turns":1,"usage":{"input_tokens":21952,"output_tokens":23,"cache_read_tokens":0}}),
    );
    let (u, _) = record_run_usage(&db, run, Some(1), &agy, &first, false, false)
        .unwrap()
        .unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (21952, 23, 0));
    let rows = db.list_usage_for_run(run).unwrap();
    assert_eq!((rows[0].input, rows[0].output), (21952, 23));
    // The low-hit warning reads the stored usage (#533): the runner's sum is
    // empty here, so reading it would never warn about this 0% run.
    assert!(low_cache_hit("agy", None, 0.5).is_none());
    assert!(cache_hit_ratio("agy", &first.usage).is_none());
    assert_eq!(low_cache_hit("agy", Some(&u), 0.5), Some(0.0));
    assert!(low_cache_hit("agy", Some(&u), 0.0).is_none(), "not below");

    // No `num_turns` (#533): a resumed run's total is unknown, a new
    // conversation's total is the run.
    let no_turns = || {
        run_with(
            serde_json::json!({"status":"SUCCESS","usage":{"input_tokens":24242,"output_tokens":45,"cache_read_tokens":19895}}),
        )
    };
    let run = db.start_run("acme-z", "agy", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    assert!(
        record_run_usage(&db, run, Some(1), &agy, &no_turns(), true, true)
            .unwrap()
            .is_none()
    );
    assert!(db.list_usage_for_run(run).unwrap().is_empty());
    let (u, _) = record_run_usage(&db, run, Some(1), &agy, &no_turns(), false, false)
        .unwrap()
        .unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (24242, 45, 19895));
}

/// Review note on #533: a run back on agy after a failover is not a resume
/// (`resume_delta` false) yet still sends the stored `--conversation`, so a
/// result total without `num_turns` holds the earlier turns. No usage row.
#[test]
fn record_run_usage_agy_back_after_failover_without_num_turns_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-f", "/repo", None).unwrap();
    // agy's default: no session id flag, the conversation id comes back.
    let mut agy = stub_provider("agy", "");
    agy.resume_flag = "--conversation".into();
    let first = db.start_run("acme-f", "agy", "m").unwrap();
    db.set_provider_session("acme-f", Some("agy"), Some("conv-1"))
        .unwrap();
    db.finish_run(first, "stalled", None).unwrap();
    // Failover: another provider ran and the task-level session was cleared.
    let other = db.start_run("acme-f", "claude", "m").unwrap();
    db.set_provider_session("acme-f", None, None).unwrap();
    db.finish_run(other, "error", Some(1)).unwrap();

    let run = db.start_run("acme-f", "agy", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let (session, new_session) = ensure_session(&db, "acme-f", &agy).unwrap();
    assert_eq!(session.as_deref(), Some("conv-1"), "agy's session is kept");
    assert!(!new_session);
    let switching = db
        .list_runs(Some("acme-f"))
        .unwrap()
        .into_iter()
        .rfind(|r| r.id != run)
        .is_some_and(|r| r.provider != agy.name);
    assert!(switching, "so the scheduler's resume_delta is false");
    let spec = crate::providers::build_command(
        &agy,
        std::path::Path::new("/tmp"),
        std::path::Path::new("/tmp/prompt.md"),
        "hi",
        session.as_deref(),
        new_session,
    )
    .unwrap();
    assert!(spec
        .args
        .windows(2)
        .any(|w| w == ["--conversation", "conv-1"]));

    let result = runner::RunResult {
        outcome: "success".into(),
        exit_code: Some(0),
        session_id: Some("conv-1".into()),
        usage: crate::providers::UsageNumbers::default(),
        usage_raw: vec![
            serde_json::json!({"status":"SUCCESS","usage":{"input_tokens":24242,"output_tokens":45,"cache_read_tokens":19895}}),
        ],
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };
    let sent = session.as_deref().is_some_and(|s| !s.is_empty());
    assert!(
        record_run_usage(&db, run, Some(1), &agy, &result, false, sent)
            .unwrap()
            .is_none()
    );
    assert!(db.list_usage_for_run(run).unwrap().is_empty());
}

#[test]
fn record_run_usage_plan_when_subscription_has_no_cost() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-c", "/repo", None).unwrap();
    let run = db.start_run("acme-c", "cursor", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let cursor = stub_provider("cursor", "--resume");
    let result = runner::RunResult {
        outcome: "success".into(),
        exit_code: Some(0),
        session_id: Some("s".into()),
        usage: crate::providers::UsageNumbers {
            input: 80,
            output: 40,
            cache_read: 400,
            cache_write: 15,
            cost_usd: None,
        },
        usage_raw: vec![serde_json::json!({
            "usage":{"inputTokens":80,"outputTokens":40,"cacheReadTokens":400,"cacheWriteTokens":15}
        })],
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };
    record_run_usage(&db, run, Some(1), &cursor, &result, false, false).unwrap();
    let rows = db.list_usage_for_run(run).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cost_kind.as_deref(), Some("plan"));
    assert!(rows[0].cost_usd.is_none());
}

#[test]
fn low_cache_warn_skips_cold_session() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-9", "/repo", Some(9)).unwrap();
    assert!(!should_warn_low_cache(&db, "acme-9", None).unwrap());
    let stalled = db.start_run("acme-9", "grok", "m").unwrap();
    db.set_run_session(stalled, "sess-9").unwrap();
    db.finish_run(stalled, "stalled", None).unwrap();
    assert!(
        !should_warn_low_cache(&db, "acme-9", Some("sess-9")).unwrap(),
        "a stalled first run is still a cold session"
    );
    let ok = db.start_run("acme-9", "grok", "m").unwrap();
    db.set_run_session(ok, "sess-9").unwrap();
    db.finish_run(ok, "success", Some(0)).unwrap();
    assert!(should_warn_low_cache(&db, "acme-9", Some("sess-9")).unwrap());
    assert!(!should_warn_low_cache(&db, "acme-9", Some("other")).unwrap());
}

fn stub_provider(name: &str, session_id_flag: &str) -> Provider {
    Provider {
        name: name.into(),
        kind: name.into(),
        preset: String::new(),
        enabled: true,
        cli: std::path::PathBuf::from(name),
        legacy_expected_version: false,
        version_args: vec!["--version".into()],
        model: "m".into(),
        fallback_models: vec![],
        model_flag: "--model".into(),
        max_parallel: 1,
        cooldown_after_limit: Duration::from_secs(1),
        degraded_after_stall: Duration::from_secs(2),
        heartbeat_timeout: Duration::from_secs(1),
        run_timeout: Duration::from_secs(1),
        resume_flag: "--resume".into(),
        session_id_flag: session_id_flag.into(),
        cwd_flag: String::new(),
        permission_mode: String::new(),
        permission_mode_flag: "--permission-mode".into(),
        prompt_mode: "arg".into(),
        prompt_file_prefix: "@".into(),
        profile: String::new(),
        sandbox: String::new(),
        args: vec![],
        extra_args: vec![],
        config_overrides: vec![],
        quota: vec![],
        reported_usage: String::new(),
        skip_at: 0.9,
        reported_usage_interval: Duration::from_secs(600),
        reported_usage_timeout: Duration::from_secs(20),
        health: Default::default(),
        plugin: false,
        max_turns: 0,
        cache_window: std::time::Duration::from_secs(3600),
        keepwarm: None,
        system_prompt_flag: String::new(),
        keep_alive: String::new(),
        capabilities: Vec::new(),
        allow_shell: false,
        native_agents_md: false,
        kill_switch: Default::default(),
    }
}

#[test]
fn interrupted_session_resume_rules() {
    // CLI reported a session: resume it.
    assert!(interrupted_session_resumable(Some("s1"), None, false));
    assert!(interrupted_session_resumable(Some("s1"), Some("g1"), true));
    // Existing session atr resumed: still resumable.
    assert!(interrupted_session_resumable(None, Some("s0"), false));
    // Fresh atr-chosen id never confirmed, or nothing at all: start fresh.
    assert!(!interrupted_session_resumable(None, Some("g1"), true));
    assert!(!interrupted_session_resumable(None, None, false));
    assert!(!interrupted_session_resumable(Some(""), None, false));
}

#[test]
fn ensure_session_is_per_provider() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("acme-8", "/repo", Some(8)).unwrap();
    db.set_provider_session("acme-8", Some("claude"), Some("claude-sid"))
        .unwrap();
    let claude = stub_provider("claude", "");
    let grok = stub_provider("grok", "--session-id");

    let (sid, new) = ensure_session(&db, "acme-8", &claude).unwrap();
    assert_eq!(sid.as_deref(), Some("claude-sid"));
    assert!(!new, "must resume this provider's own session");

    let (sid, new) = ensure_session(&db, "acme-8", &grok).unwrap();
    assert!(new, "other provider must start a fresh session");
    let grok_sid = sid.expect("grok generates a uuid when session_id_flag is set");
    assert_ne!(grok_sid, "claude-sid");
    assert_eq!(
        db.task_session("acme-8", "claude").unwrap().as_deref(),
        Some("claude-sid")
    );
    assert_eq!(
        db.task_session("acme-8", "grok").unwrap().as_deref(),
        Some(grok_sid.as_str())
    );
}

fn two_provider_cfg(dir: &std::path::Path, budget: f64) -> crate::config::Config {
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[github]
poll_interval = "60s"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider.quota]]
window = "5h"
budget = {budget}
unit = "usd"
threshold = 0.85
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
        cli = cli,
        budget = budget,
    );
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    crate::config::Config::from_raw(raw).unwrap()
}

#[test]
fn quota_skips_new_task_but_keeps_existing() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 50.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("new-1", "/repo", None).unwrap();
    db.upsert_task("old-1", "/repo", None).unwrap();
    db.set_provider_session("old-1", Some("claude"), Some("sid"))
        .unwrap();
    let run = db.start_run("old-1", "claude", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);
    db.insert_usage_at(
        run,
        None,
        "claude",
        0,
        0,
        0,
        0,
        Some(45.0),
        Some("est"),
        "{}",
        &crate::rfc3339::millis(t0 - SignedDuration::from_hours(1)),
    )
    .unwrap();
    let clock = crate::clock::Clock::frozen(t0);
    let inflight = HashMap::new();
    let new_task = db.get_task("new-1").unwrap().unwrap();
    let picked = pick_provider(&cfg, &db, &inflight, &new_task, &clock)
        .unwrap()
        .expect("overflow to grok");
    assert_eq!(picked.name, "grok");
    let old = db.get_task("old-1").unwrap().unwrap();
    let picked = pick_provider(&cfg, &db, &inflight, &old, &clock)
        .unwrap()
        .expect("existing stays on claude");
    assert_eq!(picked.name, "claude");
    let later = crate::clock::Clock::frozen(t0 + SignedDuration::from_hours(5));
    let picked = pick_provider(&cfg, &db, &inflight, &new_task, &later)
        .unwrap()
        .expect("window rolled off");
    assert_eq!(picked.name, "claude");
}

#[test]
fn reported_limit_skips_new_until_reset() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("new-2", "/repo", None).unwrap();
    db.upsert_task("old-2", "/repo", None).unwrap();
    db.set_provider_session("old-2", Some("claude"), Some("sid"))
        .unwrap();
    let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);
    let reset = t0 + SignedDuration::from_hours(2);
    db.record_limit(
        "claude",
        Some(&crate::rfc3339::millis(reset)),
        "429",
        "{}",
        &crate::rfc3339::millis(t0),
    )
    .unwrap();
    let clock = crate::clock::Clock::frozen(t0);
    let inflight = HashMap::new();
    let new_task = db.get_task("new-2").unwrap().unwrap();
    let picked = pick_provider(&cfg, &db, &inflight, &new_task, &clock)
        .unwrap()
        .unwrap();
    assert_eq!(picked.name, "grok");
    // A stated reset holds the task whose session is on claude too: resuming
    // it there would only hit the same limit (#361). A soft quota window
    // still keeps it (`quota_skips_new_task_but_keeps_existing`).
    let old = db.get_task("old-2").unwrap().unwrap();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &old, &clock)
            .unwrap()
            .unwrap()
            .name,
        "grok"
    );
    let after = crate::clock::Clock::frozen(reset + SignedDuration::from_mins(1));
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &old, &after)
            .unwrap()
            .unwrap()
            .name,
        "claude"
    );
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &new_task, &after)
            .unwrap()
            .unwrap()
            .name,
        "claude"
    );
}

#[test]
fn reported_usage_skips_new_task() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
    cfg.providers[0].reported_usage = "claude_stream".into();
    cfg.providers[0].skip_at = 0.9;
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("new-r", "/repo", None).unwrap();
    db.upsert_task("old-r", "/repo", None).unwrap();
    db.set_provider_session("old-r", Some("claude"), Some("sid"))
        .unwrap();
    let t0 = crate::clock::utc(2026, 10, 13, 12, 0, 0);
    let reset = t0 + SignedDuration::from_hours(2);
    db.upsert_provider_usage(
        "claude",
        "five_hour",
        Some(0.95),
        None,
        None,
        Some(&crate::rfc3339::millis(reset)),
        Some("allowed"),
        &crate::rfc3339::millis(t0),
    )
    .unwrap();
    let clock = crate::clock::Clock::frozen(t0);
    let inflight = HashMap::new();
    let new_task = db.get_task("new-r").unwrap().unwrap();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &new_task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "grok"
    );
    let old = db.get_task("old-r").unwrap().unwrap();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &old, &clock)
            .unwrap()
            .unwrap()
            .name,
        "claude"
    );
}

#[test]
fn all_cooling_stays_queued() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("acme-cool", "/repo", None).unwrap();
    db.set_tried("acme-cool", Some("claude,grok")).unwrap();
    db.set_status("acme-cool", "running").unwrap();
    let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
    db.set_cooldown("claude", &until).unwrap();
    db.set_cooldown("grok", &until).unwrap();
    let clock = crate::clock::Clock::system();
    assert!(waiting_on_cooldown(&cfg, &db, &clock, None).unwrap());
    assert_eq!(
        settle_no_provider(&cfg, &db, "acme-cool", &clock).unwrap(),
        "queued"
    );
    let task = db.get_task("acme-cool").unwrap().unwrap();
    assert_eq!(task.status, "queued");
    assert!(task.tried.as_deref().unwrap_or("").is_empty());
}

#[test]
fn no_cooldown_and_no_provider_fails() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("acme-done", "/repo", None).unwrap();
    db.set_tried("acme-done", Some("claude,grok")).unwrap();
    assert!(!waiting_on_cooldown(&cfg, &db, &crate::clock::Clock::system(), None).unwrap());
    assert_eq!(
        settle_no_provider(&cfg, &db, "acme-done", &crate::clock::Clock::system()).unwrap(),
        "failed"
    );
}

#[test]
fn repo_inflight_counts_matching_path() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("demo-1-1", "/tmp/demo-1", Some(1)).unwrap();
    db.upsert_task("demo-2-1", "/tmp/demo-2", Some(1)).unwrap();
    let mut inflight = HashMap::new();
    inflight.insert(
        "demo-1-1".into(),
        InFlight {
            provider: "claude".into(),
            pid: 1,
            run_id: 1,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    inflight.insert(
        "demo-2-1".into(),
        InFlight {
            provider: "claude".into(),
            pid: 2,
            run_id: 2,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    let entry = crate::config::RepoEntry {
        name: "demo-1".into(),
        path: std::path::PathBuf::from("/tmp/demo-1"),
        github: "owner/demo-1".into(),
        label: "for:atr".into(),
        enabled: true,
        branch_prefix: String::new(),
        base: String::new(),
        system_prompt_file: std::path::PathBuf::new(),
        max_parallel: 1,
        lessons: None,
        notify_agent: String::new(),
        owner: String::new(),
        pr_watch: None,
        shorthand: false,
    };
    assert_eq!(repo_inflight_count(&db, &inflight, &entry), 1);
}

#[test]
fn order_runnable_prefers_in_window_then_same_provider() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
cache_window = "1h"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
        cli = cli,
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap();
    shared.db.upsert_task("warm", "/repo", None).unwrap();
    shared.db.upsert_task("batch", "/repo", None).unwrap();
    shared.db.upsert_task("other", "/repo", None).unwrap();
    shared.db.upsert_task("done-grok", "/repo", None).unwrap();
    shared.db.set_status("warm", "waiting").unwrap();
    shared.db.set_status("batch", "queued").unwrap();
    shared.db.set_status("other", "queued").unwrap();
    shared.db.set_status("done-grok", "done").unwrap();
    shared
        .db
        .set_provider_session("warm", Some("claude"), Some("sid-warm"))
        .unwrap();
    shared
        .db
        .set_provider_session("batch", Some("grok"), None)
        .unwrap();
    shared
        .db
        .set_provider_session("other", Some("claude"), None)
        .unwrap();
    shared.db.enqueue_message("warm", "follow", "test").unwrap();
    shared.db.enqueue_message("batch", "new", "test").unwrap();
    shared.db.enqueue_message("other", "new", "test").unwrap();
    let warm_run = shared.db.start_run("warm", "claude", "m").unwrap();
    shared.db.finish_run(warm_run, "success", Some(0)).unwrap();
    let grok_run = shared.db.start_run("done-grok", "grok", "m").unwrap();
    shared.db.finish_run(grok_run, "success", Some(0)).unwrap();
    let keys = order_runnable(
        &shared.config,
        &shared.db,
        &mut DispatchPauses::default(),
        None,
    )
    .unwrap();
    assert_eq!(keys[0], "warm", "in-window follow-up first: {keys:?}");
    assert_eq!(
        keys[1], "batch",
        "last finished provider batched next: {keys:?}"
    );
    assert_eq!(keys[2], "other", "{keys:?}");
}

fn class_cfg(dir: &std::path::Path, labels: &str) -> crate::config::Config {
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
driver = "cursor"
{labels}
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
max_parallel = 1
capabilities = ["browser"]
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
max_parallel = 1
[[provider]]
name = "cursor"
kind = "cursor"
cli = "{cli}"
max_parallel = 1
capabilities = ["browser"]
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
        cli = cli,
    ))
    .unwrap()
}

fn labelled(db: &Db, key: &str, labels: &str) -> crate::db::Task {
    db.upsert_task(key, "/repo", None).unwrap();
    db.set_task_labels(key, labels).unwrap();
    db.get_task(key).unwrap().unwrap()
}

#[test]
fn class_list_picks_the_first_usable_and_waits_when_busy() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\n",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let clock = crate::clock::Clock::system();
    let task = labelled(&db, "t", "atr:test");
    let inflight = HashMap::new();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "grok",
        "class order, not global claude-first"
    );
    let mut busy = HashMap::new();
    busy.insert(
        "other".into(),
        InFlight {
            provider: "grok".into(),
            pid: 1,
            run_id: 1,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    // grok is full and still on the list, so the next listed name is used.
    assert_eq!(
        pick_provider(&cfg, &db, &busy, &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "claude"
    );
    let only = class_cfg(
        dir.path(),
        "[labels.\"atr:test\"]\nproviders = [\"grok\"]\n",
    );
    assert!(
        pick_provider(&only, &db, &busy, &task, &clock)
            .unwrap()
            .is_none(),
        "the only listed provider is full; do not use claude or cursor"
    );
    db.set_enabled_override("grok", false).unwrap();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "claude"
    );
}

#[test]
fn non_strict_disabled_list_falls_through_and_strict_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let loose = class_cfg(
        dir.path(),
        "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\n",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.set_enabled_override("grok", false).unwrap();
    db.set_enabled_override("claude", false).unwrap();
    let clock = crate::clock::Clock::system();
    let task = labelled(&db, "t", "atr:test");
    let inflight = HashMap::new();
    assert_eq!(
        pick_provider(&loose, &db, &inflight, &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "cursor"
    );
    let strict = class_cfg(
        dir.path(),
        "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\nstrict = true\n",
    );
    assert!(pick_provider(&strict, &db, &inflight, &task, &clock)
        .unwrap()
        .is_none());
    let why = strict_wait_reason(&strict, &db, &inflight, &task, &clock).unwrap();
    assert!(why.contains("atr:test"), "{why}");
    assert!(why.contains("strict"), "{why}");
    assert!(why.contains("no provider left"), "{why}");
}

#[test]
fn soft_hint_outside_a_strict_list_is_skipped_and_one_inside_wins() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:code\"]\nproviders = [\"grok\", \"claude\"]\nstrict = true\n",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let clock = crate::clock::Clock::system();
    let inflight = HashMap::new();
    let mut outside = labelled(&db, "out", "atr:code");
    db.set_provider_hint("out", "cursor").unwrap();
    outside.provider_hint = "cursor".into();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &outside, &clock)
            .unwrap()
            .unwrap()
            .name,
        "grok"
    );
    let mut inside = labelled(&db, "in", "atr:code");
    db.set_provider_hint("in", "claude").unwrap();
    inside.provider_hint = "claude".into();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &inside, &clock)
            .unwrap()
            .unwrap()
            .name,
        "claude"
    );
    // A non-strict list still lets a soft hint outside the list win.
    let loose = class_cfg(
        dir.path(),
        "[labels.\"atr:code\"]\nproviders = [\"grok\", \"claude\"]\n",
    );
    assert_eq!(
        pick_provider(&loose, &db, &inflight, &outside, &clock)
            .unwrap()
            .unwrap()
            .name,
        "cursor"
    );
}

#[test]
fn driver_role_outside_a_strict_list_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("plan-1", "/repo", None).unwrap();
    db.set_task_labels("plan-1", "atr:code").unwrap();
    db.set_task_role("plan-1", "plan").unwrap();
    let task = db.get_task("plan-1").unwrap().unwrap();
    let clock = crate::clock::Clock::system();
    assert_eq!(
        pick_provider(&cfg, &db, &HashMap::new(), &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "grok"
    );
}

#[tokio::test]
async fn two_class_labels_never_start_and_show_in_status_and_dashboard() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        r#"
[labels."atr:test"]
providers = ["claude", "grok"]
[labels."atr:code"]
providers = ["grok"]
strict = true
"#,
    );
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap();
    shared.db.upsert_task("both", "/repo", None).unwrap();
    shared
        .db
        .set_task_labels("both", "atr:code, atr:test")
        .unwrap();
    shared.db.set_status("both", "queued").unwrap();
    shared.db.enqueue_message("both", "do it", "test").unwrap();
    dispatch_available(&shared).await.unwrap();
    let both = shared.db.get_task("both").unwrap().unwrap();
    assert_eq!(both.status, "needs_attention");
    assert_eq!(
        both.result_text,
        "more than one class label: atr:code, atr:test (one allowed)"
    );
    assert!(shared.db.list_runs(Some("both")).unwrap().is_empty());
    let status = shared.status_json();
    let why = status["groups"]["failing"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "both")
        .unwrap()["why"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(why.contains("one allowed"), "{why}");
    let snap = crate::dashboard::snapshot(&shared);
    let row = snap["finished"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "both")
        .unwrap();
    assert_eq!(row["result"], "needs_attention");
    assert!(row["reason"]
        .as_str()
        .unwrap()
        .contains("atr:code, atr:test"));
}

#[test]
fn strict_model_pin_still_wins_outside_the_class_list() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let mut task = labelled(&db, "pin", "atr:code");
    db.set_provider_hint("pin", "cursor").unwrap();
    db.set_model_override("pin", "gpt").unwrap();
    task.provider_hint = "cursor".into();
    task.model_override = "gpt".into();
    assert_eq!(
        pick_provider(
            &cfg,
            &db,
            &HashMap::new(),
            &task,
            &crate::clock::Clock::system()
        )
        .unwrap()
        .unwrap()
        .name,
        "cursor"
    );
}

#[test]
fn class_list_respects_needs_browser() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:test\"]\nproviders = [\"grok\", \"claude\"]\nstrict = true\n",
    );
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let mut task = labelled(&db, "b", "atr:test");
    db.set_task_needs("b", "browser").unwrap();
    task.needs = "browser".into();
    let clock = crate::clock::Clock::system();
    assert_eq!(
        pick_provider(&cfg, &db, &HashMap::new(), &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "claude",
        "grok has no browser capability"
    );
    let only_grok = class_cfg(
        dir.path(),
        "[labels.\"atr:test\"]\nproviders = [\"grok\"]\nstrict = true\n",
    );
    assert!(
        pick_provider(&only_grok, &db, &HashMap::new(), &task, &clock)
            .unwrap()
            .is_none()
    );
}

#[test]
fn assistant_list_is_unchanged_by_a_class_list() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\n",
    );
    cfg.telegram.assistant.providers = vec!["claude".into()];
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let mut task = labelled(&db, "tg42", "atr:code");
    task.key = "tg42".into();
    assert_eq!(
        pick_provider(
            &cfg,
            &db,
            &HashMap::new(),
            &task,
            &crate::clock::Clock::system()
        )
        .unwrap()
        .unwrap()
        .name,
        "claude"
    );
}

#[tokio::test]
async fn failover_stops_at_the_end_of_a_strict_list() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        "[labels.\"atr:code\"]\nproviders = [\"grok\"]\nstrict = true\npriority = 10\n",
    );
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    let task = labelled(&shared.db, "code-1", "atr:code");
    let grok = cfg.provider("grok").unwrap().clone();
    let result = runner::RunResult {
        outcome: "failed".into(),
        exit_code: Some(1),
        session_id: None,
        usage: Default::default(),
        usage_raw: vec![],
        snippet: String::new(),
        classified: None,
        stderr: String::new(),
    };
    handle_failover(&shared, &cfg, &task.key, &grok, &result, 1, dir.path())
        .await
        .unwrap();
    let after = shared.db.get_task("code-1").unwrap().unwrap();
    assert_eq!(after.status, "failed", "claude is outside the strict list");
    assert!(
        after.result_text.contains("atr:code") && after.result_text.contains("strict"),
        "{}",
        after.result_text
    );
    assert_eq!(after.tried.as_deref(), Some("grok"));
}

/// #527: a compare arm whose task has an empty provider records its
/// `arm_unavailable` marker run under atr's own name, never an empty one.
#[test]
fn strict_arm_marker_run_never_has_an_empty_provider() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(dir.path(), "");
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    let mut task = labelled(&shared.db, "arm-1", "atr:code");
    task.provider = Some(String::new());
    fail_strict_arm(&shared, &cfg, &task, None, "provider gone");
    let runs = shared.db.list_runs(Some("arm-1")).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].provider, crate::providers::INTERNAL_PROVIDER);
    assert_eq!(runs[0].outcome.as_deref(), Some("arm_unavailable"));
    assert_eq!(dispatch::marker_provider(Some(" claude ")), "claude");
    assert_eq!(dispatch::marker_provider(Some("  ")), "atr");
    assert_eq!(dispatch::marker_provider(None), "atr");
}

#[test]
fn order_runnable_starts_a_later_test_task_before_an_earlier_code_task() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(
        dir.path(),
        r#"
[labels."atr:test"]
providers = ["claude", "grok"]
priority = 0
[labels."atr:code"]
providers = ["claude"]
strict = true
priority = 10
"#,
    );
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap();
    shared.db.upsert_task("code-old", "/repo", None).unwrap();
    shared.db.upsert_task("test-new", "/repo", None).unwrap();
    shared.db.set_task_labels("code-old", "atr:code").unwrap();
    shared.db.set_task_labels("test-new", "atr:test").unwrap();
    shared.db.set_status("code-old", "queued").unwrap();
    shared.db.set_status("test-new", "queued").unwrap();
    shared
        .db
        .set_timestamps("code-old", "2026-01-01T00:00:00Z", "2026-01-01T00:00:00Z")
        .unwrap();
    shared
        .db
        .set_timestamps("test-new", "2026-06-01T00:00:00Z", "2026-06-01T00:00:00Z")
        .unwrap();
    shared
        .db
        .enqueue_message("code-old", "code", "test")
        .unwrap();
    shared
        .db
        .enqueue_message("test-new", "test", "test")
        .unwrap();
    let keys = order_runnable(
        &shared.config,
        &shared.db,
        &mut DispatchPauses::default(),
        None,
    )
    .unwrap();
    assert_eq!(
        keys[0], "test-new",
        "priority 0 before priority 10: {keys:?}"
    );
    assert_eq!(keys[1], "code-old", "{keys:?}");
}

#[tokio::test]
async fn order_runnable_isolates_full_pass_and_single_key_sees_only_its_own_error() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = class_cfg(dir.path(), "");
    let shared = Arc::new(crate::app::Shared::from_config(dir.path().join("c.toml"), cfg).unwrap());
    shared.db.upsert_task("cli-bad", "/repo", None).unwrap();
    shared.db.upsert_task("good-1", "/repo", None).unwrap();
    shared.db.enqueue_message("cli-bad", "m", "test").unwrap();
    shared.db.enqueue_message("good-1", "m", "test").unwrap();
    // Corrupt one integer column so get_task("cli-bad") fails with InvalidColumnType
    // while runnable_keys() and get_task("good-1") keep succeeding.
    let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
    conn.execute(
        "UPDATE tasks SET stall_retries = 'not-an-int' WHERE key = 'cli-bad'",
        [],
    )
    .unwrap();
    drop(conn);

    // Full pass (isolate = true): logs, pauses cli-bad, and keeps good-1 first.
    let mut pauses = DispatchPauses::default();
    let keys = order_runnable(&shared.config, &shared.db, &mut pauses, None).unwrap();
    assert_eq!(keys, vec!["good-1".to_string(), "cli-bad".to_string()]);

    // Single-key path: the asked key's own error comes back, and dispatch_key
    // surfaces it.
    assert!(
        order_runnable(
            &shared.config,
            &shared.db,
            &mut DispatchPauses::default(),
            Some("cli-bad")
        )
        .is_err(),
        "single-key order_runnable must return that key's get_task error"
    );
    // Another key's poisoned row does not fail a single-key pass.
    let mut one = DispatchPauses::default();
    let keys = order_runnable(&shared.config, &shared.db, &mut one, Some("good-1")).unwrap();
    assert_eq!(keys, vec!["good-1".to_string()]);
    assert!(!one.paused("cli-bad", std::time::Instant::now()));
    assert!(
        dispatch_key(&shared, "cli-bad").await.is_err(),
        "single-key dispatch_key must surface get_task error to TUI/ask"
    );
}

fn ollama_cfg(dir: &std::path::Path) -> crate::config::Config {
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "ol-a"
kind = "opencode"
preset = "ollama"
model = "ollama/llama3.2"
cli = "{cli}"
max_parallel = 2
[[provider]]
name = "ol-b"
kind = "opencode"
preset = "ollama"
model = "ollama/llama3.2"
cli = "{cli}"
max_parallel = 2
[[provider]]
name = "ol-c"
kind = "opencode"
preset = "ollama"
model = "ollama/mistral"
cli = "{cli}"
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
        cli = cli,
    );
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    crate::config::Config::from_raw(raw).unwrap()
}

#[test]
fn ollama_same_model_is_serial() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = ollama_cfg(dir.path());
    let a = cfg.provider("ol-a").unwrap();
    let b = cfg.provider("ol-b").unwrap();
    let c = cfg.provider("ol-c").unwrap();
    assert!(a.is_ollama() && b.is_ollama() && c.is_ollama());
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let clock = crate::clock::Clock::system();
    let mut inflight = HashMap::new();
    inflight.insert(
        "t1".into(),
        InFlight {
            provider: "ol-a".into(),
            pid: 1,
            run_id: 1,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    assert_eq!(
        unavailable(&cfg, a, &db, &inflight, false, &clock).unwrap(),
        Some("full")
    );
    assert_eq!(
        unavailable(&cfg, b, &db, &inflight, false, &clock).unwrap(),
        Some("full"),
        "same Ollama model must be serial even on another provider name"
    );
    assert_eq!(
        unavailable(&cfg, c, &db, &inflight, false, &clock).unwrap(),
        None,
        "a different Ollama model can run"
    );
}

#[test]
fn chat_runs_on_an_ollama_model_do_not_make_real_work_wait() {
    // A chat turn on the same Ollama model is not a slot for real work.
    let dir = tempfile::tempdir().unwrap();
    let cfg = ollama_cfg(dir.path());
    let b = cfg.provider("ol-b").unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("sl_C1_t1-2", "/etc", None).unwrap();
    db.start_run("sl_C1_t1-2", "ol-a", "").unwrap();
    let clock = crate::clock::Clock::system();
    let slot = |provider: &str| InFlight {
        provider: provider.into(),
        pid: 1,
        run_id: 1,
        kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
        shadow: false,
    };
    let mut inflight = HashMap::new();
    inflight.insert("tg42".to_string(), slot("ol-a"));
    assert_eq!(
        unavailable(&cfg, b, &db, &inflight, false, &clock).unwrap(),
        None,
        "chat runs on the same model, in process and in the db, do not count"
    );
    inflight.insert("demo-1".to_string(), slot("ol-a"));
    assert_eq!(
        unavailable(&cfg, b, &db, &inflight, false, &clock).unwrap(),
        Some("full"),
        "a real run on the same model still does"
    );
}

#[test]
fn max_parallel_zero_does_not_mark_the_provider_full() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let mut provider = stub_provider("claude", "");
    provider.max_parallel = 0;
    provider.cli = std::path::PathBuf::from(existing_true_cli());
    let cfg = two_provider_cfg(dir.path(), 1.0);
    let mut inflight = HashMap::new();
    inflight.insert(
        "c0".into(),
        InFlight {
            provider: "claude".into(),
            pid: 1,
            run_id: 1,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    inflight.insert(
        "c1".into(),
        InFlight {
            provider: "claude".into(),
            pid: 1,
            run_id: 2,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    assert_eq!(
        unavailable(
            &cfg,
            &provider,
            &db,
            &inflight,
            false,
            &crate::clock::Clock::system()
        )
        .unwrap(),
        None,
        "max_parallel 0 defers to host slots"
    );
    provider.max_parallel = 1;
    assert_eq!(
        unavailable(
            &cfg,
            &provider,
            &db,
            &inflight,
            false,
            &crate::clock::Clock::system()
        )
        .unwrap(),
        Some("full")
    );
}

fn existing_true_cli() -> &'static str {
    if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    }
}

fn shared_for_reconcile(dir: &std::path::Path) -> std::sync::Arc<Shared> {
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let cli = existing_true_cli();
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    Shared::from_config(dir.join("c.toml"), cfg).unwrap()
}

/// #486: a chat turn frees its key before its in-flight slot drops, and the
/// next turn can be claimed in between. The old slot must not remove the
/// new turn's entry: selfheal then saw a `running` task with no in-flight
/// entry and no run yet, requeued it, and a second CLI ran next to the first.
#[test]
fn an_old_inflight_slot_leaves_the_next_runs_entry_alone() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let entry = |kill: &std::sync::Arc<std::sync::Mutex<Option<u32>>>| InFlight {
        provider: "claude".into(),
        pid: 0,
        run_id: 0,
        kill: kill.clone(),
        shadow: false,
    };
    let first = std::sync::Arc::new(std::sync::Mutex::new(None));
    shared
        .run
        .inflight
        .lock()
        .unwrap()
        .insert("tg42".into(), entry(&first));
    let old_slot = InflightSlot {
        shared: shared.clone(),
        key: "tg42".into(),
        kill: first.clone(),
    };
    // The turn ends and frees the chat at once (its own entry).
    assert!(shared.release_inflight("tg42", &first));
    // The next question is claimed before the old slot drops.
    let next = std::sync::Arc::new(std::sync::Mutex::new(None));
    shared
        .run
        .inflight
        .lock()
        .unwrap()
        .insert("tg42".into(), entry(&next));
    drop(old_slot);
    let map = shared.run.inflight.lock().unwrap();
    let kept = map.get("tg42").expect("the next turn keeps its entry");
    assert!(std::sync::Arc::ptr_eq(&kept.kill, &next));
    drop(map);
    // A late early-release of the old turn leaves it too; its own slot frees it.
    assert!(!shared.release_inflight("tg42", &first));
    drop(InflightSlot {
        shared: shared.clone(),
        key: "tg42".into(),
        kill: next,
    });
    assert!(shared.run.inflight.lock().unwrap().get("tg42").is_none());
}

#[test]
fn fail_claimed_marks_running_task_failed_with_reason() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.db.upsert_task("task-etc", "/etc", None).unwrap();
    shared.db.set_status("task-etc", "running").unwrap();
    fail_claimed(
        &shared.config,
        &shared.db,
        "task-etc",
        &anyhow::anyhow!("/etc is not a git repository"),
    );
    let t = shared.db.get_task("task-etc").unwrap().unwrap();
    assert_eq!(t.status, "failed");
    assert!(
        t.result_text.contains("not a git repository"),
        "{}",
        t.result_text
    );
}

fn shared_with_cli(dir: &std::path::Path, cli: &str) -> std::sync::Arc<Shared> {
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    Shared::from_config(dir.join("c.toml"), cfg).unwrap()
}

/// A stand-in "CLI" in its own process group, so killing its group can
/// never reach the test runner.
fn spawn_sleeper() -> std::process::Child {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap()
}

fn wait_exit(child: &mut std::process::Child, ms: u64) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    while std::time::Instant::now() < end {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// The state `lessons::reflect` is in after its CLI exited and before it
/// records the outcome: the hidden reflect task `running`, its run open with
/// a gone PID, and no in-flight entry (reflect runs never have one).
fn open_reflect_run_with_exited_cli(db: &Db, key: &str) -> i64 {
    let rkey = crate::lessons::reflect_key(key);
    db.upsert_task_spec(
        &rkey,
        "",
        None,
        Some("none"),
        Some("text"),
        None,
        Some("cli"),
    )
    .unwrap();
    db.set_task_role(&rkey, crate::lessons::REFLECT_ROLE)
        .unwrap();
    db.set_status(&rkey, "running").unwrap();
    let run = db.start_run(&rkey, "claude", "m").unwrap();
    let mut child = spawn_sleeper();
    db.set_run_pid(run, child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    run
}

/// #605: reconcile ran between the reflect CLI's exit and `reflect`
/// recording its outcome. Selfheal reaped the run and re-queued the hidden
/// task with a continue message, so the dispatcher ran it a second time as
/// a normal task (two reflect runs).
#[test]
fn reconcile_leaves_a_live_reflect_run_to_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let run = open_reflect_run_with_exited_cli(&shared.db, "work-605");
    let rkey = crate::lessons::reflect_key("work-605");

    reconcile(&shared).unwrap();

    let t = shared.db.get_task(&rkey).unwrap().unwrap();
    assert_eq!(t.status, "running", "{}", t.result_text);
    assert!(t.result_text.is_empty(), "{}", t.result_text);
    assert!(shared.db.pending_messages(&rkey).unwrap().is_empty());
    assert!(!shared.db.runnable_keys().unwrap().contains(&rkey));
    assert_eq!(shared.db.open_run_for_task(&rkey).unwrap(), Some(run));
    // `reflect` then records its own outcome: one run, nothing to dispatch.
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    shared.db.set_status(&rkey, "done").unwrap();
    reconcile(&shared).unwrap();
    let runs = shared.db.list_runs(Some(&rkey)).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome.as_deref(), Some("success"));
    assert_eq!(shared.db.get_task(&rkey).unwrap().unwrap().status, "done");
}

/// #605: a reflect row queued with a pending message (selfheal did this
/// before the fix) is never claimed and run by the dispatcher as a task.
#[tokio::test]
async fn dispatch_never_runs_a_queued_reflect_task() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let rkey = crate::lessons::reflect_key("work-607");
    shared.db.upsert_task(&rkey, "/etc", None).unwrap();
    shared
        .db
        .set_task_role(&rkey, crate::lessons::REFLECT_ROLE)
        .unwrap();
    shared.db.set_status(&rkey, "queued").unwrap();
    shared
        .db
        .enqueue_message(&rkey, crate::prompt::REAP_CONTINUE, "selfheal")
        .unwrap();
    assert!(shared.db.runnable_keys().unwrap().contains(&rkey));

    dispatch_available(&shared).await.unwrap();

    assert_eq!(shared.db.get_task(&rkey).unwrap().unwrap().status, "queued");
    assert!(!crate::util::lock_or_recover(&shared.run.inflight).contains_key(&rkey));
    assert!(shared.db.list_runs(Some(&rkey)).unwrap().is_empty());
    assert_eq!(shared.db.pending_messages(&rkey).unwrap().len(), 1);
}

/// A reflect run left open by a dead `atr serve` is failed, never re-queued
/// by selfheal or restart recovery: the dispatcher must not run it (#605).
#[test]
fn a_dead_owners_reflect_run_is_failed_not_requeued() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let run = open_reflect_run_with_exited_cli(&shared.db, "work-606");
    let rkey = crate::lessons::reflect_key("work-606");
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner(&rkey, None).unwrap();
    // A reflect row the dispatcher wrongly ran before this fix has a
    // worktree, which is what restart recovery needs to resume a task.
    let wt = dir.path().join("reflect-wt");
    std::fs::create_dir_all(&wt).unwrap();
    shared
        .db
        .set_worktree(&rkey, &wt.display().to_string())
        .unwrap();

    assert_eq!(recover_restart_orphans(&shared).unwrap(), 0);
    assert!(reconcile(&shared).unwrap() >= 1);

    let t = shared.db.get_task(&rkey).unwrap().unwrap();
    assert_eq!(t.status, "failed", "{}", t.result_text);
    assert!(shared.db.pending_messages(&rkey).unwrap().is_empty());
    assert!(!shared.db.runnable_keys().unwrap().contains(&rkey));
    let runs = shared.db.list_runs(Some(&rkey)).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome.as_deref(), Some("failed"));
}

#[test]
fn reap_orphans_at_start_kills_left_over_cli_and_selfheal_requeues() {
    // Regression (#5 item 5): serve was SIGKILLed while a CLI ran in its
    // own process group; the task stayed `running` forever.
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/bin/sleep");
    let mut child = spawn_sleeper();
    shared.db.upsert_task("task-left", "/etc", None).unwrap();
    shared.db.set_status("task-left", "running").unwrap();
    let run = shared.db.start_run("task-left", "claude", "").unwrap();
    shared.db.set_run_pid(run, child.id()).unwrap();
    // Previous serve is gone: clear the test-process owner stamp so this
    // looks like a leftover CLI after SIGKILL of serve.
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner("task-left", None).unwrap();

    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 1);
    assert!(wait_exit(&mut child, 5000), "orphaned CLI must be killed");
    assert!(reconcile(&shared).unwrap() >= 1);
    let t = shared.db.get_task("task-left").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(
        t.result_text.contains("re-queued once") || t.result_text.contains("orphaned"),
        "{}",
        t.result_text
    );
    assert!(shared.db.open_runs().unwrap().is_empty());
}

#[test]
fn reap_orphans_at_start_leaves_unrelated_or_inflight_pids_alone() {
    // A reused PID (start token mismatch) must never be killed, and neither
    // may a run this serve is still tracking.
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/bin/sleep");
    let mut child = spawn_sleeper();
    shared.db.upsert_task("task-reused", "/etc", None).unwrap();
    let run = shared.db.start_run("task-reused", "claude", "").unwrap();
    shared
        .db
        .set_run_pid_with_token(run, child.id(), Some("stale-start-token"))
        .unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner("task-reused", None).unwrap();
    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 0);
    assert!(child.try_wait().unwrap().is_none(), "unrelated PID killed");

    let dir2 = tempfile::tempdir().unwrap();
    let shared2 = shared_with_cli(dir2.path(), "/bin/sleep");
    shared2.db.upsert_task("task-live", "/etc", None).unwrap();
    let run2 = shared2.db.start_run("task-live", "claude", "").unwrap();
    shared2.db.set_run_pid(run2, child.id()).unwrap();
    crate::util::lock_or_recover(&shared2.run.inflight).insert(
        "task-live".into(),
        InFlight {
            provider: "claude".into(),
            pid: child.id(),
            run_id: run2,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    assert_eq!(reap_orphans_at_start(&shared2.db, &shared2.run).unwrap(), 0);
    assert_eq!(reconcile(&shared2).unwrap(), 0);
    assert!(child.try_wait().unwrap().is_none(), "in-flight CLI killed");
    let _ = child.kill();
    let _ = child.wait();
}

/// Spawn an unrelated process in its own process group whose command line
/// mentions `claude` (the provider CLI name). Used to prove orphan cleanup
/// trusts the OS start token rather than substring `ps` matching (#556).
/// Cleans up its whole process group on drop.
struct UnrelatedGroup(std::process::Child);

impl UnrelatedGroup {
    fn id(&self) -> u32 {
        self.0.id()
    }
    fn is_alive(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }
    fn stop(&mut self) {
        crate::runner::terminate_tree_now(self.0.id());
        let _ = self.0.wait();
    }
}

impl Drop for UnrelatedGroup {
    fn drop(&mut self) {
        crate::runner::terminate_tree_now(self.0.id());
        let _ = self.0.wait();
    }
}

fn spawn_unrelated_mentioning_claude() -> UnrelatedGroup {
    use std::os::unix::process::CommandExt;
    UnrelatedGroup(
        std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 60; true", "claude"])
            .process_group(0)
            .spawn()
            .unwrap(),
    )
}

#[test]
fn reap_orphans_at_start_matches_by_start_token_not_cli_name() {
    // Provider CLI name in config does not match `sleep`, yet the recorded
    // start token matches the live orphaned child: reap kills it by token.
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/usr/local/bin/claude");
    let mut child = spawn_sleeper();
    shared.db.upsert_task("task-match", "/etc", None).unwrap();
    shared.db.set_status("task-match", "running").unwrap();
    let run = shared.db.start_run("task-match", "claude", "").unwrap();
    shared.db.set_run_pid(run, child.id()).unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner("task-match", None).unwrap();

    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 1);
    assert!(
        wait_exit(&mut child, 5000),
        "matching-token CLI must be killed"
    );
}

#[test]
fn reused_pid_mentioning_claude_is_not_killed_and_task_is_not_wedged() {
    // Regression (#556): PID reuse by an unrelated process whose command line
    // contains `claude` must neither tree-kill that process nor wedge the
    // task in `running` forever.
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/usr/local/bin/claude");
    shared.config.write().selfheal.enabled = false;
    let mut unrelated = spawn_unrelated_mentioning_claude();
    shared.db.upsert_task("task-reused", "/etc", None).unwrap();
    shared.db.set_status("task-reused", "running").unwrap();
    let run = shared.db.start_run("task-reused", "claude", "").unwrap();
    shared
        .db
        .set_run_pid_with_token(run, unrelated.id(), Some("old-process-start-token"))
        .unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner("task-reused", None).unwrap();

    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 0);
    assert!(
        unrelated.is_alive(),
        "unrelated process mentioning claude must not be killed"
    );

    // Reconcile treats the mismatched token as gone and fails the run/task.
    assert!(reconcile(&shared).unwrap() >= 1);
    let t = shared.db.get_task("task-reused").unwrap().unwrap();
    assert_eq!(t.status, "failed", "reused PID must not wedge task running");
    assert!(shared.db.open_runs().unwrap().is_empty());
    assert!(
        unrelated.is_alive(),
        "reconcile must not kill unrelated process"
    );

    // With restart.resume enabled and a worktree present, recover_restart_orphans
    // sees the reused PID as gone and resumes without killing the unrelated process.
    let wt = dir.path().join("wt-reused");
    std::fs::create_dir_all(&wt).unwrap();
    shared
        .db
        .upsert_task("task-reused-resume", "/etc", None)
        .unwrap();
    shared
        .db
        .set_status("task-reused-resume", "running")
        .unwrap();
    shared
        .db
        .set_worktree("task-reused-resume", &wt.display().to_string())
        .unwrap();
    let run2 = shared
        .db
        .start_run("task-reused-resume", "claude", "")
        .unwrap();
    shared
        .db
        .set_run_pid_with_token(run2, unrelated.id(), Some("old-process-start-token"))
        .unwrap();
    shared.db.set_run_owner(run2, None).unwrap();
    shared
        .db
        .set_task_owner("task-reused-resume", None)
        .unwrap();
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
    assert_eq!(
        shared
            .db
            .get_task("task-reused-resume")
            .unwrap()
            .unwrap()
            .status,
        "queued"
    );
    assert!(unrelated.is_alive());

    // Force-cancel across processes must not tree-kill on a mismatched token either.
    shared
        .db
        .upsert_task("task-reused-cancel", "/etc", None)
        .unwrap();
    shared
        .db
        .set_status("task-reused-cancel", "running")
        .unwrap();
    let run3 = shared
        .db
        .start_run("task-reused-cancel", "claude", "")
        .unwrap();
    shared
        .db
        .set_run_pid_with_token(run3, unrelated.id(), Some("old-process-start-token"))
        .unwrap();
    shared.cancel("task-reused-cancel", true).unwrap();
    assert!(
        unrelated.is_alive(),
        "force-cancel must not kill reused PID"
    );
    assert_eq!(
        shared
            .db
            .get_task("task-reused-cancel")
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
    assert!(shared
        .db
        .open_run_for_task("task-reused-cancel")
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn missing_pid_start_token_keeps_worktree_until_process_exits() {
    // Migrated legacy row (`pid` set, `pid_started` NULL) whose PID is alive:
    // identity is unknown, so atr must never tree-kill on a bare PID match,
    // and must not let go of the worktree either. The run stays open, the
    // task is parked in `needs_attention`, nothing is dispatched, and the
    // tree stays blocked until the process exits (#556).
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/usr/local/bin/claude");
    let wt = dir.path().join("wt-legacy");
    std::fs::create_dir_all(&wt).unwrap();
    let mut unrelated = spawn_unrelated_mentioning_claude();
    let key = "task-legacy";
    shared.db.upsert_task(key, "/etc", None).unwrap();
    shared.db.set_status(key, "running").unwrap();
    shared
        .db
        .set_worktree(key, &wt.display().to_string())
        .unwrap();
    let run = shared.db.start_run(key, "claude", "").unwrap();
    shared
        .db
        .set_run_pid_with_token(run, unrelated.id(), None)
        .unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner(key, None).unwrap();
    shared.db.enqueue_message(key, "follow-up", "test").unwrap();

    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 0);
    assert!(
        unrelated.is_alive(),
        "missing-token row must never tree-kill on bare PID"
    );
    assert_eq!(
        recover_restart_orphans(&shared).unwrap(),
        0,
        "missing-token row with live PID must not auto-resume"
    );

    reconcile(&shared).unwrap();
    let t = shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "needs_attention");
    assert_eq!(t.result_text, super::reconcile::UNVERIFIED_RUN_PARKED);
    assert_eq!(shared.db.open_run_for_task(key).unwrap(), Some(run));
    assert!(unrelated.is_alive(), "reconcile must not kill it");

    // The pending message is not dispatched, and the tree stays taken.
    assert!(!shared.db.runnable_keys().unwrap().iter().any(|k| k == key));
    super::dispatch::dispatch_key(&shared, key).await.unwrap();
    assert_eq!(shared.db.list_runs(Some(key)).unwrap().len(), 1);
    assert_eq!(shared.db.pending_messages(key).unwrap().len(), 1);
    assert_eq!(
        shared.db.get_task(key).unwrap().unwrap().status,
        "needs_attention"
    );
    assert_eq!(
        shared
            .db
            .worktree_blocked_by(&wt, "task-other", &[])
            .unwrap()
            .as_deref(),
        Some(key)
    );

    // Force-cancel refuses: it can neither kill the bare PID nor free the tree.
    assert!(shared.cancel(key, true).is_err());
    assert!(
        unrelated.is_alive(),
        "force-cancel must never kill bare PID without start token"
    );
    assert_eq!(shared.db.open_run_for_task(key).unwrap(), Some(run));
    assert_eq!(
        shared
            .db
            .worktree_blocked_by(&wt, "task-other", &[])
            .unwrap()
            .as_deref(),
        Some(key)
    );

    // Once the process exits, the run is reclaimed and the message re-queued.
    unrelated.stop();
    reconcile(&shared).unwrap();
    let t = shared.db.get_task(key).unwrap().unwrap();
    assert!(shared.db.open_run_for_task(key).unwrap().is_none());
    assert_eq!(t.status, "queued", "{}", t.result_text);
    assert_ne!(t.result_text, super::reconcile::UNVERIFIED_RUN_PARKED);
    assert_eq!(
        shared
            .db
            .worktree_blocked_by(&wt, "task-other", &[])
            .unwrap(),
        None
    );
}

#[test]
fn reap_orphans_at_start_spares_live_tui_owner() {
    // Serve restart must not kill a CLI owned by a live TUI / ask process.
    let dir = tempfile::tempdir().unwrap();
    let tui = shared_with_cli(dir.path(), "/bin/sleep");
    let mut child = spawn_sleeper();
    tui.db.upsert_task("cli-default", "/etc", None).unwrap();
    tui.db.set_status("cli-default", "running").unwrap();
    let run = tui.db.start_run("cli-default", "claude", "").unwrap();
    tui.db.set_run_pid(run, child.id()).unwrap();
    assert!(tui.db.list_runs(Some("cli-default")).unwrap()[0].owner_alive());

    let serve = Shared::from_config(dir.path().join("c.toml"), tui.config.snapshot()).unwrap();
    assert!(
        crate::util::lock_or_recover(&serve.run.inflight).is_empty(),
        "new serve process has empty inflight"
    );
    assert_eq!(reap_orphans_at_start(&serve.db, &serve.run).unwrap(), 0);
    assert!(
        child.try_wait().unwrap().is_none(),
        "live TUI CLI must not be killed"
    );
    assert_eq!(reconcile(&serve).unwrap(), 0);
    let t = serve.db.get_task("cli-default").unwrap().unwrap();
    assert_eq!(t.status, "running");
    assert!(serve.db.open_run_for_task("cli-default").unwrap().is_some());
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn reap_orphans_at_start_still_reaps_dead_owner() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/bin/sleep");
    let mut child = spawn_sleeper();
    shared.db.upsert_task("cli-dead", "/etc", None).unwrap();
    shared.db.set_status("cli-dead", "running").unwrap();
    let run = shared.db.start_run("cli-dead", "claude", "").unwrap();
    shared.db.set_run_pid(run, child.id()).unwrap();
    shared
        .db
        .set_run_owner(
            run,
            Some(&crate::owner::OwnerId {
                pid: 1_999_999_999,
                started: "1".into(),
            }),
        )
        .unwrap();
    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 1);
    assert!(wait_exit(&mut child, 5000), "dead-owner CLI must be killed");
}

fn live_owner_child(child: &std::process::Child) -> crate::owner::OwnerId {
    let pid = i64::from(child.id());
    crate::owner::OwnerId {
        pid,
        started: crate::owner::process_start_token(pid).expect("child start token"),
    }
}

#[test]
fn reconcile_spares_live_tui_run_without_cli_pid() {
    // Window between start_run and set_run_pid: serve must not mark failed.
    // TUI is a different live process (a sleeper), not this test binary.
    let dir = tempfile::tempdir().unwrap();
    let mut tui_proc = spawn_sleeper();
    let tui_owner = live_owner_child(&tui_proc);
    let tui = shared_for_reconcile(dir.path());
    tui.db.upsert_task("cli-default", "/etc", None).unwrap();
    tui.db.set_status("cli-default", "running").unwrap();
    let run = tui.db.start_run("cli-default", "grok", "m").unwrap();
    tui.db.set_run_owner(run, Some(&tui_owner)).unwrap();
    tui.db
        .set_task_owner("cli-default", Some(&tui_owner))
        .unwrap();
    assert!(tui.db.list_runs(Some("cli-default")).unwrap()[0].owner_alive());

    let serve = Shared::from_config(dir.path().join("c.toml"), tui.config.snapshot()).unwrap();
    assert!(!reclaim_dead_open_run(&serve, "cli-default").unwrap());
    assert_eq!(reconcile(&serve).unwrap(), 0);
    assert_eq!(
        serve.db.get_task("cli-default").unwrap().unwrap().status,
        "running"
    );
    assert!(serve.db.open_run_for_task("cli-default").unwrap().is_some());
    let _ = tui_proc.kill();
    let _ = tui_proc.wait();
}

#[test]
fn reconcile_spares_running_tui_task_with_live_owner_no_run() {
    // Window between claim_task and start_run.
    let dir = tempfile::tempdir().unwrap();
    let mut tui_proc = spawn_sleeper();
    let tui_owner = live_owner_child(&tui_proc);
    let tui = shared_for_reconcile(dir.path());
    tui.db.upsert_task("cli-work", "/etc", None).unwrap();
    tui.db.set_status("cli-work", "queued").unwrap();
    assert!(tui.db.claim_task("cli-work").unwrap());
    tui.db.set_task_owner("cli-work", Some(&tui_owner)).unwrap();
    assert!(tui.db.task_owner_alive("cli-work").unwrap());
    assert!(tui.db.open_run_for_task("cli-work").unwrap().is_none());

    let serve = Shared::from_config(dir.path().join("c.toml"), tui.config.snapshot()).unwrap();
    assert_eq!(reconcile(&serve).unwrap(), 0);
    assert_eq!(
        serve.db.get_task("cli-work").unwrap().unwrap().status,
        "running"
    );
    let _ = tui_proc.kill();
    let _ = tui_proc.wait();
}

#[test]
fn reconcile_leaves_held_and_retry_for_live_owner() {
    let dir = tempfile::tempdir().unwrap();
    let mut tui_proc = spawn_sleeper();
    let tui_owner = live_owner_child(&tui_proc);
    let tui = shared_for_reconcile(dir.path());

    tui.db.upsert_task("held-1", "/etc", None).unwrap();
    tui.db.set_status("held-1", "held").unwrap();
    tui.db.set_hold("held-1", "after b failed", true).unwrap();
    tui.db.enqueue_message("held-1", "go", "cli").unwrap();
    let run = tui.db.start_run("held-1", "claude", "").unwrap();
    tui.db.set_run_owner(run, Some(&tui_owner)).unwrap();
    tui.db.set_task_owner("held-1", Some(&tui_owner)).unwrap();

    tui.db.upsert_task("retry-1", "/etc", None).unwrap();
    tui.db
        .set_retry("retry-1", 1, Some("2099-01-01T00:00:00.000Z"), "overloaded")
        .unwrap();
    tui.db.enqueue_message("retry-1", "go", "cli").unwrap();
    tui.db.set_task_owner("retry-1", Some(&tui_owner)).unwrap();

    let serve = Shared::from_config(dir.path().join("c.toml"), tui.config.snapshot()).unwrap();
    assert_eq!(reap_orphans_at_start(&serve.db, &serve.run).unwrap(), 0);
    assert_eq!(reconcile(&serve).unwrap(), 0);
    let held = serve.db.get_task("held-1").unwrap().unwrap();
    assert_eq!(held.status, "held");
    assert_eq!(held.hold_reason, "after b failed");
    assert!(serve.db.open_run_for_task("held-1").unwrap().is_some());
    assert!(!requeue_if_pending(&serve.db, &serve.run, "held-1").unwrap());
    assert_eq!(serve.db.get_task("held-1").unwrap().unwrap().status, "held");
    let retry = serve.db.get_task("retry-1").unwrap().unwrap();
    assert_eq!(retry.status, "queued");
    assert_eq!(retry.retry_attempt, 1);
    assert_eq!(retry.retry_reason, "overloaded");
    let _ = tui_proc.kill();
    let _ = tui_proc.wait();
}

#[test]
fn reconcile_still_fails_when_tui_owner_is_dead() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.db.upsert_task("cli-gone", "/etc", None).unwrap();
    shared.db.set_status("cli-gone", "running").unwrap();
    let run = shared.db.start_run("cli-gone", "claude", "m").unwrap();
    shared
        .db
        .set_run_owner(
            run,
            Some(&crate::owner::OwnerId {
                pid: 1_999_999_999,
                started: "1".into(),
            }),
        )
        .unwrap();
    shared
        .db
        .set_task_owner(
            "cli-gone",
            Some(&crate::owner::OwnerId {
                pid: 1_999_999_999,
                started: "1".into(),
            }),
        )
        .unwrap();
    assert!(reclaim_dead_open_run(&shared, "cli-gone").unwrap());
    let t = shared.db.get_task("cli-gone").unwrap().unwrap();
    assert_eq!(t.status, "failed");
    assert!(
        t.result_text.contains("orphaned") || t.result_text.contains("process gone"),
        "{}",
        t.result_text
    );
}

#[test]
fn unavailable_counts_live_foreign_owner_runs() {
    let dir = tempfile::tempdir().unwrap();
    let tui = shared_with_cli(dir.path(), existing_true_cli());
    tui.db.upsert_task("cli-default", "/etc", None).unwrap();
    tui.db.start_run("cli-default", "claude", "").unwrap();
    let serve = Shared::from_config(dir.path().join("c.toml"), tui.config.snapshot()).unwrap();
    let cfg = serve.config.snapshot();
    let p = cfg.provider("claude").unwrap();
    let clock = crate::clock::Clock::system();
    let inflight = HashMap::new();
    assert_eq!(
        unavailable(&cfg, p, &serve.db, &inflight, false, &clock).unwrap(),
        Some("full"),
        "a live TUI run must fill max_parallel=1 for serve"
    );
}

#[test]
fn chat_runs_never_take_a_provider_slot_from_real_work() {
    // #400: a live Telegram or Slack assistant run does not count
    // toward max_parallel, in process or in the db.
    let dir = tempfile::tempdir().unwrap();
    let serve = shared_with_cli(dir.path(), existing_true_cli());
    for key in ["tg42", "sl_C1_t1-2"] {
        serve.db.upsert_task(key, "/etc", None).unwrap();
        serve.db.start_run(key, "claude", "").unwrap();
    }
    // Status shows the same count: chat runs are not in `inflight`.
    let status = serve.status_json();
    let claude = status["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "claude")
        .unwrap();
    assert_eq!(claude["inflight"], 0, "{claude}");
    let cfg = serve.config.snapshot();
    let p = cfg.provider("claude").unwrap();
    let clock = crate::clock::Clock::system();
    let mut inflight = HashMap::new();
    inflight.insert(
        "tg42".to_string(),
        InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: 1,
            kill: Arc::new(Mutex::new(None)),
            shadow: false,
        },
    );
    assert_eq!(
        unavailable(&cfg, p, &serve.db, &inflight, false, &clock).unwrap(),
        None,
        "max_parallel=1 is still free for a real task"
    );
    // The db-side cap check agrees: a worker run starts.
    serve.db.upsert_task("demo-1", "/etc", None).unwrap();
    assert!(serve
        .db
        .try_start_run("demo-1", "claude", "", 1)
        .unwrap()
        .is_some());
    // And a real run does fill it.
    assert_eq!(
        unavailable(&cfg, p, &serve.db, &inflight, false, &clock).unwrap(),
        Some("full")
    );
}

#[test]
fn reconcile_fails_open_run_whose_pid_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_with_cli(dir.path(), "/bin/sleep");
    let mut child = spawn_sleeper();
    let pid = child.id();
    child.kill().unwrap();
    child.wait().unwrap();
    shared.db.upsert_task("task-gone", "/etc", None).unwrap();
    shared.db.set_status("task-gone", "running").unwrap();
    let run = shared.db.start_run("task-gone", "claude", "").unwrap();
    shared.db.set_run_pid(run, pid).unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner("task-gone", None).unwrap();
    assert!(reconcile(&shared).unwrap() >= 1);
    let t = shared.db.get_task("task-gone").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(
        t.result_text.contains("re-queued once") || t.result_text.contains("process gone"),
        "{}",
        t.result_text
    );
    let runs = shared.db.list_runs(Some("task-gone")).unwrap();
    assert_eq!(
        runs.iter()
            .find(|r| r.id == run)
            .unwrap()
            .outcome
            .as_deref(),
        Some("reaped")
    );
}

#[test]
fn reconcile_reaps_orphaned_running_task_without_run() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.db.upsert_task("task-orphan", "/etc", None).unwrap();
    shared.db.set_status("task-orphan", "running").unwrap();
    shared.db.set_task_owner("task-orphan", None).unwrap();
    let n = reconcile(&shared).unwrap();
    assert!(n >= 1, "expected to reap orphaned running task");
    let t = shared.db.get_task("task-orphan").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(
        t.result_text.contains("re-queued once")
            || t.result_text.contains("orphaned")
            || t.result_text.contains("setup"),
        "{}",
        t.result_text
    );
}

fn orphaned_running_with_worktree(db: &Db, key: &str, worktree: &std::path::Path) -> i64 {
    std::fs::create_dir_all(worktree).unwrap();
    db.upsert_task(key, "/etc", None).unwrap();
    db.set_status(key, "running").unwrap();
    db.set_worktree(key, &worktree.display().to_string())
        .unwrap();
    let run = db.start_run(key, "claude", "").unwrap();
    db.set_run_pid(run, 1_999_999_999).unwrap();
    db.set_run_owner(run, None).unwrap();
    db.set_task_owner(key, None).unwrap();
    run
}

#[test]
fn recover_restart_orphans_resumes_once_with_note() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let wt = dir.path().join("wt");
    let run = orphaned_running_with_worktree(&shared.db, "task-resume", &wt);

    assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
    assert_eq!(reconcile(&shared).unwrap(), 0);
    let t = shared.db.get_task("task-resume").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(
        t.result_text.contains("atr restart") && t.result_text.contains("resuming"),
        "{}",
        t.result_text
    );
    let pending = shared.db.pending_messages("task-resume").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].body, prompt::RESTART_CONTINUE);
    assert_eq!(pending[0].source, "restart");
    let runs = shared.db.list_runs(Some("task-resume")).unwrap();
    let finished = runs.iter().find(|r| r.id == run).unwrap();
    assert_eq!(finished.outcome.as_deref(), Some("restarted"));
    assert_eq!(
        prompt::turn_preamble(finished.outcome.as_deref()),
        Some(prompt::RESTART_PREAMBLE)
    );
    assert!(prompt::RESTART_PREAMBLE.contains("atr restart"));
    assert!(prompt::RESTART_PREAMBLE.contains("git push"));
}

/// #379: the CLI of a killed `atr serve` dies of its broken pipe on its
/// own. Until it is collected `kill -0` still finds it and `ps` may no
/// longer name its command. The next start must neither take it for an
/// unrelated live process nor leave the task: it resumes it.
#[test]
fn a_cli_that_exited_but_is_not_collected_yet_is_resumed_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let wt = dir.path().join("wt");
    let run = orphaned_running_with_worktree(&shared.db, "task-zombie", &wt);
    let mut child = std::process::Command::new("sleep")
        .arg("120")
        .spawn()
        .unwrap();
    let pid = i64::from(child.id());
    shared.db.set_run_pid(run, child.id()).unwrap();
    child.kill().unwrap();
    // Killed, and not collected by this process (its parent) yet.
    let end = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !reconcile::pid_exited(pid) {
        assert!(std::time::Instant::now() < end, "the child never exited");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(pid_alive(pid), "the test wants an uncollected process");

    assert_eq!(reap_orphans_at_start(&shared.db, &shared.run).unwrap(), 0);
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
    let t = shared.db.get_task("task-zombie").unwrap().unwrap();
    assert_eq!(t.status, "queued", "{}", t.result_text);
    let runs = shared.db.list_runs(Some("task-zombie")).unwrap();
    let finished = runs.iter().find(|r| r.id == run).unwrap();
    assert_eq!(finished.outcome.as_deref(), Some("restarted"));
    child.wait().unwrap();
}

#[test]
fn restart_resume_keeps_its_pool_slot() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let repo = dir.path().join("ios");
    std::fs::create_dir_all(&repo).unwrap();
    let slot0 = worktree::pool_slot_path(dir.path(), &repo, "claude", 0);
    let slot1 = worktree::pool_slot_path(dir.path(), &repo, "claude", 1);
    std::fs::create_dir_all(&slot0).unwrap();
    shared
        .db
        .upsert_task("mhost-299-fa2180dd-ios", &repo.display().to_string(), None)
        .unwrap();
    shared
        .db
        .set_status("mhost-299-fa2180dd-ios", "running")
        .unwrap();
    shared
        .db
        .set_worktree("mhost-299-fa2180dd-ios", &slot0.display().to_string())
        .unwrap();
    let run = shared
        .db
        .start_run("mhost-299-fa2180dd-ios", "claude", "")
        .unwrap();
    shared.db.set_run_pid(run, 1_999_999_999).unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared
        .db
        .set_task_owner("mhost-299-fa2180dd-ios", None)
        .unwrap();

    assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
    let resumed = shared
        .db
        .get_task("mhost-299-fa2180dd-ios")
        .unwrap()
        .unwrap();
    assert_eq!(resumed.status, "queued");

    shared
        .db
        .upsert_task("mhost-282-05f5f64e-ios", &repo.display().to_string(), None)
        .unwrap();
    shared
        .db
        .set_status("mhost-282-05f5f64e-ios", "running")
        .unwrap();
    let other = prepare_pool_slot(
        &shared.db,
        dir.path(),
        &repo,
        "claude",
        "mhost-282-05f5f64e-ios",
        None,
        2,
        &[],
    )
    .unwrap();
    let (slot, dest) = other.expect("second task gets the free slot");
    assert_eq!(slot, 1);
    assert_eq!(dest, slot1);

    let again = prepare_pool_slot(
        &shared.db,
        dir.path(),
        &repo,
        "claude",
        "mhost-299-fa2180dd-ios",
        Some(&slot0),
        2,
        &[],
    )
    .unwrap();
    let (slot, dest) = again.expect("resumed task keeps claude-0");
    assert_eq!(slot, 0);
    assert_eq!(dest, slot0);
}

#[test]
fn prepare_pool_slot_refuses_tree_another_live_task_owns() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let repo = dir.path().join("ios");
    std::fs::create_dir_all(&repo).unwrap();
    let slot0 = worktree::pool_slot_path(dir.path(), &repo, "claude", 0);
    shared
        .db
        .upsert_task("mhost-299-fa2180dd-ios", &repo.display().to_string(), None)
        .unwrap();
    shared
        .db
        .set_status("mhost-299-fa2180dd-ios", "running")
        .unwrap();
    shared
        .db
        .set_worktree("mhost-299-fa2180dd-ios", &slot0.display().to_string())
        .unwrap();
    shared
        .db
        .upsert_task("mhost-282-05f5f64e-ios", &repo.display().to_string(), None)
        .unwrap();
    shared
        .db
        .set_status("mhost-282-05f5f64e-ios", "running")
        .unwrap();
    shared
        .db
        .set_worktree("mhost-282-05f5f64e-ios", &slot0.display().to_string())
        .unwrap();
    assert_eq!(
        prepare_pool_slot(
            &shared.db,
            dir.path(),
            &repo,
            "claude",
            "mhost-282-05f5f64e-ios",
            Some(&slot0),
            2,
            &[],
        )
        .unwrap()
        .map(|(slot, _)| slot),
        Some(1),
        "B must not be handed the worktree A is running in"
    );
    let owner = shared
        .db
        .worktree_blocked_by(&slot0, "mhost-282-05f5f64e-ios", &[])
        .unwrap();
    assert_eq!(owner.as_deref(), Some("mhost-299-fa2180dd-ios"));
}

#[test]
fn recover_restart_orphans_second_restart_or_missing_worktree_or_prepare_fails() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let wt = dir.path().join("wt");
    orphaned_running_with_worktree(&shared.db, "task-again", &wt);
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);

    // The resumed turn is now in flight and serve dies again.
    shared.db.set_status("task-again", "running").unwrap();
    let run2 = shared.db.start_run("task-again", "claude", "").unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages("task-again")
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run2).unwrap();
    shared.db.set_run_pid(run2, 1_999_999_998).unwrap();
    shared.db.set_run_owner(run2, None).unwrap();
    shared.db.set_task_owner("task-again", None).unwrap();
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 0);
    assert!(reconcile(&shared).unwrap() >= 1);
    let t = shared.db.get_task("task-again").unwrap().unwrap();
    assert_eq!(t.status, "needs_attention");
    assert!(
        t.result_text.contains("after one automatic re-queue")
            || t.result_text.contains("orphaned")
            || t.result_text.contains("process gone"),
        "{}",
        t.result_text
    );

    let miss_dir = dir.path().join("miss");
    std::fs::create_dir_all(&miss_dir).unwrap();
    let missing = shared_for_reconcile(&miss_dir);
    missing
        .db
        .upsert_task("task-gone-wt", "/etc", None)
        .unwrap();
    missing.db.set_status("task-gone-wt", "running").unwrap();
    missing
        .db
        .set_worktree("task-gone-wt", "/no/such/worktree")
        .unwrap();
    let run = missing.db.start_run("task-gone-wt", "claude", "").unwrap();
    missing.db.set_run_pid(run, 1_999_999_997).unwrap();
    missing.db.set_run_owner(run, None).unwrap();
    missing.db.set_task_owner("task-gone-wt", None).unwrap();
    assert_eq!(recover_restart_orphans(&missing).unwrap(), 0);
    assert!(reconcile(&missing).unwrap() >= 1);
    let t = missing.db.get_task("task-gone-wt").unwrap().unwrap();
    assert_eq!(t.status, "needs_attention");
    assert!(
        t.result_text.contains("worktree missing") || t.result_text.contains("orphaned"),
        "{}",
        t.result_text
    );

    let prep_dir = dir.path().join("prep");
    std::fs::create_dir_all(&prep_dir).unwrap();
    let prep = shared_for_reconcile(&prep_dir);
    let prep_wt = dir.path().join("prep-wt");
    std::fs::create_dir_all(&prep_wt).unwrap();
    prep.db.upsert_task("task-prep", "/etc", None).unwrap();
    prep.db.set_status("task-prep", "running").unwrap();
    prep.db
        .set_worktree("task-prep", &prep_wt.display().to_string())
        .unwrap();
    prep.db.set_task_owner("task-prep", None).unwrap();
    assert_eq!(recover_restart_orphans(&prep).unwrap(), 0);
    assert!(reconcile(&prep).unwrap() >= 1);
    let t = prep.db.get_task("task-prep").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert!(
        t.result_text.contains("re-queued once")
            || t.result_text.contains("orphaned")
            || t.result_text.contains("setup"),
        "{}",
        t.result_text
    );
}

#[test]
fn recover_restart_orphans_respects_config_off_and_held() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.config.write().restart.resume = false;
    let wt = dir.path().join("wt");
    orphaned_running_with_worktree(&shared.db, "task-off", &wt);
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 0);
    assert!(reconcile(&shared).unwrap() >= 1);
    assert_eq!(
        shared.db.get_task("task-off").unwrap().unwrap().status,
        "queued",
        "selfheal still re-queues once when [restart] resume is off"
    );

    let held_dir = dir.path().join("held");
    std::fs::create_dir_all(&held_dir).unwrap();
    let held = shared_for_reconcile(&held_dir);
    let held_wt = dir.path().join("held-wt");
    orphaned_running_with_worktree(&held.db, "held-1", &held_wt);
    held.db.set_status("held-1", "held").unwrap();
    held.db.set_hold("held-1", "after b failed", true).unwrap();
    assert_eq!(held.db.get_task("held-1").unwrap().unwrap().status, "held");
    assert_eq!(recover_restart_orphans(&held).unwrap(), 0);
    let _ = reconcile(&held).unwrap();
    let t = held.db.get_task("held-1").unwrap().unwrap();
    assert_eq!(t.status, "held");
    assert_eq!(t.hold_reason, "after b failed");
}

#[test]
fn selfheal_reap_off_still_fails_dead_open_run() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.config.write().selfheal.reap = false;
    let wt = dir.path().join("wt");
    orphaned_running_with_worktree(&shared.db, "task-off-heal", &wt);
    assert!(reconcile(&shared).unwrap() >= 1);
    let t = shared.db.get_task("task-off-heal").unwrap().unwrap();
    assert_eq!(t.status, "failed");
    assert!(
        t.result_text.contains("orphaned") || t.result_text.contains("process gone"),
        "{}",
        t.result_text
    );
}

#[test]
fn reclaim_dead_open_run_reclaims_this_process_leftover_without_cli() {
    // A stale open run stamped with this process (crash after start_run,
    // or a test fixture) must not block the next TUI turn.
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.db.upsert_task("cli-default", "", None).unwrap();
    shared.db.set_status("cli-default", "running").unwrap();
    let run = shared.db.start_run("cli-default", "grok", "m").unwrap();
    shared.db.set_run_pid(run, 1_999_999_999).unwrap();
    assert!(reclaim_dead_open_run(&shared, "cli-default").unwrap());
    assert!(shared
        .db
        .open_run_for_task("cli-default")
        .unwrap()
        .is_none());
}

#[test]
fn reclaim_dead_open_run_requeues_pending_without_clobbering_result_text() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    shared.db.upsert_task("cli-default", "", None).unwrap();
    shared.db.set_status("cli-default", "failed").unwrap();
    shared
        .db
        .set_task_result(
            "cli-default",
            "That looks like a stray keystroke — nothing for me to act on. What did you want to do?",
            "",
            None,
        )
        .unwrap();
    let run = shared
        .db
        .start_run("cli-default", "grok", "Available")
        .unwrap();
    shared.db.set_run_pid(run, 1_999_999_999).unwrap();
    shared.db.set_run_owner(run, None).unwrap();
    shared.db.set_task_owner("cli-default", None).unwrap();
    shared
        .db
        .enqueue_message("cli-default", "what can you do for me?", "cli")
        .unwrap();
    assert!(shared
        .db
        .open_run_for_task("cli-default")
        .unwrap()
        .is_some());
    assert!(reclaim_dead_open_run(&shared, "cli-default").unwrap());
    assert!(shared
        .db
        .open_run_for_task("cli-default")
        .unwrap()
        .is_none());
    let t = shared.db.get_task("cli-default").unwrap().unwrap();
    assert!(
        t.result_text.contains("stray keystroke"),
        "do not clobber older success: {}",
        t.result_text
    );
    assert!(requeue_if_pending(&shared.db, &shared.run, "cli-default").unwrap());
    assert_eq!(
        shared.db.get_task("cli-default").unwrap().unwrap().status,
        "queued"
    );
    assert_eq!(shared.db.pending_messages("cli-default").unwrap().len(), 1);
}

#[test]
fn provider_hint_wins_over_config_order() {
    // Regression: `atr add --provider grok` must go to grok even though
    // claude is first in the order and idle.
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("hint-1", "/repo", None).unwrap();
    db.set_provider_hint("hint-1", "grok").unwrap();
    let clock = crate::clock::Clock::system();
    let inflight = HashMap::new();
    let t = db.get_task("hint-1").unwrap().unwrap();
    let picked = pick_provider(&cfg, &db, &inflight, &t, &clock)
        .unwrap()
        .expect("grok");
    assert_eq!(picked.name, "grok");
    // Already tried: falls back to the normal order.
    db.set_tried("hint-1", Some("grok")).unwrap();
    let t = db.get_task("hint-1").unwrap().unwrap();
    let picked = pick_provider(&cfg, &db, &inflight, &t, &clock)
        .unwrap()
        .expect("claude");
    assert_eq!(picked.name, "claude");
    // Unknown hint is ignored rather than stalling the task.
    db.upsert_task("hint-2", "/repo", None).unwrap();
    db.set_provider_hint("hint-2", "nope").unwrap();
    let t = db.get_task("hint-2").unwrap().unwrap();
    let picked = pick_provider(&cfg, &db, &inflight, &t, &clock)
        .unwrap()
        .expect("claude");
    assert_eq!(picked.name, "claude");
}

fn fake_cli(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    crate::test_exec::write_exec(&p, "#!/bin/sh\nexit 0\n");
    p
}

fn needs_cfg(dir: &std::path::Path, desktop_check: &str) -> crate::config::Config {
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
desktop_check = "{check}"
[github]
poll_interval = "60s"
[[provider]]
name = "claude"
kind = "claude"
cli = "{a}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{b}"
capabilities = "browser"
[[provider]]
name = "desk"
kind = "codex"
cli = "{c}"
capabilities = ["browser", "desktop"]
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
        check = desktop_check,
        a = fake_cli(dir, "fake-claude").display(),
        b = fake_cli(dir, "fake-grok").display(),
        c = fake_cli(dir, "fake-codex").display(),
    );
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    crate::config::Config::from_raw(raw).unwrap()
}

fn pick_name(cfg: &crate::config::Config, db: &Db, key: &str) -> Option<String> {
    let t = db.get_task(key).unwrap().unwrap();
    pick_provider(cfg, db, &HashMap::new(), &t, &crate::clock::Clock::system())
        .unwrap()
        .map(|p| p.name)
}

#[test]
fn needs_route_to_capable_providers() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = needs_cfg(dir.path(), "true");
    assert_eq!(cfg.provider("grok").unwrap().capabilities, vec!["browser"]);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("plain", "/repo", None).unwrap();
    assert_eq!(pick_name(&cfg, &db, "plain").as_deref(), Some("claude"));

    db.upsert_task("web", "/repo", None).unwrap();
    db.set_task_needs("web", "browser").unwrap();
    assert_eq!(pick_name(&cfg, &db, "web").as_deref(), Some("grok"));

    // A hint for an incapable provider is ignored.
    db.set_provider_hint("web", "claude").unwrap();
    assert_eq!(pick_name(&cfg, &db, "web").as_deref(), Some("grok"));

    // GitHub `needs:browser` label works without stored needs.
    db.upsert_task("gh", "/repo", None).unwrap();
    db.set_task_labels("gh", "for:atr,needs:browser").unwrap();
    assert_eq!(pick_name(&cfg, &db, "gh").as_deref(), Some("grok"));

    db.upsert_task("gui", "/repo", None).unwrap();
    db.set_task_needs("gui", "desktop").unwrap();
    assert_eq!(pick_name(&cfg, &db, "gui").as_deref(), Some("desk"));

    // No capable provider left: wait instead of using an incapable one.
    db.set_tried("web", Some("grok,desk")).unwrap();
    assert_eq!(pick_name(&cfg, &db, "web"), None);
}

#[test]
fn desktop_tasks_wait_for_unlocked_session() {
    let dir = tempfile::tempdir().unwrap();
    let flag = dir.path().join("session-unlocked");
    // Fake session probe: ready only while the flag file exists.
    let probe = dir.path().join("fake-session");
    {
        crate::test_exec::write_exec(&probe, format!("#!/bin/sh\ntest -e '{}'\n", flag.display()));
    }
    let locked = needs_cfg(dir.path(), &probe.display().to_string());
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("gui", "/repo", None).unwrap();
    db.set_task_needs("gui", "desktop").unwrap();
    db.upsert_task("web", "/repo", None).unwrap();
    db.set_task_needs("web", "browser").unwrap();
    assert_eq!(pick_name(&locked, &db, "gui"), None, "locked: wait");
    // Browser tasks don't need the graphical session.
    assert_eq!(pick_name(&locked, &db, "web").as_deref(), Some("grok"));

    std::fs::write(&flag, "").unwrap();
    // Different command string so the short probe cache is bypassed.
    let unlocked = needs_cfg(dir.path(), &format!("sh {}", probe.display()));
    assert_eq!(pick_name(&unlocked, &db, "gui").as_deref(), Some("desk"));
}

fn model_pin_task(db: &Db, key: &str) -> crate::db::Task {
    db.upsert_task(key, "/repo", None).unwrap();
    db.set_provider_hint(key, "grok").unwrap();
    db.set_model_override(key, "grok-override-9").unwrap();
    db.get_task(key).unwrap().unwrap()
}

fn pick(
    cfg: &Config,
    db: &Db,
    inflight: &HashMap<String, InFlight>,
    t: &crate::db::Task,
) -> Option<String> {
    pick_provider(cfg, db, inflight, t, &crate::clock::Clock::system())
        .unwrap()
        .map(|p| p.name)
}

#[test]
fn model_pin_runs_on_its_provider_ignoring_order_and_stale_state() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let t = model_pin_task(&db, "pin-1");
    let none = HashMap::new();
    assert_eq!(pick(&cfg, &db, &none, &t).as_deref(), Some("grok"));
    assert_eq!(strict_provider(&t), Some("grok"));
    // An older soft run on claude, or a `tried` left by it, changes nothing.
    db.set_provider_session("pin-1", Some("claude"), Some("sid"))
        .unwrap();
    db.set_tried("pin-1", Some("grok")).unwrap();
    let t = db.get_task("pin-1").unwrap().unwrap();
    assert_eq!(pick(&cfg, &db, &none, &t).as_deref(), Some("grok"));
}

#[test]
fn model_pin_waits_while_its_provider_is_busy_cooling_or_degraded() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
    cfg.providers[1].max_parallel = 1;
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let t = model_pin_task(&db, "pin-2");

    let mut busy = HashMap::new();
    busy.insert(
        "other".to_string(),
        InFlight {
            provider: "grok".into(),
            pid: 0,
            run_id: 0,
            kill: Arc::new(Mutex::new(None)),
            shadow: false,
        },
    );
    assert_eq!(
        pick(&cfg, &db, &busy, &t),
        None,
        "claude is free but not allowed"
    );

    let none = HashMap::new();
    let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
    db.set_cooldown("grok", &until).unwrap();
    assert_eq!(pick(&cfg, &db, &none, &t), None);
    // A session on it does not skip the wait.
    db.set_provider_session("pin-2", Some("grok"), Some("sid"))
        .unwrap();
    let t = db.get_task("pin-2").unwrap().unwrap();
    assert_eq!(pick(&cfg, &db, &none, &t), None);
    db.set_cooldown("grok", "2000-01-01T00:00:00Z").unwrap();

    db.set_degraded_until("grok", Some(&until)).unwrap();
    assert_eq!(pick(&cfg, &db, &none, &t), None);
}

#[test]
fn model_pin_reports_why_its_provider_cannot_run() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let t = model_pin_task(&db, "pin-3");
    assert_eq!(strict_pin_unusable(&cfg, &db, &t), None);
    cfg.providers[1].enabled = false;
    assert_eq!(
        strict_pin_unusable(&cfg, &db, &t).as_deref(),
        Some("provider grok is disabled")
    );
    assert_eq!(pick(&cfg, &db, &HashMap::new(), &t), None);
}

#[test]
fn provider_hint_without_a_model_is_not_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    db.upsert_task("soft-1", "/repo", None).unwrap();
    db.set_provider_hint("soft-1", "grok").unwrap();
    let t = db.get_task("soft-1").unwrap().unwrap();
    assert!(!strictly_pinned(&t));
    assert_eq!(strict_provider(&t), None);
    cfg.providers[1].enabled = false;
    assert_eq!(
        pick(&cfg, &db, &HashMap::new(), &t).as_deref(),
        Some("claude")
    );
}

#[test]
fn assistant_stall_leaves_provider_health_untouched() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
        cli = cli,
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    shared.db.upsert_task("tg42", "/repo", None).unwrap();
    shared.db.set_status("tg42", "running").unwrap();
    let run = shared.db.start_run("tg42", "grok", "").unwrap();
    shared.db.enqueue_message("tg42", "hi", "telegram").unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages("tg42")
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run).unwrap();

    let provider = cfg
        .providers
        .iter()
        .find(|p| p.name == "grok")
        .unwrap()
        .clone();
    assert_eq!(
        record_stall(&shared, &cfg, "tg42", &provider, run, true, false).unwrap(),
        StallFollowup::Done
    );
    let (cooling, degraded) = shared.db.provider_blocked("grok").unwrap();
    assert!(
        !cooling && !degraded,
        "assistant stall must not cool or degrade grok"
    );
    let t = shared.db.get_task("tg42").unwrap().unwrap();
    assert_eq!(t.status, "failed");
    assert_eq!(t.stall_retries, 0);

    shared.db.upsert_task("work-1", "/repo", None).unwrap();
    shared.db.set_status("work-1", "running").unwrap();
    let run2 = shared.db.start_run("work-1", "grok", "").unwrap();
    shared.db.enqueue_message("work-1", "do it", "cli").unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages("work-1")
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run2).unwrap();
    assert_eq!(
        record_stall(&shared, &cfg, "work-1", &provider, run2, false, false).unwrap(),
        StallFollowup::Done
    );
    let (_, degraded) = shared.db.provider_blocked("grok").unwrap();
    assert!(degraded, "normal stall still degrades the provider");
    let t = shared.db.get_task("work-1").unwrap().unwrap();
    assert_eq!(t.status, "queued");
}

#[test]
fn cap_messages_are_not_stall_or_hang() {
    let resume = cap_resume_text(
        "mhost-9674b0fc-proof",
        "claude",
        Duration::from_secs(90 * 60),
        1,
        1,
    );
    assert_eq!(
        resume,
        "cap reached mhost-9674b0fc-proof provider=claude after 90m, resuming same session (1/1)"
    );
    assert!(!resume.contains("stalled"));
    assert!(!resume.contains("hang"));
    assert!(!resume.contains("heartbeat"));
    let hang = stall_hang_text("mhost-9674b0fc-proof", "claude");
    assert_eq!(
        hang,
        "stalled mhost-9674b0fc-proof provider=claude (CLI hang / heartbeat)"
    );
    let next = cap_exhausted_next_action(false, true, "claude");
    let exhausted = cap_exhausted_text("mhost-9674b0fc-proof", 1, 1, &next);
    assert_eq!(
        exhausted,
        "cap reached mhost-9674b0fc-proof, same-session retries exhausted (1/1), not overflowing pinned provider=claude; marking needs_attention"
    );
    assert!(!exhausted.contains("stalled"));
    assert!(!exhausted.contains("hang"));
    assert_eq!(
        cap_exhausted_next_action(true, false, "claude"),
        "overflowing to next provider"
    );
}

#[test]
fn cap_exhaust_is_not_a_usage_limit_and_does_not_overflow_pinned() {
    let dir = tempfile::tempdir().unwrap();
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
        cli = cli,
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    shared
        .db
        .upsert_task("mhost-9674b0fc-proof", "/repo", None)
        .unwrap();
    shared
        .db
        .set_provider_hint("mhost-9674b0fc-proof", "claude")
        .unwrap();
    shared
        .db
        .set_status("mhost-9674b0fc-proof", "running")
        .unwrap();
    let run = shared
        .db
        .start_run("mhost-9674b0fc-proof", "claude", "")
        .unwrap();
    shared
        .db
        .enqueue_message("mhost-9674b0fc-proof", "prove it", "cli")
        .unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages("mhost-9674b0fc-proof")
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run).unwrap();
    let provider = cfg
        .providers
        .iter()
        .find(|p| p.name == "claude")
        .unwrap()
        .clone();

    assert_eq!(
        record_cap_hit(
            &shared,
            &cfg,
            "mhost-9674b0fc-proof",
            &provider,
            run,
            false,
            false
        )
        .unwrap(),
        StallFollowup::Done
    );
    let t = shared.db.get_task("mhost-9674b0fc-proof").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert_eq!(t.stall_retries, 1);
    let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
    assert!(!cooling && !degraded, "cap resume must not cool or degrade");

    let run2 = shared
        .db
        .start_run("mhost-9674b0fc-proof", "claude", "")
        .unwrap();
    assert_eq!(
        record_cap_hit(
            &shared,
            &cfg,
            "mhost-9674b0fc-proof",
            &provider,
            run2,
            false,
            false
        )
        .unwrap(),
        StallFollowup::Done
    );
    let t = shared.db.get_task("mhost-9674b0fc-proof").unwrap().unwrap();
    assert_eq!(t.status, "needs_attention");
    let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
    assert!(
        !cooling && !degraded,
        "cap exhaust must not look like a usage limit"
    );
    assert_ne!(
        unavailable(
            &cfg,
            &provider,
            &shared.db,
            &HashMap::new(),
            false,
            &Clock::system()
        )
        .unwrap(),
        Some("limit")
    );
    assert_eq!(
        crate::config::WALL_CLOCK_CAP_REASON,
        "wall_clock_cap",
        "cap skip reason is distinct from limit"
    );
}

#[test]
fn cap_exhaust_overflows_unpinned_without_limit_reason() {
    let dir = tempfile::tempdir().unwrap();
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
        cli = cli,
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    shared.db.upsert_task("free-1", "/repo", None).unwrap();
    shared.db.set_stall_retries("free-1", 1).unwrap();
    shared.db.set_status("free-1", "running").unwrap();
    let run = shared.db.start_run("free-1", "claude", "").unwrap();
    shared.db.enqueue_message("free-1", "go", "cli").unwrap();
    let ids: Vec<i64> = shared
        .db
        .pending_messages("free-1")
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    shared.db.mark_consumed(&ids, run).unwrap();
    let provider = cfg
        .providers
        .iter()
        .find(|p| p.name == "claude")
        .unwrap()
        .clone();
    assert_eq!(
        record_cap_hit(&shared, &cfg, "free-1", &provider, run, false, false).unwrap(),
        StallFollowup::Failover
    );
    let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
    assert!(!cooling && !degraded);
    assert_ne!(
        unavailable(
            &cfg,
            &provider,
            &shared.db,
            &HashMap::new(),
            false,
            &Clock::system()
        )
        .unwrap(),
        Some("limit"),
        "cap overflow must not classify claude as limit"
    );
}

#[test]
fn is_cap_same_session_retry_requires_resumed_cap_run() {
    let mut row = crate::db::RunRow {
        id: 1,
        task_key: "t".into(),
        provider: "claude".into(),
        model: Some("opus".into()),
        pid: None,
        pid_started: None,
        started: String::new(),
        ended: None,
        outcome: Some("run_timeout".into()),
        last_event_at: None,
        exit_code: None,
        session_id: Some("sid-1".into()),
        handoff: None,
        prefix_hash: None,
        owner_pid: None,
        owner_started: None,
        cache_class: None,
        cache_reason: None,
        cache_sig: None,
        cache_idle_secs: None,
    };
    assert!(is_cap_same_session_retry(
        true,
        std::slice::from_ref(&row),
        "claude",
        Some("sid-1")
    ));
    assert!(!is_cap_same_session_retry(
        false,
        std::slice::from_ref(&row),
        "claude",
        Some("sid-1")
    ));
    assert!(!is_cap_same_session_retry(
        true,
        std::slice::from_ref(&row),
        "grok",
        Some("sid-1")
    ));
    assert!(!is_cap_same_session_retry(
        true,
        std::slice::from_ref(&row),
        "claude",
        Some("sid-2")
    ));
    row.outcome = Some("stalled".into());
    assert!(!is_cap_same_session_retry(
        true,
        std::slice::from_ref(&row),
        "claude",
        Some("sid-1")
    ));
}

#[tokio::test]
async fn run_claimed_stops_proof_lane_on_hard_flow_failure() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app-repo");
    crate::worktree::init_sample_repo(&repo).unwrap();
    let qa = dir.path().join("app-qa");
    let run_dir = qa.join("E-356-M1-0bb1067b-android");
    std::fs::create_dir_all(&run_dir).unwrap();
    let lanes = run_dir.join("lanes.txt");
    let flow_log = run_dir.join("flow.log");

    let cli = dir.path().join("fake-claude");
    crate::test_exec::write_exec(
        &cli,
        format!(
            r#"#!/bin/sh
cat >/dev/null
echo '{{"type":"system","subtype":"init","session_id":"s-proof-run"}}'
cat > '{}' <<'EOF'
Unknown Property: visibilityPercentage in qa/e2e/maestro/flows/customer/smoke.yaml
EOF
cat > '{}' <<'EOF'
android drive start 09:57:47Z
android stopped on customer.smoke smoke FAIL rc=1
EOF
i=0
while [ "$i" -lt 200 ]; do
  echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"looping"}}]}} }}'
  sleep 0.05
  i=$((i + 1))
done
"#,
            flow_log.display(),
            lanes.display()
        ),
    );

    let prompt_file = dir.path().join("p.md");
    std::fs::write(&prompt_file, "sys\n").unwrap();
    let cfg_path = dir.path().join("c.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{wt}"
repo_path = "{repo}"
system_prompt_file = "{pf}"
kill_grace = "200ms"
liveness_paths = ["{qa}"]
[cache]
worktree_pool = false
[github]
poll_interval = "60s"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
run_timeout = "60s"
"#,
            db = dir.path().join("s.db").display(),
            wt = dir.path().join("wt").display(),
            repo = repo.display(),
            pf = prompt_file.display(),
            qa = qa.display(),
            cli = cli.display(),
        ),
    )
    .unwrap();
    let cfg = crate::config::load_config(&cfg_path).unwrap();
    let shared = crate::app::Shared::from_config(cfg_path, cfg.clone()).unwrap();
    let key = "app-repo-356-android";
    shared
        .db
        .upsert_task(key, &repo.display().to_string(), Some(356))
        .unwrap();
    shared.db.set_task_labels(key, "proof").unwrap();
    shared.db.set_status(key, "running").unwrap();
    shared.db.enqueue_message(key, "run proof", "cli").unwrap();
    let provider = cfg.provider("claude").unwrap().clone();

    run_claimed_with_proof_timings(
        shared.clone(),
        key.into(),
        provider,
        Duration::from_millis(120),
        Duration::from_millis(40),
    )
    .await
    .unwrap();

    let t = shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "failed", "{t:?}");
    let last_outcome = shared.db.last_run_outcome(key).unwrap();
    assert_eq!(
        last_outcome.as_deref(),
        Some(crate::config::PROOF_HARD_FAIL_OUTCOME)
    );
    assert!(
        t.result_text
            .contains("android stopped on customer.smoke smoke FAIL rc=1"),
        "{}",
        t.result_text
    );
    assert!(
        t.result_text
            .contains("Unknown Property: visibilityPercentage"),
        "{}",
        t.result_text
    );
    let why = crate::status::failing_why(&t.result_text, last_outcome.as_deref());
    assert!(why.contains("android stopped on customer.smoke"), "{why}");
    let (cooling, degraded) = shared.db.provider_blocked("claude").unwrap();
    assert!(!cooling && !degraded, "must not cool or degrade provider");
    assert!(
        shared.db.pending_messages(key).unwrap().is_empty(),
        "must not unconsume/retry"
    );
}

#[tokio::test]
async fn run_claimed_cap_retry_does_not_fail_with_false_tests_modified() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("app-repo");
    crate::worktree::init_sample_repo(&repo).unwrap();
    std::fs::create_dir_all(repo.join("tests")).unwrap();
    std::fs::write(repo.join("tests/check.sh"), "MAIN\n").unwrap();
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let st = crate::util::git_command()
            .current_dir(cwd)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    git(&repo, &["add", "tests/check.sh"]);
    git(&repo, &["commit", "-m", "tests on main"]);
    git(&repo, &["checkout", "-b", "develop"]);
    std::fs::write(repo.join("tests/check.sh"), "DEVELOP\n").unwrap();
    git(&repo, &["add", "tests/check.sh"]);
    git(&repo, &["commit", "-m", "tests on develop"]);

    let cli = dir.path().join("fake-claude");
    crate::test_exec::write_exec(
        &cli,
        r#"#!/bin/sh
cat >/dev/null
echo '{"type":"system","subtype":"init","session_id":"sess-cap-1"}'
echo '{"type":"result","subtype":"success","result":"VERDICT: PASS finished retry","usage":{"input_tokens":10,"output_tokens":5}}'
"#,
    );

    let prompt_file = dir.path().join("p.md");
    std::fs::write(&prompt_file, "sys\n").unwrap();
    let cfg_path = dir.path().join("c.toml");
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
enabled = true
protect_tests = true
commands = ["grep -q '^MAIN$' tests/check.sh"]
[[repo]]
name = "app-repo"
path = "{repo}"
github = "ExampleOrg/app-repo"
base = "develop"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
            // A proof lane asks GitHub about its issue before it starts
            // (#235). This `gh` answers nothing, so the lane starts as before.
            gh = existing_true_cli(),
            db = dir.path().join("s.db").display(),
            wt = dir.path().join("wt").display(),
            repo = repo.display(),
            pf = prompt_file.display(),
            cli = cli.display(),
        ),
    )
    .unwrap();
    let cfg = crate::config::load_config(&cfg_path).unwrap();
    let shared = crate::app::Shared::from_config(cfg_path, cfg.clone()).unwrap();
    let key = "app-repo-356-android";
    let wt = crate::worktree::ensure_worktree(
        &repo,
        &cfg.worktree_root,
        key,
        &cfg.worktree_branch_prefix,
        "main",
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(wt.join("tests/check.sh")).unwrap(),
        "MAIN\n"
    );

    shared
        .db
        .upsert_task(key, &repo.display().to_string(), Some(356))
        .unwrap();
    shared
        .db
        .set_worktree(key, &wt.display().to_string())
        .unwrap();
    shared
        .db
        .set_provider_session(key, Some("claude"), Some("sess-cap-1"))
        .unwrap();
    let run1 = shared.db.start_run(key, "claude", "opus").unwrap();
    shared.db.set_run_session(run1, "sess-cap-1").unwrap();
    shared
        .db
        .finish_run(run1, crate::config::RUN_TIMEOUT_OUTCOME, None)
        .unwrap();
    shared.db.set_stall_retries(key, 1).unwrap();
    shared.db.set_status(key, "running").unwrap();
    shared
        .db
        .enqueue_message(key, "prove PR #355", "cli")
        .unwrap();

    let provider = cfg.provider("claude").unwrap().clone();
    run_claimed(shared.clone(), key.into(), provider)
        .await
        .unwrap();

    let t = shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{t:?}");
    assert_eq!(
        shared.db.last_run_outcome(key).unwrap().as_deref(),
        Some("success")
    );
}

fn git_ok(dir: &std::path::Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(st.success(), "git {args:?} in {}", dir.display());
}

/// Task `key` runs on `repo`'s pool and leaves `README.md` edited in its slot.
fn park_with_edit(
    db: &Db,
    root: &std::path::Path,
    repo: &std::path::Path,
    key: &str,
    status: &str,
) -> std::path::PathBuf {
    db.upsert_task(key, &repo.display().to_string(), None)
        .unwrap();
    db.set_status(key, "running").unwrap();
    let (slot, dest) = prepare_pool_slot(db, root, repo, "claude", key, None, 1, &[])
        .unwrap()
        .expect("free slot");
    let wt = worktree::acquire_pool_worktree(
        repo, root, "claude", slot, key, "atr", "main", true, false,
    )
    .unwrap();
    assert_eq!(wt, dest);
    db.set_worktree(key, &wt.display().to_string()).unwrap();
    std::fs::write(wt.join("README.md"), "undelivered edit\n").unwrap();
    db.set_status(key, status).unwrap();
    wt
}

fn next_slot(db: &Db, root: &std::path::Path, repo: &std::path::Path, key: &str) -> Option<u32> {
    db.upsert_task(key, &repo.display().to_string(), None)
        .unwrap();
    db.set_status(key, "running").unwrap();
    prepare_pool_slot(db, root, repo, "claude", key, None, 1, &[])
        .unwrap()
        .map(|(slot, _)| slot)
}

/// #183: a `waiting` / `needs_attention` task with undelivered work keeps its
/// pool slot, so the next task cannot `reset --hard` / `clean -fd` over it.
#[test]
fn parked_task_with_undelivered_work_holds_its_pool_slot() {
    for status in ["waiting", "needs_attention"] {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_for_reconcile(dir.path());
        let repo = dir.path().join("app");
        worktree::init_sample_repo(&repo).unwrap();
        let wt = park_with_edit(&shared.db, dir.path(), &repo, "gh-1", status);

        assert_eq!(
            next_slot(&shared.db, dir.path(), &repo, "gh-2"),
            None,
            "{status}: dirty slot must stay with gh-1"
        );
        assert_eq!(
            shared
                .db
                .worktree_blocked_by(&wt, "gh-2", &[])
                .unwrap()
                .as_deref(),
            Some("gh-1")
        );
        assert!(shared.db.pool_slot_holds_work("gh-1", &wt).unwrap());
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md")).unwrap(),
            "undelivered edit\n",
            "the edit must survive"
        );
        assert_eq!(worktree::current_branch(&wt).as_deref(), Some("atr/gh-1"));

        // Committed but never pushed is still undelivered.
        git_ok(&wt, &["commit", "-qam", "work"]);
        assert_eq!(next_slot(&shared.db, dir.path(), &repo, "gh-2"), None);

        // The same task continuing (follow-up) still gets its own slot back.
        shared.db.set_status("gh-1", "queued").unwrap();
        assert_eq!(
            prepare_pool_slot(
                &shared.db,
                dir.path(),
                &repo,
                "claude",
                "gh-1",
                Some(&wt),
                1,
                &[]
            )
            .unwrap()
            .map(|(s, _)| s),
            Some(0)
        );
        shared.db.set_status("gh-1", status).unwrap();

        // Delivered: the branch is on the remote, so the slot is free.
        let remote = dir.path().join("remote.git");
        git_ok(dir.path(), &["init", "-q", "--bare", "remote.git"]);
        git_ok(
            &repo,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        git_ok(&wt, &["push", "-q", "-u", "origin", "HEAD"]);
        assert!(!shared.db.pool_slot_holds_work("gh-1", &wt).unwrap());
        assert_eq!(next_slot(&shared.db, dir.path(), &repo, "gh-2"), Some(0));
    }
}

#[test]
fn done_or_clean_parked_task_frees_its_pool_slot() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let repo = dir.path().join("app");
    worktree::init_sample_repo(&repo).unwrap();

    // Done (delivered or closed by the operator) never holds, dirty or not.
    let wt = park_with_edit(&shared.db, dir.path(), &repo, "gh-1", "done");
    assert!(!shared.db.pool_slot_holds_work("gh-1", &wt).unwrap());
    assert_eq!(next_slot(&shared.db, dir.path(), &repo, "gh-2"), Some(0));
    shared.db.set_status("gh-2", "failed").unwrap();
    shared.db.release_pool_slots("gh-2").unwrap();

    // A waiting task whose tree has nothing past main does not hold either.
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let repo = dir.path().join("app");
    worktree::init_sample_repo(&repo).unwrap();
    let wt = park_with_edit(&shared.db, dir.path(), &repo, "gh-3", "waiting");
    git_ok(&wt, &["checkout", "-q", "--", "."]);
    assert!(!shared.db.pool_slot_holds_work("gh-3", &wt).unwrap());
    assert_eq!(next_slot(&shared.db, dir.path(), &repo, "gh-4"), Some(0));
}

#[test]
fn smart_router_scheduler_tier_quota_agy_and_strict_pin() {
    let _plan_cache = crate::plan_usage::test_cache_lock();
    crate::plan_usage::cache_clear();

    let dir = tempfile::tempdir().unwrap();
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
state_db = "{db}"
worktree_root = "{wt}"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
[[provider]]
name = "agy"
kind = "agy"
cli = "{cli}"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
[[provider]]
name = "spark"
kind = "opencode"
preset = "spark"
cli = "{cli}"
[labels."atr:code"]
providers = ["claude", "agy", "grok", "spark"]
strict = true
[hub]
coding_labels = ["atr:code"]
coding_class_label = "atr:code"
intake_labels = ["atr:code"]
[hub.router]
enabled = true
"#,
        db = dir.path().join("s.db").display(),
        wt = dir.path().join("wt").display(),
        cli = cli,
    ))
    .unwrap();
    let db = Db::open(&cfg.state_db).unwrap();
    let inflight = HashMap::new();
    let clock = Clock::frozen(crate::clock::utc(2026, 12, 3, 12, 0, 0));

    // 1) Easy tier picks spark first within the class list.
    let easy_task = crate::db::Task {
        key: "t-easy".into(),
        labels: "atr:code,difficulty:easy".into(),
        ..Default::default()
    };
    let p_easy = pick_detail(&cfg, &db, &inflight, &easy_task, &clock).unwrap();
    assert_eq!(p_easy.provider.as_ref().unwrap().name, "spark");
    assert!(
        p_easy
            .route_reason
            .as_deref()
            .unwrap()
            .contains("tier=easy -> spark"),
        "{:?}",
        p_easy.route_reason
    );

    // 2) Retry escalates easy -> normal, moving off spark to claude.
    let mut easy_retry = easy_task.clone();
    easy_retry.retry_attempt = 1;
    let p_retry = pick_detail(&cfg, &db, &inflight, &easy_retry, &clock).unwrap();
    assert_eq!(p_retry.provider.as_ref().unwrap().name, "claude");
    assert!(
        p_retry
            .route_reason
            .as_deref()
            .unwrap()
            .contains("escalated from easy"),
        "{:?}",
        p_retry.route_reason
    );

    // 3) Claude 5h over threshold -> skipped; agy Gemini 5h exhausted -> falls back to agy Claude.
    let row = |provider: &str, metric: &str, pct: f64| crate::plan_usage::PlanRow {
        provider: provider.into(),
        metric: metric.into(),
        used: Some(pct),
        limit: Some(100.0),
        pct: Some(pct),
        resets_at: Some("2026-12-03T17:00:00Z".into()),
        source: "test".into(),
        read_at: "2026-12-03T12:00:00Z".into(),
        error: None,
        status: "ok".into(),
        reason: None,
    };
    crate::plan_usage::cache_put(vec![
        row("claude", "five_hour", 95.0),
        row("claude", "seven_day", 15.0),
        row("agy", "gemini_5h", 96.0),
        row("agy", "gemini_7d", 20.0),
        row("agy", "claude_gpt_5h", 10.0),
        row("agy", "claude_gpt_7d", 15.0),
    ]);
    let hard_task = crate::db::Task {
        key: "t-hard".into(),
        labels: "atr:code".into(),
        ..Default::default()
    };
    let p_agy_fb = pick_detail(&cfg, &db, &inflight, &hard_task, &clock).unwrap();
    assert_eq!(p_agy_fb.provider.as_ref().unwrap().name, "agy");
    assert_eq!(
        p_agy_fb.routed_model.as_deref(),
        Some("claude-sonnet-5-5-medium")
    );
    assert!(
        p_agy_fb
            .route_reason
            .as_deref()
            .unwrap()
            .contains("agy fallback"),
        "{:?}",
        p_agy_fb.route_reason
    );

    // 4) Strict provider+model pin bypasses router even when easy + over quota.
    let pinned_task = crate::db::Task {
        key: "t-pin".into(),
        labels: "atr:code,difficulty:easy,provider:claude,model:claude-opus-5-5".into(),
        provider_hint: "claude".into(),
        model_override: "claude-opus-5-5".into(),
        ..Default::default()
    };
    let p_pin = pick_detail(&cfg, &db, &inflight, &pinned_task, &clock).unwrap();
    assert_eq!(p_pin.provider.as_ref().unwrap().name, "claude");
    assert!(
        p_pin
            .route_reason
            .as_deref()
            .unwrap()
            .contains("strict pin: provider=claude model=claude-opus-5-5 (router bypassed"),
        "{:?}",
        p_pin.route_reason
    );

    crate::plan_usage::cache_clear();
}

// --- #212: a queued task blocked by held worktree slots ---

fn slot_cfg(dir: &std::path::Path, extra: &str) -> Config {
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
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
max_parallel = 1
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
max_parallel = 1
"#,
        db = dir.join("s.db").display(),
        root = dir.display(),
        cli = existing_true_cli(),
    ))
    .unwrap()
}

/// A repo with `holder` parked on the only claude slot with an edit in it,
/// and `gh-2` queued for the same repo.
fn held_slot_fixture(
    dir: &std::path::Path,
    extra: &str,
    holder_status: &str,
) -> (
    std::sync::Arc<Shared>,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let shared = Shared::from_config(dir.join("c.toml"), slot_cfg(dir, extra)).unwrap();
    let repo = dir.join("app");
    worktree::init_sample_repo(&repo).unwrap();
    let wt = park_with_edit(&shared.db, dir, &repo, "gh-1", holder_status);
    shared
        .db
        .upsert_task("gh-2", &repo.display().to_string(), None)
        .unwrap();
    shared.db.set_status("gh-2", "queued").unwrap();
    shared.db.enqueue_message("gh-2", "do it", "test").unwrap();
    (shared, repo, wt)
}

fn slot_pick(config: &ConfigHandle, db: &Db, key: &str) -> pick::SlotPick {
    let cfg = config.snapshot();
    let task = db.get_task(key).unwrap().unwrap();
    pick_with_slots(
        &cfg,
        db,
        &HashMap::new(),
        &task,
        &crate::clock::Clock::system(),
    )
    .unwrap()
}

const HELD_BY_GH1: &str =
    "waiting for a worktree slot: held by gh-1 (needs_attention, 1 uncommitted file)";

/// The wait names the holder and why, in `atr status`, `atr tasks`, the
/// dashboard and `atr doctor`, and the task is never claimed meanwhile.
#[tokio::test]
async fn held_slot_wait_is_visible_and_the_task_is_not_claimed() {
    let dir = tempfile::tempdir().unwrap();
    // Only claude may run it, so there is nowhere to fall back to.
    let extra = "[labels.\"atr:code\"]\nproviders = [\"claude\"]\nstrict = true\n";
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), extra, "needs_attention");
    shared.db.set_task_labels("gh-2", "atr:code").unwrap();

    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert!(sp.pick.provider.is_none());
    let block = sp.blocked.expect("blocked on slots");
    assert_eq!(block.provider, "claude");
    assert!(block.held());
    assert_eq!(block.reason(), HELD_BY_GH1);

    dispatch_available(&shared).await.unwrap();
    let t = shared.db.get_task("gh-2").unwrap().unwrap();
    assert_eq!(t.status, "queued", "never claimed while its slots are held");
    assert!(shared.db.list_runs(Some("gh-2")).unwrap().is_empty());
    assert!(crate::util::lock_or_recover(&shared.run.inflight).is_empty());
    assert_eq!(
        crate::util::lock_or_recover(&shared.run.slot_wait)
            .get("gh-2")
            .map(|w| w.reason.clone())
            .as_deref(),
        Some(HELD_BY_GH1)
    );

    let status = shared.status_json();
    let why = status["groups"]["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "gh-2")
        .expect("gh-2 in the waiting group")["why"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(why, HELD_BY_GH1);

    let detail = crate::app::task_detail_text(&shared, "gh-2", false).unwrap();
    assert!(
        detail.contains(&format!("wait\t{HELD_BY_GH1}\n")),
        "{detail}"
    );
    let holder = crate::app::task_detail_text(&shared, "gh-1", false).unwrap();
    assert!(!holder.contains("wait\t"), "{holder}");

    let snap = crate::dashboard::snapshot(&shared);
    let row = snap["queued"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == "gh-2")
        .unwrap();
    assert_eq!(row["reason"], HELD_BY_GH1);

    let cfg = shared.config.snapshot();
    let mut checks = Vec::new();
    crate::doctor::held_slots_check_with_db(&mut checks, &cfg, &shared.db);
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].name, "worktree slots");
    assert_eq!(checks[0].detail, format!("gh-2 {HELD_BY_GH1}"));
    assert!(checks[0]
        .hint
        .as_deref()
        .unwrap()
        .contains("atr slots release"));
}

/// Blocked only by held slots: the next provider the normal rules allow runs it.
#[test]
fn held_slots_fall_back_to_the_next_provider() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), "", "waiting");
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert_eq!(sp.pick.provider.map(|p| p.name).as_deref(), Some("grok"));
    assert_eq!(sp.passed, vec!["claude".to_string()]);
    assert!(sp.blocked.is_none());
    let cfg = shared.config.snapshot();
    let task = shared.db.get_task("gh-2").unwrap().unwrap();
    assert_eq!(
        slot_wait_reason(
            &cfg,
            &shared.db,
            &HashMap::new(),
            &task,
            &crate::clock::Clock::system()
        ),
        None,
        "a task that can run elsewhere is not shown as waiting for a slot"
    );

    // A class list is honoured: it moves to the next listed provider only.
    let dir = tempfile::tempdir().unwrap();
    let extra = "[labels.\"atr:code\"]\nproviders = [\"claude\", \"grok\"]\nstrict = true\n";
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), extra, "needs_attention");
    shared.db.set_task_labels("gh-2", "atr:code").unwrap();
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert_eq!(sp.pick.provider.map(|p| p.name).as_deref(), Some("grok"));

    // A soft `--provider claude` is a preference: it moves on too.
    shared.db.set_task_labels("gh-2", "").unwrap();
    shared.db.set_provider_hint("gh-2", "claude").unwrap();
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert_eq!(sp.pick.provider.map(|p| p.name).as_deref(), Some("grok"));
}

/// A model pin never moves, and slots owned only by live tasks free
/// themselves: both wait, with the reason.
#[test]
fn strict_pin_and_live_holders_wait_instead_of_falling_back() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), "", "needs_attention");
    shared.db.set_provider_hint("gh-2", "claude").unwrap();
    shared
        .db
        .set_model_override("gh-2", "claude-opus-5-5")
        .unwrap();
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert!(sp.pick.provider.is_none());
    assert!(sp.passed.is_empty());
    assert_eq!(sp.blocked.unwrap().reason(), HELD_BY_GH1);

    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), "", "running");
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert!(sp.pick.provider.is_none(), "a live holder: wait for it");
    let block = sp.blocked.unwrap();
    assert!(!block.held());
    assert_eq!(
        block.reason(),
        "waiting for a worktree slot: held by gh-1 (running)"
    );
}

/// An untracked tool dir such as `.boost/` does not hold the slot.
#[test]
fn untracked_tool_dir_does_not_hold_a_pool_slot() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, repo, wt) = held_slot_fixture(dir.path(), "", "waiting");
    git_ok(&wt, &["checkout", "-q", "--", "."]);
    std::fs::create_dir_all(wt.join(".boost")).unwrap();
    std::fs::write(wt.join(".boost/state.json"), "{}\n").unwrap();
    assert!(!shared.db.pool_slot_holds_work("gh-1", &wt).unwrap());
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert_eq!(sp.pick.provider.map(|p| p.name).as_deref(), Some("claude"));
    assert!(sp.passed.is_empty());
    assert_eq!(next_slot(&shared.db, dir.path(), &repo, "gh-3"), Some(0));
}

/// `atr slots` lists the holder; `atr slots release` saves its work under
/// `refs/atr/leftover/...` and frees the slot, leaving the files in place.
#[test]
fn slots_release_saves_the_work_and_frees_the_slot() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, repo, wt) = held_slot_fixture(dir.path(), "", "needs_attention");
    let wt_s = wt.display().to_string();

    let views = crate::poolslots::list(&shared.db).unwrap();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].name, "claude-0");
    assert_eq!(views[0].repo, "app");
    assert_eq!(views[0].holder.task, "gh-1");
    assert!(views[0].holder.parked);
    assert_eq!(views[0].why, "needs_attention, 1 uncommitted file");
    let cfg = shared.config.snapshot();
    let text = crate::poolslots::list_text(&views, &cfg.display_timezone);
    assert!(
        text.contains("claude-0\tapp\theld by gh-1 (needs_attention, 1 uncommitted file) since "),
        "{text}"
    );
    assert!(text.contains("atr slots release <task>"), "{text}");
    let json = crate::poolslots::list_json(&views);
    assert_eq!(json["slots"][0]["task"], "gh-1");
    assert_eq!(json["slots"][0]["held"], true);
    assert_eq!(json["slots"][0]["path"], wt_s.as_str());

    let err = crate::poolslots::release(&shared, "gh-2").unwrap_err();
    assert!(err.to_string().contains("holds no worktree slot"), "{err}");
    let err = crate::poolslots::release(&shared, "nope").unwrap_err();
    assert!(err.to_string().contains("no held worktree slot"), "{err}");

    let done = crate::poolslots::release(&shared, "gh-1").unwrap();
    assert_eq!(done.slot, "claude-0");
    assert_eq!(done.task, "gh-1");
    let saved = done.saved.clone().expect("the edit is saved");
    assert!(saved.starts_with("refs/atr/leftover/claude-0-"), "{saved}");
    let out = std::process::Command::new("git")
        .args(["show", &format!("{saved}:README.md")])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "undelivered edit\n",
        "the saved ref is readable from the repo"
    );
    assert!(done.text().contains(&saved), "{}", done.text());
    assert_eq!(
        std::fs::read_to_string(wt.join("README.md")).unwrap(),
        "undelivered edit\n",
        "the release leaves the files; the next task on the slot resets it"
    );

    // The task keeps its status, history and stored tree (the directory its
    // next turn prefers); it no longer holds the slot.
    let holder = shared.db.get_task("gh-1").unwrap().unwrap();
    assert_eq!(holder.status, "needs_attention");
    assert_eq!(holder.worktree, Some(wt_s.clone()));
    assert!(crate::poolslots::list(&shared.db).unwrap().is_empty());
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert_eq!(sp.pick.provider.map(|p| p.name).as_deref(), Some("claude"));
    assert!(sp.blocked.is_none());
    assert_eq!(next_slot(&shared.db, dir.path(), &repo, "gh-2"), Some(0));
}

/// Release never touches a slot a live task is using.
#[test]
fn slots_release_refuses_a_live_holder() {
    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo, wt) = held_slot_fixture(dir.path(), "", "running");
    let views = crate::poolslots::list(&shared.db).unwrap();
    assert_eq!(views.len(), 1);
    assert!(!views[0].holder.parked);
    assert_eq!(views[0].why, "running");
    let err = crate::poolslots::release(&shared, "gh-1").unwrap_err();
    assert!(err.to_string().contains("in use by gh-1"), "{err}");
    assert_eq!(
        std::fs::read_to_string(wt.join("README.md")).unwrap(),
        "undelivered edit\n",
        "a live task's tree is left alone"
    );
    assert_eq!(
        shared.db.get_task("gh-1").unwrap().unwrap().worktree,
        Some(wt.display().to_string())
    );
    assert!(!shared.db.release_parked_slot("gh-1", &wt).unwrap());
}

/// #282: a task whose tree gc removed continues on its own branch. A first
/// run, and a run whose start commit is pinned, start where they always did.
#[test]
fn resume_branch_is_for_a_task_that_ran_before_and_starts_at_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    crate::worktree::init_sample_repo(&repo).unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("demo-1", &repo.display().to_string(), None)
        .unwrap();
    let ask = |start: &str| execute::resume_branch(&db, &repo, "atr", "demo-1", start, "main");

    assert_eq!(ask("main"), None, "no branch yet");
    let st = crate::util::git_command()
        .current_dir(&repo)
        .args(["branch", "atr/demo-1", "main"])
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        ask("main"),
        None,
        "a first run resets a leftover branch of the same name"
    );
    let run = db.start_run("demo-1", "claude", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    assert_eq!(
        ask("main"),
        None,
        "the branch has no commit of its own: start from the base"
    );
    let git = |args: &[&str]| {
        let st = crate::util::git_command()
            .current_dir(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    git(&["checkout", "-q", "atr/demo-1"]);
    git(&["commit", "-q", "--allow-empty", "-m", "task work"]);
    git(&["checkout", "-q", "main"]);
    assert_eq!(ask("main").as_deref(), Some("atr/demo-1"));
    assert_eq!(
        ask("0123abcd"),
        None,
        "a proof lane starts at the pull request head"
    );
}

/// A clock this many hours after now, for the held-slot age rule (#364).
fn hours_from_now(h: i64) -> jiff::Timestamp {
    jiff::Timestamp::now() + SignedDuration::from_hours(h)
}

/// #364: a slot a `needs_attention` task has held past `[worktree]
/// held_slot_release_after` is released by itself the way `atr slots
/// release` does it: the work is saved under `refs/atr/leftover/...`, the
/// task keeps its status, and the queued task gets the slot.
#[test]
fn held_slot_past_the_threshold_is_released_with_its_work_saved() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"24h\"\n";
    let (shared, repo, wt) = held_slot_fixture(dir.path(), extra, "needs_attention");
    let cfg = shared.config.snapshot();
    assert_eq!(
        cfg.worktree.held_slot_release_after,
        Some(std::time::Duration::from_secs(24 * 3600))
    );

    // Younger than the threshold: listed with its age and release time, kept.
    let now = jiff::Timestamp::now();
    let held = crate::poolslots::held(&cfg, &shared.db, now).unwrap();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].name, "claude-0");
    assert!(matches!(
        held[0].release,
        crate::poolslots::AutoRelease::At(_)
    ));
    assert!(crate::poolslots::auto_release(&shared, now).is_empty());
    let status = shared.status_json();
    let row = &status["held_slots"][0];
    assert_eq!(row["task"], "gh-1");
    assert_eq!(row["slot"], "claude-0");
    assert_eq!(row["auto_release"], "at");
    assert!(row["auto_release_at"].is_string(), "{row}");
    let note = row["note"].as_str().unwrap();
    assert!(note.starts_with("held 0m; auto-release in 23h 5"), "{note}");
    let text = crate::app::format_status_table(&shared, None);
    assert!(
        text.contains(
            "held slot claude-0 (app): gh-1 needs_attention; held 0m; auto-release in 23h 5"
        ),
        "{text}"
    );

    // 25 hours on: due, released, work saved.
    let later = hours_from_now(25);
    let done = crate::poolslots::auto_release(&shared, later);
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].released.task, "gh-1");
    assert_eq!(done[0].released.slot, "claude-0");
    assert!(
        done[0]
            .reason
            .starts_with("needs_attention for 1d 1h (held_slot_release_after 1d)"),
        "{}",
        done[0].reason
    );
    let saved = done[0].released.saved.clone().expect("the edit is saved");
    assert!(saved.starts_with("refs/atr/leftover/claude-0-"), "{saved}");
    let out = std::process::Command::new("git")
        .args(["show", &format!("{saved}:README.md")])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "undelivered edit\n");
    assert_eq!(
        std::fs::read_to_string(wt.join("README.md")).unwrap(),
        "undelivered edit\n",
        "the files stay until the next task takes the slot"
    );
    let holder = shared.db.get_task("gh-1").unwrap().unwrap();
    assert_eq!(
        holder.status, "needs_attention",
        "the task keeps its status"
    );
    assert_eq!(holder.worktree, Some(wt.display().to_string()));
    assert!(crate::poolslots::held(&cfg, &shared.db, later)
        .unwrap()
        .is_empty());
    let sp = slot_pick(&shared.config, &shared.db, "gh-2");
    assert_eq!(sp.pick.provider.map(|p| p.name).as_deref(), Some("claude"));
    // Nothing left to release.
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(48)).is_empty());
}

/// `/status` `held_slots` reads the pool holders (a `git` call per parked
/// tree) once and keeps the list for a short while, so a busy host answers
/// `/status` fast. A holder whose task no longer rests drops out at once, and
/// a release forgets the list.
#[test]
fn status_held_slots_come_from_a_short_lived_cache() {
    let rows = |shared: &Shared| -> Vec<String> {
        shared.status_json()["held_slots"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r["task"].as_str().unwrap(),
                    r["status"].as_str().unwrap()
                )
            })
            .collect()
    };
    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo, wt) = held_slot_fixture(dir.path(), "", "needs_attention");
    assert!(!shared
        .caches
        .held_slots
        .is_fresh(crate::poolslots::HELD_MAX_STALE));
    assert_eq!(rows(&shared), vec!["gh-1 needs_attention"]);
    assert!(shared
        .caches
        .held_slots
        .is_fresh(crate::poolslots::HELD_FRESH));

    // The task started again: the db changed, so the list is read again.
    shared.db.set_status("gh-1", "queued").unwrap();
    assert!(rows(&shared).is_empty());
    shared.db.set_status("gh-1", "waiting").unwrap();
    assert_eq!(rows(&shared), vec!["gh-1 waiting"]);

    // Only the tree changed (no db change): the kept list is used until it
    // is read again.
    let st = crate::util::git_command()
        .current_dir(&wt)
        .args(["checkout", "-q", "--", "README.md"])
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(rows(&shared), vec!["gh-1 waiting"]);
    shared.caches.held_slots.clear();
    assert!(rows(&shared).is_empty());

    // The fingerprint is stable, and an outcome-only change moves it.
    let run = shared.db.start_run("gh-1", "claude", "m").unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    let print = shared.db.pool_hold_fingerprint().unwrap();
    assert_eq!(shared.db.pool_hold_fingerprint().unwrap(), print);
    shared.db.set_run_outcome(run, "checked").unwrap();
    assert_ne!(shared.db.pool_hold_fingerprint().unwrap(), print);

    // `atr slots release` forgets the kept list.
    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), "", "needs_attention");
    assert_eq!(rows(&shared), vec!["gh-1 needs_attention"]);
    crate::poolslots::release(&shared, "gh-1").unwrap();
    assert!(!shared
        .caches
        .held_slots
        .is_fresh(crate::poolslots::HELD_MAX_STALE));
    assert!(rows(&shared).is_empty());
}

/// #364: an idle (`waiting`) holder is released the same way.
#[test]
fn an_idle_holder_is_released_after_the_threshold_too() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"6h\"\n";
    let (shared, _repo, wt) = held_slot_fixture(dir.path(), extra, "waiting");
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(5)).is_empty());
    let done = crate::poolslots::auto_release(&shared, hours_from_now(7));
    assert_eq!(done.len(), 1);
    assert!(
        done[0].reason.starts_with("idle for 7h"),
        "{}",
        done[0].reason
    );
    let holder = shared.db.get_task("gh-1").unwrap().unwrap();
    assert_eq!(holder.status, "waiting");
    assert_eq!(holder.worktree, Some(wt.display().to_string()));
}

/// #364: never a running task, a live session turn, or with the setting off.
#[test]
fn auto_release_never_touches_a_live_holder_or_runs_when_off() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"1h\"\n";
    let (shared, _repo, wt) = held_slot_fixture(dir.path(), extra, "running");
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(1000)).is_empty());
    assert_eq!(
        std::fs::read_to_string(wt.join("README.md")).unwrap(),
        "undelivered edit\n",
        "a running task's tree is left alone"
    );
    assert_eq!(
        shared.db.get_task("gh-1").unwrap().unwrap().worktree,
        Some(wt.display().to_string())
    );

    // A finished task whose run is still open (a live session turn).
    shared.db.set_status("gh-1", "needs_attention").unwrap();
    // Owned by this process: alive.
    let run = shared.db.start_run("gh-1", "claude", "m").unwrap();
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(1000)).is_empty());
    assert!(shared
        .db
        .get_task("gh-1")
        .unwrap()
        .unwrap()
        .worktree
        .is_some());
    shared.db.finish_run(run, "success", Some(0)).unwrap();

    // Off: nothing is released, and doctor warns about the old slot.
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"off\"\n";
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), extra, "needs_attention");
    let cfg = shared.config.snapshot();
    assert_eq!(cfg.worktree.held_slot_release_after, None);
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(1000)).is_empty());
    let mut checks = Vec::new();
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, hours_from_now(2));
    assert!(checks.is_empty(), "younger than 24h: no warning");
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, hours_from_now(30));
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].name, "held slot age");
    assert_eq!(checks[0].detail, "claude-0 (app) held by gh-1 for 1d 6h");
    assert!(checks[0]
        .hint
        .as_deref()
        .unwrap()
        .contains("auto-release is off"));
    let status = shared.status_json();
    assert_eq!(status["held_slots"][0]["auto_release"], "off");
}

#[test]
fn auto_release_decision_by_age_and_state() {
    use crate::poolslots::{auto_release_decision as decide, AutoRelease};
    let now = jiff::Timestamp::now();
    let day = Some(std::time::Duration::from_secs(24 * 3600));
    let ago = |h: i64| Some(now - SignedDuration::from_hours(h));
    assert_eq!(
        decide(true, "needs_attention", "gh-1", ago(25), day, None, now),
        AutoRelease::Due
    );
    assert_eq!(
        decide(true, "waiting", "gh-1", ago(24), day, None, now),
        AutoRelease::Due
    );
    assert_eq!(
        decide(true, "needs_attention", "gh-1", ago(1), day, None, now),
        AutoRelease::At(now + SignedDuration::from_hours(23))
    );
    assert_eq!(
        decide(true, "needs_attention", "gh-1", ago(99), None, None, now),
        AutoRelease::Off
    );
    // A rest time atr cannot read starts the clock now.
    assert_eq!(
        decide(true, "waiting", "gh-1", None, day, None, now),
        AutoRelease::At(now + SignedDuration::from_hours(24))
    );
    for status in ["running", "queued", "held", "done", "failed", "cancelled"] {
        assert_eq!(
            decide(true, status, "gh-1", ago(99), day, None, now),
            AutoRelease::Never,
            "{status}"
        );
    }
    assert_eq!(
        decide(false, "needs_attention", "gh-1", ago(99), day, None, now),
        AutoRelease::Never
    );
    assert_eq!(
        decide(true, "waiting", "cli-default", ago(99), day, None, now),
        AutoRelease::Never
    );
}

/// #364 review: the release never touches the tree's files, so a follow-up
/// that arrives at any moment keeps its work. Before the release a task that
/// moved on keeps its slot; after it, the files are still in the tree and
/// the task's next turn takes the slot back on its own branch as it is (the
/// scheduler's `keep_pool_worktree_on`), with no reset.
#[test]
fn a_follow_up_around_the_release_keeps_its_tree() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"1h\"\n";
    let (shared, repo, wt) = held_slot_fixture(dir.path(), extra, "needs_attention");
    let dirty = || std::fs::read_to_string(wt.join("README.md")).unwrap();
    let kept = |shared: &Shared| {
        assert_eq!(
            shared.db.get_task("gh-1").unwrap().unwrap().worktree,
            Some(wt.display().to_string())
        );
    };

    // Claimed into flight, or queued, before the db is asked: no release.
    crate::util::lock_or_recover(&shared.run.inflight).insert(
        "gh-1".into(),
        InFlight {
            provider: "claude".into(),
            pid: 1,
            run_id: 1,
            kill: std::sync::Arc::new(std::sync::Mutex::new(None)),
            shadow: false,
        },
    );
    let err = crate::poolslots::release(&shared, "gh-1").unwrap_err();
    assert!(err.to_string().contains("keeps the slot"), "{err}");
    crate::util::lock_or_recover(&shared.run.inflight).clear();
    shared.db.set_status("gh-1", "queued").unwrap();
    assert!(!shared.db.release_parked_slot("gh-1", &wt).unwrap());
    shared.db.set_status("gh-1", "needs_attention").unwrap();
    assert!(!shared
        .db
        .release_parked_slot("gh-1", &dir.path().join("elsewhere"))
        .unwrap());
    assert_eq!(dirty(), "undelivered edit\n");
    kept(&shared);

    // A follow-up is already waiting when the release runs: it goes through,
    // and the files stay.
    shared
        .db
        .enqueue_message("gh-1", "open the PR", "test")
        .unwrap();
    let done = crate::poolslots::auto_release(&shared, hours_from_now(48));
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].released.saved.is_some());
    assert_eq!(
        dirty(),
        "undelivered edit\n",
        "the release leaves the files"
    );
    let holder = shared.db.get_task("gh-1").unwrap().unwrap();
    assert_eq!(holder.worktree, Some(wt.display().to_string()));
    assert_eq!(holder.status, "needs_attention");

    // The follow-up's turn prefers its stored tree and keeps it as is.
    let branch = worktree::branch_name("atr", "gh-1");
    shared.db.set_status("gh-1", "running").unwrap();
    let (slot, dest) = prepare_pool_slot(
        &shared.db,
        dir.path(),
        &repo,
        "claude",
        "gh-1",
        Some(&wt),
        1,
        &[],
    )
    .unwrap()
    .expect("its slot is free");
    assert_eq!((slot, dest.as_path()), (0, wt.as_path()));
    assert!(worktree::keep_pool_worktree_on(
        &wt,
        &branch,
        Some(&wt.display().to_string())
    ));
    assert_eq!(dirty(), "undelivered edit\n");
}

/// A pool of two slots for `repo`: `gh-0` running on slot 0, `gh-1` on slot
/// 1 with an edit and a detached HEAD, resting `needs_attention`.
fn detached_holder_on_slot_1(
    db: &Db,
    root: &std::path::Path,
    repo: &std::path::Path,
) -> std::path::PathBuf {
    for (key, want) in [("gh-0", 0), ("gh-1", 1)] {
        db.upsert_task(key, &repo.display().to_string(), None)
            .unwrap();
        db.set_status(key, "running").unwrap();
        let (slot, _) = prepare_pool_slot(db, root, repo, "claude", key, None, 2, &[])
            .unwrap()
            .expect("free slot");
        assert_eq!(slot, want);
        let wt = worktree::acquire_pool_worktree(
            repo, root, "claude", slot, key, "atr", "main", true, false,
        )
        .unwrap();
        db.set_worktree(key, &wt.display().to_string()).unwrap();
    }
    let wt1 = worktree::pool_slot_path(root, repo, "claude", 1);
    git_ok(&wt1, &["checkout", "-q", "--detach"]);
    std::fs::write(wt1.join("README.md"), "undelivered edit\n").unwrap();
    db.set_status("gh-1", "needs_attention").unwrap();
    wt1
}

/// #364 review (4th round): a detached dirty tree on slot 1, slot 0 free,
/// released; the task's follow-up gets slot 1 back with its files, not the
/// lowest free slot with a reset.
#[test]
fn a_released_detached_tree_on_a_higher_slot_comes_back_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = Shared::from_config(root.join("c.toml"), slot_cfg(root, "")).unwrap();
    let repo = root.join("app");
    worktree::init_sample_repo(&repo).unwrap();
    let wt1 = detached_holder_on_slot_1(&shared.db, root, &repo);
    shared.db.set_status("gh-0", "done").unwrap();

    let done = crate::poolslots::release(&shared, "gh-1").unwrap();
    assert_eq!(done.slot, "claude-1");
    assert!(done.saved.is_some());
    let task = shared.db.get_task("gh-1").unwrap().unwrap();
    assert_eq!(task.worktree, Some(wt1.display().to_string()));
    assert!(crate::poolslots::list(&shared.db).unwrap().is_empty());

    // The follow-up is claimed: it prefers its stored tree, slot 1.
    shared.db.set_status("gh-1", "running").unwrap();
    let existing = task.worktree.clone().unwrap();
    let (slot, dest) = prepare_pool_slot(
        &shared.db,
        root,
        &repo,
        "claude",
        "gh-1",
        Some(std::path::Path::new(&existing)),
        2,
        &[],
    )
    .unwrap()
    .expect("its slot is free");
    assert_eq!(slot, 1, "not the lowest free slot");
    let branch = worktree::branch_name("atr", "gh-1");
    let keep = worktree::keep_pool_worktree_on(&dest, &branch, Some(&existing));
    assert!(keep, "a detached tree of its own is kept");
    worktree::acquire_pool_worktree_on(
        &repo, root, "claude", slot, "gh-1", &branch, "main", !keep, false,
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(wt1.join("README.md")).unwrap(),
        "undelivered edit\n",
        "the follow-up finds its files"
    );
    assert_eq!(worktree::current_branch(&wt1), None, "still detached");
}

/// #364 review (4th and 5th round): another task took the released slot
/// first. The released task forgets that tree, the work is in the leftover
/// ref, the new holder's tree is never touched, and once the slot is free
/// again the released task's next turn is reset onto its own branch.
#[test]
fn a_released_slot_another_task_took_is_left_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let shared = Shared::from_config(root.join("c.toml"), slot_cfg(root, "")).unwrap();
    let repo = root.join("app");
    worktree::init_sample_repo(&repo).unwrap();
    let wt1 = detached_holder_on_slot_1(&shared.db, root, &repo);
    let saved = crate::poolslots::release(&shared, "gh-1")
        .unwrap()
        .saved
        .expect("leftover ref");

    // gh-2 starts while gh-0 still runs on slot 0: it gets slot 1.
    shared
        .db
        .upsert_task("gh-2", &repo.display().to_string(), None)
        .unwrap();
    shared.db.set_status("gh-2", "running").unwrap();
    let (slot, _) = prepare_pool_slot(&shared.db, root, &repo, "claude", "gh-2", None, 2, &[])
        .unwrap()
        .expect("the released slot is free");
    assert_eq!(slot, 1);
    worktree::acquire_pool_worktree(&repo, root, "claude", 1, "gh-2", "atr", "main", true, false)
        .unwrap();
    shared
        .db
        .set_worktree("gh-2", &wt1.display().to_string())
        .unwrap();
    std::fs::write(wt1.join("GH2.md"), "gh-2 work\n").unwrap();

    // gh-2 took the tree: gh-1 no longer prefers it.
    assert_eq!(shared.db.get_task("gh-1").unwrap().unwrap().worktree, None);
    // gh-1's follow-up while gh-2 runs there: it waits.
    shared.db.set_status("gh-1", "running").unwrap();
    assert_eq!(
        prepare_pool_slot(&shared.db, root, &repo, "claude", "gh-1", None, 2, &[]).unwrap(),
        None
    );
    assert_eq!(
        std::fs::read_to_string(wt1.join("GH2.md")).unwrap(),
        "gh-2 work\n",
        "nothing is wiped under the new holder"
    );
    let out = std::process::Command::new("git")
        .args(["show", &format!("{saved}:README.md")])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "undelivered edit\n");

    // gh-2 finishes and the slot is free again: gh-1's next turn gets it on
    // its own branch, reset, without gh-2's branch or files.
    shared.db.set_status("gh-2", "done").unwrap();
    let (slot, dest) = prepare_pool_slot(&shared.db, root, &repo, "claude", "gh-1", None, 2, &[])
        .unwrap()
        .expect("slot 1 is free again");
    assert_eq!(slot, 1);
    let branch = worktree::branch_name("atr", "gh-1");
    let keep = worktree::keep_pool_worktree_on(&dest, &branch, None);
    assert!(!keep, "gh-2's tree is not gh-1's");
    worktree::acquire_pool_worktree_on(
        &repo, root, "claude", slot, "gh-1", &branch, "main", !keep, false,
    )
    .unwrap();
    assert_eq!(
        worktree::current_branch(&wt1).as_deref(),
        Some(branch.as_str())
    );
    assert!(!wt1.join("GH2.md").exists(), "no gh-2 files");
}

/// #362: a resting task's final message is stored before its status says
/// `waiting`. A proof lane's verdict is read from it the moment the hub sees
/// `waiting`; storing it only in `finalize`, after a `git diff`, let the
/// hub lock the lane `not_proven` on an empty result (or a previous turn's
/// verdict). A trigger records what a reader would see at that moment.
#[test]
fn finish_waiting_stores_the_final_message_before_the_task_shows_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    {
        let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE seen_at_waiting (result_text TEXT);
             CREATE TRIGGER record_waiting AFTER UPDATE OF status ON tasks
             WHEN NEW.status = 'waiting'
             BEGIN INSERT INTO seen_at_waiting VALUES (NEW.result_text); END;",
        )
        .unwrap();
    }
    let key = "demo-7-ios";
    shared.db.upsert_task(key, "/nonexistent", Some(7)).unwrap();
    shared.db.set_status(key, "running").unwrap();
    // A previous turn's verdict is still the stored result.
    shared
        .db
        .set_task_result(key, "VERDICT: PASS", "", None)
        .unwrap();
    let run = shared.db.start_run(key, "claude", "m").unwrap();
    shared
        .db
        .insert_event(
            run,
            "result",
            &serde_json::json!({"type": "result", "subtype": "success",
                "result": "Fixtures were not reset.\nVERDICT: NOT PROVEN"})
            .to_string(),
        )
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();
    let cfg = shared.config.snapshot();
    finish_waiting(&shared, &cfg, key, "claude", false).unwrap();

    let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
    let seen: Vec<String> = conn
        .prepare("SELECT result_text FROM seen_at_waiting")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].ends_with("VERDICT: NOT PROVEN"), "{seen:?}");
    let status = shared.status_json();
    let row = status["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .cloned()
        .unwrap();
    assert_eq!(
        (row["status"].as_str(), row["verdict"].as_str()),
        (Some("waiting"), Some("NOT PROVEN"))
    );
}

#[test]
fn finish_waiting_patch_diff_timeout_parks_needs_attention_without_finished_notify() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "t"],
        &["commit", "-q", "--allow-empty", "-m", "init"],
        &["config", "core.fsmonitor", "sleep 20 #"],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
    }
    std::fs::write(repo.join("edit.txt"), "hello\n").unwrap();

    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let cli = existing_true_cli();
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[hub_report]
enabled = true
hub_url = "http://127.0.0.1:1"
worker = "w1"
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
        repo = repo.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    // Direct alert cards into `meta` (`hub_alert:*`) synchronously so we can
    // inspect exactly which notify events fired.
    shared.db.meta_set("hub_chat_alerts", "1").unwrap();

    {
        let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE seen_statuses (status TEXT);
             CREATE TRIGGER record_status AFTER UPDATE OF status ON tasks
             BEGIN INSERT INTO seen_statuses VALUES (NEW.status); END;",
        )
        .unwrap();
    }

    let key = "patch-timeout";
    let patch_out = dir.path().join("out.patch");
    shared
        .db
        .upsert_task_spec(
            key,
            &repo.to_string_lossy(),
            None,
            Some("git"),
            Some("patch"),
            Some(&patch_out.to_string_lossy()),
            Some("cli"),
        )
        .unwrap();
    shared
        .db
        .set_worktree(key, &repo.to_string_lossy())
        .unwrap();
    shared.db.set_status(key, "running").unwrap();
    let run = shared.db.start_run(key, "claude", "m").unwrap();
    shared
        .db
        .insert_event(
            run,
            "result",
            &serde_json::json!({"type": "result", "subtype": "success", "result": "made edit"})
                .to_string(),
        )
        .unwrap();
    shared.db.finish_run(run, "success", Some(0)).unwrap();

    crate::util::with_git_timeout(std::time::Duration::from_millis(400), || {
        finish_waiting(&shared, &cfg, key, "claude", false).unwrap();
    });

    assert!(!patch_out.exists(), "patch file must not be written");
    let task = shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(task.status, "needs_attention");
    assert!(
        task.result_text.contains("Delivery failed:")
            && task.result_text.contains("git diff unavailable"),
        "expected delivery error in result_text, got: {}",
        task.result_text
    );
    assert!(
        task.result_diff.is_empty(),
        "placeholder must not be persisted"
    );

    // Status transitioned to `needs_attention` without ever flashing `waiting`.
    let conn = rusqlite::Connection::open(dir.path().join("s.db")).unwrap();
    let statuses: Vec<String> = conn
        .prepare("SELECT status FROM seen_statuses")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(!statuses.iter().any(|s| s == "waiting"), "{statuses:?}");
    assert_eq!(statuses.last().map(String::as_str), Some("needs_attention"));

    // Only NeedsAttention alert was recorded; no Finished notify fired, and
    // the card still offers `/diff` because `/diff` reads the worktree live.
    let held = shared.db.meta_with_prefix("hub_alert:").unwrap();
    let alerts: Vec<serde_json::Value> = held
        .iter()
        .filter_map(|(_, v)| serde_json::from_str::<serde_json::Value>(v).ok())
        .collect();
    let events: Vec<&str> = alerts
        .iter()
        .filter_map(|v| v["alert"]["event"].as_str())
        .collect();
    assert_eq!(events, vec!["needs_attention"]);
    let card_text = alerts[0]["alert"]["text"].as_str().unwrap_or("");
    assert!(
        card_text.contains("/diff patch-timeout"),
        "NeedsAttention card should still offer /diff after failed patch capture: {card_text}"
    );
}

#[test]
fn a_stated_quota_reset_holds_even_the_task_whose_session_is_on_that_provider() {
    // #361: a task resumed with `--conversation` on agy went straight back to
    // agy after its quota error. A plain cooldown still lets the session's
    // own provider resume (transient retries rely on that); a reset the CLI
    // stated does not.
    let dir = tempfile::tempdir().unwrap();
    let cfg = two_provider_cfg(dir.path(), 10_000.0);
    let db = Db::open(&dir.path().join("state.db")).unwrap();
    let inflight = HashMap::new();
    let clock = crate::clock::Clock::system();
    let claude = cfg.provider("claude").unwrap();

    let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
    db.set_cooldown("claude", &until).unwrap();
    assert_eq!(
        unavailable(&cfg, claude, &db, &inflight, true, &clock).unwrap(),
        None
    );
    assert_eq!(
        unavailable(&cfg, claude, &db, &inflight, false, &clock).unwrap(),
        Some("limit")
    );

    let reset = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(5254));
    db.record_limit("claude", Some(&reset), "quota", "{}", &clock.rfc3339())
        .unwrap();
    assert_eq!(
        unavailable(&cfg, claude, &db, &inflight, true, &clock).unwrap(),
        Some("limit")
    );

    // The task bound to claude picks grok, with nothing tried yet.
    db.upsert_task("acme-361", "/repo", None).unwrap();
    db.set_provider_session("acme-361", Some("claude"), Some("sid-1"))
        .unwrap();
    db.set_status("acme-361", "queued").unwrap();
    let task = db.get_task("acme-361").unwrap().unwrap();
    assert_eq!(
        pick_provider(&cfg, &db, &inflight, &task, &clock)
            .unwrap()
            .unwrap()
            .name,
        "grok"
    );
    assert_eq!(
        crate::scheduler::cooldown_wait_reason(&cfg, &db, &inflight, &task, &clock),
        None,
        "grok can take it now"
    );

    // With grok cooling too the task waits and says why.
    db.set_cooldown("grok", &until).unwrap();
    assert!(pick_provider(&cfg, &db, &inflight, &task, &clock)
        .unwrap()
        .is_none());
    let why = crate::scheduler::cooldown_wait_reason(&cfg, &db, &inflight, &task, &clock)
        .expect("a reason");
    assert!(why.starts_with("providers cooling: claude until "), "{why}");
    assert!(why.contains(", grok until "), "{why}");
}

/// #364: a TUI or chat assistant session keeps its slot unless `[worktree]
/// held_slot_idle_release` is set; `atr doctor` warns about a due slot only
/// once serve had time to release it.
#[test]
fn assistant_keys_and_the_doctor_grace_for_a_due_slot() {
    use crate::poolslots::{auto_release_decision as decide, AutoRelease};
    let now = jiff::Timestamp::now();
    let key = "tg42".to_string();
    assert!(crate::telegram::is_assistant_key(&key), "{key}");
    let day = Some(std::time::Duration::from_secs(24 * 3600));
    let old = Some(now - SignedDuration::from_hours(99));
    assert_eq!(
        decide(true, "waiting", &key, old, day, None, now),
        AutoRelease::Never
    );

    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"24h\"\n";
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), extra, "needs_attention");
    let cfg = shared.config.snapshot();
    let mut checks = Vec::new();
    // Due for 5 minutes: serve releases it within a minute; no warning yet.
    let just_due = jiff::Timestamp::now() + SignedDuration::from_mins(24 * 60 + 5);
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, just_due);
    assert!(checks.is_empty(), "{:?}", checks.first().map(|c| &c.detail));
    let long_due = jiff::Timestamp::now() + SignedDuration::from_hours(26);
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, long_due);
    assert_eq!(checks.len(), 1);
    assert!(
        checks[0].detail.contains("held by gh-1 for 1d 2h"),
        "{}",
        checks[0].detail
    );
    assert!(checks[0]
        .hint
        .as_deref()
        .unwrap()
        .contains("held slot auto-release skipped"));
}

#[test]
fn a_soft_model_applies_on_its_provider_only_and_never_while_cooling() {
    // #402: `/model`, `/task_model`, `/add --prefer` store a soft model; a
    // cooled one is not passed again, so the provider's own chain decides.
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    db.upsert_task("t-1", "/r", None).unwrap();
    db.set_provider_hint("t-1", "claude").unwrap();
    db.meta_set(&super::soft_model_key("t-1"), "claude-opus-5-5")
        .unwrap();
    let task = db.get_task("t-1").unwrap().unwrap();
    assert!(!strictly_pinned(&task), "soft: never a pin");
    let mut p = stub_provider("claude", "");
    assert!(super::apply_soft_model(&mut p, &task, &db));
    assert_eq!(p.model, "claude-opus-5-5");
    let mut other = stub_provider("grok", "");
    let before = other.model.clone();
    assert!(!super::apply_soft_model(&mut other, &task, &db));
    assert_eq!(other.model, before, "another provider keeps its own model");
    let until = crate::db::cooldown_rfc3339(std::time::Duration::from_secs(600));
    db.set_model_cooldown("claude", "claude-opus-5-5", &until)
        .unwrap();
    let mut p = stub_provider("claude", "");
    let before = p.model.clone();
    assert!(!super::apply_soft_model(&mut p, &task, &db));
    assert_eq!(p.model, before, "a cooling soft model is not passed again");
    // Once the cooldown has passed, the soft model applies again.
    db.set_model_cooldown("claude", "claude-opus-5-5", "2000-01-01T00:00:00Z")
        .unwrap();
    let mut p = stub_provider("claude", "");
    assert!(super::apply_soft_model(&mut p, &task, &db));
}

/// A TUI session slot (`cli-default`) idle with undelivered work.
fn idle_session_fixture(
    dir: &std::path::Path,
    extra: &str,
) -> (std::sync::Arc<Shared>, std::path::PathBuf) {
    let shared = Shared::from_config(dir.join("c.toml"), slot_cfg(dir, extra)).unwrap();
    let repo = dir.join("app");
    worktree::init_sample_repo(&repo).unwrap();
    park_with_edit(&shared.db, dir, &repo, "cli-default", "waiting");
    (shared, repo)
}

/// `[worktree] held_slot_idle_release`: a session idle past the window is
/// released through the same save-then-release path, the work saved under
/// `refs/atr/leftover/...`; one active within the window is kept.
#[test]
fn idle_session_past_the_window_is_released_and_an_active_one_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_idle_release = \"24h\"\n";
    let (shared, repo) = idle_session_fixture(dir.path(), extra);
    let cfg = shared.config.snapshot();
    assert_eq!(
        cfg.worktree.held_slot_idle_release,
        Some(std::time::Duration::from_secs(24 * 3600))
    );

    // Active within the window: the status shows the policy, nothing happens.
    let now = jiff::Timestamp::now();
    let held = crate::poolslots::held(&cfg, &shared.db, now).unwrap();
    assert_eq!(held.len(), 1);
    assert!(matches!(
        held[0].release,
        crate::poolslots::AutoRelease::At(_)
    ));
    let note = crate::poolslots::held_note(&held[0], now);
    assert!(note.contains("auto-release in 23h"), "{note}");
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(23)).is_empty());
    assert_eq!(
        crate::poolslots::held(&cfg, &shared.db, now).unwrap().len(),
        1
    );

    // A session with a turn running is not held at all, whatever the age.
    shared.db.set_status("cli-default", "running").unwrap();
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(99)).is_empty());
    shared.db.set_status("cli-default", "waiting").unwrap();

    // Idle past the window: released, work saved, status kept.
    let done = crate::poolslots::auto_release(&shared, hours_from_now(25));
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(done[0].released.task, "cli-default");
    assert!(
        done[0].reason.contains("(held_slot_idle_release 1d)"),
        "{}",
        done[0].reason
    );
    let saved = done[0].released.saved.clone().expect("the edit is saved");
    assert!(saved.starts_with("refs/atr/leftover/claude-0-"), "{saved}");
    let out = std::process::Command::new("git")
        .args(["show", &format!("{saved}:README.md")])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "undelivered edit\n");
    assert_eq!(
        shared.db.get_task("cli-default").unwrap().unwrap().status,
        "waiting"
    );
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(99)).is_empty());
}

/// Off by default: an idle session keeps its slot however old, and the
/// default config has no idle policy.
#[test]
fn idle_session_release_is_off_by_default() {
    assert_eq!(
        crate::config::WorktreeConfig::default().held_slot_idle_release,
        None
    );
    let dir = tempfile::tempdir().unwrap();
    let (shared, _repo) = idle_session_fixture(dir.path(), "");
    let cfg = shared.config.snapshot();
    assert_eq!(cfg.worktree.held_slot_idle_release, None);
    let held = crate::poolslots::held(&cfg, &shared.db, jiff::Timestamp::now()).unwrap();
    assert_eq!(held[0].release, crate::poolslots::AutoRelease::Never);
    assert!(
        crate::poolslots::held_note(&held[0], jiff::Timestamp::now())
            .contains("held_slot_idle_release is off")
    );
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(1000)).is_empty());
    assert_eq!(
        crate::poolslots::held(&cfg, &shared.db, hours_from_now(1000))
            .unwrap()
            .len(),
        1
    );
}

/// A stub Telegram API that counts the `sendMessage` calls it gets.
#[allow(clippy::type_complexity)]
fn count_telegram_sends() -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = std::sync::Arc::new(AtomicUsize::new(0));
    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let (c, st) = (count.clone(), stop.clone());
    let sent = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let bodies = sent.clone();
    std::thread::spawn(move || {
        while let Ok((mut s, _)) = listener.accept() {
            if st.load(Ordering::SeqCst) {
                return;
            }
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        break;
                    }
                }
            }
            bodies
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf).to_string());
            c.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
            );
        }
    });
    (base, count, stop, sent)
}

/// The release of a held slot notifies once (`held`, naming the slot and the
/// saved ref); a shadow task's release sends nothing.
fn release_and_count_notifies(
    shadow: bool,
) -> (usize, Vec<crate::poolslots::AutoReleased>, Vec<String>) {
    use std::sync::atomic::Ordering;
    let (base, count, stop, sent) = count_telegram_sends();
    std::env::set_var("ATR_HELD_NOTIFY_TEST_TOKEN", "tok");
    let dir = tempfile::tempdir().unwrap();
    let extra = format!(
        "[worktree]\nheld_slot_release_after = \"24h\"\n[telegram]\nenabled = false\nbot_token_env = \"ATR_HELD_NOTIFY_TEST_TOKEN\"\nallowed_chat_ids = [42]\napi_base = \"{base}\"\n"
    );
    let (shared, _repo, _wt) = held_slot_fixture(dir.path(), &extra, "needs_attention");
    if shadow {
        shared.db.mark_shadow("gh-1").unwrap();
    }
    let done = crate::poolslots::auto_release(&shared, hours_from_now(25));
    let n = count.load(Ordering::SeqCst);
    // A second pass has nothing left to release or notify.
    assert!(crate::poolslots::auto_release(&shared, hours_from_now(26)).is_empty());
    assert_eq!(count.load(Ordering::SeqCst), n);
    stop.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(base.trim_start_matches("http://"));
    let bodies = sent.lock().unwrap().clone();
    (n, done, bodies)
}

#[test]
fn a_slot_release_notifies_once_and_a_shadow_release_does_not() {
    let (n, done, bodies) = release_and_count_notifies(false);
    assert_eq!(done.len(), 1, "{done:?}");
    assert_eq!(n, 1, "one notification for one release");
    let saved = done[0].released.saved.clone().unwrap();
    assert!(
        bodies[0].contains("released idle slot claude-0"),
        "{}",
        bodies[0]
    );
    assert!(
        bodies[0].contains(&format!("work saved at {saved}")),
        "{}",
        bodies[0]
    );

    let (n, done, _) = release_and_count_notifies(true);
    assert_eq!(done.len(), 1, "the shadow slot is still released: {done:?}");
    assert_eq!(n, 0, "a shadow task sends nothing");
}

/// `atr doctor` ages a session slot by `held_slot_idle_release` and words its
/// hint from the rows it warns about (not from rows inside the grace).
#[test]
fn doctor_held_slot_age_follows_the_session_key_and_the_warned_rows() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"off\"\nheld_slot_idle_release = \"6h\"\n";
    let (shared, _repo) = idle_session_fixture(dir.path(), extra);
    let cfg = shared.config.snapshot();
    let mut checks = Vec::new();
    // Due for 5 minutes: inside the grace, no warning.
    let inside = jiff::Timestamp::now() + SignedDuration::from_mins(6 * 60 + 5);
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, inside);
    assert!(checks.is_empty(), "{:?}", checks.first().map(|c| &c.detail));
    // Past the grace: warned, with the session hint and no "auto-release is off".
    let past = jiff::Timestamp::now() + SignedDuration::from_hours(8);
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, past);
    assert_eq!(checks.len(), 1);
    let hint = checks[0].hint.as_deref().unwrap();
    assert!(hint.contains("held_slot_idle_release"), "{hint}");
    assert!(!hint.contains("auto-release is off"), "{hint}");
    // With the session key off the session is never warned about.
    let off = "[worktree]\nheld_slot_release_after = \"off\"\n";
    let dir2 = tempfile::tempdir().unwrap();
    let (shared2, _r) = idle_session_fixture(dir2.path(), off);
    let cfg2 = shared2.config.snapshot();
    let mut none = Vec::new();
    crate::doctor::held_slot_age_check_with_db(&mut none, &cfg2, &shared2.db, hours_from_now(99));
    assert!(none.is_empty());
}

/// A task held with auto-release off is warned with the "set the key" hint
/// even while a session slot has only just become due (inside the grace).
#[test]
fn doctor_hint_for_a_task_is_not_replaced_by_a_session_inside_the_grace() {
    let dir = tempfile::tempdir().unwrap();
    let extra = "[worktree]\nheld_slot_release_after = \"off\"\nheld_slot_idle_release = \"24h\"\n";
    let shared =
        Shared::from_config(dir.path().join("c.toml"), slot_cfg(dir.path(), extra)).unwrap();
    let repo = dir.path().join("app");
    worktree::init_sample_repo(&repo).unwrap();
    for key in ["gh-1", "cli-default"] {
        shared
            .db
            .upsert_task(key, &repo.display().to_string(), None)
            .unwrap();
        shared.db.set_status(key, "running").unwrap();
        let (slot, _dest) =
            prepare_pool_slot(&shared.db, dir.path(), &repo, "claude", key, None, 2, &[])
                .unwrap()
                .expect("free slot");
        let wt = worktree::acquire_pool_worktree(
            &repo,
            dir.path(),
            "claude",
            slot,
            key,
            "atr",
            "main",
            true,
            false,
        )
        .unwrap();
        shared
            .db
            .set_worktree(key, &wt.display().to_string())
            .unwrap();
        std::fs::write(wt.join("README.md"), "undelivered edit\n").unwrap();
        shared.db.set_status(key, "waiting").unwrap();
    }
    let cfg = shared.config.snapshot();
    let mut checks = Vec::new();
    // The session is 5 minutes past its 24h (inside the grace); the task
    // (release off) is older than 24h and warned.
    let at = jiff::Timestamp::now() + SignedDuration::from_mins(24 * 60 + 5);
    crate::doctor::held_slot_age_check_with_db(&mut checks, &cfg, &shared.db, at);
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert!(checks[0].detail.contains("gh-1"), "{}", checks[0].detail);
    assert!(!checks[0].detail.contains("cli-default"));
    let hint = checks[0].hint.as_deref().unwrap();
    assert!(hint.contains("auto-release is off"), "{hint}");
    assert!(!hint.contains("held_slot_idle_release"), "{hint}");
}

#[test]
fn code_ending_for_delivery_gap_distinguishes_uncommitted_and_noop_from_push_refused() {
    let uncommitted = code_ending_for_delivery_gap(
        "feature/x",
        "2 uncommitted files in the worktree",
        None,
        "VERDICT: PASS".into(),
    );
    assert!(matches!(
        uncommitted,
        crate::output::CodeEnding::NotDelivered { .. }
    ));
    let body = crate::output::code_pr_comment_body("demo-1", &uncommitted);
    assert!(
        body.contains("2 uncommitted files in the worktree"),
        "{body}"
    );
    assert!(!body.contains("push refused"), "{body}");
    assert_eq!(
        crate::lane_verdict::parse(&body).map(|(v, _)| v),
        Some(crate::lane_verdict::Verdict::NotProven)
    );

    let nothing =
        code_ending_for_delivery_gap("feature/x", "no commit past abcdef0", None, String::new());
    assert!(matches!(
        nothing,
        crate::output::CodeEnding::NotDelivered { .. }
    ));
    let body = crate::output::code_pr_comment_body("demo-2", &nothing);
    assert!(body.contains("no commit past abcdef0"), "{body}");
    assert!(!body.contains("push refused"), "{body}");

    let refused = code_ending_for_delivery_gap(
        "feature/x",
        "1 unpushed commit and no pull request",
        Some("git push to origin failed: protected branch".into()),
        "VERDICT: PASS".into(),
    );
    assert!(matches!(
        refused,
        crate::output::CodeEnding::PushRefused { .. }
    ));
    let body = crate::output::code_pr_comment_body("demo-3", &refused);
    assert!(
        body.contains("push refused") && body.contains("protected branch"),
        "{body}"
    );
}

#[test]
fn git_diff_says_unavailable_when_git_times_out_or_fails() {
    let git = |dir: &std::path::Path, args: &[&str]| {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success());
    };
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path();
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-qm", "init"]);
    assert_eq!(
        git_diff(repo),
        "(no unstaged diff; review the branch)",
        "a clean tree is the empty-diff sentence"
    );
    // A hanging fsmonitor hook makes `git diff` run past the limit.
    git(repo, &["config", "core.fsmonitor", "sleep 20 #"]);
    let out =
        crate::util::with_git_timeout(std::time::Duration::from_millis(400), || git_diff(repo));
    assert_eq!(out, "(git diff unavailable)");
    // Not a repository: git exits non-zero, which is not an empty diff.
    let plain = tempfile::tempdir().unwrap();
    assert_eq!(git_diff(plain.path()), "(git diff unavailable)");
}

/// #667: a limit set only on the worker's `[[provider]]` guards the
/// built-in review too, and the review's usage is stored under every source
/// of limits (none included), so its tokens count toward the task total.
#[tokio::test]
async fn review_counts_under_the_worker_provider_limits_and_without_any() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let worker_cli = fake_cli(dir.path(), "worker-cli");
    let rev_cli = dir.path().join("rev-cli");
    crate::test_exec::write_exec(
        &rev_cli,
        "#!/bin/sh\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"looks fine\",\"session_id\":\"s1\",\"usage\":{\"input_tokens\":30,\"output_tokens\":9}}'\n",
    );
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
driver = "rev"
[review]
enabled = true
[[provider]]
name = "worker"
kind = "claude"
cli = "{worker}"
max_tokens = 100
[[provider]]
name = "rev"
kind = "claude"
cli = "{rev}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
        worker = worker_cli.display(),
        rev = rev_cli.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    let db = &shared.db;
    let worker = cfg.provider("worker").unwrap().clone();
    assert_eq!(worker.kill_switch.max_tokens, Some(100));
    let mut unlimited = worker.clone();
    unlimited.kill_switch = crate::kill_switch::Limits::default();
    for (key, input) in [("spent", 150), ("fresh", 10), ("open", 150)] {
        db.upsert_task(key, "/repo", None).unwrap();
        let run = db.start_run(key, "worker", "m").unwrap();
        db.insert_usage(run, None, "worker", input, 0, 0, 0, None, None, "{}")
            .unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
    }
    let wt = dir.path();
    // (task, worker provider, runs after, tokens after)
    for (key, provider, runs, tokens) in [
        ("spent", &worker, 1, 150),
        ("fresh", &worker, 2, 49),
        ("open", &unlimited, 2, 189),
    ] {
        let task = db.get_task(key).unwrap().unwrap();
        maybe_review(&shared, &cfg, key, &task, provider, wt, false)
            .await
            .unwrap();
        assert_eq!(db.list_runs(Some(key)).unwrap().len(), runs, "{key}");
        assert_eq!(db.task_spend(key).unwrap().tokens, tokens, "{key}");
    }
    // A review whose usage cannot be stored is an error, as on a worker
    // run, not a review that cost nothing.
    rusqlite::Connection::open(dir.path().join("s.db"))
        .unwrap()
        .execute_batch("DROP TABLE usage")
        .unwrap();
    let task = db.get_task("open").unwrap().unwrap();
    let err = maybe_review(&shared, &cfg, "open", &task, &unlimited, wt, false)
        .await
        .err()
        .expect("the usage write fails");
    assert!(format!("{err:#}").contains("review's usage"), "{err:#}");
}

/// #665: the built-in review is another start of the task. With the budget
/// used up it does not start; the worker's result stands.
#[tokio::test]
async fn review_does_not_start_once_the_budget_is_used_up() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let cli = if std::path::Path::new("/bin/true").exists() {
        "/bin/true"
    } else {
        "/usr/bin/true"
    };
    let text = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[review]
enabled = true
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
        db = dir.path().join("s.db").display(),
        root = dir.path().display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
    let cfg = crate::config::Config::from_raw(raw).unwrap();
    let shared = crate::app::Shared::from_config(dir.path().join("c.toml"), cfg.clone()).unwrap();
    let db = &shared.db;
    for key in ["spent", "fresh"] {
        db.upsert_task(key, "/repo", None).unwrap();
        db.set_task_kill_switch(
            key,
            &crate::kill_switch::Limits {
                max_tokens: Some(if key == "spent" { 100 } else { 10_000 }),
                ..Default::default()
            },
        )
        .unwrap();
        let run = db.start_run(key, "claude", "m").unwrap();
        db.insert_usage(run, None, "claude", 100, 50, 0, 0, None, None, "{}")
            .unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
    }
    let wt = dir.path();
    for (key, runs) in [("spent", 1), ("fresh", 2)] {
        let task = db.get_task(key).unwrap().unwrap();
        let worker = cfg.provider("claude").unwrap().clone();
        let after = maybe_review(&shared, &cfg, key, &task, &worker, wt, false)
            .await
            .unwrap();
        assert!(matches!(after, ReviewAfter::Skip), "{key}");
        assert_eq!(db.list_runs(Some(key)).unwrap().len(), runs, "{key}");
    }
}

/// #685: rows an older atr stored as `success` take the outcome of their
/// verdict at the next start; everything else is left alone.
#[test]
fn old_proof_lane_rows_get_their_verdict_outcome_once() {
    let dir = tempfile::tempdir().unwrap();
    let shared = shared_for_reconcile(dir.path());
    let add = |key: &str, status: &str, outcome: &str, text: &str| {
        let db = &shared.db;
        db.upsert_task(key, "/nonexistent", Some(7)).unwrap();
        let run = db.start_run(key, "claude", "m").unwrap();
        db.finish_run(run, outcome, Some(0)).unwrap();
        db.set_task_result(key, text, "", None).unwrap();
        db.set_status(key, status).unwrap();
    };
    let rows = [
        (
            "demo-1-ios",
            "waiting",
            "success",
            "VERDICT: FLAKY 2/3",
            "proof_flaky",
        ),
        (
            "demo-2-ios",
            "done",
            "checked",
            "VERDICT: FAIL",
            "proof_failed",
        ),
        (
            "demo-3-android",
            "waiting",
            "success",
            "no line",
            "not_proven",
        ),
        (
            "demo-4-ios",
            "waiting",
            "success",
            "VERDICT: PASS",
            "success",
        ),
        (
            "demo-5-ios",
            "waiting",
            "stalled",
            "VERDICT: FAIL",
            "stalled",
        ),
        (
            "demo-6-ios",
            "queued",
            "success",
            "VERDICT: FAIL",
            "success",
        ),
        ("demo-7", "waiting", "success", "VERDICT: FAIL", "success"),
        (
            "demo-10-ios",
            "waiting",
            "success",
            r#"{"result":"No simulator available"}"#,
            "not_proven",
        ),
    ];
    for (key, status, outcome, text, _) in rows {
        add(key, status, outcome, text);
    }
    // An older atr's built-in review of a proof lane is not the proof.
    let review = r#"{"verdict":"approve"}"#;
    add("demo-8-ios", "waiting", "success", review);
    add("demo-11-ios", "waiting", "success", "");
    let run = shared.db.list_runs(Some("demo-11-ios")).unwrap()[0].id;
    let raw = r#"{"structuredOutput":{"verdict":"approve"},"sessionId":"s"}"#;
    shared.db.insert_event(run, "result", raw).unwrap();
    // The run's own message wins over a result text of another run.
    add("demo-9-ios", "waiting", "success", "VERDICT: FLAKY");
    let run = shared.db.list_runs(Some("demo-9-ios")).unwrap()[0].id;
    let own = serde_json::json!({"type": "result", "subtype": "success",
        "result": "VERDICT: PASS"});
    shared
        .db
        .insert_event(run, "result", &own.to_string())
        .unwrap();

    assert_eq!(backfill_lane_outcomes(&shared).unwrap(), 4);
    for key in ["demo-8-ios", "demo-9-ios", "demo-11-ios"] {
        let got = shared.db.last_run_outcome(key).unwrap();
        assert_eq!(got.as_deref(), Some("success"), "{key}");
    }
    for (key, .., want) in rows {
        let got = shared.db.last_run_outcome(key).unwrap();
        assert_eq!(got.as_deref(), Some(want), "{key}");
    }
    assert_eq!(backfill_lane_outcomes(&shared).unwrap(), 0);

    // A run another process started since is the newest: the older one, read
    // before it, keeps its outcome.
    let db = &shared.db;
    let old = db.list_runs(Some("demo-4-ios")).unwrap()[0].id;
    let newer = db.start_run("demo-4-ios", "claude", "m").unwrap();
    assert!(!db.set_latest_run_outcome(old, "proof_flaky").unwrap());
    assert_eq!(db.run_outcome(old).unwrap().as_deref(), Some("success"));
    assert!(db.set_latest_run_outcome(newer, "proof_flaky").unwrap());
}

use super::*;
use crate::config::Provider;
use std::time::Duration;

fn build_command(
    p: &Provider,
    worktree: &Path,
    prompt_path: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
) -> CommandSpec {
    super::build_command(p, worktree, prompt_path, prompt, session, new_session)
        .expect("build_command")
}

#[allow(clippy::too_many_arguments)]
fn build_command_opts(
    p: &Provider,
    worktree: &Path,
    prompt_path: &Path,
    prompt: &str,
    session: Option<&str>,
    new_session: bool,
    fork_from: Option<&str>,
    system_prompt: Option<&Path>,
) -> CommandSpec {
    super::build_command_opts(
        p,
        worktree,
        prompt_path,
        prompt,
        session,
        new_session,
        fork_from,
        system_prompt,
    )
    .expect("build_command_opts")
}

pub(crate) fn stub(kind: &str) -> Provider {
    Provider {
        name: kind.into(),
        kind: kind.into(),
        preset: String::new(),
        enabled: true,
        cli: PathBuf::from(kind),
        legacy_expected_version: false,
        version_args: vec!["--version".into()],
        model: "m".into(),
        fallback_models: vec![],
        model_flag: if kind == "codex" {
            "-m".into()
        } else {
            "--model".into()
        },
        max_parallel: 1,
        cooldown_after_limit: Duration::from_secs(1),
        degraded_after_stall: Duration::from_secs(2),
        heartbeat_timeout: Duration::from_secs(1),
        run_timeout: Duration::from_secs(1),
        resume_flag: if kind == "agy" {
            "--conversation".into()
        } else {
            "--resume".into()
        },
        session_id_flag: String::new(),
        cwd_flag: String::new(),
        permission_mode: String::new(),
        permission_mode_flag: "--permission-mode".into(),
        prompt_mode: if kind == "gemini" || kind == "agy" {
            "stdin".into()
        } else {
            "arg".into()
        },
        prompt_file_prefix: "@".into(),
        profile: String::new(),
        sandbox: "workspace-write".into(),
        args: if kind == "codex" {
            vec![]
        } else if kind == "gemini" {
            vec![
                "--output-format".into(),
                "stream-json".into(),
                "--skip-trust".into(),
                "--approval-mode".into(),
                "yolo".into(),
            ]
        } else if kind == "agy" {
            vec![
                "--output-format".into(),
                "stream-json".into(),
                "--input-format".into(),
                "stream-json".into(),
                "--dangerously-skip-permissions".into(),
            ]
        } else {
            vec!["-p".into()]
        },
        extra_args: vec![],
        config_overrides: if kind == "codex" {
            vec!["model_provider=\"openai\"".into()]
        } else {
            vec![]
        },
        quota: vec![],
        reported_usage: String::new(),
        skip_at: 0.9,
        reported_usage_interval: Duration::from_secs(600),
        reported_usage_timeout: Duration::from_secs(20),
        health: Default::default(),
        plugin: false,
        max_turns: 0,
        cache_window: Duration::from_secs(3600),
        keepwarm: None,
        system_prompt_flag: crate::config::default_system_prompt_flag(kind).into(),
        keep_alive: String::new(),
        capabilities: Vec::new(),
        allow_shell: false,
        native_agents_md: false,
        kill_switch: Default::default(),
    }
}

#[test]
fn cost_kind_plan_when_no_dollars() {
    assert_eq!(usage_cost_kind(None), "plan");
    assert_eq!(usage_cost_kind(Some(0.01)), "est");
}

#[test]
fn codex_kind_stores_uncached_input() {
    let v: Value = serde_json::from_str(
        r#"{"usage":{"input_tokens":200,"cached_input_tokens":160,"cache_write_input_tokens":10,"output_tokens":30}}"#,
    )
    .unwrap();
    let spark = extract_usage("codex", &v);
    assert_eq!(spark.input, 40);
    assert_eq!(spark.cache_read, 160);
    assert_eq!(spark.cache_write, 10);
    let hit = cache_hit_ratio("codex", &spark).unwrap();
    assert!(
        (hit - 160.0 / 200.0).abs() < 1e-9,
        "codex hit {hit} (cache_read / original input, no cache_write)"
    );
    let claude_shaped = extract_usage(
        "claude",
        &serde_json::from_str(
            r#"{"usage":{"input_tokens":100,"cache_read_input_tokens":800,"cache_creation_input_tokens":20,"output_tokens":50}}"#,
        )
        .unwrap(),
    );
    assert_eq!(
        claude_shaped.input, 100,
        "non-codex input stays uncached as reported"
    );
    assert_eq!(claude_shaped.cache_read, 800);
}

#[test]
fn claude_result_shape() {
    let line = r#"{"type":"result","subtype":"success","session_id":"s1","total_cost_usd":0.02,"usage":{"input_tokens":11,"cache_creation_input_tokens":22,"cache_read_input_tokens":33,"output_tokens":44}}"#;
    match parse_line("claude", line).unwrap() {
        ParsedEvent::Usage { usage, .. } => {
            assert_eq!(usage.input, 11);
            assert_eq!(usage.cache_write, 22);
            assert_eq!(usage.cache_read, 33);
            assert_eq!(usage.output, 44);
            assert_eq!(usage.cost_usd, Some(0.02));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        session_id(&serde_json::from_str(line).unwrap()).as_deref(),
        Some("s1")
    );
}

#[test]
fn grok_json_shape() {
    let blob = r#"{"text":"hi","sessionId":"g1","usage":{"input_tokens":1,"cache_read_input_tokens":2,"cache_creation_input_tokens":3,"output_tokens":4,"reasoning_tokens":5,"total_tokens":6},"total_cost_usd":0.01}"#;
    let evs = parse_blob("grok", blob);
    let usage = evs
        .iter()
        .find_map(|e| match e {
            ParsedEvent::Usage { usage, .. } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input, 1);
    assert_eq!(usage.cache_read, 2);
    assert_eq!(usage.cache_write, 3);
    assert_eq!(usage.output, 4);
    assert_eq!(usage.cost_usd, Some(0.01));
}

#[test]
fn cursor_camel_case() {
    let line = r#"{"type":"result","subtype":"success","result":"ok","session_id":"c1","usage":{"inputTokens":8,"outputTokens":9,"cacheReadTokens":10,"cacheWriteTokens":11}}"#;
    match parse_line("cursor", line).unwrap() {
        ParsedEvent::Usage { usage, .. } => {
            assert_eq!(
                usage,
                UsageNumbers {
                    input: 8,
                    output: 9,
                    cache_read: 10,
                    cache_write: 11,
                    cost_usd: None
                }
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn codex_events() {
    let started = r#"{"type":"thread.started","thread_id":"thr-1"}"#;
    assert_eq!(
        parse_line("codex", started),
        Some(ParsedEvent::Session("thr-1".into()))
    );
    let done = r#"{"type":"turn.completed","usage":{"input_tokens":200,"cached_input_tokens":160,"cache_write_input_tokens":10,"output_tokens":30,"reasoning_output_tokens":8}}"#;
    match parse_line("codex", done).unwrap() {
        ParsedEvent::Usage { usage, .. } => {
            assert_eq!(usage.input, 40, "uncached = input - cached");
            assert_eq!(usage.cache_read, 160);
            assert_eq!(usage.cache_write, 10);
            assert_eq!(usage.output, 30);
            let hit = cache_hit_ratio("codex", &usage).unwrap();
            assert!(
                (hit - 160.0 / 200.0).abs() < 1e-9,
                "hit {hit} want 80% (160/200), not 160/210 from extra cache_write"
            );
        }
        other => panic!("{other:?}"),
    }
    let fail = r#"{"type":"turn.failed","error":{"message":"rate limit exceeded"}}"#;
    match parse_line("codex", fail).unwrap() {
        ParsedEvent::Failed(m) => assert!(m.contains("rate limit")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn opencode_json_events() {
    let start = r#"{"type":"step_start","sessionID":"ses_abc","part":{"type":"step-start"}}"#;
    match parse_line("opencode", start).unwrap() {
        ParsedEvent::Session(id) => assert_eq!(id, "ses_abc"),
        other => panic!("{other:?}"),
    }
    let done = r#"{"type":"step_finish","sessionID":"ses_abc","part":{"type":"step-finish","reason":"stop","cost":0.001,"tokens":{"input":671,"output":8,"reasoning":0,"cache":{"read":21415,"write":0}}}}"#;
    match parse_line("opencode", done).unwrap() {
        ParsedEvent::Usage { usage, .. } => {
            assert_eq!(usage.input, 671);
            assert_eq!(usage.output, 8);
            assert_eq!(usage.cache_read, 21415);
            assert_eq!(usage.cost_usd, Some(0.001));
        }
        other => panic!("{other:?}"),
    }
    let err = r#"{"type":"error","sessionID":"ses_abc","error":{"name":"APIError","data":{"message":"unauthorized","statusCode":401}}}"#;
    match parse_line("opencode", err).unwrap() {
        ParsedEvent::Failed(m) => assert!(m.contains("unauthorized"), "{m}"),
        other => panic!("{other:?}"),
    }
    let ev: Value = serde_json::from_str(err).unwrap();
    assert_eq!(classify_error_value(&ev), Some(ErrorClass::Auth));
}

#[test]
fn gemini_stream_json_and_json_blob() {
    let init = r#"{"type":"init","timestamp":"2026-01-01T00:00:00.000Z","session_id":"ses-g1","model":"gemini-2.5-pro"}"#;
    match parse_line("gemini", init).unwrap() {
        ParsedEvent::Session(id) => assert_eq!(id, "ses-g1"),
        other => panic!("{other:?}"),
    }
    let msg =
        r#"{"type":"message","timestamp":"t","role":"assistant","content":"hi","delta":true}"#;
    assert_eq!(parse_line("gemini", msg), Some(ParsedEvent::Heartbeat));
    let result = r#"{"type":"result","timestamp":"t","status":"success","session_id":"ses-g1","stats":{"total_tokens":25113,"input_tokens":24939,"output_tokens":20,"cached":21263,"input":24939,"duration_ms":100,"tool_calls":0,"models":{"gemini-2.5-pro":{"tokens":{"prompt":24939,"candidates":20,"total":25113,"cached":21263,"thoughts":154,"tool":0}}}}}"#;
    match parse_line("gemini", result).unwrap() {
        ParsedEvent::Usage {
            usage,
            result_text,
            is_error,
            ..
        } => {
            assert_eq!(usage.input, 24939 - 21263);
            assert_eq!(usage.output, 20);
            assert_eq!(usage.cache_read, 21263);
            assert!(usage.cost_usd.is_none());
            assert!(!is_error);
            assert!(result_text.is_none());
        }
        other => panic!("{other:?}"),
    }
    let blob = r#"{"response":"The capital of France is Paris.","stats":{"models":{"gemini-2.5-pro":{"tokens":{"prompt":100,"candidates":8,"total":108,"cached":40,"thoughts":0,"tool":0}}}}}"#;
    let evs = parse_blob("gemini", blob);
    let usage = evs
        .iter()
        .find_map(|e| match e {
            ParsedEvent::Usage {
                usage,
                result_text,
                is_error,
                ..
            } => {
                assert_eq!(
                    result_text.as_deref(),
                    Some("The capital of France is Paris.")
                );
                assert!(!*is_error);
                Some(usage.clone())
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input, 60);
    assert_eq!(usage.output, 8);
    assert_eq!(usage.cache_read, 40);

    let fixture = include_str!("../../tests/fixtures/usage/gemini.json");
    let fixture_evs = parse_blob("gemini", fixture);
    let fixture_usage = fixture_evs
        .iter()
        .find_map(|e| match e {
            ParsedEvent::Usage { usage, .. } => Some(usage.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(fixture_usage.input, 24939 - 21263);
    assert_eq!(fixture_usage.output, 20);
    assert_eq!(fixture_usage.cache_read, 21263);

    let auth =
        r#"{"response":"","error":{"type":"AuthError","message":"not authenticated","code":401}}"#;
    match parse_blob("gemini", auth).into_iter().find(|e| {
        matches!(
            e,
            ParsedEvent::Failed(_) | ParsedEvent::Usage { is_error: true, .. }
        )
    }) {
        Some(ParsedEvent::Failed(m)) => assert!(m.contains("not authenticated"), "{m}"),
        Some(ParsedEvent::Usage { is_error, raw, .. }) => {
            assert!(is_error);
            assert_eq!(classify_error_value(&raw), Some(ErrorClass::Auth));
        }
        other => panic!("{other:?}"),
    }
    let auth_ev: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"AuthError","message":"not authenticated","code":401}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&auth_ev), Some(ErrorClass::Auth));
    let turns: Value = serde_json::from_str(
        r#"{"type":"error","severity":"error","message":"Maximum session turns exceeded"}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&turns), Some(ErrorClass::Limit));
}

#[test]
fn gemini_command_uses_stdin_not_argv_prompt() {
    let p = stub("gemini");
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "SECRET-PROMPT",
        Some("ses-g1"),
        false,
    );
    assert_eq!(spec.program, PathBuf::from("gemini"));
    assert!(
        spec.args
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]),
        "{:?}",
        spec.args
    );
    assert!(
        spec.args.iter().any(|a| a == "--skip-trust"),
        "{:?}",
        spec.args
    );
    assert!(
        spec.args.windows(2).any(|w| w == ["--model", "m"]),
        "{:?}",
        spec.args
    );
    assert!(
        spec.args.windows(2).any(|w| w == ["--resume", "ses-g1"]),
        "{:?}",
        spec.args
    );
    assert!(
        spec.args
            .windows(2)
            .any(|w| w == ["--approval-mode", "yolo"]),
        "{:?}",
        spec.args
    );
    assert!(
        !spec
            .args
            .iter()
            .any(|a| a == "-p" || a == "--yolo" || a == "-y"),
        "gemini --prompt is a string flag; do not pass boolean -p/--yolo: {:?}",
        spec.args
    );
    assert!(!spec.args.iter().any(|a| a.contains("SECRET-PROMPT")));
    assert_eq!(spec.stdin_text.as_deref(), Some("SECRET-PROMPT"));
    assert_eq!(spec.cwd, PathBuf::from("/wt"));
}

/// Real `agy` 1.5.31 output (#524), ids and paths made neutral.
const AGY_FIRST_JSON: &str = include_str!("../../tests/fixtures/usage/agy-first.json");
const AGY_RESUME: &str = include_str!("../../tests/fixtures/usage/agy-resume.jsonl");
const AGY_TOOLS: &str = include_str!("../../tests/fixtures/usage/agy-tools.jsonl");

fn hit(kind: &str, u: &UsageNumbers) -> f64 {
    cache_hit_ratio(kind, u).unwrap()
}

#[test]
fn agy_first_run_has_no_cache_and_keeps_all_input() {
    // `--output-format json`, a new conversation: the one object is the turn.
    let u = sum_blob_usage("agy", AGY_FIRST_JSON);
    assert_eq!((u.input, u.output, u.cache_read), (21952, 23, 0));
    assert_eq!(hit("agy", &u), 0.0);
}

#[test]
fn agy_resumed_run_counts_its_steps_not_the_conversation_total() {
    // `--conversation <id>` on the conversation above. The step: input 2290,
    // cache_read 19895. The result: the conversation total, input 24242
    // (21952 + 2290), output 45 (23 + 22).
    let u = sum_blob_usage("agy", AGY_RESUME);
    assert_eq!((u.input, u.output, u.cache_read), (2290, 22, 19895));
    // cache_read far above a small input no longer clamps input to 0.
    assert!(u.cache_read > u.input && u.input > 0);
    let h = hit("agy", &u);
    assert!((h - 19895.0 / (2290.0 + 19895.0)).abs() < 1e-9, "{h}");
    assert!(h < 1.0);
}

#[test]
fn agy_multi_step_run_adds_every_finished_step_once() {
    // A new conversation with two tool calls: three model calls, and their sum
    // equals the result's total (the conversation is this run alone).
    let u = sum_blob_usage("agy", AGY_TOOLS);
    assert_eq!(
        (u.input, u.output, u.cache_read),
        (9494 + 2445 + 2150, 174 + 63 + 56, 7264 + 7660)
    );
    let total = AGY_TOOLS
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["event"] == "result")
        .unwrap();
    let total = &total["result"]["usage"];
    assert_eq!(total["input_tokens"], u.input);
    assert_eq!(total["output_tokens"], u.output);
    assert_eq!(total["cache_read_tokens"], u.cache_read);
    let h = hit("agy", &u);
    assert!((0.4..0.6).contains(&h), "{h}");
}

/// The runner's view of a run: summed usage and every usage event's raw.
fn agy_run_from(text: &str) -> Option<(UsageNumbers, Value)> {
    agy_run_from_resume(text, false)
}

fn agy_run_from_resume(text: &str, sent_session: bool) -> Option<(UsageNumbers, Value)> {
    let mut summed = UsageNumbers::default();
    let mut raws = Vec::new();
    for ev in parse_blob("agy", text) {
        if let ParsedEvent::Usage { usage, raw, .. } = ev {
            summed.merge(&usage);
            raws.push(raw);
        }
    }
    agy_run_usage(&summed, &raws, sent_session)
}

#[test]
fn agy_run_usage_steps_first_then_a_one_turn_total_else_unknown() {
    // Steps seen: their sum, and the record reads back as the same numbers.
    let (u, record) = agy_run_from(AGY_RESUME).unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (2290, 22, 19895));
    let back = extract_usage("agy", &record);
    assert_eq!(
        (back.input, back.output, back.cache_read),
        (2290, 22, 19895)
    );
    assert_eq!(record["result"]["num_turns"], 2);
    // `--output-format json`, one turn: the object is this run.
    let (u, _) = agy_run_from(AGY_FIRST_JSON).unwrap();
    assert_eq!((u.input, u.cache_read), (21952, 0));
    // A stream with no finished step (only the result).
    let no_steps: String = AGY_RESUME
        .lines()
        .filter(|l| !l.contains("\"usage\"") || l.contains("\"event\":\"result\""))
        .map(|l| format!("{l}\n"))
        .collect();
    assert_eq!(sum_blob_usage("agy", &no_steps), UsageNumbers::default());
    // ... on a resumed conversation (num_turns 2): unknown, not zeros.
    assert!(agy_run_from(&no_steps).is_none());
    // ... on a one-turn conversation: the result's total.
    let one_turn = no_steps.replace("\"num_turns\":2", "\"num_turns\":1");
    let (u, _) = agy_run_from(&one_turn).unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (24242, 45, 19895));
    // A json-mode object of a resumed conversation: unknown as well.
    let resumed_json = AGY_FIRST_JSON.replace("\"num_turns\":1", "\"num_turns\":3");
    assert!(agy_run_from(&resumed_json).is_none());
    // No `num_turns` (#533): the total is this run only on a new
    // conversation (no `--conversation` sent); a continued one without the
    // field is unknown, never the
    // conversation's total stored as one run.
    let no_turns = no_steps.replace("\"num_turns\":2,", "");
    assert!(!no_turns.contains("num_turns"));
    assert!(agy_run_from_resume(&no_turns, true).is_none());
    let (u, _) = agy_run_from_resume(&no_turns, false).unwrap();
    assert_eq!((u.input, u.output, u.cache_read), (24242, 45, 19895));
    // `num_turns` wins over the sent-session flag when present.
    assert!(agy_run_from_resume(&no_steps, false).is_none());
    assert!(agy_run_from_resume(&one_turn, true).is_some());
    // Steps are summed whatever the flag says.
    assert!(agy_run_from_resume(AGY_RESUME, true).is_some());
    // `thinking_tokens` are inside `output_tokens` in every recorded usage
    // (total = input + output), so the stored output already counts them.
    for text in [AGY_FIRST_JSON, AGY_RESUME, AGY_TOOLS] {
        for v in text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            let u = v
                .pointer("/usage")
                .or_else(|| v.pointer("/result/usage"))
                .or_else(|| v.pointer("/step_update/usage"));
            let Some(u) = u else { continue };
            assert!(u["thinking_tokens"].as_u64().unwrap() <= u["output_tokens"].as_u64().unwrap());
            assert_eq!(
                u["total_tokens"].as_u64(),
                Some(u["input_tokens"].as_u64().unwrap() + u["output_tokens"].as_u64().unwrap()),
                "{u}"
            );
        }
    }
    // A step with usage but no `state` is not counted (its DONE may follow).
    let no_state = r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"agent_response","usage":{"input_tokens":5,"output_tokens":1,"cache_read_tokens":0}}}"#;
    assert_eq!(parse_line("agy", no_state), Some(ParsedEvent::Heartbeat));
}

#[test]
fn agy_has_no_system_prompt_slot_even_with_a_flag() {
    let mut p = stub("agy");
    assert!(!has_system_prompt_slot(&p));
    p.system_prompt_flag = "--append-system-prompt-file".into();
    assert!(!has_system_prompt_slot(&p), "build_agy ignores the flag");
    assert!(has_system_prompt_slot(&stub("codex")));
    let mut claude = stub("claude");
    claude.system_prompt_flag = "--append-system-prompt-file".into();
    assert!(has_system_prompt_slot(&claude));
    claude.system_prompt_flag.clear();
    assert!(!has_system_prompt_slot(&claude));
}

#[test]
fn agy_stream_json_and_stdin_user_event() {
    let init = r#"{"event":"init","conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","init":{"cwd":"/wt","permission_mode":"always-proceed"}}"#;
    match parse_line("agy", init).unwrap() {
        ParsedEvent::Session(id) => {
            assert_eq!(id, "c3b66b04-872b-4fbe-a3a4-058a026ef20a")
        }
        other => panic!("{other:?}"),
    }
    let step = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","state":"DONE","step_type":"agent_response","usage":{"input_tokens":10,"output_tokens":2,"cache_read_tokens":1,"total_tokens":12}}}"#;
    match parse_line("agy", step).unwrap() {
        ParsedEvent::Usage {
            usage,
            result_text,
            is_error,
            ..
        } => {
            // #524: agy input already leaves the cache reads out.
            assert_eq!((usage.input, usage.output, usage.cache_read), (10, 2, 1));
            assert!(result_text.is_none());
            assert!(!is_error);
        }
        other => panic!("{other:?}"),
    }
    let active = r#"{"event":"step_update","step_update":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","state":"ACTIVE","step_type":"agent_response","text_delta":"po"}}"#;
    assert_eq!(parse_line("agy", active), Some(ParsedEvent::Heartbeat));
    let result = r#"{"event":"result","result":{"conversation_id":"c3b66b04-872b-4fbe-a3a4-058a026ef20a","status":"SUCCESS","response":"pong\n","usage":{"input_tokens":10415,"output_tokens":657,"thinking_tokens":616,"cache_read_tokens":8113,"total_tokens":11072}}}"#;
    match parse_line("agy", result).unwrap() {
        ParsedEvent::Usage {
            usage,
            result_text,
            is_error,
            ..
        } => {
            // The conversation total: the steps carry this run's tokens.
            assert_eq!(usage, UsageNumbers::default());
            assert!(!is_error);
            assert_eq!(result_text.as_deref(), Some("pong\n"));
        }
        other => panic!("{other:?}"),
    }
    let err = r#"{"event":"result","result":{"conversation_id":"x","status":"ERROR","error":"authentication required"}}"#;
    match parse_line("agy", err).unwrap() {
        ParsedEvent::Failed(m) => assert!(m.contains("authentication required"), "{m}"),
        other => panic!("{other:?}"),
    }

    let p = stub("agy");
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "SECRET-PROMPT",
        Some("conv-1"),
        false,
    );
    assert!(spec
        .args
        .windows(2)
        .any(|w| w == ["--output-format", "stream-json"]));
    assert!(spec
        .args
        .windows(2)
        .any(|w| w == ["--input-format", "stream-json"]));
    assert!(spec
        .args
        .iter()
        .any(|a| a == "--dangerously-skip-permissions"));
    assert!(spec
        .args
        .windows(2)
        .any(|w| w == ["--conversation", "conv-1"]));
    assert!(!spec.args.iter().any(|a| a == "-p" || a.contains("SECRET")));
    let stdin: serde_json::Value =
        serde_json::from_str(spec.stdin_text.as_deref().unwrap()).unwrap();
    assert_eq!(stdin["event"], "user");
    assert_eq!(stdin["message"]["content"], "SECRET-PROMPT");
    let mut confined = spec.clone();
    apply_dir_confinement(&p, &mut confined, Path::new("/notes"));
    assert!(confined
        .args
        .windows(2)
        .any(|w| w == ["--add-dir", "/notes"]));
}

#[test]
fn opencode_command_uses_file_not_argv_prompt() {
    let mut p = stub("opencode");
    p.model = "moonshotai/kimi-k2.6".into();
    p.cli = PathBuf::from("opencode");
    p.resume_flag = "--session".into();
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "SECRET-PROMPT",
        Some("ses_1"),
        false,
    );
    assert_eq!(spec.program, PathBuf::from("opencode"));
    assert!(spec.args.iter().any(|a| a == "run"));
    assert!(spec.args.windows(2).any(|w| w == ["--format", "json"]));
    assert!(spec.args.contains(&"--auto".into()));
    assert!(spec
        .args
        .windows(2)
        .any(|w| w == ["--model", "moonshotai/kimi-k2.6"]));
    assert!(spec.args.windows(2).any(|w| w == ["--session", "ses_1"]));
    assert!(spec
        .args
        .windows(2)
        .any(|w| w == ["--file", "/wt/.atr/prompt.md"]));
    // OpenCode 2.x rejects both flags ("Unrecognized flag") and exits 1.
    assert!(!spec.args.iter().any(|a| a == "--dir"), "{:?}", spec.args);
    assert!(
        !spec.args.iter().any(|a| a == "--system"),
        "{:?}",
        spec.args
    );
    assert_eq!(spec.cwd, PathBuf::from("/wt"));
    assert!(!spec.args.iter().any(|a| a.contains("SECRET-PROMPT")));
    assert!(spec.stdin_text.is_none());
}

#[test]
fn opencode_run_denies_shell_via_config_content() {
    let mut p = stub("opencode");
    p.cli = PathBuf::from("/nonexistent/opencode");
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "x",
        None,
        true,
    );
    let (_, v) = spec
        .env
        .iter()
        .find(|(k, _)| k == "OPENCODE_CONFIG_CONTENT")
        .expect("OPENCODE_CONFIG_CONTENT set");
    let j: Value = serde_json::from_str(v).unwrap();
    let denied: Vec<&str> = j["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["effect"] == "deny")
        .map(|r| r["action"].as_str().unwrap())
        .collect();
    for a in [
        "shell",
        "execute",
        "external_directory",
        "subagent",
        "skill",
    ] {
        assert!(denied.contains(&a), "{a} not denied: {v}");
    }
    // Unknown version (missing binary): the 1.x map is written too.
    assert_eq!(j["permission"]["bash"], "deny", "{v}");
    assert_eq!(j["permission"]["external_directory"], "deny", "{v}");
    assert_eq!(j["permission"]["skill"], "deny", "{v}");
    // Other CLIs get no extra env.
    let c = build_command(
        &stub("claude"),
        Path::new("/wt"),
        Path::new("/p"),
        "x",
        None,
        true,
    );
    assert!(c.env.is_empty());
}

#[test]
fn opencode_config_content_by_version_and_opt_in() {
    let v2: Value = serde_json::from_str(&opencode_config_content(Some(2), false, None)).unwrap();
    assert!(v2.get("permission").is_none(), "{v2}");
    assert!(v2["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["action"] == "shell"));
    let v1: Value = serde_json::from_str(&opencode_config_content(Some(1), false, None)).unwrap();
    assert!(v1.get("permissions").is_none(), "{v1}");
    assert_eq!(v1["permission"]["bash"], "deny");
    // allow_shell keeps the shell but still denies leaving the worktree.
    let ok: Value = serde_json::from_str(&opencode_config_content(Some(2), true, None)).unwrap();
    let acts: Vec<_> = ok["permissions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["action"].clone())
        .collect();
    assert!(!acts.contains(&Value::from("shell")), "{ok}");
    assert!(acts.contains(&Value::from("external_directory")), "{ok}");
    // The caller's own config content is kept; atr's denies come last.
    let mine =
        r#"{"model":"x/y","permissions":[{"action":"read","resource":"*","effect":"allow"}]}"#;
    let m: Value =
        serde_json::from_str(&opencode_config_content(Some(2), false, Some(mine))).unwrap();
    assert_eq!(m["model"], "x/y");
    let rules = m["permissions"].as_array().unwrap();
    assert_eq!(rules[0]["action"], "read");
    assert_eq!(rules.last().unwrap()["effect"], "deny");
    // Junk is ignored, not an error.
    assert!(opencode_config_content(None, false, Some("not json")).contains("permissions"));
}

#[test]
fn parses_opencode_versions() {
    assert_eq!(parse_opencode_major("opencode v2.0.28\n"), Some(2));
    assert_eq!(parse_opencode_major("1.0.132"), Some(1));
    assert_eq!(parse_opencode_major("opencode 1.0.132"), Some(1));
    assert_eq!(parse_opencode_major("garbage"), None);
    assert_eq!(opencode_major(Path::new("/nonexistent/opencode")), None);
}

#[test]
fn classify_only_structured_errors() {
    let success_mentions_quota: Value = serde_json::from_str(
        r#"{"type":"result","is_error":false,"result":"fixed issue 429 and mentioned quota","usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&success_mentions_quota), None);

    let limit: Value = serde_json::from_str(
        r#"{"type":"result","is_error":true,"result":"rate limit exceeded (429)"}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&limit), Some(ErrorClass::Limit));

    let auth: Value = serde_json::from_str(
        r#"{"type":"result","is_error":true,"result":"authentication failed: unauthorized"}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&auth), Some(ErrorClass::Auth));

    let failed: Value = serde_json::from_str(
        r#"{"type":"turn.failed","error":{"code":429,"message":"too many requests"}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&failed), Some(ErrorClass::Limit));

    let grok_limit: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"UsageLimitReached","message":"weekly cap"}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&grok_limit), Some(ErrorClass::Limit));
    let grok_pool: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"UsagePoolExhausted","message":"pool empty"}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&grok_pool), Some(ErrorClass::Limit));
    let grok_rl: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"RateLimited","message":"slow down"}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&grok_rl), Some(ErrorClass::Limit));

    let grok_unavail: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"ServiceUnavailable","message":"try later"}}"#,
    )
    .unwrap();
    assert_eq!(
        classify_error_value(&grok_unavail),
        Some(ErrorClass::Unavailable)
    );
    let grok_net: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"NetworkError","message":"connection reset by peer"}}"#,
    )
    .unwrap();
    assert_eq!(
        classify_error_value(&grok_net),
        Some(ErrorClass::Unavailable)
    );
    let grok_global: Value = serde_json::from_str(
        r#"{"type":"error","error":{"type":"GlobalRateLimit","message":"global"}}"#,
    )
    .unwrap();
    assert_eq!(
        classify_error_value(&grok_global),
        Some(ErrorClass::Unavailable)
    );
    let dns: Value = serde_json::from_str(
        r#"{"type":"error","error":{"message":"getaddrinfo: nodename nor servname provided"}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&dns), Some(ErrorClass::Unavailable));
    let over: Value =
        serde_json::from_str(r#"{"type":"result","is_error":true,"result":"overloaded (529)"}"#)
            .unwrap();
    assert_eq!(classify_error_value(&over), Some(ErrorClass::Unavailable));
    let gw: Value = serde_json::from_str(
        r#"{"type":"turn.failed","error":{"code":504,"message":"gateway timeout"}}"#,
    )
    .unwrap();
    assert_eq!(classify_error_value(&gw), Some(ErrorClass::Unavailable));
}

#[test]
fn keychain_lock_is_detected() {
    assert!(looks_like_keychain_lock(
        "Could not access the login keychain (locked)"
    ));
    assert!(looks_like_keychain_lock("User interaction is not allowed."));
    assert!(!looks_like_keychain_lock("cursor-agent 2026.10.01"));
}

#[tokio::test]
async fn version_check_detects_locked_keychain() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("cursor-agent");
    crate::test_exec::write_exec(
        &script,
        "#!/bin/sh\necho 'Could not access the login keychain (locked)' >&2\nexit 1\n",
    );
    let mut p = stub("cursor");
    p.cli = script;
    let v = check_version(&p).await;
    assert!(v.keychain_locked);
    assert_eq!(
        v.error.as_deref(),
        Some("keychain locked (SSH session), run inside the GUI session")
    );
}

#[test]
fn prompt_is_never_passed_on_argv() {
    let mut p = stub("claude");
    p.prompt_mode = "stdin".into();
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "SECRET PROMPT BODY",
        None,
        false,
    );
    assert!(spec.args.iter().all(|a| !a.contains("SECRET PROMPT BODY")));
    assert_eq!(spec.stdin_text.as_deref(), Some("SECRET PROMPT BODY"));

    let mut g = stub("grok");
    g.prompt_mode = "file".into();
    g.prompt_file_prefix = "--prompt-file=".into();
    let spec = build_command(
        &g,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "SECRET PROMPT BODY",
        None,
        false,
    );
    assert!(spec
        .args
        .iter()
        .any(|a| a == "--prompt-file=/wt/.atr/prompt.md"));
    assert!(spec.args.iter().all(|a| !a.contains("SECRET PROMPT BODY")));
}

#[test]
fn codex_command_uses_overrides() {
    let p = stub("codex");
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "hello",
        None,
        false,
    );
    assert!(spec
        .args
        .windows(2)
        .any(|w| w[0] == "-c" && w[1].contains("model_provider")));
    assert!(spec.args.contains(&"exec".into()));
    assert!(spec.args.iter().all(|a| a != "hello"));
    assert_eq!(spec.stdin_text.as_deref(), Some("hello"));
    let resume = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "more",
        Some("thr-1"),
        false,
    );
    assert_eq!(resume.args[0], "exec");
    assert_eq!(resume.args[1], "resume");
    assert_eq!(resume.args[2], "thr-1");
}

#[test]
fn grok_new_session_uses_session_id_flag() {
    let mut g = stub("grok");
    g.session_id_flag = "--session-id".into();
    g.resume_flag = "--resume".into();
    g.prompt_mode = "file".into();
    g.prompt_file_prefix = "--prompt-file=".into();
    let sid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let start = build_command(
        &g,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "hi",
        Some(sid),
        true,
    );
    assert!(
        start
            .args
            .windows(2)
            .any(|w| w[0] == "--session-id" && w[1] == sid),
        "new grok session must pass --session-id, got {:?}",
        start.args
    );
    assert!(!start.args.iter().any(|a| a == "--resume"));

    let resume = build_command(
        &g,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "more",
        Some(sid),
        false,
    );
    assert!(
        resume
            .args
            .windows(2)
            .any(|w| w[0] == "--resume" && w[1] == sid),
        "stall retry must --resume the generated id, got {:?}",
        resume.args
    );
    assert!(!resume.args.iter().any(|a| a == "--session-id"));
    assert!(start.args.windows(2).any(|w| w == ["--max-turns", "30"]));
}

#[test]
fn grok_fork_session_flags() {
    let mut g = stub("grok");
    g.kind = "grok".into();
    g.prompt_mode = "file".into();
    g.prompt_file_prefix = "--prompt-file=".into();
    let spec = build_command_opts(
        &g,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "retry",
        Some("new-sid"),
        false,
        Some("old-sid"),
        None,
    );
    assert!(
        spec.args.windows(2).any(|w| w == ["-r", "old-sid"]),
        "{:?}",
        spec.args
    );
    assert!(spec.args.iter().any(|a| a == "--fork-session"));
    assert!(spec.args.windows(2).any(|w| w == ["-s", "new-sid"]));
    assert!(!spec.args.iter().any(|a| a == "--resume"));
}

#[test]
fn grok_usage_cli_subtracts_cache_reads() {
    let v: Value = serde_json::from_str(
        r#"{"session":{"inputTokens":120,"cachedReadTokens":20,"cacheCreationTokens":5,"outputTokens":8,"costUsdTicks":2500,"turns":[{}]}}"#,
    )
    .unwrap();
    let u = parse_grok_usage_cli(&v).unwrap();
    assert_eq!(u.input, 100);
    assert_eq!(u.cache_read, 20);
    assert_eq!(u.cache_write, 5);
    assert_eq!(u.output, 8);
    assert!((u.cost_usd.unwrap() - 2.5e-7).abs() < 1e-15);
    // Real Grok Build 1.0.52 output from the hub host: 126833600 ticks = $0.0126836.
    let real: Value = serde_json::from_str(
        r#"{"sessionId":"s","session":{"inputTokens":19090,"outputTokens":142,"cachedReadTokens":1152,"cacheCreationTokens":0,"costUsdTicks":126833600,"primaryModelId":"grok-4.7-build"}}"#,
    )
    .unwrap();
    let r = parse_grok_usage_cli(&real).unwrap();
    assert!((r.cost_usd.unwrap() - 0.01268336).abs() < 1e-12);
    assert_eq!(r.input, 19090 - 1152);
}

#[test]
fn grok_usage_record_keeps_cache_reads() {
    // Run 128 on the hub host: `grok usage` reported 81792 of
    // 117874 input tokens as cache reads (69.4%); atr stored cache_read 0.
    let raw: Value = serde_json::from_str(
        r#"{"sessionId":"0f5cd62a-4e84-4649-9e0b-4d9558d478f6","source":"grok usage","usage":{"cacheCreationTokens":0,"cachedReadTokens":81792,"cost_usd":0.03995612,"inputTokens":117874,"outputTokens":743}}"#,
    )
    .unwrap();
    let u = extract_usage("grok", &raw);
    assert_eq!(u.cache_read, 81792);
    assert_eq!(u.input, 117874 - 81792, "input stored uncached");
    assert_eq!(u.cache_write, 0);
    assert_eq!(u.output, 743);
    assert!((u.cost_usd.unwrap() - 0.03995612).abs() < 1e-12);
    let hit = cache_hit_ratio("grok", &u).unwrap();
    assert!((hit - 0.6939).abs() < 0.001, "hit {hit}");
    // Same numbers as parsing the CLI's own output directly.
    let cli: Value = serde_json::from_str(
        r#"{"sessionId":"0f5cd62a-4e84-4649-9e0b-4d9558d478f6","session":{"inputTokens":117874,"outputTokens":743,"cachedReadTokens":81792,"cacheCreationTokens":0,"reasoningTokens":270,"totalTokens":118617,"modelCalls":6,"costUsdTicks":399561200,"turnCount":1,"primaryModelId":"grok-4.7-build"}}"#,
    )
    .unwrap();
    let c = parse_grok_usage_cli(&cli).unwrap();
    assert_eq!(
        (c.input, c.cache_read, c.output),
        (u.input, u.cache_read, u.output)
    );
}

#[test]
fn grok_stream_timeline_types() {
    for ty in [
        "text",
        "thought",
        "tool_call",
        "tool_call_update",
        "end",
        "SubagentCompleted",
    ] {
        let line = format!(r#"{{"type":"{ty}","text":"x"}}"#);
        assert!(parse_line("grok", &line).is_some(), "{ty} should parse");
    }
    let usage = parse_line(
        "grok",
        r#"{"type":"usage","usage":{"input_tokens":1,"output_tokens":2}}"#,
    )
    .unwrap();
    assert!(matches!(usage, ParsedEvent::Usage { .. }));
}

#[test]
fn claude_exclude_dynamic_flag_follows_the_help_probe() {
    let mut p = stub("claude");
    p.cli = PathBuf::from("/opt/test/claude-626");
    p.args = vec!["-p".into(), "--output-format".into(), "stream-json".into()];
    let wt = Path::new("/wt");
    let pp = Path::new("/wt/.atr/prompt.md");
    let count = |spec: &CommandSpec| {
        spec.args
            .iter()
            .filter(|a| *a == CLAUDE_EXCLUDE_DYNAMIC)
            .count()
    };
    // Unknown or older CLI: never passed (it would reject the flag).
    for session in [None, Some("s1")] {
        assert_eq!(count(&build_command(&p, wt, pp, "hi", session, false)), 0);
    }
    let fake = fake_claude_exclude_dynamic(&p.cli, false);
    assert_eq!(count(&build_command(&p, wt, pp, "hi", None, false)), 0);
    // A CLI whose --help lists it: first run and resume both get it, once,
    // right after the configured args.
    fake.set(true);
    for (session, new) in [(None, false), (Some("s1"), true), (Some("s1"), false)] {
        let spec = build_command(&p, wt, pp, "hi", session, new);
        assert_eq!(count(&spec), 1, "{:?}", spec.args);
        assert_eq!(spec.args[3], CLAUDE_EXCLUDE_DYNAMIC);
    }
    // Already in the configured args: not added twice.
    p.args.push(CLAUDE_EXCLUDE_DYNAMIC.into());
    assert_eq!(count(&build_command(&p, wt, pp, "hi", None, false)), 1);
    p.args.pop();
    p.extra_args = vec![CLAUDE_EXCLUDE_DYNAMIC.into()];
    assert_eq!(count(&build_command(&p, wt, pp, "hi", None, false)), 1);
    // Other kinds never get it.
    let mut g = stub("grok");
    g.cli = p.cli.clone();
    assert_eq!(count(&build_command(&g, wt, pp, "hi", None, false)), 0);
    // Dropping the guard clears the fake answer.
    p.extra_args.clear();
    drop(fake);
    assert_eq!(count(&build_command(&p, wt, pp, "hi", None, false)), 0);
}

#[test]
fn help_lists_flag_matches_whole_words_only() {
    let help = b"  --exclude-dynamic-system-prompt-sections\n      Move per-machine sections\n";
    assert!(cmd::help_lists_flag(help, CLAUDE_EXCLUDE_DYNAMIC));
    assert!(!cmd::help_lists_flag(
        b"  --exclude-dynamic-system-prompt-sections-v2\n",
        CLAUDE_EXCLUDE_DYNAMIC
    ));
    assert!(!cmd::help_lists_flag(
        b"  --append-system-prompt-file <file>\n",
        CLAUDE_EXCLUDE_DYNAMIC
    ));
    // Bold/colour escapes around the flag do not hide it.
    assert!(cmd::help_lists_flag(
        b"  \x1b[1m--exclude-dynamic-system-prompt-sections\x1b[0m  Move sections\n",
        CLAUDE_EXCLUDE_DYNAMIC
    ));
}

#[test]
fn claude_help_probe_caches_answers_and_backs_off_failures() {
    use std::time::Instant;
    let cache = Default::default();
    let key = || (PathBuf::from("/opt/test/claude"), None);
    let runs = std::cell::Cell::new(0);
    let probe = |r: Option<bool>| {
        let runs = &runs;
        move || {
            runs.set(runs.get() + 1);
            r
        }
    };
    let t0 = Instant::now();
    let later = |d: Duration| t0 + d;
    // A failed probe (timeout, spawn error, non-zero exit) is `false` and is
    // not run again inside the backoff window.
    assert!(!cmd::cached_help_probe(&cache, key(), t0, probe(None)));
    let inside = later(cmd::HELP_PROBE_RETRY - Duration::from_secs(1));
    assert!(!cmd::cached_help_probe(
        &cache,
        key(),
        inside,
        probe(Some(true))
    ));
    assert_eq!(runs.get(), 1);
    // After the window it is probed again; a still-failing probe restarts it.
    let t1 = later(cmd::HELP_PROBE_RETRY);
    assert!(!cmd::cached_help_probe(&cache, key(), t1, probe(None)));
    assert_eq!(runs.get(), 2);
    let t2 = t1 + cmd::HELP_PROBE_RETRY - Duration::from_secs(1);
    assert!(!cmd::cached_help_probe(
        &cache,
        key(),
        t2,
        probe(Some(true))
    ));
    assert_eq!(runs.get(), 2);
    // Once the window passes, a definite answer is cached for good.
    let t3 = t1 + cmd::HELP_PROBE_RETRY;
    assert!(cmd::cached_help_probe(&cache, key(), t3, probe(Some(true))));
    let far = t3 + cmd::HELP_PROBE_RETRY * 10;
    assert!(cmd::cached_help_probe(&cache, key(), far, probe(None)));
    assert_eq!(runs.get(), 3);
    // A racing probe that finished later cannot flip a cached `true`, either
    // with `false` or with a failure.
    for late in [Some(false), None] {
        let other = || (PathBuf::from(format!("/opt/test/claude-{late:?}")), None);
        let raced = cmd::cached_help_probe(&cache, other(), t0, || {
            assert!(cmd::cached_help_probe(&cache, other(), t0, || Some(true)));
            late
        });
        assert!(raced);
        assert!(cmd::cached_help_probe(&cache, other(), far, probe(None)));
    }
    assert_eq!(runs.get(), 3);
}

#[test]
fn claude_permission_mode_is_passed() {
    let mut p = stub("claude");
    p.permission_mode = "bypassPermissions".into();
    p.prompt_mode = "stdin".into();
    let spec = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "hi",
        None,
        false,
    );
    assert!(
        spec.args
            .windows(2)
            .any(|w| w[0] == "--permission-mode" && w[1] == "bypassPermissions"),
        "headless Claude needs --permission-mode, got {:?}",
        spec.args
    );
}

#[test]
fn permission_denials_is_not_success() {
    // A denial with no finished text is still needs_attention.
    let empty: Value = serde_json::from_str(
        r#"{"type":"result","subtype":"success","is_error":false,"result":"","permission_denials":[{"tool_name":"Edit"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert!(result_needs_attention(&empty));
    match parse_value("claude", &empty).unwrap() {
        ParsedEvent::Usage { is_error, .. } => assert!(is_error),
        other => panic!("{other:?}"),
    }

    let errored: Value = serde_json::from_str(
        r#"{"type":"result","subtype":"error","is_error":true,"result":"ok","permission_denials":[{"tool_name":"Bash"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert!(result_needs_attention(&errored));

    let stopped: Value = serde_json::from_str(
        r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"permission_denied","result":"VERDICT: PASS 48/48","permission_denials":[{"tool_name":"Bash"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert!(result_needs_attention(&stopped));

    // Recovered denial on a finished successful turn (#277 final result,
    // and M1 #277 intermediate result events). Must not poison the run.
    let recovered: Value = serde_json::from_str(
        r#"{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","result":"VERDICT: PASS. TOTAL: 48/48","permission_denials":[{"tool_name":"Bash"}],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert!(!result_needs_attention(&recovered));
    match parse_value("claude", &recovered).unwrap() {
        ParsedEvent::Usage { is_error, .. } => assert!(!is_error),
        other => panic!("{other:?}"),
    }

    let unfinished: Value = serde_json::from_str(
        r#"{"type":"result","subtype":"success","is_error":false,"result":"I wasn't able to finish the work","permission_denials":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert!(result_needs_attention(&unfinished));

    let ok: Value = serde_json::from_str(
        r#"{"type":"result","subtype":"success","is_error":false,"result":"done","permission_denials":[],"usage":{"input_tokens":1,"output_tokens":1}}"#,
    )
    .unwrap();
    assert!(!result_needs_attention(&ok));
}

#[test]
fn session_uuid_is_v4() {
    let id = new_session_uuid();
    let parts: Vec<_> = id.split('-').collect();
    assert_eq!(parts.len(), 5, "{id}");
    assert_eq!(parts[0].len(), 8);
    assert_eq!(parts[1].len(), 4);
    assert_eq!(parts[2].len(), 4);
    assert!(parts[2].starts_with('4'), "{id}");
    assert_eq!(parts[3].len(), 4);
    assert!(
        matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
        "{id}"
    );
    assert_eq!(parts[4].len(), 12);
}

#[test]
fn each_cli_gets_its_system_prompt_slot() {
    let sys = Path::new("/wt/.atr/system.md");
    let mut claude = stub("claude");
    claude.prompt_mode = "stdin".into();
    let c = build_command_opts(
        &claude,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(sys),
    );
    assert!(
        c.args
            .windows(2)
            .any(|w| w == ["--append-system-prompt-file", "/wt/.atr/system.md"]),
        "{:?}",
        c.args
    );
    assert!(!c.args.iter().any(|a| a == "var"), "prefix stays off argv");

    let dir = tempfile::tempdir().unwrap();
    let grok_sys = dir.path().join("system.md");
    let rules = "atr grok rules\n";
    std::fs::write(&grok_sys, rules).unwrap();
    let mut grok = stub("grok");
    grok.prompt_mode = "file".into();
    grok.prompt_file_prefix = "--prompt-file=".into();
    let g = build_command_opts(
        &grok,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(&grok_sys),
    );
    assert!(
        g.args
            .windows(2)
            .any(|w| w[0] == "--rules" && w[1] == rules),
        "{:?}",
        g.args
    );
    assert!(
        !g.args.iter().any(|a| a.contains("system.md")),
        "grok --rules must be the file text, got {:?}",
        g.args
    );

    let mut oc = stub("opencode");
    oc.kind = "opencode".into();
    let o = build_command_opts(
        &oc,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(sys),
    );
    assert!(
        o.args
            .windows(2)
            .any(|w| w == ["--file", "/wt/.atr/system.md"]),
        "{:?}",
        o.args
    );
    let sys_at = o
        .args
        .iter()
        .position(|a| a == "/wt/.atr/system.md")
        .unwrap();
    let prompt_at = o
        .args
        .iter()
        .position(|a| a == "/wt/.atr/prompt.md")
        .unwrap();
    assert!(
        sys_at < prompt_at,
        "stable prefix must be attached first: {:?}",
        o.args
    );

    let mut cx = stub("codex");
    cx.kind = "codex".into();
    let x = build_command_opts(
        &cx,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(sys),
    );
    assert!(
        x.args
            .iter()
            .any(|a| a.starts_with("model_instructions_file=") && a.contains("system.md")),
        "{:?}",
        x.args
    );
    assert_eq!(x.stdin_text.as_deref(), Some("var"));

    let resume = build_command_opts(
        &claude,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "only delta",
        Some("sid"),
        false,
        None,
        None,
    );
    assert!(!resume
        .args
        .iter()
        .any(|a| a.contains("append-system-prompt") || a == "--rules"));
}

#[test]
fn grok_rules_argv_is_file_text_not_path() {
    let dir = tempfile::tempdir().unwrap();
    let sys = dir.path().join("system.md");
    // Shell metacharacters must survive as one argv element. `Command::arg`
    // does not interpolate them; this asserts the vector we hand it.
    let rules = "Follow atr.\nDo not expand $HOME or `uname` or \"quotes\".\n$(echo no)\n";
    std::fs::write(&sys, rules).unwrap();
    let path = sys.display().to_string();
    let mut grok = stub("grok");
    grok.prompt_mode = "file".into();
    grok.prompt_file_prefix = "--prompt-file=".into();
    let g = super::build_command_opts(
        &grok,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(&sys),
    )
    .unwrap();
    assert!(
        g.args
            .windows(2)
            .any(|w| w[0] == "--rules" && w[1] == rules),
        "argv must contain the rules text: {:?}",
        g.args
    );
    assert!(
        !g.args.iter().any(|a| a == &path),
        "argv must not contain the rules path {path}: {:?}",
        g.args
    );

    grok.system_prompt_flag = "--append-system-prompt".into();
    let alias = super::build_command_opts(
        &grok,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(&sys),
    )
    .unwrap();
    assert!(
        alias
            .args
            .windows(2)
            .any(|w| w[0] == "--append-system-prompt" && w[1] == rules),
        "{:?}",
        alias.args
    );

    // A non-text override stays a path (no invented file flag).
    grok.system_prompt_flag = "--rules-file".into();
    let custom = super::build_command_opts(
        &grok,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(&sys),
    )
    .unwrap();
    assert!(
        custom
            .args
            .windows(2)
            .any(|w| w[0] == "--rules-file" && w[1] == path),
        "{:?}",
        custom.args
    );

    let missing = dir.path().join("missing.md");
    grok.system_prompt_flag = "--rules".into();
    let err = super::build_command_opts(
        &grok,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(&missing),
    )
    .unwrap_err();
    assert!(err.to_string().contains("read grok rules file"), "{err:#}");

    std::fs::write(&sys, "x".repeat(grok_rules_arg_limit() + 1)).unwrap();
    let err = super::build_command_opts(
        &grok,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(&sys),
    )
    .unwrap_err();
    assert!(err.to_string().contains("bytes"), "{err:#}");
}

#[test]
fn codex_base_prompt_is_replaced_via_model_instructions_file() {
    let sys = Path::new("/wt/.atr/system.md");
    let mut cx = stub("codex");
    cx.kind = "codex".into();
    let x = build_command_opts(
        &cx,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(sys),
    );
    // `-c model_instructions_file="…"` as one pair; never the ignored
    // legacy `instructions_file` key.
    let at = x
        .args
        .iter()
        .position(|a| a == "model_instructions_file=\"/wt/.atr/system.md\"")
        .unwrap_or_else(|| panic!("{:?}", x.args));
    assert_eq!(x.args[at - 1], "-c");
    assert!(!x.args.iter().any(|a| a.starts_with("instructions_file=")));

    // No system file (resume delta): no key; codex keeps the base
    // instructions stored in the session.
    let r = build_command_opts(
        &cx,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "delta",
        Some("sid"),
        false,
        None,
        None,
    );
    assert!(!r.args.iter().any(|a| a.contains("instructions_file")));

    // An operator override wins; atr does not add a second one.
    cx.config_overrides = vec!["model_instructions_file = \"/mine.md\"".into()];
    let o = build_command_opts(
        &cx,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "var",
        None,
        true,
        None,
        Some(sys),
    );
    let n = o
        .args
        .iter()
        .filter(|a| a.contains("model_instructions_file"))
        .count();
    assert_eq!(n, 1, "{:?}", o.args);
    assert!(!o.args.iter().any(|a| a.contains("system.md")));
}

#[test]
fn dir_confinement_adds_claude_add_dir_and_codex_sandbox() {
    let mut claude = stub("claude");
    claude.permission_mode = "bypassPermissions".into();
    let mut spec = build_command(
        &claude,
        Path::new("/notes"),
        Path::new("/state/prompts/t/prompt.md"),
        "hi",
        None,
        true,
    );
    apply_dir_confinement(&claude, &mut spec, Path::new("/notes"));
    assert!(
        spec.args.windows(2).any(|w| w == ["--add-dir", "/notes"]),
        "{:?}",
        spec.args
    );

    let mut codex = stub("codex");
    codex.sandbox = String::new();
    let mut spec = build_command(
        &codex,
        Path::new("/notes"),
        Path::new("/state/prompts/t/prompt.md"),
        "hi",
        None,
        true,
    );
    apply_dir_confinement(&codex, &mut spec, Path::new("/notes"));
    assert!(
        spec.args.windows(2).any(|w| w == ["-s", "workspace-write"]),
        "{:?}",
        spec.args
    );

    let gemini = stub("gemini");
    let mut spec = build_command(
        &gemini,
        Path::new("/notes"),
        Path::new("/state/prompts/t/prompt.md"),
        "hi",
        None,
        true,
    );
    apply_dir_confinement(&gemini, &mut spec, Path::new("/notes"));
    assert!(
        spec.args
            .windows(2)
            .any(|w| w == ["--include-directories", "/notes"]),
        "{:?}",
        spec.args
    );
}
#[test]
fn codex_always_skips_git_repo_check() {
    // Regression: `dir`/`none` workspaces are not git repos; without the
    // flag codex exits 1 before reading the prompt. Both new and resumed
    // sessions must carry it.
    let p = stub("codex");
    for session in [None, Some("thr-9")] {
        let spec = build_command(
            &p,
            Path::new("/tmp/not-a-repo"),
            Path::new("/tmp/not-a-repo/.atr/prompt.md"),
            "hi",
            session,
            false,
        );
        assert!(
            spec.args.iter().any(|a| a == "--skip-git-repo-check"),
            "session={session:?} args={:?}",
            spec.args
        );
    }
}

#[test]
fn codex_pins_user_approvals_reviewer() {
    // #637: Codex 0.180 defaults eligible workspace-write sessions to
    // automatic approval review. atr pins the reviewer with a `-c` override
    // (accepted by CLIs older than the 0.180 `--approvals-reviewer` flag) so
    // headless runs do not change across Codex versions.
    let p = stub("codex");
    for session in [None, Some("thr-1")] {
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "hi",
            session,
            false,
        );
        let pins: Vec<_> = spec
            .args
            .windows(2)
            .filter(|w| w[0] == "-c" && w[1].starts_with("approvals_reviewer="))
            .collect();
        assert_eq!(
            pins,
            vec![["-c".to_string(), "approvals_reviewer=\"user\"".to_string()]],
            "session={session:?} args={:?}",
            spec.args
        );
        assert!(!spec
            .args
            .iter()
            .any(|a| a.starts_with("--approvals-reviewer")));
    }
    let new = build_command(
        &p,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "hi",
        None,
        false,
    );
    let mut want: Vec<String> = [
        "exec",
        "--json",
        "--skip-git-repo-check",
        "-C",
        "/wt",
        "-s",
        "workspace-write",
        "-m",
        "m",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for ov in &p.config_overrides {
        want.push("-c".into());
        want.push(ov.clone());
    }
    want.push("-c".into());
    want.push("approvals_reviewer=\"user\"".into());
    assert_eq!(new.args, want);
}

#[test]
fn codex_operator_reviewer_choice_wins() {
    // Each case sets the reviewer one way; atr must add no pin and keep the
    // operator's own tokens on the argv (new and resumed runs).
    let cases: &[(&str, &[&str])] = &[
        ("override", &[]),
        ("override-spaced", &[]),
        ("args", &["--approvals-reviewer", "auto_review"]),
        ("extra_args", &["--approvals-reviewer", "auto_review"]),
        ("extra_args", &["--approvals-reviewer=auto_review"]),
        ("args", &["--approve-for-me"]),
        (
            "extra_args",
            &["--dangerously-bypass-approvals-and-sandbox"],
        ),
        ("args", &["-c", "approvals_reviewer=auto_review"]),
        ("extra_args", &["-c", "approvals_reviewer=auto_review"]),
        ("args", &["--config", "approvals_reviewer=\"auto_review\""]),
        (
            "extra_args",
            &["--config", "approvals_reviewer=\"auto_review\""],
        ),
        ("args", &["--config=approvals_reviewer=auto_review"]),
        ("extra_args", &["-c=approvals_reviewer=auto_review"]),
        ("args", &["-capprovals_reviewer=auto_review"]),
    ];
    for (i, (slot, tokens)) in cases.iter().enumerate() {
        let mut p = stub("codex");
        let tokens: Vec<String> = tokens.iter().map(|t| t.to_string()).collect();
        let want: Vec<String> = match *slot {
            "override" => {
                p.config_overrides
                    .push("approvals_reviewer=\"auto_review\"".into());
                vec!["-c".into(), "approvals_reviewer=\"auto_review\"".into()]
            }
            "override-spaced" => {
                p.config_overrides.push(" approvals_reviewer = user".into());
                vec!["-c".into(), " approvals_reviewer = user".into()]
            }
            "args" => {
                p.args.extend(tokens.clone());
                tokens
            }
            _ => {
                p.extra_args.extend(tokens.clone());
                tokens
            }
        };
        for session in [None, Some("thr-1")] {
            let spec = build_command(
                &p,
                Path::new("/wt"),
                Path::new("/wt/.atr/prompt.md"),
                "hi",
                session,
                false,
            );
            assert!(
                !spec.args.iter().any(|a| a == "approvals_reviewer=\"user\""),
                "case {i} session={session:?}: {:?}",
                spec.args
            );
            assert!(
                spec.args.windows(want.len()).any(|w| w == want.as_slice()),
                "case {i} session={session:?}: operator choice missing: {:?}",
                spec.args
            );
        }
    }
}

#[test]
fn codex_non_openai_base_url_defaults_web_search_disabled() {
    // #689: codex-kind providers pointing at a non-OpenAI endpoint get
    // `-c web_search="disabled"` by default on new and resumed runs.
    let cases: &[(&str, &[&str])] = &[
        (
            "override",
            &[
                "model_provider=\"spark\"",
                "model_providers.spark.base_url=\"http://127.0.0.1:8091/v1\"",
            ],
        ),
        (
            "override",
            &[
                "model_provider=\"local\"",
                "model_providers.local.base_url = \"http://host-a:8000/v1\"",
            ],
        ),
        (
            "override",
            &["model_providers.openai.base_url = \"http://host-a:8000/v1\""],
        ),
        // A newline-separated trailing assignment inside a single override
        // must not be treated as an explicit web_search choice.
        (
            "override",
            &[
                "model_provider=\"local\"",
                "model_providers.local={name=\"local\",base_url=\"http://127.0.0.1:8091/v1\",wire_api=\"responses\"}\nweb_search=\"live\"",
            ],
        ),
        ("override", &["openai_base_url=\"http://host-a:8000/v1\""]),
        ("override", &["base_url=\"https://api.example.com/v1\""]),
        (
            "override",
            &["openai_base_url=\"https://not-openai.com/v1\""],
        ),
        (
            "override",
            &["openai_base_url=\"https://api.openai.com.example.com/v1\""],
        ),
        (
            "override",
            &["openai_base_url=\"https://api.openai.com@example.com/v1\""],
        ),
        ("override", &["openai_base_url=\"http://[::1]:8000/v1\""]),
        (
            "override",
            &[
                "model_provider=\"local\"",
                "model_providers.local={name=\"local\",base_url=\"http://127.0.0.1:8091/v1\",wire_api=\"responses\"}",
            ],
        ),
        ("args", &["-c", "openai_base_url=\"http://host-a:8000/v1\""]),
        (
            "extra_args",
            &[
                "--config=model_provider=\"local\"",
                "--config=model_providers.local.base_url=\"http://host-a:8000/v1\"",
            ],
        ),
    ];
    for (i, (slot, tokens)) in cases.iter().enumerate() {
        let mut p = stub("codex");
        match *slot {
            "override" => {
                p.config_overrides = tokens.iter().map(|s| (*s).to_string()).collect();
            }
            "args" => {
                p.config_overrides.clear();
                p.args = tokens.iter().map(|s| (*s).to_string()).collect();
            }
            _ => {
                p.config_overrides.clear();
                p.extra_args = tokens.iter().map(|s| (*s).to_string()).collect();
            }
        }
        for session in [None, Some("thr-1")] {
            let spec = build_command(
                &p,
                Path::new("/wt"),
                Path::new("/wt/.atr/prompt.md"),
                "hi",
                session,
                false,
            );
            let ws: Vec<_> = spec
                .args
                .windows(2)
                .filter(|w| w[0] == "-c" && w[1].starts_with("web_search"))
                .collect();
            assert_eq!(
                ws,
                vec![["-c".to_string(), "web_search=\"disabled\"".to_string()]],
                "case {i} session={session:?} args={:?}",
                spec.args
            );
        }
    }

    // Non-codex providers are never touched.
    let mut claude = stub("claude");
    claude.config_overrides = vec!["base_url=\"http://host-a:8000/v1\"".into()];
    let spec = build_command(
        &claude,
        Path::new("/wt"),
        Path::new("/wt/.atr/prompt.md"),
        "hi",
        None,
        true,
    );
    assert!(!spec.args.iter().any(|a| a.contains("web_search")));
}

#[test]
fn codex_openai_or_unset_base_url_leaves_web_search_unchanged() {
    let cases: &[&[&str]] = &[
        // No base_url at all (default codex override).
        &["model_provider=\"openai\""],
        &[],
        // OpenAI endpoints.
        &["openai_base_url=\"https://api.openai.com/v1\""],
        &["openai_base_url=\"https://API.OPENAI.COM:443/v1\""],
        &["openai_base_url=\"https://api.openai.com./v1\""],
        &["openai_base_url=\"https://us.api.openai.com/v1\""],
        &["openai_base_url=\"https://openai.com/v1\""],
        // TOML unicode escape resolves to api.openai.com.
        &["model_providers.openai.base_url=\"https://api\\u002eopenai.com/v1\""],
        // Azure OpenAI endpoints.
        &[
            "model_provider=\"azure\"",
            "model_providers.azure.base_url=\"https://my-resource.openai.azure.com/openai/v1\"",
        ],
        // Active model_provider selects the OpenAI base_url even when another
        // provider block has a local URL.
        &[
            "model_provider=\"openai\"",
            "model_providers.spark.base_url=\"http://host-a:8000/v1\"",
            "model_providers.openai.base_url=\"https://api.openai.com/v1\"",
        ],
        // Active model_provider="openai" ignores an inactive provider's URL.
        &[
            "model_provider=\"openai\"",
            "model_providers.local.base_url=\"http://127.0.0.1:8091/v1\"",
        ],
        // Active non-openai model_provider ignores openai_base_url.
        &[
            "model_provider=\"spark\"",
            "openai_base_url=\"http://127.0.0.1:8091/v1\"",
        ],
        // Spare local provider URL with no model_provider selected (default
        // remains built-in openai) leaves web_search unchanged.
        &["model_providers.local.base_url=\"http://127.0.0.1:8091/v1\""],
        // Whole-table replacement without base_url invalidates an earlier
        // local base_url for that provider.
        &[
            "model_provider=\"local\"",
            "model_providers.local.base_url=\"http://127.0.0.1:8091/v1\"",
            "model_providers.local={name=\"local\",wire_api=\"responses\"}",
        ],
        // Later dotted override overrides an earlier inline-table local URL.
        &[
            "model_provider=\"local\"",
            "model_providers.local={name=\"local\",base_url=\"http://127.0.0.1:8091/v1\"}",
            "model_providers.local.base_url=\"https://api.openai.com/v1\"",
        ],
    ];
    for (i, overrides) in cases.iter().enumerate() {
        let mut p = stub("codex");
        p.config_overrides = overrides.iter().map(|s| (*s).to_string()).collect();
        for session in [None, Some("thr-1")] {
            let spec = build_command(
                &p,
                Path::new("/wt"),
                Path::new("/wt/.atr/prompt.md"),
                "hi",
                session,
                false,
            );
            assert!(
                !spec.args.iter().any(|a| a.contains("web_search")),
                "case {i} session={session:?} args={:?}",
                spec.args
            );
        }
    }
}

#[test]
fn codex_explicit_web_search_override_wins_both_ways() {
    // Non-OpenAI base_url with explicit web_search enabled or disabled:
    // operator choice wins, atr adds no extra web_search override.
    let non_openai_cases: &[(&str, &[&str], &[&str])] = &[
        (
            "override",
            &["web_search = \"live\""],
            &["-c", "web_search = \"live\""],
        ),
        (
            "override",
            &["web_search=\"cached\""],
            &["-c", "web_search=\"cached\""],
        ),
        (
            "override",
            &["web_search=\"disabled\""],
            &["-c", "web_search=\"disabled\""],
        ),
        (
            "args",
            &["-c", "web_search=\"live\""],
            &["-c", "web_search=\"live\""],
        ),
        (
            "extra_args",
            &["--config", "web_search=\"live\""],
            &["--config", "web_search=\"live\""],
        ),
        (
            "extra_args",
            &["--config=web_search=\"live\""],
            &["--config=web_search=\"live\""],
        ),
        ("args", &["--search"], &["--search"]),
    ];
    for (i, (slot, tokens, want)) in non_openai_cases.iter().enumerate() {
        let mut p = stub("codex");
        p.config_overrides = vec![
            "model_provider=\"spark\"".into(),
            "model_providers.spark.base_url=\"http://host-a:8000/v1\"".into(),
        ];
        match *slot {
            "override" => {
                p.config_overrides
                    .extend(tokens.iter().map(|s| (*s).to_string()));
            }
            "args" => {
                p.args.extend(tokens.iter().map(|s| (*s).to_string()));
            }
            _ => {
                p.extra_args.extend(tokens.iter().map(|s| (*s).to_string()));
            }
        }
        let want: Vec<String> = want.iter().map(|s| (*s).to_string()).collect();
        for session in [None, Some("thr-1")] {
            let spec = build_command(
                &p,
                Path::new("/wt"),
                Path::new("/wt/.atr/prompt.md"),
                "hi",
                session,
                false,
            );
            assert!(
                spec.args.windows(want.len()).any(|w| w == want.as_slice()),
                "case {i} session={session:?} missing operator choice: {:?}",
                spec.args
            );
            let ws_count = spec
                .args
                .iter()
                .filter(|a| a.contains("web_search") || a.as_str() == "--search")
                .count();
            assert_eq!(
                ws_count, 1,
                "case {i} session={session:?} should not add a second web_search: {:?}",
                spec.args
            );
        }
    }

    // OpenAI / unset base_url with explicit web_search="disabled" also wins.
    for base in [None, Some("openai_base_url=\"https://api.openai.com/v1\"")] {
        let mut p = stub("codex");
        p.config_overrides = vec!["web_search=\"disabled\"".into()];
        if let Some(b) = base {
            p.config_overrides.push(b.into());
        }
        let spec = build_command(
            &p,
            Path::new("/wt"),
            Path::new("/wt/.atr/prompt.md"),
            "hi",
            None,
            false,
        );
        let ws: Vec<_> = spec
            .args
            .windows(2)
            .filter(|w| w[0] == "-c" && w[1].contains("web_search"))
            .collect();
        assert_eq!(
            ws,
            vec![["-c".to_string(), "web_search=\"disabled\"".to_string()]],
            "base={base:?} args={:?}",
            spec.args
        );
    }
}

#[test]
fn grok_usage_cost_is_ticks_not_dollars() {
    // Regression: costUsdTicks is 1e-10 USD; reading it as dollars made
    // ~19k tokens show as $126.
    let v = serde_json::json!({"costUsdTicks": 1_268_336_000u64, "inputTokens": 19000});
    let u = parse_grok_usage_cli(&v).expect("usage");
    let cost = u.cost_usd.expect("cost");
    assert!((cost - 0.1268336).abs() < 1e-9, "cost={cost}");
    assert!(cost < 1.0);
    assert_eq!(GROK_TICKS_PER_USD, 1e10);
}

#[test]
fn stderr_quota_line_finds_agy_quota_errors_only() {
    // #361: what agy printed on the hub host and the M1, exit 3, empty stdout.
    let agy = "error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h27m34s.";
    assert_eq!(stderr_quota_line(agy), Some(agy));
    let noisy = format!("loading config\n  {agy}\n");
    assert_eq!(stderr_quota_line(&noisy), Some(agy));
    assert!(stderr_quota_line("Error: quota exceeded for project").is_some());
    // Not an error line, or not about a reached quota.
    assert_eq!(stderr_quota_line("warning: quota reached 80%"), None);
    assert_eq!(stderr_quota_line("reading quota.rs: quota reached?"), None);
    assert_eq!(stderr_quota_line("error: connection reset"), None);
    assert_eq!(stderr_quota_line("error: quota check failed"), None);
    assert_eq!(
        stderr_quota_line("error: quota endpoint exhausted retries"),
        None
    );
    assert!(stderr_quota_line("Error: You have exceeded your quota").is_some());
    assert_eq!(stderr_quota_line(""), None);
}

impl Provider {
    pub fn test_stub(name: &str) -> Self {
        Self {
            name: name.into(),
            kind: name.into(),
            preset: String::new(),
            enabled: true,
            cli: PathBuf::from(name),
            legacy_expected_version: false,
            version_args: vec!["--version".into()],
            model: "m".into(),
            fallback_models: Vec::new(),
            model_flag: "--model".into(),
            max_parallel: 1,
            cooldown_after_limit: Duration::from_secs(1),
            degraded_after_stall: Duration::from_secs(2),
            heartbeat_timeout: Duration::from_secs(1),
            run_timeout: Duration::from_secs(1),
            resume_flag: "--resume".into(),
            session_id_flag: String::new(),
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
            health: ProviderHealth::default(),
            plugin: false,
            max_turns: 0,
            cache_window: Duration::from_secs(3600),
            keepwarm: None,
            system_prompt_flag: String::new(),
            keep_alive: String::new(),
            capabilities: Vec::new(),
            allow_shell: false,
            native_agents_md: false,
            kill_switch: Default::default(),
        }
    }
}

/// `owner/name` from a slug, HTTPS URL, or `git@github.com:` URL.
mod github_tokens_tests {
    #[test]
    fn parses_github_tokens_table() {
        let cfg = super::parse_config_toml(
            "[github]\nenabled = false\n[github.tokens]\nrimusz = \"ATR_GH_TOKEN_RIMUSZ\"\nOtherOrg = \"ATR_GH_TOKEN_OTHERORG\"\n\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap();
        assert_eq!(cfg.github.tokens.len(), 2);
        assert_eq!(
            crate::gh_token::owner_key(&cfg.github.tokens, "otherorg"),
            Some("ATR_GH_TOKEN_OTHERORG")
        );
    }
}

use super::*;

#[test]
fn no_shell_providers_get_one_more_verify_retry() {
    const P: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
    let v = parse_config_toml(P).unwrap().verify;
    assert_eq!((v.max_retries, v.no_shell_extra_retries), (1, 1));
    let mut oc = Provider::test_stub("opencode");
    assert!(!oc.has_shell());
    assert_eq!(v.retries_for(&oc), 2);
    oc.allow_shell = true;
    assert!(oc.has_shell());
    assert_eq!(v.retries_for(&oc), 1);
    assert_eq!(v.retries_for(&Provider::test_stub("claude")), 1);
    let v = parse_config_toml(&format!(
        "[verify]\nmax_retries = 3\nno_shell_extra_retries = 0\n{P}"
    ))
    .unwrap()
    .verify;
    assert_eq!(v.retries_for(&Provider::test_stub("opencode")), 3);
    let s = parse_config_toml(P).unwrap().scratch;
    assert!(s.drop && s.revert_docs);
    let s = parse_config_toml(&format!("[scratch]\nrevert_docs = false\n{P}"))
        .unwrap()
        .scratch;
    assert!(s.drop && !s.revert_docs);
    // Default scope: only no-shell providers get cleaned up.
    let s = parse_config_toml(P).unwrap().scratch;
    assert_eq!(s.scope, ScratchScope::NoShell);
    assert!(s.applies_to(Some(&Provider::test_stub("opencode"))));
    for kind in ["claude", "grok", "cursor", "codex", "agy"] {
        assert!(!s.applies_to(Some(&Provider::test_stub(kind))), "{kind}");
    }
    let mut oc = Provider::test_stub("opencode");
    oc.allow_shell = true;
    assert!(!s.applies_to(Some(&oc)));
    assert!(!s.applies_to(None));
    let s = parse_config_toml(&format!("[scratch]\nscope = \"all\"\n{P}"))
        .unwrap()
        .scratch;
    assert_eq!(s.scope, ScratchScope::All);
    assert!(s.applies_to(Some(&Provider::test_stub("claude"))));
    assert!(parse_config_toml(&format!("[scratch]\nscope = \"bogus\"\n{P}")).is_err());
}

/// #212: `[cache] slot_ignore_untracked` has a built-in default, takes a
/// list, drops entries that are not plain relative paths, and `[]` is off.
#[test]
fn slot_ignore_untracked_default_and_override() {
    let text = std::fs::read_to_string("config/example.toml").unwrap();
    let cfg = parse_config_toml(&text).unwrap();
    assert_eq!(
        cfg.cache.slot_ignore_untracked,
        vec![".boost".to_string(), ".boostgraph".to_string()]
    );
    let set = |value: &str| {
        let with = text.replacen(
            "[cache]\n",
            &format!("[cache]\nslot_ignore_untracked = {value}\n"),
            1,
        );
        parse_config_toml(&with)
            .unwrap()
            .cache
            .slot_ignore_untracked
    };
    assert_eq!(
        set(r#"[".boost/", "tools/cache", "/abs", "../up", ""]"#),
        vec![".boost".to_string(), "tools/cache".to_string()]
    );
    assert!(set("[]").is_empty(), "an empty list turns the rule off");
}

#[test]
fn keepwarm_parses_and_is_claude_only() {
    let text = std::fs::read_to_string("config/example.toml").unwrap();
    let on = text.replacen(
        "kind = \"claude\"\n",
        "kind = \"claude\"\nkeepwarm = \"50m\"\nkeepwarm_max_pings = 2\n",
        1,
    );
    let cfg = parse_config_toml(&on).unwrap();
    let kw = cfg.provider("claude").unwrap().keepwarm.clone().unwrap();
    assert_eq!(kw.interval, Duration::from_secs(50 * 60));
    assert_eq!(kw.ttl, Duration::from_secs(3600));
    assert_eq!(kw.max_pings, 2);
    assert_eq!(cfg.provider("grok").unwrap().keepwarm, None);
    let off = text.replacen(
        "kind = \"claude\"\n",
        "kind = \"claude\"\nkeepwarm = \"off\"\n",
        1,
    );
    assert_eq!(
        parse_config_toml(&off)
            .unwrap()
            .provider("claude")
            .unwrap()
            .keepwarm,
        None
    );
    let grok = text.replacen(
        "kind = \"grok\"\n",
        "kind = \"grok\"\nkeepwarm = \"50m\"\n",
        1,
    );
    assert!(parse_config_toml(&grok).is_err());
    let too_long = text.replacen(
        "kind = \"claude\"\n",
        "kind = \"claude\"\nkeepwarm = \"2h\"\n",
        1,
    );
    assert!(parse_config_toml(&too_long).is_err());
}

#[test]
fn example_config_parses() {
    let text = std::fs::read_to_string("config/example.toml").unwrap();
    let cfg = parse_config_toml(&text).unwrap();
    let names: Vec<_> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["claude", "grok", "cursor", "codex"]);
    let joined = text.to_ascii_lowercase();
    for banned in ["acme", "/opt/homebrew", "for:legacy"] {
        assert!(
            !joined.contains(banned),
            "example must stay neutral, found {banned}"
        );
    }
    let grok = cfg.provider("grok").unwrap();
    assert!(!grok.args.iter().any(|a| a == "-p"));
    assert_eq!(grok.prompt_file_prefix, "--prompt-file=");
    assert_eq!(grok.prompt_mode, "file");
    assert_eq!(grok.session_id_flag, "--session-id");
    assert_eq!(grok.resume_flag, "--resume");
    assert_eq!(grok.reported_usage, "grok_billing");
    assert!(cfg.cache.worktree_pool);
    assert_eq!(cfg.cache.headline_min_input, 40_000);
    assert!((cfg.cache.avoidable_miss_warn_rate - 0.25).abs() < 1e-9);
    let claude = cfg.provider("claude").unwrap();
    assert_eq!(claude.permission_mode, "bypassPermissions");
    assert_eq!(claude.permission_mode_flag, "--permission-mode");
    assert_eq!(claude.cache_window, Duration::from_secs(5 * 60));
    assert_eq!(claude.keepwarm, None, "keep-warm is off by default");
    assert_eq!(claude.system_prompt_flag, "--append-system-prompt-file");
    assert_eq!(grok.system_prompt_flag, "--rules");
    assert_eq!(grok.cache_window, Duration::from_secs(60 * 60));
    assert_eq!(claude.reported_usage, "claude_stream");
    assert_eq!(claude.prompt_mode, "stdin");
    assert!(
        cfg.state_db
            .to_string_lossy()
            .ends_with(".local/share/atr/state.db")
            || cfg.state_db.exists()
            || cfg
                .state_db
                .to_string_lossy()
                .ends_with(".config/atr/state.db"),
        "example must keep the data-dir default (or migrate), got {}",
        cfg.state_db.display()
    );
    let codex = cfg.provider("codex").unwrap();
    assert!(codex
        .config_overrides
        .iter()
        .any(|c| c.contains("model_provider")));
    assert!(codex.model.is_empty(), "codex model is optional");
    assert!(cfg.handoff.max_bytes >= 256);
    assert!(!cfg.shadow.enabled);
    assert_eq!(cfg.github.label, DEFAULT_GITHUB_LABEL);
    assert!(cfg.shadow.labels.is_empty());
    assert!(
        cfg.worktree_root.to_string_lossy().ends_with("atr-work"),
        "{}",
        cfg.worktree_root.display()
    );
    assert!(cfg.shadow.repo_path.as_os_str().is_empty());
    assert_eq!(cfg.task_key_prefix, "task");
    assert_eq!(cfg.worktree_branch_prefix, "atr");
    assert_eq!(cfg.update.github_repo, "rimusz/agent-task-runner");
    assert_eq!(cfg.shadow.verify_mode, ShadowVerifyMode::Record);
    assert_eq!(cfg.provider("cursor").unwrap().reported_usage, "none");
    assert_eq!(cfg.log.keep, 5);
    assert!(
        cfg.log
            .path
            .to_string_lossy()
            .ends_with(".local/share/atr/atr.log"),
        "{}",
        cfg.log.path.display()
    );
    assert!(!cfg.gc.session_files);
    assert!(cfg.mcp.enabled);
    assert_eq!(cfg.mcp.token_env, "ATR_MCP_TOKEN");
    assert!(text.contains("name = \"spark\""));
    assert!(text.contains("kind = \"codex\""));
    assert!(text.contains("kind = \"opencode\""));
    assert!(text.contains("preset = \"spark\""));
    let kimi = crate::presets::builtin("kimi").unwrap();
    assert_eq!(kimi.kind, "opencode");
    assert_eq!(kimi.model, "moonshotai/kimi-k2.6");
    assert!(crate::presets::builtin("ollama").is_some());
    assert_eq!(crate::presets::builtin("spark").unwrap().kind, "opencode");
    for p in &cfg.presets {
        assert!(
            p.cli.is_empty() || !p.cli.to_ascii_lowercase().contains("key"),
            "preset must not store keys"
        );
    }
}

#[test]
fn provider_preset_fills_default_model() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[[provider]]
name = "kimi"
kind = "opencode"
preset = "kimi"
"#,
    )
    .unwrap();
    let k = cfg.provider("kimi").unwrap();
    assert_eq!(k.preset, "kimi");
    assert_eq!(k.model, "moonshotai/kimi-k2.6");
    assert_eq!(k.kind, "opencode");
    assert_eq!(k.reported_usage, "none");
}

#[test]
fn preset_rejects_api_key_field() {
    let err = parse_config_toml(
        r#"
repo_path = "/tmp"
[[preset]]
name = "kimi"
kind = "opencode"
model = "moonshotai/kimi-k2.6"
api_key = "secret"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("api_key"), "{err}");
}

#[test]
fn unknown_config_key_is_ignored_with_nearest_hint() {
    let cfg = parse_config_toml(
        r#"
listen = "127.0.0.1:0"
repo_path = "/tmp/repo"
worktree_root = "/tmp/wt"
system_prompt_file = "/tmp/p.md"
repoo_path = "/oops"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(cfg.repo_path, std::path::PathBuf::from("/tmp/repo"));
    assert_eq!(
        cfg.unknown_keys,
        vec![UnknownKey {
            path: "repoo_path".into(),
            nearest: Some("repo_path".into()),
        }]
    );
    assert!(cfg.unknown_keys[0].to_string().contains("repo_path"));
}

#[test]
fn newer_sections_and_nested_keys_do_not_break_older_binaries() {
    // A config written for a newer atr (new tables, new keys inside known
    // tables and inside [[provider]]) must still load.
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[future_table]
enabled = true
arms = ["grok", "claude"]
[future_table.variants]
minimal = "Prefer the smallest change."
[another_future]
max_entries = 20
[telegram]
brand_new_knob = 3
[[provider]]
name = "claude"
kind = "claude"
future_flag = true
[[repo]]
name = "app"
path = "/tmp/app"
github = "o/app"
future_knob = true
"#,
    )
    .unwrap();
    assert_eq!(cfg.providers.len(), 1);
    let paths: Vec<&str> = cfg.unknown_keys.iter().map(|k| k.path.as_str()).collect();
    assert!(paths.contains(&"future_table"), "{paths:?}");
    assert!(paths.contains(&"another_future"), "{paths:?}");
    assert!(paths.contains(&"telegram.brand_new_knob"), "{paths:?}");
    assert!(paths.contains(&"provider.0.future_flag"), "{paths:?}");
    assert!(paths.contains(&"repo.0.future_knob"), "{paths:?}");
    assert_eq!(
        unknown_keys("repo_path = \"/x\"\n"),
        Vec::<UnknownKey>::new()
    );
}

#[test]
fn unknown_secret_looking_key_is_still_an_error() {
    for key in [
        "api_key",
        "openai_api_key",
        "token",
        "bot_token",
        "password",
    ] {
        let err = parse_config_toml(&format!(
            "repo_path = \"/tmp\"\n[telegram]\n{key} = \"x\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains(key) && err.contains("secret"), "{key}: {err}");
    }
}

#[test]
fn telegram_events_rejects_unknown_names() {
    let err = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
events = ["failed", "nope"]
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown telegram.events"), "{err}");
    assert!(err.contains("nope"), "{err}");

    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
events = ["failed", "needs_attention", "stalled", "failed"]
allowed_user_ids = [7]
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(
        cfg.telegram.events,
        vec!["failed", "needs_attention", "stalled"]
    );
    assert_eq!(cfg.telegram.allowed_user_ids, vec![7]);
}

#[test]
fn tincan_section_parses_and_fills_default_events() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[notify.tincan]
enabled = true
default_agent = "App-Team"
[labels.proof]
notify_agent = "Proofy"
run_timeout = "3h"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(cfg.notify.tincan.enabled);
    assert_eq!(cfg.notify.tincan.bin, "tincan");
    assert_eq!(cfg.notify.tincan.default_agent, "app-team");
    assert_eq!(
        cfg.notify.tincan.events,
        crate::notify::default_tincan_event_names()
    );
    assert_eq!(cfg.notify.tincan.timeout, Duration::from_secs(10));
    assert!(!cfg.notify.tincan.urgent);
    assert_eq!(
        cfg.label_policy("proof").notify_agent.as_deref(),
        Some("proofy")
    );
}

#[test]
fn tincan_events_reject_unknown_names() {
    let err = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[notify.tincan]
events = ["failed", "nope"]
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown notify.tincan.events"), "{err}");
    assert!(err.contains("nope"), "{err}");
}

#[test]
fn tincan_rejects_multi_agent_and_zero_timeout() {
    let agent = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[notify.tincan]
default_agent = "app-team,other"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(agent.contains("single agent name"), "{agent}");
    let label = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[labels.proof]
notify_agent = "-app-team"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(label.contains("labels.proof.notify_agent"), "{label}");
    let timeout = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[notify.tincan]
timeout = "0s"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(timeout.contains("at least 100ms"), "{timeout}");
}

#[test]
fn known_field_names_cover_nested_tables() {
    let known = known_field_names();
    for k in [
        "repo_path",
        "token_env",
        "max_parallel",
        "allowed_chat_ids",
        "allowed_user_ids",
        "events",
        "label",
        "backoff",
        "min_memory_mb",
        "min_testing_memory_mb",
        "max_memory_pressure",
        "min_memory_free_pct",
        "max_swap_used_mb",
        "gate_cooldown",
        "max_total",
        "max_testing",
        "max_coding",
        "max_research",
        "max_heavy",
        "adaptive",
        "max_total_adaptive",
        "adaptive_max_load",
        "adaptive_min_available_pct",
        "external_jobs_dir",
        "external_job_ttl",
        "build_jobs",
        "build_jobs_load",
        "nice",
        "verify_wait",
        "resume",
        "timezone",
        "default_agent",
        "notify_agent",
        "urgent",
    ] {
        assert!(known.iter().any(|f| f == k), "{k} missing");
    }
}

#[test]
fn ui_timezone_overrides_display_timezone() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
display_timezone = "UTC"
[ui]
timezone = "Asia/Dubai"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(cfg.display_timezone.label, "Asia/Dubai");
    assert!(cfg.timezone_error.is_none());
}

#[test]
fn invalid_timezone_loads_with_error_for_doctor() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[ui]
timezone = "Not/AZone"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(cfg.timezone_error.is_some(), "{:?}", cfg.timezone_error);
    assert!(
        cfg.timezone_error.as_deref().unwrap().contains("Not/AZone"),
        "{:?}",
        cfg.timezone_error
    );
}

#[test]
fn retry_and_host_defaults() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(cfg.retry.enabled);
    assert_eq!(cfg.retry.max_attempts, 4);
    assert_eq!(cfg.retry.backoff_raw, ["1m", "2m", "4m", "8m"]);
    assert!(cfg.restart.resume);
    assert!(cfg.host.enabled);
    assert!((cfg.host.max_load - 0.85).abs() < f64::EPSILON);
    assert_eq!(cfg.host.min_memory_mb, 512);
    assert_eq!(cfg.host.min_testing_memory_mb, 0);
    assert_eq!(cfg.host.max_memory_pressure, MemoryPressureCap::Off);
    assert_eq!(cfg.host.min_memory_free_pct, 0);
    assert_eq!(cfg.host.max_swap_used_mb, 0);
    assert_eq!(cfg.host.gate_cooldown, Duration::ZERO);
    assert_eq!(cfg.host.settle, Duration::from_secs(30));
    assert_eq!(cfg.host.max_total, 0);
    assert_eq!(cfg.host.max_testing, 0);
    assert_eq!(cfg.host.max_coding, 0);
    assert_eq!(cfg.host.max_research, 0);
    assert!(!cfg.host.adaptive);
    assert_eq!(cfg.host.max_total_adaptive, 0);
    assert!((cfg.host.adaptive_max_load - 0.5).abs() < f64::EPSILON);
    assert_eq!(cfg.host.adaptive_min_available_pct, 30);
    assert!(cfg.selfheal.enabled);
    assert!(cfg.selfheal.reap);
    assert!(cfg.selfheal.settle);
    assert!(cfg.selfheal.cleanup);
    assert!(cfg.selfheal.check);
    assert_eq!(cfg.selfheal.interval, Duration::from_secs(30));
    assert_eq!(cfg.selfheal.check_interval, Duration::from_secs(5 * 60));
    assert_eq!(cfg.selfheal.stuck_timeout, Duration::from_secs(10 * 60));
    assert_eq!(cfg.selfheal.artifact_age, Duration::from_secs(14 * 86400));
    assert_eq!(cfg.selfheal.slot_grace, Duration::from_secs(2 * 60));
    assert_eq!(cfg.selfheal.disk_min_mb, 512);
    assert_eq!(cfg.selfheal.lock_files, ["~/.local/state/m1-runner.lock"]);
    assert_eq!(cfg.selfheal.summary_names, ["summary.md"]);
}

#[test]
fn host_pressure_keys_parse_and_reject_bad_values() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[host]
max_memory_pressure = "normal"
min_memory_free_pct = 20
min_testing_memory_mb = 14336
max_swap_used_mb = 4096
gate_cooldown = "15s"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(cfg.host.max_memory_pressure, MemoryPressureCap::Normal);
    assert_eq!(cfg.host.min_memory_free_pct, 20);
    assert_eq!(cfg.host.min_testing_memory_mb, 14336);
    assert_eq!(cfg.host.max_swap_used_mb, 4096);
    assert_eq!(cfg.host.gate_cooldown, Duration::from_secs(15));
    assert_eq!(cfg.host.max_total, 0);

    let bad_pressure = parse_config_toml(
        r#"
repo_path = "/tmp"
[host]
max_memory_pressure = "critical"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        bad_pressure.contains("max_memory_pressure"),
        "{bad_pressure}"
    );

    let bad_pct = parse_config_toml(
        r#"
repo_path = "/tmp"
[host]
min_memory_free_pct = 101
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(bad_pct.contains("min_memory_free_pct"), "{bad_pct}");

    let known = unknown_keys(
        r#"
repo_path = "/tmp"
[host]
max_memory_pressure = "warn"
min_memory_free_pct = 20
"#,
    );
    assert!(
        known
            .iter()
            .all(|k| k.path != "host.max_memory_pressure" && k.path != "host.min_memory_free_pct"),
        "{known:?}"
    );
}

#[test]
fn host_adaptive_keys_parse_and_reject_bad_values() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[host]
max_total = 3
adaptive = true
max_total_adaptive = 6
adaptive_max_load = 0.4
adaptive_min_available_pct = 25
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(cfg.host.adaptive);
    assert_eq!(cfg.host.max_total_adaptive, 6);
    assert!((cfg.host.adaptive_max_load - 0.4).abs() < f64::EPSILON);
    assert_eq!(cfg.host.adaptive_min_available_pct, 25);
    assert!(crate::host::adaptive_on(&cfg.host));
    for (key, bad) in [
        ("adaptive_min_available_pct", "101"),
        ("adaptive_max_load", "-1.0"),
    ] {
        let err = parse_config_toml(&format!(
            "repo_path = \"/tmp\"\n[host]\n{key} = {bad}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains(key), "{err}");
    }
}

#[test]
fn host_slot_keys_default_off_and_parse() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[host]
max_total = 3
max_testing = 1
max_coding = 3
max_research = 3
[[provider]]
name = "claude"
kind = "claude"
max_parallel = 0
[[provider]]
name = "spark"
kind = "codex"
max_parallel = 1
"#,
    )
    .unwrap();
    assert_eq!(cfg.host.max_total, 3);
    assert_eq!(cfg.host.max_testing, 1);
    assert_eq!(cfg.host.max_coding, 3);
    assert_eq!(cfg.host.max_research, 3);
    assert_eq!(cfg.provider_run_cap(0), u32::MAX);
    assert_eq!(cfg.provider_pool_width(0), 3);
    assert_eq!(cfg.provider_run_cap(1), 1);
    assert_eq!(cfg.provider_pool_width(1), 1);
    let legacy = parse_config_toml(
        r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(legacy.providers[0].max_parallel, 1);
    assert_eq!(legacy.provider_pool_width(0), 4);
}

#[test]
fn short_provider_block_fills_kind_defaults() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "spark"
kind = "codex"
"#,
    )
    .unwrap();
    let c = cfg.provider("claude").unwrap();
    assert_eq!(c.reported_usage, "claude_stream");
    assert_eq!(c.permission_mode, "bypassPermissions");
    assert!(c.args.iter().any(|a| a == "-p"));
    let s = cfg.provider("spark").unwrap();
    assert_eq!(s.kind, "codex");
    assert!(s
        .config_overrides
        .iter()
        .any(|o| o.contains("model_provider")));
}

#[test]
fn mini_shaped_verbose_config_still_parses() {
    let cfg = parse_config_toml(
        r#"
listen = "127.0.0.1:7420"
state_db = "~/.local/share/atr/state.db"
worktree_root = "~/atr-work"
repo_path = "~/src/acme"
worktree_branch_prefix = "otto"
task_key_prefix = "acme"
system_prompt_file = "~/.config/atr/system-prompt.md"
[github]
enabled = true
repo = "owner/acme"
label = "for:legacy"
[[provider]]
name = "claude"
kind = "claude"
enabled = true
cli = "/opt/homebrew/bin/claude"
expected_version = "2.1.287"
model = "opus"
heartbeat_timeout = "10m"
[provider.health]
heartbeat_timeout = "10m"
stall_resumes = 1
"#,
    )
    .unwrap();
    assert_eq!(cfg.task_key_prefix, "acme");
    assert_eq!(cfg.worktree_branch_prefix, "otto");
    assert_eq!(cfg.github.label, "for:legacy");
    assert!(
        cfg.repos.is_empty(),
        "single-repo shorthand must not invent [[repo]]"
    );
    let watch = cfg.effective_repos();
    assert_eq!(watch.len(), 1);
    assert!(watch[0].shorthand);
    assert_eq!(watch[0].name, "acme");
    assert_eq!(watch[0].github, "owner/acme");
    assert_eq!(cfg.issue_task_key(&watch[0], 123), "acme-123");
    let omitted = parse_config_toml(
        r#"
listen = "127.0.0.1:7420"
repo_path = "~/src/acme"
system_prompt_file = "~/.config/atr/system-prompt.md"
[github]
enabled = true
repo = "owner/acme"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(omitted.github.label, DEFAULT_GITHUB_LABEL);
    let c = cfg.provider("claude").unwrap();
    assert_eq!(c.model, "opus");
    assert_eq!(c.cli, PathBuf::from("/opt/homebrew/bin/claude"));
    assert_eq!(c.health.stall_resumes, 1);
}

#[test]
fn missing_config_tells_you_to_run_init() {
    let err = load_config(Path::new("/no/such/atr-config.toml"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("run atr init"), "{err}");
}

#[test]
fn serve_names_empty_required_settings() {
    let cfg = parse_config_toml(
        r#"
repo_path = ""
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    cfg.validate_for_serve()
        .expect("github off: empty repo_path is allowed");
    let gh = parse_config_toml(
        r#"
repo_path = ""
[github]
enabled = true
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    let err = gh.validate_for_serve().unwrap_err().to_string();
    assert!(err.contains("repo_path"), "{err}");
}

#[test]
fn source_table_overrides_and_defaults() {
    let none = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(none.sources.is_empty());
    assert!(!none.intake_allows(crate::task::SourceKind::Github));
    assert!(none.intake_allows(crate::task::SourceKind::Mcp));
    assert!(none.intake_allows(crate::task::SourceKind::Cli));
    assert!(!none.intake_allows(crate::task::SourceKind::Inbox));
    let with = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[[source]]
kind = "inbox"
dir = "/tmp/atr-inbox"
[[source]]
kind = "github"
enabled = false
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(with.intake_allows(crate::task::SourceKind::Inbox));
    assert!(!with.intake_allows(crate::task::SourceKind::Github));
    assert!(with.intake_allows(crate::task::SourceKind::Mcp));
    assert_eq!(with.inbox_sources()[0].dir, PathBuf::from("/tmp/atr-inbox"));
}

#[test]
fn telegram_chat_id_comes_only_from_allowed_chat_ids() {
    std::env::set_var("ATR_TELEGRAM_CHAT_ID", "99");
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
enabled = false
allowed_chat_ids = []
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(
        cfg.telegram.allowed_chat_ids.is_empty(),
        "ATR_TELEGRAM_CHAT_ID must not fill allowed_chat_ids"
    );
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
enabled = true
allowed_chat_ids = [42]
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(cfg.telegram.allowed_chat_ids, vec![42]);
    assert!(cfg.telegram.allowed_user_ids.is_empty());
    assert!(cfg.telegram.events.is_empty());
    assert!(!cfg.telegram.assistant.enabled);
    assert!(cfg.telegram.assistant.provider.is_empty());
    assert_eq!(cfg.telegram.assistant.timeout, Duration::from_secs(600));
    assert_eq!(
        cfg.telegram.assistant.session_max_idle,
        Duration::from_secs(3600)
    );
    assert_eq!(cfg.assistant_order(), vec!["claude".to_string()]);
    assert_eq!(cfg.telegram.host_dir, "~/atr-ops");
    assert!(!cfg.telegram.deny.wrapper);
    assert!(cfg.telegram.deny.rules.is_empty());

    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
enabled = true
allowed_chat_ids = [42]
[telegram.assistant]
enabled = true
provider = "claude"
timeout = "2m"
session_max_idle = "0"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(cfg.telegram.assistant.session_max_idle, Duration::ZERO);
    // A single `provider` pin keeps its own path: no default order.
    assert!(cfg.assistant_order().is_empty());
    assert!(cfg.telegram.assistant.enabled);
    assert_eq!(cfg.telegram.assistant.provider, "claude");
    assert_eq!(cfg.telegram.assistant.timeout, Duration::from_secs(120));
    assert!(cfg.telegram.assistant.providers.is_empty());
    assert!(cfg.dashboard.enabled);
    assert_eq!(cfg.dashboard.bind, "127.0.0.1");

    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[dashboard]
enabled = false
bind = "100.64.0.10"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(!cfg.dashboard.enabled);
    assert_eq!(cfg.dashboard.bind, "100.64.0.10");
}

#[test]
fn telegram_host_dir_wins_over_deprecated_mini_dir() {
    let alias = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
mini_dir = "~/old-ops"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(alias.telegram.host_dir, "~/old-ops");

    let both = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
host_dir = "~/atr-ops"
mini_dir = "~/old-ops"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(both.telegram.host_dir, "~/atr-ops");

    let host = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[telegram]
host_dir = "/tmp/ops"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(host.telegram.host_dir, "/tmp/ops");
}

#[test]
fn default_paths_use_dot_config_on_every_os() {
    let dir = default_atr_dir();
    let dir_s = dir.to_string_lossy();
    assert!(
        dir_s.ends_with(".config/atr") || dir_s.ends_with(".config/atr/"),
        "{dir_s}"
    );
    assert!(
        !dir_s.contains("Application Support"),
        "must not use macOS Application Support: {dir_s}"
    );
    let db = default_state_db_path();
    assert!(
        db.to_string_lossy().ends_with(".local/share/atr/state.db"),
        "{}",
        db.display()
    );
}

#[test]
fn resolve_state_db_reuses_legacy_when_default_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let default_new = tmp.path().join("share").join("state.db");
    let legacy = tmp.path().join("config").join("state.db");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, "legacy-db").unwrap();

    let resolved = resolve_state_db_paths(default_new.clone(), legacy.clone(), default_new.clone());
    assert_eq!(resolved, legacy, "must not open a fresh default database");

    let custom = tmp.path().join("custom").join("state.db");
    let resolved = resolve_state_db_paths(custom.clone(), legacy.clone(), default_new.clone());
    assert_eq!(
        resolved, custom,
        "a non-default path that does not exist yet is created, not redirected"
    );

    std::fs::create_dir_all(default_new.parent().unwrap()).unwrap();
    std::fs::write(&default_new, "new-db").unwrap();
    let resolved = resolve_state_db_paths(default_new.clone(), legacy, default_new.clone());
    assert_eq!(resolved, default_new, "existing configured path wins");
}

#[test]
fn explicit_repos_win_over_shorthand() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp/old"
task_key_prefix = "old"
[github]
enabled = true
repo = "owner/old"
label = "for:atr"
[[repo]]
name = "demo-1"
path = "/tmp/demo-1"
github = "owner/demo-1"
[[repo]]
name = "demo-2"
path = "/tmp/demo-2"
github = "owner/demo-2"
label = "for:team"
enabled = false
max_parallel = 1
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert_eq!(cfg.repos.len(), 2);
    let watch = cfg.effective_repos();
    assert_eq!(watch.len(), 2);
    assert!(!watch[0].shorthand);
    assert_eq!(watch[0].name, "demo-1");
    assert_eq!(watch[0].label, DEFAULT_GITHUB_LABEL);
    assert_eq!(cfg.issue_task_key(&watch[0], 9), "demo-1-9");
    assert!(!watch[1].enabled);
    assert_eq!(watch[1].label, "for:team");
    assert_eq!(watch[1].max_parallel, 1);
    assert_eq!(cfg.enabled_watch_repos().len(), 1);
    assert!(cfg.missing_required().is_empty());
    assert_eq!(
        cfg.resolve_repo_filter("demo-1").map(|r| r.name),
        Some("demo-1".into())
    );
    assert_eq!(
        cfg.resolve_repo_filter("owner/demo-2").map(|r| r.name),
        Some("demo-2".into())
    );
}

#[test]
fn serve_allows_empty_repo_path_when_repos_present() {
    let cfg = parse_config_toml(
        r#"
repo_path = ""
[github]
enabled = true
[[repo]]
name = "demo-1"
path = "/tmp/demo-1"
github = "owner/demo-1"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(
        cfg.missing_required().is_empty(),
        "{:?}",
        cfg.missing_required()
    );
    cfg.validate_for_serve().unwrap();
}

#[test]
fn driver_defaults_to_grok_then_first_enabled() {
    let grok_first = parse_config_toml(
        r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
"#,
    )
    .unwrap();
    assert_eq!(grok_first.driver_name().as_deref(), Some("grok"));
    assert_eq!(grok_first.planner.mode, PlannerMode::Auto);
    assert!(!grok_first.review.enabled);

    let named = parse_config_toml(
        r#"
repo_path = "/tmp"
driver = "claude"
planner = "always"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
"#,
    )
    .unwrap();
    assert_eq!(named.driver_name().as_deref(), Some("claude"));
    assert_eq!(named.planner.mode, PlannerMode::Always);

    let no_grok = parse_config_toml(
        r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
enabled = true
[[provider]]
name = "grok"
kind = "grok"
enabled = false
"#,
    )
    .unwrap();
    assert_eq!(no_grok.driver_name().as_deref(), Some("claude"));
}

#[test]
fn mcp_defaults_without_table() {
    let cfg = parse_config_toml(
        r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap();
    assert!(cfg.mcp.enabled);
    assert_eq!(cfg.mcp.token_env, "ATR_MCP_TOKEN");
    assert!(cfg
        .mcp
        .token_file
        .to_string_lossy()
        .ends_with(".config/atr/mcp.token"));
}

#[test]
fn parse_github_slug_accepts_urls() {
    assert_eq!(parse_github_slug("owner/name").unwrap(), "owner/name");
    assert_eq!(
        parse_github_slug("https://github.com/owner/name.git").unwrap(),
        "owner/name"
    );
    assert_eq!(
        parse_github_slug("git@github.com:owner/name.git").unwrap(),
        "owner/name"
    );
    assert!(parse_github_slug("not-a-slug").is_err());
}

mod assistant_providers_tests {
    use super::*;

    const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
[[provider]]
name = "codex"
kind = "codex"
"#;

    #[test]
    fn assistant_providers_parse_dedupe_and_display() {
        let cfg = parse_config_toml(&format!(
            "[telegram.assistant]\nenabled = true\nprovider = \"claude\"\nproviders = [\"grok\", \" codex \", \"grok\", \"claude\"]\n{PROVIDERS}"
        ))
        .unwrap();
        let ast = &cfg.telegram.assistant;
        assert_eq!(ast.providers, vec!["grok", "codex", "claude"]);
        assert!(ast.both_set());
        assert_eq!(ast.display(), "grok > codex > claude");
        let cfg = parse_config_toml(PROVIDERS).unwrap();
        assert!(cfg.telegram.assistant.providers.is_empty());
        assert_eq!(
            cfg.telegram.assistant.display(),
            "first available (grok first)"
        );
    }

    #[test]
    fn assistant_providers_must_name_configured_providers() {
        let err = parse_config_toml(&format!(
            "[telegram.assistant]\nproviders = [\"grok\", \"kimi\"]\n{PROVIDERS}"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("\"kimi\" is not a [[provider]]"), "{err}");
        assert!(err.contains("claude, grok, codex"), "{err}");
    }
}

mod tui_providers_tests {
    use super::*;

    const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
"#;

    #[test]
    fn tui_providers_parse_dedupe_and_display() {
        let cfg = parse_config_toml(&format!(
            "[tui]\nproviders = [\"grok\", \" claude \", \"grok\"]\n{PROVIDERS}"
        ))
        .unwrap();
        assert_eq!(cfg.tui.providers, vec!["grok", "claude"]);
        assert_eq!(cfg.tui.display(), "grok > claude");
        let cfg = parse_config_toml(PROVIDERS).unwrap();
        assert!(cfg.tui.providers.is_empty());
        assert_eq!(cfg.tui.display(), "first available");
    }

    #[test]
    fn tui_providers_must_name_configured_providers() {
        let err = parse_config_toml(&format!("[tui]\nproviders = [\"kimi\"]\n{PROVIDERS}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"kimi\" is not a [[provider]]"), "{err}");
    }

    #[test]
    fn tui_theme_parses_and_rejects_unknown() {
        assert_eq!(
            parse_config_toml(PROVIDERS).unwrap().tui.theme,
            TuiTheme::Dark
        );
        assert_eq!(
            parse_config_toml(&format!("[tui]\ntheme = \"light\"\n{PROVIDERS}"))
                .unwrap()
                .tui
                .theme,
            TuiTheme::Light
        );
        assert_eq!(
            parse_config_toml(&format!("[tui]\ntheme = \"plain\"\n{PROVIDERS}"))
                .unwrap()
                .tui
                .theme,
            TuiTheme::Plain
        );
        assert_eq!(
            parse_config_toml(&format!("[tui]\ntheme = \"no-color\"\n{PROVIDERS}"))
                .unwrap()
                .tui
                .theme,
            TuiTheme::Plain
        );
        let err = parse_config_toml(&format!("[tui]\ntheme = \"neon\"\n{PROVIDERS}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("dark, light, or plain"), "{err}");
    }

    #[test]
    fn parse_labels_trims_drops_empties_and_dedupes() {
        assert_eq!(
            parse_labels("for:atr, for:agnt"),
            vec!["for:atr", "for:agnt"]
        );
        assert_eq!(
            parse_labels(" for:atr ,, for:agnt ,FOR:ATR,"),
            vec!["for:atr", "for:agnt"]
        );
        assert_eq!(parse_labels("for:atr"), vec!["for:atr"]);
        assert!(parse_labels(" , ").is_empty());
        assert!(parse_labels("").is_empty());
    }

    fn label_cfg(section: &str) -> Config {
        let text = format!(
            "repo_path = \"/tmp/r\"\ntask_key_prefix = \"demo\"\n{section}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n"
        );
        Config::from_raw(toml::from_str::<RawConfig>(&text).unwrap()).unwrap()
    }

    #[test]
    fn repo_label_takes_a_list_and_empty_still_defaults() {
        let list = "[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\nlabel = \"for:atr, for:agnt,,\"\n";
        let cfg = label_cfg(list);
        assert_eq!(cfg.repos[0].labels(), vec!["for:atr", "for:agnt"]);
        assert_eq!(cfg.repos[0].label, "for:atr,for:agnt");
        let blank =
            "[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\nlabel = \" , \"\n";
        assert_eq!(
            label_cfg(blank).repos[0].labels(),
            vec![DEFAULT_GITHUB_LABEL]
        );
    }

    #[test]
    fn github_label_shorthand_takes_a_list_and_empty_stays_off() {
        let cfg = label_cfg("[github]\nrepo = \"o/a\"\nlabel = \"for:atr, for:agnt\"\n");
        assert_eq!(cfg.shorthand_repo().labels(), vec!["for:atr", "for:agnt"]);
        let off = label_cfg("[github]\nrepo = \"o/a\"\nlabel = \"\"\n");
        assert!(off.shorthand_repo().labels().is_empty());
        assert!(off.shorthand_repo().label.is_empty());
    }

    const LABEL_REPO: &str = "[[repo]]\nname = \"a\"\npath = \"/tmp/a\"\ngithub = \"o/a\"\n";

    #[test]
    fn repo_without_a_label_inherits_the_github_label() {
        let absent = format!("[github]\nlabel = \"for:atr, for:agnt\"\n{LABEL_REPO}");
        assert_eq!(
            label_cfg(&absent).repos[0].labels(),
            vec!["for:atr", "for:agnt"]
        );
        let empty = format!("[github]\nlabel = \"for:atr,for:agnt\"\n{LABEL_REPO}label = \" \"\n");
        assert_eq!(
            label_cfg(&empty).repos[0].labels(),
            vec!["for:atr", "for:agnt"]
        );
    }

    #[test]
    fn repo_with_its_own_label_keeps_it() {
        let own =
            format!("[github]\nlabel = \"for:atr,for:agnt\"\n{LABEL_REPO}label = \"for:team\"\n");
        assert_eq!(label_cfg(&own).repos[0].labels(), vec!["for:team"]);
    }

    #[test]
    fn repo_label_defaults_when_both_are_empty() {
        let explicit = format!("[github]\nlabel = \"\"\n{LABEL_REPO}");
        assert_eq!(
            label_cfg(&explicit).repos[0].labels(),
            vec![DEFAULT_GITHUB_LABEL]
        );
        assert_eq!(
            label_cfg(LABEL_REPO).repos[0].labels(),
            vec![DEFAULT_GITHUB_LABEL]
        );
    }

    fn cap_cfg(extra: &str) -> Config {
        parse_config_toml(&format!(
            r#"
repo_path = "/tmp"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
run_timeout = "90m"
[provider.health]
stall_resumes = 1
"#
        ))
        .unwrap()
    }

    fn cap_task(labels: &str, hint: &str) -> crate::db::Task {
        crate::db::Task {
            labels: labels.into(),
            provider_hint: hint.into(),
            ..Default::default()
        }
    }

    #[test]
    fn cap_policy_precedence_is_task_then_label_then_provider() {
        let cfg = cap_cfg(
            r#"
overflow_on_cap = false
[labels.proof]
run_timeout = "3h"
stall_resumes = 4
overflow_on_cap = true
[labels.other]
run_timeout = "10m"
"#,
        );
        let claude = cfg.provider("claude").unwrap();
        let from_label = cfg.cap_policy(&cap_task("proof", "claude"), claude);
        assert_eq!(from_label.run_timeout, Duration::from_secs(3 * 3600));
        assert_eq!(from_label.stall_resumes, 4);
        assert!(from_label.overflow_on_cap);

        let mut task = cap_task("proof", "claude");
        task.run_timeout = "2h".into();
        task.stall_resumes = Some(2);
        task.overflow_on_cap = Some(false);
        let from_task = cfg.cap_policy(&task, claude);
        assert_eq!(from_task.run_timeout, Duration::from_secs(2 * 3600));
        assert_eq!(from_task.stall_resumes, 2);
        assert!(!from_task.overflow_on_cap);

        let unlabelled = cfg.cap_policy(&cap_task("", "claude"), claude);
        assert_eq!(unlabelled.run_timeout, Duration::from_secs(90 * 60));
        assert_eq!(unlabelled.stall_resumes, 1);
        assert!(
            !unlabelled.overflow_on_cap,
            "global overflow_on_cap = false"
        );
    }

    fn kill_cfg(provider_keys: &str, labels: &str) -> Config {
        parse_config_toml(&format!(
            r#"
repo_path = "/tmp"
{labels}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{provider_keys}
"#
        ))
        .unwrap()
    }

    #[test]
    fn kill_switch_is_off_when_no_key_is_set() {
        let cfg = cap_cfg("");
        let claude = cfg.provider("claude").unwrap();
        assert!(claude.kill_switch.is_off());
        assert!(cfg
            .kill_switch(&cap_task("proof", "claude"), claude)
            .is_off());
    }

    #[test]
    fn kill_switch_precedence_is_task_then_label_then_provider_per_key() {
        let cfg = kill_cfg(
            "max_tokens = 3000\nmax_cost_usd = 3.0\nmax_turns_total = 30\nmax_repeated_failures = 3",
            "[labels.proof]\nmax_tokens = 2000\nmax_cost_usd = 2.5\n[labels.other]\nmax_tokens = 1",
        );
        let claude = cfg.provider("claude").unwrap();
        let provider_only = cfg.kill_switch(&cap_task("", "claude"), claude);
        assert_eq!(provider_only.max_tokens, Some(3000));
        assert_eq!(provider_only.max_repeated_failures, Some(3));

        let from_label = cfg.kill_switch(&cap_task("proof,other", "claude"), claude);
        assert_eq!(
            from_label.max_tokens,
            Some(2000),
            "first matching label wins"
        );
        assert_eq!(from_label.max_cost_usd, Some(2.5));
        assert_eq!(
            from_label.max_turns_total,
            Some(30),
            "unset on the label: provider"
        );

        let mut task = cap_task("proof", "claude");
        task.kill_switch = crate::kill_switch::Limits {
            max_tokens: Some(1000),
            max_repeated_failures: Some(2),
            ..Default::default()
        };
        let from_task = cfg.kill_switch(&task, claude);
        assert_eq!(from_task.max_tokens, Some(1000));
        assert_eq!(from_task.max_cost_usd, Some(2.5));
        assert_eq!(from_task.max_turns_total, Some(30));
        assert_eq!(from_task.max_repeated_failures, Some(2));
    }

    #[test]
    fn kill_switch_zero_is_off_and_a_negative_cost_is_an_error() {
        let cfg = kill_cfg("max_tokens = 0\nmax_cost_usd = 0.0", "");
        assert!(cfg.provider("claude").unwrap().kill_switch.is_off());
        let err = parse_config_toml(
            "repo_path = \"/tmp\"\n[labels.x]\nmax_cost_usd = -1.0\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("max_cost_usd"), "{err:#}");
    }

    #[test]
    fn cap_overflow_defaults_off_for_pinned_provider() {
        let cfg = cap_cfg("");
        let claude = cfg.provider("claude").unwrap();
        let pinned = cfg.cap_policy(&cap_task("", "claude"), claude);
        assert!(
            !pinned.overflow_on_cap,
            "explicit provider pin must not overflow on cap"
        );
        let free = cfg.cap_policy(&cap_task("", ""), claude);
        assert!(
            free.overflow_on_cap,
            "unpinned tasks keep overflow on cap by default"
        );
    }

    #[test]
    fn label_policy_is_case_insensitive_and_first_match_wins() {
        let cfg = cap_cfg(
            r#"
[labels.Proof]
run_timeout = "3h"
stall_resumes = 4
[labels.later]
run_timeout = "10m"
stall_resumes = 9
"#,
        );
        let p = cfg.label_policy("for:atr,PROOF,later");
        assert_eq!(p.run_timeout, Some(Duration::from_secs(3 * 3600)));
        assert_eq!(p.stall_resumes, Some(4));
    }

    #[test]
    fn liveness_paths_precedence_is_task_then_label_then_global() {
        let empty = cap_cfg("");
        assert!(empty.liveness_paths.is_empty());
        assert!(empty.liveness_paths_for(&cap_task("", "claude")).is_empty());

        let cfg = cap_cfg(
            r#"
liveness_paths = ["~/app-qa", "  "]
[labels.Proof]
liveness_paths = ["/tmp/proof-qa"]
[labels.Quiet]
liveness_paths = []
"#,
        );
        assert!(
            cfg.unknown_keys.is_empty(),
            "liveness_paths must be known: {:?}",
            cfg.unknown_keys
        );

        let unlabelled = cfg.liveness_paths_for(&cap_task("", "claude"));
        assert_eq!(unlabelled, vec![expand_path("~/app-qa")]);

        let from_label = cfg.liveness_paths_for(&cap_task("for:atr,proof", "claude"));
        assert_eq!(from_label, vec![PathBuf::from("/tmp/proof-qa")]);

        let cleared_by_label = cfg.liveness_paths_for(&cap_task("quiet", "claude"));
        assert!(
            cleared_by_label.is_empty(),
            "explicit empty label liveness_paths must override global"
        );

        let mut task = cap_task("proof", "claude");
        task.liveness_paths = Some(vec!["/tmp/task-qa".into()]);
        assert_eq!(
            cfg.liveness_paths_for(&task),
            vec![PathBuf::from("/tmp/task-qa")]
        );

        task.liveness_paths = Some(vec![]);
        assert!(
            cfg.liveness_paths_for(&task).is_empty(),
            "explicit empty task liveness_paths must override label and global"
        );
    }
}

mod label_class_tests {
    use super::*;

    const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
[[provider]]
name = "grok"
kind = "grok"
[[provider]]
name = "agy"
kind = "agy"
[[provider]]
name = "spark"
kind = "opencode"
"#;

    fn parse(extra: &str) -> Result<Config> {
        parse_config_toml(&format!("{extra}\n{PROVIDERS}"))
    }

    #[test]
    fn quoted_colon_keys_parse_dedupe_and_default() {
        let cfg = parse(
            r#"
[labels."atr:test"]
providers = ["claude", " grok ", "claude", "", "agy", "spark"]
priority = 0
[labels."atr:code"]
providers = ["claude", "agy", "grok", "spark"]
strict = true
priority = 10
[labels.proof]
run_timeout = "3h"
"#,
        )
        .unwrap();
        let test = cfg.labels.get("atr:test").unwrap();
        assert_eq!(
            test.providers.clone().unwrap(),
            ["claude", "grok", "agy", "spark"]
                .map(str::to_string)
                .to_vec()
        );
        assert_eq!(test.strict, None);
        assert_eq!(test.priority, Some(0));
        let code = cfg.labels.get("atr:code").unwrap();
        assert_eq!(code.strict, Some(true));
        assert_eq!(code.priority, Some(10));
        let proof = cfg.labels.get("proof").unwrap();
        assert!(proof.providers.is_none());
        assert_eq!(proof.strict, None);
        assert_eq!(proof.priority, None);
        let lists = cfg.class_lists();
        assert_eq!(
            lists[0].line(),
            "class atr:code (strict): claude > agy > grok > spark"
        );
        assert_eq!(
            lists[1].line(),
            "class atr:test: claude > grok > agy > spark"
        );
        let merged = cfg.label_policy("ATR:TEST");
        assert_eq!(merged.providers_from.as_deref(), Some("atr:test"));
        assert!(!merged.is_strict_list());
        assert_eq!(merged.priority_or_zero(), 0);
        let bare = cfg.label_policy("proof");
        assert!(bare.providers.is_none());
        assert_eq!(bare.priority_or_zero(), 0);
    }

    #[test]
    fn first_label_fills_each_unset_class_field() {
        let cfg = parse(
            r#"
[labels."atr:code"]
providers = ["claude", "agy"]
priority = 10
[labels."atr:test"]
providers = ["grok"]
strict = true
priority = 0
"#,
        )
        .unwrap();
        let both = cfg.label_policy("atr:code,atr:test");
        assert_eq!(
            both.providers.clone().unwrap(),
            ["claude", "agy"].map(str::to_string).to_vec()
        );
        assert_eq!(both.providers_from.as_deref(), Some("atr:code"));
        assert_eq!(
            both.strict,
            Some(true),
            "strict was unset on the first label"
        );
        assert!(both.is_strict_list());
        assert_eq!(both.priority, Some(10));
        // strict on the first label is false when set, and blocks the later true.
        let cfg = parse(
            r#"
[labels."atr:code"]
providers = ["claude"]
strict = false
[labels."atr:test"]
providers = ["grok"]
strict = true
"#,
        )
        .unwrap();
        let p = cfg.label_policy("atr:code,atr:test");
        assert_eq!(p.strict, Some(false));
        assert!(!p.is_strict_list());
    }

    #[test]
    fn unknown_provider_and_strict_without_a_list_are_load_errors() {
        let err = parse("[labels.\"atr:test\"]\nproviders = [\"claude\", \"kimi\"]\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"kimi\" is not a [[provider]]"), "{err}");
        assert!(err.contains("[labels.atr:test]"), "{err}");
        let err = parse("[labels.\"atr:code\"]\nstrict = true\n")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("strict = true needs a non-empty providers list"),
            "{err}"
        );
    }
}

#[test]
fn telegram_alerts_mode_parses_all_and_failures() {
    let def = parse_config_toml("[[provider]]\nname = \"claude\"\nkind = \"claude\"\n").unwrap();
    assert_eq!(def.telegram.alerts, TelegramAlerts::All);

    let fail = parse_config_toml(
        "[telegram]\nalerts = \"failures\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
    )
    .unwrap();
    assert_eq!(fail.telegram.alerts, TelegramAlerts::Failures);

    let err = parse_config_toml(
        "[telegram]\nalerts = \"noisy\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown telegram.alerts value"), "{err}");
}

#[test]
fn proof_section_names_app_repos_by_their_last_part() {
    let base = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
    let none = parse_config_toml(base).unwrap();
    assert!(none.proof.app_repos.is_empty());
    assert!(!none.proof.is_app_repo("acme/app-repo"));
    assert!(none.proof.scope_file.is_none());
    let cfg = parse_config_toml(&format!(
        "{base}[proof]\napp_repos = [\"Acme/App-Repo\", \" \", \"~/src/other-app/\"]\nstanding_approval = \"  ok to run  \"\nscope_file = \"/tmp/scope.toml\"\n"
    ))
    .unwrap();
    assert_eq!(cfg.proof.app_repos, ["app-repo", "other-app"]);
    assert!(cfg.proof.is_app_repo("/home/user/src/app-repo"));
    assert!(cfg.proof.is_app_repo("example/OTHER-APP"));
    assert!(!cfg.proof.is_app_repo("example/app-repo-ios"));
    assert_eq!(cfg.proof.standing_approval, "ok to run");
    assert_eq!(
        cfg.proof.scope_file.as_deref(),
        Some(Path::new("/tmp/scope.toml"))
    );
}

#[test]
fn proof_loop_rule_and_repo_tables_default_off_and_load() {
    let base = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
    let none = parse_config_toml(base).unwrap();
    assert_eq!(none.proof.loop_count_fast, 0);
    assert_eq!(none.proof.loop_count_slow, 3);
    assert_eq!(none.proof.loop_minutes_threshold, 10);
    assert!(none.proof.repos.is_empty());
    assert!(none.proof_repo_for("/home/user/src/app-repo").is_none());
    let text = format!(
        "{base}[proof]\napp_repos = [\"app-repo\"]\nloop_count_fast = 6\nloop_count_slow = 2\nloop_minutes_threshold = 15\n\
         [proof.repo.\"Example/App-Repo\"]\nconfig_only_globs = [\" mobile/App.js \", \"\"]\nconfig_only_loop_flows = [\"customer.smoke\"]\n\
         carry_over = true\npreflight = true\nenv_file = \" mobile/.env \"\nios_bundle_id = \"com.example.app\"\nandroid_package = \"com.example.app.dev\"\n\
         e2e_dir = \" qa/e2e \"\n"
    );
    assert!(unknown_keys(&text).is_empty(), "{:?}", unknown_keys(&text));
    let cfg = parse_config_toml(&text).unwrap();
    assert_eq!(
        (
            cfg.proof.loop_count_fast,
            cfg.proof.loop_count_slow,
            cfg.proof.loop_minutes_threshold
        ),
        (6, 2, 15)
    );
    let r = cfg.proof_repo_for("/home/user/src/app-repo").unwrap();
    assert_eq!(r.name, "app-repo");
    assert_eq!(r.config_only_globs, ["mobile/App.js"]);
    assert_eq!(r.config_only_loop_flows, ["customer.smoke"]);
    assert!(r.carry_over && r.preflight);
    assert_eq!(r.env_file, "mobile/.env");
    assert_eq!(r.e2e_dir, "qa/e2e");
    assert_eq!(r.dev_client_for("ios"), Some("com.example.app"));
    assert_eq!(r.dev_client_for("android"), Some("com.example.app.dev"));
    assert!(cfg.proof_repo_for("/home/user/src/other").is_none());
    // A misspelt key in the table is reported like any other.
    let bad = format!("{base}[proof.repo.app-repo]\ncarry_overr = true\n");
    assert_eq!(unknown_keys(&bad).len(), 1);
}

#[test]
fn hub_review_status_prefix_and_deny_branches_are_checked() {
    let base = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
    let cfg = parse_config_toml(&format!(
        "{base}[hub]\nreview_status_prefix = \"team-a\"\n[telegram.deny]\nprotected_branches = [\"release/x\"]\n"
    ))
    .unwrap();
    assert_eq!(cfg.hub.review_status_prefix, "team-a");
    assert_eq!(cfg.telegram.deny.protected_branches, ["release/x"]);
    let err = parse_config_toml(&format!("{base}[hub]\nreview_status_prefix = \"a/b\"\n"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("review_status_prefix"), "{err}");
    let err = parse_config_toml(&format!(
        "{base}[telegram.deny]\nprotected_branches = [\"x;rm\"]\n"
    ))
    .unwrap_err()
    .to_string();
    assert!(err.contains("protected_branches"), "{err}");
}

#[test]
fn removed_gemini_provider_fails_at_load_with_clear_message() {
    let err = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[[provider]]
name = "gemini"
kind = "gemini"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.to_ascii_lowercase().contains("removed"),
        "expected removed-provider message, got: {err}"
    );
    assert!(err.contains("agy"), "expected agy hint, got: {err}");

    let preset_err = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[[preset]]
name = "my-gemini"
kind = "gemini"
[[provider]]
name = "claude"
kind = "claude"
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        preset_err.to_ascii_lowercase().contains("removed"),
        "expected removed-preset message, got: {preset_err}"
    );
    assert!(
        preset_err.contains("agy"),
        "expected agy hint, got: {preset_err}"
    );

    let trimmed_err = parse_config_toml(
        r#"
repo_path = "/tmp/repo"
[[provider]]
name = "gemini-ws"
kind = "gemini "
"#,
    )
    .unwrap_err()
    .to_string();
    assert!(
        trimmed_err.to_ascii_lowercase().contains("removed"),
        "expected removed-provider message for trimmed kind, got: {trimmed_err}"
    );
}

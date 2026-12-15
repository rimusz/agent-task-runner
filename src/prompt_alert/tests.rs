use super::detect::{
    detect_prompts, parse_ps_output, DesktopSource, MacosDesktopSource, ProcessInfo, WindowInfo,
};
use super::hub::{
    flush_hub_alerts, flush_hub_alerts_at, format_until, format_waited, login_alert_text,
    login_fixed_text, login_removed_text, pending_outbox, prompt_cleared_text, prompt_open_text,
    take_report,
};
use super::login::{
    check_cursor_cli_status, check_logins, classify_cursor_keychain, classify_cursor_status_output,
    enabled_clis, parse_opencode_auth_json, parse_opencode_auth_list_output, parse_security_exit,
    KeychainPresence, LoginStatusSource, RealLoginStatusSource,
};
use super::*;
use crate::config::Provider;
use crate::db::Db;
use jiff::SignedDuration;
use std::collections::HashMap;
use std::sync::Mutex;

// ------------------------------------------------------------------ fakes

struct FakeDesktop {
    processes: Vec<ProcessInfo>,
    windows: Option<Vec<WindowInfo>>,
    console_user: Option<String>,
    calls: Mutex<usize>,
}

impl FakeDesktop {
    fn clean() -> Self {
        Self {
            processes: vec![
                ProcessInfo {
                    pid: 1,
                    name: "launchd".into(),
                    exe: "/sbin/launchd".into(),
                },
                ProcessInfo {
                    pid: 500,
                    name: "Finder".into(),
                    exe: "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder".into(),
                },
            ],
            windows: Some(vec![WindowInfo {
                owner_pid: 500,
                layer: 0,
                width: 800.0,
                height: 600.0,
            }]),
            console_user: Some("alice".into()),
            calls: Mutex::new(0),
        }
    }

    fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl DesktopSource for FakeDesktop {
    fn processes(&self) -> Vec<ProcessInfo> {
        *self.calls.lock().unwrap() += 1;
        self.processes.clone()
    }

    fn windows(&self) -> Option<Vec<WindowInfo>> {
        self.windows.clone()
    }

    fn console_user(&self) -> Option<String> {
        self.console_user.clone()
    }
}

struct FakeLoginSource {
    map: HashMap<String, (LoginState, Option<String>)>,
    calls: Mutex<usize>,
}

impl FakeLoginSource {
    fn new(entries: &[(&str, LoginState, Option<&str>)]) -> Self {
        let mut map = HashMap::new();
        for (cli, state, exp) in entries {
            map.insert(
                (*cli).to_string(),
                (*state, exp.map(std::string::ToString::to_string)),
            );
        }
        Self {
            map,
            calls: Mutex::new(0),
        }
    }

    fn call_count(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl LoginStatusSource for FakeLoginSource {
    fn check(
        &self,
        cli: &str,
        _providers: &[Provider],
        _now: Timestamp,
        _warn_before: Duration,
    ) -> LoginStatus {
        *self.calls.lock().unwrap() += 1;
        let (state, expires_at) = self
            .map
            .get(cli)
            .cloned()
            .unwrap_or((LoginState::Unknown, None));
        LoginStatus {
            cli: cli.to_string(),
            state,
            expires_at,
        }
    }
}

fn stub_provider(name: &str, kind: &str, enabled: bool) -> Provider {
    let mut p = Provider::test_stub(name);
    p.kind = kind.into();
    p.enabled = enabled;
    p
}

fn ts(s: &str) -> Timestamp {
    crate::rfc3339::parse(s).unwrap()
}

const BASE_TOML: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\n";

fn parse_cfg(extra: &str) -> anyhow::Result<crate::config::Config> {
    crate::config::parse_config_toml(&format!("{BASE_TOML}\n{extra}"))
}

// ------------------------------------------------------------------ config

#[test]
fn config_defaults_and_valid_overrides() {
    let cfg = parse_cfg("").unwrap();
    assert!(!cfg.prompt_alert.enabled);
    assert_eq!(cfg.prompt_alert.interval, Duration::from_secs(300));
    assert!(!cfg.prompt_alert.login_check);
    assert_eq!(cfg.prompt_alert.login_interval, Duration::from_secs(86_400));
    assert_eq!(
        cfg.prompt_alert.login_warn_before,
        Duration::from_secs(72 * 3600)
    );

    let custom = parse_cfg(
        r#"
[prompt_alert]
enabled = true
interval = "10m"
login_check = true
login_interval = "12h"
login_warn_before = "48h"
"#,
    )
    .unwrap();
    assert!(custom.prompt_alert.enabled);
    assert_eq!(custom.prompt_alert.interval, Duration::from_secs(600));
    assert!(custom.prompt_alert.login_check);
    assert_eq!(
        custom.prompt_alert.login_interval,
        Duration::from_secs(12 * 3600)
    );
    assert_eq!(
        custom.prompt_alert.login_warn_before,
        Duration::from_secs(48 * 3600)
    );
    assert!(custom.unknown_keys.is_empty());
}

#[test]
fn config_validates_ranges_and_unknown_or_secret_keys() {
    // interval out of range (1m..1h)
    assert!(parse_cfg("[prompt_alert]\ninterval = \"30s\"\n").is_err());
    assert!(parse_cfg("[prompt_alert]\ninterval = \"2h\"\n").is_err());
    assert!(parse_cfg("[prompt_alert]\ninterval = \"nope\"\n").is_err());

    // login_interval out of range (1m..7d)
    assert!(parse_cfg("[prompt_alert]\nlogin_interval = \"10s\"\n").is_err());
    assert!(parse_cfg("[prompt_alert]\nlogin_interval = \"14d\"\n").is_err());

    // login_warn_before out of range (1h..30d)
    assert!(parse_cfg("[prompt_alert]\nlogin_warn_before = \"10m\"\n").is_err());
    assert!(parse_cfg("[prompt_alert]\nlogin_warn_before = \"60d\"\n").is_err());

    // unknown key tracked like other tables, secret-looking key hard-rejected
    let typo = parse_cfg("[prompt_alert]\nenabld = true\n").unwrap();
    assert_eq!(typo.unknown_keys.len(), 1);
    assert_eq!(typo.unknown_keys[0].path, "prompt_alert.enabld");
    assert_eq!(typo.unknown_keys[0].nearest.as_deref(), Some("enabled"));

    assert!(parse_cfg("[prompt_alert]\napi_key = \"secret\"\n").is_err());
}

#[test]
fn notification_events_filter_for_telegram_and_slack() {
    use crate::config::{SlackConfig, TelegramAlerts, TelegramConfig};
    use crate::notify::{alerts_allow, allows_event, parse_event_names, Event};

    // Empty events list allows both human_prompt and login_health by default.
    let tg_default = TelegramConfig::default();
    assert!(allows_event(&tg_default, Event::HumanPrompt));
    assert!(allows_event(&tg_default, Event::LoginHealth));

    let sl_default = SlackConfig::default();
    assert!(crate::slack::allows_event(&sl_default, Event::HumanPrompt));
    assert!(crate::slack::allows_event(&sl_default, Event::LoginHealth));

    // Failures alert mode admits both.
    assert!(alerts_allow(
        TelegramAlerts::Failures,
        Event::HumanPrompt,
        true
    ));
    assert!(alerts_allow(
        TelegramAlerts::Failures,
        Event::LoginHealth,
        true
    ));

    // Explicit filter excludes them unless named.
    let tg_filtered = TelegramConfig {
        events: parse_event_names(&["failed".into()]).unwrap(),
        ..TelegramConfig::default()
    };
    assert!(!allows_event(&tg_filtered, Event::HumanPrompt));
    assert!(!allows_event(&tg_filtered, Event::LoginHealth));

    let tg_included = TelegramConfig {
        events: parse_event_names(&["human_prompt".into(), "login_health".into()]).unwrap(),
        ..TelegramConfig::default()
    };
    assert!(allows_event(&tg_included, Event::HumanPrompt));
    assert!(allows_event(&tg_included, Event::LoginHealth));
}

// -------------------------------------------------- macOS prompt detection

#[test]
fn detect_clean_desktop_finds_nothing() {
    let src = FakeDesktop::clean();
    let res = detect_prompts(&src);
    assert!(res.active.is_empty());
    assert!(!res.windows_unavailable);
}

#[test]
fn detect_each_prompt_type_from_fake_sources() {
    // 1. auth_prompt via SecurityAgent process
    let mut src = FakeDesktop::clean();
    src.processes.push(ProcessInfo {
        pid: 901,
        name: "SecurityAgent".into(),
        exe: "/System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent".into(),
    });
    assert_eq!(detect_prompts(&src).active, vec![PromptKind::AuthPrompt]);

    // 2. keychain_prompt via Keychain Circle Notification + visible window
    let mut src = FakeDesktop::clean();
    src.processes.push(ProcessInfo {
        pid: 902,
        name: "Keychain Circle Notification".into(),
        exe: "/System/Library/CoreServices/Keychain Circle Notification.app/Contents/MacOS/Keychain Circle Notification".into(),
    });
    // Without a visible window, resident process does not trigger.
    assert!(detect_prompts(&src).active.is_empty());
    src.windows.as_mut().unwrap().push(WindowInfo {
        owner_pid: 902,
        layer: 3,
        width: 320.0,
        height: 180.0,
    });
    assert_eq!(
        detect_prompts(&src).active,
        vec![PromptKind::KeychainPrompt]
    );

    // 3. permission_prompt via UserNotificationCenter + visible window (PID-mapped, no titles)
    let mut src = FakeDesktop::clean();
    src.processes.push(ProcessInfo {
        pid: 903,
        name: "UserNotificationCenter".into(),
        exe: "/System/Library/CoreServices/UserNotificationCenter.app/Contents/MacOS/UserNotificationCenter".into(),
    });
    // Tiny 1x1 window does not count as an interactive prompt.
    src.windows.as_mut().unwrap().push(WindowInfo {
        owner_pid: 903,
        layer: 0,
        width: 1.0,
        height: 1.0,
    });
    assert!(detect_prompts(&src).active.is_empty());
    // Real dialog window counts.
    src.windows.as_mut().unwrap().push(WindowInfo {
        owner_pid: 903,
        layer: 8,
        width: 260.0,
        height: 210.0,
    });
    assert_eq!(
        detect_prompts(&src).active,
        vec![PromptKind::PermissionPrompt]
    );

    // 4. update_prompt via SoftwareUpdateNotificationManager + visible window
    let mut src = FakeDesktop::clean();
    src.processes.push(ProcessInfo {
        pid: 904,
        name: "SoftwareUpdateNotificationManager".into(),
        exe: "/System/Library/PrivateFrameworks/SoftwareUpdate.framework/Resources/SoftwareUpdateNotificationManager.app/Contents/MacOS/SoftwareUpdateNotificationManager".into(),
    });
    assert!(detect_prompts(&src).active.is_empty());
    src.windows.as_mut().unwrap().push(WindowInfo {
        owner_pid: 904,
        layer: 3,
        width: 400.0,
        height: 200.0,
    });
    assert_eq!(detect_prompts(&src).active, vec![PromptKind::UpdatePrompt]);

    // 5. loginwindow via console user "root" or "loginwindow"
    let mut src = FakeDesktop::clean();
    src.console_user = Some("root".into());
    assert_eq!(detect_prompts(&src).active, vec![PromptKind::Loginwindow]);
    src.console_user = Some("loginwindow".into());
    assert_eq!(detect_prompts(&src).active, vec![PromptKind::Loginwindow]);
    src.console_user = None;
    assert!(detect_prompts(&src).active.is_empty());
}

#[test]
fn detect_falls_back_to_process_and_console_checks_without_false_alarming_long_lived_helpers() {
    let src = FakeDesktop {
        processes: vec![
            ProcessInfo {
                pid: 100,
                name: "SecurityAgent".into(),
                exe: String::new(),
            },
            ProcessInfo {
                pid: 150,
                name: "Keychain Circle Notification".into(),
                exe: String::new(),
            },
            ProcessInfo {
                pid: 200,
                name: "UserNotificationCenter".into(),
                exe: String::new(),
            },
            ProcessInfo {
                pid: 300,
                name: "SoftwareUpdateNotificationManager".into(),
                exe: String::new(),
            },
        ],
        windows: None,
        console_user: Some("root".into()),
        calls: Mutex::new(0),
    };
    let res = detect_prompts(&src);
    assert!(res.windows_unavailable);
    // SecurityAgent and loginwindow are detected without a window list;
    // long-lived UserNotificationCenter, update, and keychain helper processes
    // are NOT counted as open prompts when CGWindowListCopyWindowInfo is NULL.
    assert_eq!(
        res.active,
        vec![PromptKind::AuthPrompt, PromptKind::Loginwindow]
    );
}

#[test]
fn macos_desktop_source_windows_smoke_does_not_panic() {
    let src = MacosDesktopSource;
    let res = src.windows();
    #[cfg(not(target_os = "macos"))]
    assert!(res.is_none());
    #[cfg(target_os = "macos")]
    {
        // Either None (outside GUI session) or Some(valid WindowInfo rows).
        if let Some(ws) = res {
            for w in ws {
                assert!(w.width.is_finite() && w.height.is_finite());
            }
        }
    }
}

#[test]
fn parse_ps_output_handles_paths_with_spaces() {
    let raw = "\
    1 /sbin/launchd
  412 /System/Library/CoreServices/Keychain Circle Notification.app/Contents/MacOS/Keychain Circle Notification
  999 /System/Library/Frameworks/Security.framework/Versions/A/MachServices/SecurityAgent.bundle/Contents/MacOS/SecurityAgent
";
    let procs = parse_ps_output(raw);
    assert_eq!(procs.len(), 3);
    assert_eq!(procs[1].pid, 412);
    assert_eq!(procs[1].name, "Keychain Circle Notification");
    assert_eq!(procs[2].pid, 999);
    assert_eq!(procs[2].name, "SecurityAgent");
}

#[test]
fn worker_controller_disabled_and_non_macos_do_nothing() {
    let cache = WorkerCache::default();
    let src = FakeDesktop {
        processes: vec![ProcessInfo {
            pid: 1,
            name: "SecurityAgent".into(),
            exe: String::new(),
        }],
        windows: None,
        console_user: Some("root".into()),
        calls: Mutex::new(0),
    };
    let now = ts("2026-12-15T14:21:00Z");
    let mono = Instant::now();

    // Disabled on macOS: does nothing, calls source 0 times, cache stays None.
    let mut ctrl = WorkerController::new(true);
    let off = Settings::default();
    ctrl.tick_prompts(&off, &src, &cache, now, mono);
    assert_eq!(src.call_count(), 0);
    assert_eq!(cache.snapshot().0, None);

    // Enabled on non-macOS: ignored, calls source 0 times, cache stays None.
    let mut linux_ctrl = WorkerController::new(false);
    let on = Settings {
        enabled: true,
        ..Settings::default()
    };
    linux_ctrl.tick_prompts(&on, &src, &cache, now, mono);
    assert_eq!(src.call_count(), 0);
    assert_eq!(cache.snapshot().0, None);

    // Enabled on macOS: runs, tracks first_seen across repeated polls.
    ctrl.tick_prompts(&on, &src, &cache, now, mono);
    assert_eq!(src.call_count(), 1);
    let first = cache.snapshot().0.unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].kind, "auth_prompt");
    assert_eq!(first[0].first_seen, "2026-12-15T14:21:00Z");

    // Second check after interval keeps original first_seen.
    let later_ts = now + SignedDuration::from_mins(6);
    let later_mono = mono + Duration::from_secs(360);
    ctrl.tick_prompts(&on, &src, &cache, later_ts, later_mono);
    assert_eq!(src.call_count(), 2);
    let second = cache.snapshot().0.unwrap();
    assert_eq!(second[0].first_seen, "2026-12-15T14:21:00Z");
}

// -------------------------------------------------- hub prompt state machine

#[test]
fn hub_prompt_dedupe_cleared_stale_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hub.db");
    let db = Db::open(&db_path).unwrap();

    let t0 = ts("2026-12-15T14:21:00Z");
    let p_auth = vec![PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];

    // First report: queues 1 alert naming worker, prompt type, and first-seen UTC.
    let n = take_report(&db, "host-a", Some(&p_auth), None, t0).unwrap();
    assert_eq!(n, 1);
    let out = pending_outbox(&db);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].event, "human_prompt");
    assert_eq!(
        out[0].text,
        "worker host-a is waiting on a human: auth_prompt (password / authorization dialog), since 2026-12-15 14:21 UTC"
    );

    // Repeated report while prompt stays open: 0 new alerts.
    let t1 = t0 + SignedDuration::from_mins(10);
    assert_eq!(
        take_report(&db, "host-a", Some(&p_auth), None, t1).unwrap(),
        0
    );
    assert_eq!(pending_outbox(&db).len(), 1);

    // Report with prompt_state = None (e.g. stale / disabled): does NOT clear.
    assert_eq!(take_report(&db, "host-a", None, None, t1).unwrap(), 0);
    assert_eq!(pending_outbox(&db).len(), 1);

    // Hub restart: close and reopen SQLite on the same file.
    drop(db);
    let db = Db::open(&db_path).unwrap();

    // Repeated report after hub restart: STILL 0 duplicate alerts!
    let t2 = t0 + SignedDuration::from_mins(20);
    assert_eq!(
        take_report(&db, "host-a", Some(&p_auth), None, t2).unwrap(),
        0
    );
    assert_eq!(pending_outbox(&db).len(), 1);

    // Prompt clears after 37 minutes -> 1 cleared message with waited duration and first-seen UTC.
    let t3 = t0 + SignedDuration::from_mins(37);
    assert_eq!(take_report(&db, "host-a", Some(&[]), None, t3).unwrap(), 1);
    let out = pending_outbox(&db);
    assert_eq!(out.len(), 2);
    assert_eq!(
        out[1].text,
        "worker host-a cleared: auth_prompt, waited 37m (since 2026-12-15 14:21 UTC)"
    );

    // Subsequent clean report sends nothing.
    let t4 = t3 + SignedDuration::from_mins(5);
    assert_eq!(take_report(&db, "host-a", Some(&[]), None, t4).unwrap(), 0);
}

// -------------------------------------------------- daily CLI login health

#[test]
fn enabled_clis_covers_all_six_and_skips_disabled_and_local() {
    let mut spark = stub_provider("spark", "codex", true);
    spark.preset = "spark".into();
    let mut ollama = stub_provider("local-llm", "opencode", true);
    ollama.model = "ollama/qwen2.5".into();

    let providers = vec![
        stub_provider("claude", "claude", true),
        stub_provider("claude-fast", "claude", true), // duplicate kind
        stub_provider("grok", "grok", true),
        stub_provider("codex", "codex", false), // disabled
        stub_provider("cursor", "cursor", true),
        stub_provider("agy", "agy", true),
        stub_provider("kimi", "opencode", true),
        spark,
        ollama,
    ];
    assert_eq!(
        enabled_clis(&providers),
        vec!["claude", "grok", "cursor", "agy", "opencode"]
    );
}

#[test]
fn login_health_hub_states_dedupe_transition_fixed_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("hub.db");
    let db = Db::open(&db_path).unwrap();

    let now = ts("2026-12-15T09:00:00Z");

    // 1. All healthy -> nothing sent.
    let all_ok = vec![
        LoginStatus {
            cli: "claude".into(),
            state: LoginState::Ok,
            expires_at: Some("2026-12-25T09:00:00Z".into()),
        },
        LoginStatus {
            cli: "codex".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
        LoginStatus {
            cli: "agy".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
        LoginStatus {
            cli: "opencode".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
    ];
    assert_eq!(
        take_report(&db, "host-a", None, Some(&all_ok), now).unwrap(),
        0
    );
    assert!(pending_outbox(&db).is_empty());

    // 2. Unknown status sends no alert.
    let unknown = vec![LoginStatus {
        cli: "cursor".into(),
        state: LoginState::Unknown,
        expires_at: None,
    }];
    assert_eq!(
        take_report(&db, "host-a", None, Some(&unknown), now).unwrap(),
        0
    );
    assert!(pending_outbox(&db).is_empty());

    // 3. Expiring within 3 days + logged out -> 2 alerts.
    let problems = vec![
        LoginStatus {
            cli: "claude".into(),
            state: LoginState::Expiring,
            expires_at: Some("2026-12-17T09:00:00Z".into()),
        },
        LoginStatus {
            cli: "codex".into(),
            state: LoginState::LoggedOut,
            expires_at: None,
        },
        LoginStatus {
            cli: "agy".into(),
            state: LoginState::Expiring,
            expires_at: Some("2026-12-16T09:00:00Z".into()),
        },
        LoginStatus {
            cli: "opencode".into(),
            state: LoginState::Expired,
            expires_at: Some("2026-12-14T12:00:00Z".into()),
        },
    ];
    assert_eq!(
        take_report(&db, "host-a", None, Some(&problems), now).unwrap(),
        4
    );
    let out = pending_outbox(&db);
    assert_eq!(out[0].event, "login_health");
    assert_eq!(
        out[0].text,
        "worker host-a login: claude expires 2026-12-17 09:00 UTC (in 2d)"
    );
    assert_eq!(out[1].text, "worker host-a login: codex is logged out");
    assert_eq!(
        out[2].text,
        "worker host-a login: agy expires 2026-12-16 09:00 UTC (in 1d)"
    );
    assert_eq!(
        out[3].text,
        "worker host-a login: opencode expired 2026-12-14 12:00 UTC"
    );

    // 4. Repeated daily report of same states -> 0 new alerts.
    let day2 = now + SignedDuration::from_hours(24);
    assert_eq!(
        take_report(&db, "host-a", None, Some(&problems), day2).unwrap(),
        0
    );

    // 5. Hub restart keeps dedupe state -> repeated report sends 0 alerts.
    drop(db);
    let db = Db::open(&db_path).unwrap();
    assert_eq!(
        take_report(&db, "host-a", None, Some(&problems), day2).unwrap(),
        0
    );
    assert_eq!(pending_outbox(&db).len(), 4);

    // 6. State transition: claude moves from expiring -> expired (1 new alert),
    //    codex stays logged_out (0), agy becomes unknown (0, does NOT clear),
    //    opencode becomes healthy (1 fixed message).
    let day3 = now + SignedDuration::from_hours(50);
    let transition = vec![
        LoginStatus {
            cli: "claude".into(),
            state: LoginState::Expired,
            expires_at: Some("2026-12-17T09:00:00Z".into()),
        },
        LoginStatus {
            cli: "codex".into(),
            state: LoginState::LoggedOut,
            expires_at: None,
        },
        LoginStatus {
            cli: "agy".into(),
            state: LoginState::Unknown,
            expires_at: None,
        },
        LoginStatus {
            cli: "opencode".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
    ];
    assert_eq!(
        take_report(&db, "host-a", None, Some(&transition), day3).unwrap(),
        2
    );
    let out = pending_outbox(&db);
    assert_eq!(out.len(), 6);
    assert_eq!(
        out[4].text,
        "worker host-a login: claude expired 2026-12-17 09:00 UTC"
    );
    assert_eq!(out[5].text, "worker host-a login fixed: opencode");

    // 7. claude fixed -> 1 fixed message (codex & agy still present); subsequent ok -> 0.
    let fixed = vec![
        LoginStatus {
            cli: "claude".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
        LoginStatus {
            cli: "codex".into(),
            state: LoginState::LoggedOut,
            expires_at: None,
        },
        LoginStatus {
            cli: "agy".into(),
            state: LoginState::Unknown,
            expires_at: None,
        },
        LoginStatus {
            cli: "opencode".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
    ];
    assert_eq!(
        take_report(&db, "host-a", None, Some(&fixed), day3).unwrap(),
        1
    );
    let out = pending_outbox(&db);
    assert_eq!(out[6].text, "worker host-a login fixed: claude");
    assert_eq!(
        take_report(&db, "host-a", None, Some(&fixed), day3).unwrap(),
        0
    );

    // 8. Disabling/omitting previously unhealthy CLIs (codex, agy) drops them
    //    from hub state and emits one resolved/fixed message each; repeating
    //    that reduced report emits nothing.
    let reduced = vec![
        LoginStatus {
            cli: "claude".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
        LoginStatus {
            cli: "opencode".into(),
            state: LoginState::Ok,
            expires_at: None,
        },
    ];
    assert_eq!(
        take_report(&db, "host-a", None, Some(&reduced), day3).unwrap(),
        2
    );
    let out = pending_outbox(&db);
    assert_eq!(out[7].text, login_removed_text("host-a", "agy"));
    assert_eq!(out[8].text, login_removed_text("host-a", "codex"));
    assert!(db.meta_get("login_health_state:host-a").unwrap().is_none());
    assert_eq!(
        take_report(&db, "host-a", None, Some(&reduced), day3).unwrap(),
        0
    );
}

#[test]
fn take_report_is_atomic_on_db_transaction_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("hub.db")).unwrap();
    let now = ts("2026-12-15T14:21:00Z");

    // Simulate a failure inside a multi-key meta_tx: both state and outbox roll back.
    let err: anyhow::Result<()> = db.meta_tx(|tx| {
        Db::tx_meta_set(
            tx,
            "prompt_alert_open:host-a",
            r#"{"auth_prompt":"2026-12-15T14:21:00Z"}"#,
        )?;
        anyhow::bail!("simulated outbox write failure");
    });
    assert!(err.is_err());
    assert!(db.meta_get("prompt_alert_open:host-a").unwrap().is_none());

    // A subsequent take_report still sees no open prompt and queues the alert cleanly.
    let p_auth = vec![PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];
    assert_eq!(
        take_report(&db, "host-a", Some(&p_auth), None, now).unwrap(),
        1
    );
    assert!(db.meta_get("prompt_alert_open:host-a").unwrap().is_some());
    assert_eq!(pending_outbox(&db).len(), 1);
}

#[test]
fn cursor_keychain_mapping_and_status_fallback() {
    // Presence-only exit code mapping (never -w / -g).
    assert_eq!(parse_security_exit(Some(0)), KeychainPresence::Present);
    assert_eq!(parse_security_exit(Some(36)), KeychainPresence::Locked);
    assert_eq!(parse_security_exit(Some(44)), KeychainPresence::Missing);
    assert_eq!(parse_security_exit(Some(1)), KeychainPresence::Error);
    assert_eq!(parse_security_exit(None), KeychainPresence::Error);

    // Access + refresh presence combinations.
    assert_eq!(
        classify_cursor_keychain(KeychainPresence::Present, KeychainPresence::Missing),
        LoginState::Ok
    );
    assert_eq!(
        classify_cursor_keychain(KeychainPresence::Missing, KeychainPresence::Present),
        LoginState::Ok
    );
    assert_eq!(
        classify_cursor_keychain(KeychainPresence::Locked, KeychainPresence::Missing),
        LoginState::Unknown
    );
    assert_eq!(
        classify_cursor_keychain(KeychainPresence::Missing, KeychainPresence::Locked),
        LoginState::Unknown
    );
    assert_eq!(
        classify_cursor_keychain(KeychainPresence::Error, KeychainPresence::Missing),
        LoginState::Unknown
    );
    assert_eq!(
        classify_cursor_keychain(KeychainPresence::Missing, KeychainPresence::Missing),
        LoginState::LoggedOut
    );

    // CURSOR_API_KEY env var counts as healthy without touching keychain.
    let home = tempfile::tempdir().unwrap();
    let src = RealLoginStatusSource::for_test(
        home.path().to_path_buf(),
        HashMap::from([("CURSOR_API_KEY".into(), "ck-secret-test".into())]),
    );
    let providers = vec![stub_provider("cursor", "cursor", true)];
    let st = src.check(
        "cursor",
        &providers,
        ts("2026-12-15T09:00:00Z"),
        Duration::from_secs(72 * 3600),
    );
    assert_eq!(st.state, LoginState::Ok);

    // Linux cursor-agent status classification and fake CLI execution.
    assert_eq!(
        classify_cursor_status_output("Logged in as user@example.com\n", true),
        LoginState::Ok
    );
    assert_eq!(
        classify_cursor_status_output("Not logged in. Run `cursor-agent login`\n", false),
        LoginState::LoggedOut
    );
    assert_eq!(
        classify_cursor_status_output("cursor-agent: keychain is locked.\n", false),
        LoginState::Unknown
    );
    // Unrecognized / generic exit-1 errors must map to Unknown (never false logout).
    assert_eq!(
        classify_cursor_status_output("Error: timeout talking to api\n", false),
        LoginState::Unknown
    );
    assert_eq!(
        classify_cursor_status_output("network unreachable\n", false),
        LoginState::Unknown
    );
    assert_eq!(
        classify_cursor_status_output("", false),
        LoginState::Unknown
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = home.path().join("fake-cursor-agent");
        std::fs::write(&script, "#!/bin/sh\necho 'Not logged in'\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(check_cursor_cli_status(&script), LoginState::LoggedOut);

        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Error: timeout talking to api' >&2\nexit 1\n",
        )
        .unwrap();
        assert_eq!(check_cursor_cli_status(&script), LoginState::Unknown);

        std::fs::write(&script, "#!/bin/sh\necho 'Logged in'\nexit 0\n").unwrap();
        assert_eq!(check_cursor_cli_status(&script), LoginState::Ok);
    }
}

#[test]
fn opencode_missing_preset_is_not_masked_and_auth_list_fallback_works() {
    let home = tempfile::tempdir().unwrap();
    let now = ts("2026-12-15T09:00:00Z");
    let warn = SignedDuration::from_hours(72);

    // 1. Two wanted presets (moonshotai + alibaba): moonshotai is healthy in
    //    auth.json, alibaba is missing -> must report LoggedOut (not masked!).
    let auth_v: serde_json::Value = serde_json::json!({
        "moonshotai": { "type": "api", "key": "SECRET-KIMI-KEY" }
    });
    let (st, _) = parse_opencode_auth_json(&auth_v, &["moonshotai", "alibaba"], now, warn);
    assert_eq!(st, LoginState::LoggedOut);

    // With both present -> Ok.
    let auth_both: serde_json::Value = serde_json::json!({
        "moonshotai": { "type": "api", "key": "SECRET-KIMI-KEY" },
        "alibaba": { "type": "api", "key": "SECRET-QWEN-KEY" }
    });
    let (st, _) = parse_opencode_auth_json(&auth_both, &["moonshotai", "alibaba"], now, warn);
    assert_eq!(st, LoginState::Ok);

    // Preset satisfied by env var + another preset in auth.json -> Ok.
    std::fs::create_dir_all(home.path().join(".local/share/opencode")).unwrap();
    std::fs::write(
        home.path().join(".local/share/opencode/auth.json"),
        r#"{"moonshotai":{"type":"api","key":"SECRET-KIMI-KEY"}}"#,
    )
    .unwrap();
    let mut kimi = stub_provider("kimi", "opencode", true);
    kimi.preset = "kimi".into();
    let mut qwen = stub_provider("qwen", "opencode", true);
    qwen.preset = "qwen".into();
    let providers = vec![kimi.clone(), qwen.clone()];

    // Without qwen's env key (DASHSCOPE_API_KEY), qwen is missing -> LoggedOut.
    let src_missing = RealLoginStatusSource::for_test(home.path().to_path_buf(), HashMap::new());
    assert_eq!(
        src_missing
            .check("opencode", &providers, now, Duration::from_secs(72 * 3600))
            .state,
        LoginState::LoggedOut
    );
    // With qwen's env key set, only kimi needs auth.json (which is present) -> Ok.
    let src_env = RealLoginStatusSource::for_test(
        home.path().to_path_buf(),
        HashMap::from([("DASHSCOPE_API_KEY".into(), "SECRET-QWEN-ENV".into())]),
    );
    assert_eq!(
        src_env
            .check("opencode", &providers, now, Duration::from_secs(72 * 3600))
            .state,
        LoginState::Ok
    );

    // 2. `opencode auth list` output parsing: footer prose mentioning
    //    "not logged" must NOT override a real logged-in provider.
    assert_eq!(
        parse_opencode_auth_list_output("✓ moonshotai\nOther providers are not logged in.\n", &[]),
        LoginState::Ok
    );
    assert_eq!(
        parse_opencode_auth_list_output("✓ moonshotai\n", &["moonshotai", "alibaba"]),
        LoginState::LoggedOut
    );
    assert_eq!(
        parse_opencode_auth_list_output("No providers logged in.\n", &[]),
        LoginState::LoggedOut
    );
    assert_eq!(
        parse_opencode_auth_list_output("No providers logged in.\n", &["moonshotai"]),
        LoginState::LoggedOut
    );
    // Unrecognized exit-0 stdout with no parsed provider IDs must map to
    // Unknown even when wanted_providers is non-empty (never false logout).
    assert_eq!(
        parse_opencode_auth_list_output("Some unexpected banner output\n", &["moonshotai"]),
        LoginState::Unknown
    );
    assert_eq!(
        parse_opencode_auth_list_output("", &[]),
        LoginState::LoggedOut
    );

    // 3. Real fake `opencode auth list` fallback when auth.json is absent.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::remove_file(home.path().join(".local/share/opencode/auth.json")).unwrap();
        let fake_oc = home.path().join("fake-opencode");
        std::fs::write(
            &fake_oc,
            "#!/bin/sh\necho '✓ moonshotai'\necho 'Hint: other providers not logged in'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_oc, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut oc = stub_provider("kimi", "opencode", true);
        oc.preset = "kimi".into();
        oc.cli = fake_oc.clone();
        let src_cli = RealLoginStatusSource::for_test(home.path().to_path_buf(), HashMap::new())
            .with_cli_exec(true);
        assert_eq!(
            src_cli
                .check(
                    "opencode",
                    &[oc.clone()],
                    now,
                    Duration::from_secs(72 * 3600)
                )
                .state,
            LoginState::Ok
        );

        // Non-zero exit from `opencode auth list` -> Unknown (never false logout).
        std::fs::write(&fake_oc, "#!/bin/sh\necho 'crash' >&2\nexit 1\n").unwrap();
        assert_eq!(
            src_cli
                .check("opencode", &[oc], now, Duration::from_secs(72 * 3600))
                .state,
            LoginState::Unknown
        );
    }
}

#[test]
fn flush_hub_alerts_keeps_outbox_row_on_delivery_failure_until_retry_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("hub.toml");
    let db_path = dir.path().join("hub.db");
    let wt = dir.path().join("wt");
    let token_file = dir.path().join("tg.token");
    std::fs::write(&token_file, "TESTTOKEN\n").unwrap();

    // Point api_base at a closed loopback port (occupy a client-less TCP port?
    // Even simpler: bind a listener, drop? No, per SKILL.md keep an un-listening
    // local port from an unused address or port 1 so connect fails immediately).
    let toml = format!(
        r#"
state_db = "{}"
worktree_root = "{}"
[hub]
enabled = true
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:1/status"
[telegram]
enabled = false
token_file = "{}"
allowed_chat_ids = [12345]
api_base = "http://127.0.0.1:1"
events = ["human_prompt"]
{BASE_TOML}
"#,
        db_path.display(),
        wt.display(),
        token_file.display()
    );
    let cfg = crate::config::parse_config_toml(&toml).unwrap();
    assert!(cfg.unknown_keys.is_empty(), "{:?}", cfg.unknown_keys);
    let shared = crate::app::Shared::from_config(cfg_path, cfg.clone()).unwrap();
    let _ = shared.role.set(crate::app::Role::Hub);

    let t0 = ts("2026-12-15T14:21:00Z");
    let p_auth = vec![PromptState {
        kind: "auth_prompt".into(),
        first_seen: "2026-12-15T14:21:00Z".into(),
    }];
    assert_eq!(
        take_report(&shared.db, "host-a", Some(&p_auth), None, t0).unwrap(),
        1
    );

    // Flush fails against unreachable Telegram -> outbox row MUST remain with tries = 1.
    flush_hub_alerts_at(&shared, &cfg, t0);
    let out = pending_outbox(&shared.db);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].tries, 1);
    assert!(!out[0].tg_done);
    assert!(!out[0].next_try_at.is_empty());

    // Before backoff elapses, flush skips it (tries stays 1).
    flush_hub_alerts_at(&shared, &cfg, t0 + SignedDuration::from_secs(10));
    assert_eq!(pending_outbox(&shared.db)[0].tries, 1);

    // After 24h of failures, outbox drops it cleanly.
    flush_hub_alerts_at(&shared, &cfg, t0 + SignedDuration::from_hours(25));
    assert!(pending_outbox(&shared.db).is_empty());
}

#[test]
fn worker_login_controller_disabled_runs_nothing_and_enabled_runs_on_linux_too() {
    let cache = WorkerCache::default();
    let providers = vec![
        stub_provider("claude", "claude", true),
        stub_provider("agy", "agy", true),
        stub_provider("opencode", "opencode", true),
    ];
    let src = FakeLoginSource::new(&[
        ("claude", LoginState::Ok, None),
        ("agy", LoginState::Expiring, Some("2026-12-17T09:00:00Z")),
        ("opencode", LoginState::LoggedOut, None),
    ]);
    let now = ts("2026-12-15T09:00:00Z");
    let mono = Instant::now();

    // Disabled -> 0 calls, cache stays None.
    let mut ctrl = WorkerController::new(false);
    ctrl.tick_logins(&Settings::default(), &providers, &src, &cache, now, mono);
    assert_eq!(src.call_count(), 0);
    assert_eq!(cache.snapshot().1, None);

    // Enabled on Linux -> checks all enabled CLIs once per login_interval.
    let on = Settings {
        login_check: true,
        ..Settings::default()
    };
    ctrl.tick_logins(&on, &providers, &src, &cache, now, mono);
    assert_eq!(src.call_count(), 3);
    let snap = cache.snapshot().1.unwrap();
    assert_eq!(snap.len(), 3);
    assert_eq!(snap[1].cli, "agy");
    assert_eq!(snap[1].state, LoginState::Expiring);
    assert_eq!(snap[2].cli, "opencode");
    assert_eq!(snap[2].state, LoginState::LoggedOut);

    // Calling again before login_interval elapses does not re-check.
    ctrl.tick_logins(
        &on,
        &providers,
        &src,
        &cache,
        now + SignedDuration::from_hours(1),
        mono + Duration::from_secs(3600),
    );
    assert_eq!(src.call_count(), 3);
}

#[test]
fn login_check_suppresses_legacy_worker_auth_probe_alert() {
    let off = parse_cfg("").unwrap();
    assert!(crate::auth_probe::should_send_worker_alert(&off));

    let on = parse_cfg("[prompt_alert]\nlogin_check = true\n").unwrap();
    assert!(!crate::auth_probe::should_send_worker_alert(&on));
}

#[test]
fn real_login_readers_cover_expiry_thresholds_agy_opencode_and_never_leak_tokens() {
    let home = tempfile::tempdir().unwrap();
    let now = ts("2026-12-15T09:00:00Z");
    let warn = Duration::from_secs(72 * 3600);

    // Sentinel secrets that must NEVER appear anywhere in outputs or hub state.
    let secret_claude = "SECRET_CLAUDE_ACCESS_TOKEN_999";
    let secret_grok = "SECRET_GROK_REFRESH_TOKEN_888";
    let secret_codex = "sk-secret-codex-key-777";
    let secret_agy = "SECRET_AGY_OAUTH_TOKEN_666";
    let secret_oc = "SECRET_OPENCODE_TOKEN_555";

    // Claude: expiring in 2 days (within 72h -> Expiring).
    let in_2d = (now + SignedDuration::from_hours(48)).as_second() * 1000;
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(
        home.path().join(".claude/.credentials.json"),
        format!(r#"{{"claudeAiOauth":{{"accessToken":"{secret_claude}","expiresAt":{in_2d}}}}}"#),
    )
    .unwrap();

    // Grok: expiring in 5 days (> 72h -> Ok, no alert!).
    let in_5d = crate::rfc3339::secs(now + SignedDuration::from_hours(120));
    std::fs::create_dir_all(home.path().join(".grok")).unwrap();
    std::fs::write(
        home.path().join(".grok/auth.json"),
        format!(r#"{{"access_token":"{secret_grok}","expires_at":"{in_5d}"}}"#),
    )
    .unwrap();

    // Codex: API key set -> Ok.
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::write(
        home.path().join(".codex/auth.json"),
        format!(r#"{{"OPENAI_API_KEY":"{secret_codex}"}}"#),
    )
    .unwrap();

    // agy: oauth_creds.json expired 2 hours ago, no refresh -> Expired.
    let past_2h = (now - SignedDuration::from_hours(2)).as_second() * 1000;
    std::fs::create_dir_all(home.path().join(".gemini")).unwrap();
    std::fs::write(
        home.path().join(".gemini/oauth_creds.json"),
        format!(r#"{{"access_token":"{secret_agy}","expiry_date":{past_2h}}}"#),
    )
    .unwrap();

    // opencode: auth.json expiring in 24h -> Expiring.
    let in_1d = (now + SignedDuration::from_hours(24)).as_second() * 1000;
    std::fs::create_dir_all(home.path().join(".local/share/opencode")).unwrap();
    std::fs::write(
        home.path().join(".local/share/opencode/auth.json"),
        format!(r#"{{"myprov":{{"type":"oauth","access":"{secret_oc}","expires":{in_1d}}}}}"#),
    )
    .unwrap();

    let src = RealLoginStatusSource::for_test(home.path().to_path_buf(), HashMap::new());
    let providers = vec![
        stub_provider("claude", "claude", true),
        stub_provider("grok", "grok", true),
        stub_provider("codex", "codex", true),
        stub_provider("agy", "agy", true),
        stub_provider("opencode", "opencode", true),
    ];
    let statuses = check_logins(&providers, &src, now, warn);
    let by_cli: HashMap<&str, &LoginStatus> =
        statuses.iter().map(|s| (s.cli.as_str(), s)).collect();

    assert_eq!(by_cli["claude"].state, LoginState::Expiring);
    assert_eq!(by_cli["grok"].state, LoginState::Ok);
    assert_eq!(by_cli["codex"].state, LoginState::Ok);
    assert_eq!(by_cli["agy"].state, LoginState::Expired);
    assert_eq!(by_cli["opencode"].state, LoginState::Expiring);

    // Feed through hub state + outbox and check serialized JSON + hub db + alerts for leaks.
    let db_dir = tempfile::tempdir().unwrap();
    let db = Db::open(&db_dir.path().join("hub.db")).unwrap();
    let queued = take_report(&db, "host-a", None, Some(&statuses), now).unwrap();
    // Only claude (expiring), agy (expired), opencode (expiring) alert; grok (>3d) & codex (ok) do not.
    assert_eq!(queued, 3);

    let wire_json = serde_json::to_string(&statuses).unwrap();
    let alerts_json = serde_json::to_string(&pending_outbox(&db)).unwrap();
    let db_meta: String = db
        .meta_with_prefix("")
        .unwrap()
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");

    for secret in [
        secret_claude,
        secret_grok,
        secret_codex,
        secret_agy,
        secret_oc,
    ] {
        assert!(!wire_json.contains(secret), "secret leaked in wire JSON");
        assert!(!alerts_json.contains(secret), "secret leaked in alert text");
        assert!(!db_meta.contains(secret), "secret leaked in hub db");
    }

    // Unreadable / corrupt credential JSON maps to Unknown (not LoggedOut).
    std::fs::write(home.path().join(".claude/.credentials.json"), "{not json").unwrap();
    let bad = src.check("claude", &providers, now, warn);
    assert_eq!(bad.state, LoginState::Unknown);
}

#[test]
fn hub_report_receive_and_flush_emits_only_on_hub_and_respects_events_filter() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("hub.toml");
    let db_path = dir.path().join("hub.db");
    let wt = dir.path().join("wt");
    let toml = format!(
        r#"
state_db = "{}"
worktree_root = "{}"
[hub]
enabled = true
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:1/status"
[telegram]
enabled = true
events = ["human_prompt", "login_health"]
{BASE_TOML}
"#,
        db_path.display(),
        wt.display()
    );
    let cfg = crate::config::parse_config_toml(&toml).unwrap();
    assert!(cfg.unknown_keys.is_empty(), "{:?}", cfg.unknown_keys);
    let shared = crate::app::Shared::from_config(cfg_path, cfg.clone()).unwrap();
    let _ = shared.role.set(crate::app::Role::Hub);

    let report = crate::hub_report::Report {
        worker: "host-a".into(),
        prompt_state: Some(vec![PromptState {
            kind: "auth_prompt".into(),
            first_seen: "2026-12-15T14:21:00Z".into(),
        }]),
        login_health: Some(vec![LoginStatus {
            cli: "codex".into(),
            state: LoginState::LoggedOut,
            expires_at: None,
        }]),
        ..crate::hub_report::Report::default()
    };

    let reply = crate::hub_report::receive(&shared, report);
    assert_eq!(reply.code, 200);
    assert_eq!(reply.body["poll"], serde_json::json!(true));
    assert_eq!(pending_outbox(&shared.db).len(), 2);

    // Flush hands both to the chat bot and empties the outbox.
    flush_hub_alerts(&shared, &cfg);
    assert!(pending_outbox(&shared.db).is_empty());

    // Verify helper formatting edge cases.
    assert_eq!(format_waited(45), "45s");
    assert_eq!(format_waited(37 * 60), "37m");
    assert_eq!(format_waited(90 * 60), "1h 30m");
    assert_eq!(format_until(48 * 3600), "2d");
    assert_eq!(format_until(12 * 3600), "12h");
    assert_eq!(format_until(25 * 60), "25m");
    assert!(
        prompt_open_text("w", PromptKind::AuthPrompt, "2026-12-15T14:21:00Z")
            .contains("2026-12-15 14:21 UTC")
    );
    assert!(
        prompt_cleared_text("w", PromptKind::AuthPrompt, 2220, "2026-12-15T14:21:00Z")
            .contains("waited 37m")
    );
    assert!(login_alert_text(
        "w",
        "claude",
        LoginState::Expiring,
        Some("2026-12-17T09:00:00Z"),
        ts("2026-12-15T09:00:00Z")
    )
    .contains("expires 2026-12-17 09:00 UTC (in 2d)"));
    assert_eq!(
        login_fixed_text("w", "claude"),
        "worker w login fixed: claude"
    );
}

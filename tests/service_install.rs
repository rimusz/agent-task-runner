//! `atr service install` writes its files under $HOME without loading the
//! job (ATR_INIT_SKIP_LOAD=1). Own test binary: it changes HOME.

use atr::service::{InstallOpts, InstallRole, Kind, Pair};

fn write_cfg(home: &std::path::Path) -> std::path::PathBuf {
    let dir = home.join(".config/atr");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let cfg = dir.join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            "listen = \"127.0.0.1:47610\"\nstate_db = \"{d}/data/state.db\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            d = dir.display()
        ),
    )
    .unwrap();
    cfg
}

/// One test: the steps share HOME, which is process-wide.
#[test]
fn service_install_dry_run_writes_launcher_and_unit_under_home() {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("HOME", home.path());
    std::env::set_var("ATR_INIT_SKIP_LOAD", "1");
    std::env::remove_var("ATR_CONFIG");

    // No config yet: one service (role both) and a pointer to `atr init`.
    let out = atr::service::install(None, true, None).unwrap();

    let launcher = home.path().join(".config/atr/atr-serve.sh");
    let sh = std::fs::read_to_string(&launcher).unwrap();
    assert!(!sh.contains("__ATR_BIN__"), "{sh}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&launcher).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
    let pair = Pair::for_config(&home.path().join(".config/atr/config.toml"));
    if cfg!(target_os = "macos") {
        let plist = home.path().join("Library/LaunchAgents/dev.atr.serve.plist");
        assert_eq!(pair.file(Kind::Worker), plist);
        let text = std::fs::read_to_string(&plist).unwrap();
        assert!(text.contains("dev.atr.serve"), "{text}");
        assert!(
            !text.contains("__HOME__") && !text.contains("__LABEL__"),
            "{text}"
        );
        assert!(out.contains("installed LaunchAgent"), "{out}");
        // #288: the file on disk carries the two launchd keys.
        let got = pair.installed(Kind::Worker).unwrap();
        assert_eq!(
            (got.exit_timeout, got.throttle_interval),
            (Some(60), Some(10)),
            "{text}"
        );
    } else {
        let unit = home.path().join(".config/systemd/user/atr.service");
        assert_eq!(pair.file(Kind::Worker), unit);
        let text = std::fs::read_to_string(&unit).unwrap();
        assert!(text.contains("[Service]"), "{text}");
        assert!(out.contains("installed systemd user unit"), "{out}");
    }
    assert_eq!(
        pair.installed(Kind::Worker).unwrap().role.as_deref(),
        Some("both")
    );
    assert!(!pair.file(Kind::Hub).exists(), "no config, no hub");
    assert!(out.contains("atr init"), "{out}");
    // Idempotent: a second install rewrites the same files.
    atr::service::install(None, true, None).unwrap();

    // With a config, a bare install is the pair (#231): dev.atr.hub with
    // ATR_ROLE=hub and dev.atr.serve with ATR_ROLE=worker, even on one host.
    let cfg_path = write_cfg(home.path());
    let cfg = atr::load_config(&cfg_path).unwrap();
    let out = atr::service::install_cmd(Some(&cfg), &cfg_path, &InstallOpts::default()).unwrap();
    let hub = pair.installed(Kind::Hub).expect("hub service file");
    let worker = pair.installed(Kind::Worker).expect("worker service file");
    assert_eq!(hub.role.as_deref(), Some("hub"), "{out}");
    assert_eq!(worker.role.as_deref(), Some("worker"), "{out}");
    assert_eq!(hub.config.as_deref(), Some(pair.hub_cfg.as_path()));
    assert_eq!(worker.config.as_deref(), Some(cfg_path.as_path()));
    if cfg!(target_os = "macos") {
        assert_eq!(
            pair.file(Kind::Hub),
            home.path().join("Library/LaunchAgents/dev.atr.hub.plist")
        );
        let text = std::fs::read_to_string(pair.file(Kind::Hub)).unwrap();
        assert!(text.contains("<string>dev.atr.hub</string>"), "{text}");
        assert_eq!(
            (hub.exit_timeout, hub.throttle_interval),
            (Some(60), Some(10)),
            "{text}"
        );
        assert!(worker.missing_launchd_keys().is_empty());
    } else {
        assert_eq!(
            pair.file(Kind::Hub),
            home.path().join(".config/systemd/user/atr-hub.service")
        );
    }
    let hub_cfg = atr::load_config(&pair.hub_cfg).unwrap();
    assert!(hub_cfg.hub.enabled);
    assert_eq!(
        hub_cfg.workers.len(),
        1,
        "the local worker entry is written"
    );
    assert_eq!(
        hub_cfg.workers[0].status_url,
        "http://127.0.0.1:47610/status"
    );
    assert_ne!(hub_cfg.listen, cfg.listen);

    // `--role both` is still there, on request only.
    atr::service::install_cmd(
        Some(&cfg),
        &cfg_path,
        &InstallOpts {
            role: Some(InstallRole::Both),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        pair.installed(Kind::Worker).unwrap().role.as_deref(),
        Some("both")
    );

    // Uninstall removes both.
    atr::service::uninstall_for(&cfg_path).unwrap();
    assert!(!pair.file(Kind::Hub).exists() && !pair.file(Kind::Worker).exists());
}

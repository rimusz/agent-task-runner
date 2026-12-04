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

    // #289: `atr service upgrade` writes a file an older atr left again,
    // keeps its role, and saves the state dbs into its own folder under
    // HOME. Nothing is loaded (ATR_INIT_SKIP_LOAD).
    let worker_file = pair.file(Kind::Worker);
    let current = std::fs::read_to_string(&worker_file).unwrap();
    let older = current
        .replace("    <key>RunAtLoad</key>\n    <true/>\n", "")
        .replace("Restart=on-failure\n", "");
    assert_ne!(older, current);
    std::fs::write(&worker_file, &older).unwrap();
    drop(atr::db::Db::open(&cfg.state_db).unwrap());
    let opts = atr::service::UpgradeOpts::default();
    let dry = atr::service::UpgradeOpts {
        dry_run: true,
        force: false,
    };
    let out = atr::service::upgrade_cmd(&cfg_path, dry).unwrap();
    assert!(out.starts_with("dry run: nothing was changed"), "{out}");
    assert!(!out.contains("ATR_INIT_SKIP_LOAD"), "{out}");
    assert_eq!(std::fs::read_to_string(&worker_file).unwrap(), older);
    let out = atr::service::upgrade_cmd(&cfg_path, opts).unwrap();
    assert_eq!(
        std::fs::read_to_string(&worker_file).unwrap(),
        current,
        "{out}"
    );
    assert!(
        out.ends_with("nothing was loaded (ATR_INIT_SKIP_LOAD): the files were written only"),
        "{out}"
    );
    assert_eq!(
        pair.installed(Kind::Worker).unwrap().role.as_deref(),
        Some("both"),
        "{out}"
    );
    let bak = atr::service::bak_path(&worker_file);
    assert_eq!(std::fs::read_to_string(&bak).unwrap(), older);
    let saved = atr::service::service_upgrade_backup_dir();
    assert!(saved.starts_with(home.path()), "{}", saved.display());
    assert!(saved.join("worker/state.db").exists(), "{out}");
    assert!(saved.join("backup.json").exists(), "{out}");
    // The commands that put the db back are in the output, with the label
    // and the paths of this install. They are printed, not run: the plist
    // is still the new one and the db was not copied back.
    let state_db = atr::load_config(&cfg_path).unwrap().state_db;
    let uid = unsafe { libc::getuid() };
    let label = pair.name(Kind::Worker);
    let copy = saved.join("worker/state.db");
    let db = state_db.display();
    let want: Vec<String> = if cfg!(target_os = "macos") {
        let load = format!("launchctl bootstrap gui/{uid} {}", worker_file.display());
        vec![
            format!("  {db}:"),
            format!("    launchctl bootout gui/{uid}/{label}"),
            format!(
                "    n=0; while launchctl print gui/{uid}/{label} >/dev/null 2>&1 && [ \"$n\" -lt 90 ]; do sleep 1; n=$((n+1)); done"
            ),
            format!("    if launchctl print gui/{uid}/{label} >/dev/null 2>&1; then"),
            format!("      echo \"{label} is still loaded 90 s after the bootout: nothing was copied and nothing was started. Run these lines again when it is gone.\" >&2; false"),
            "    else".to_string(),
            format!("      cp {} {db} && rm -f {db}-wal {db}-shm", copy.display()),
            format!("      {load} || {{ sleep 3; {load}; }}"),
            "    fi".to_string(),
        ]
    } else {
        vec![
            format!("  {db}:"),
            format!("    systemctl --user stop {label}"),
            format!("    cp {} {db}", copy.display()),
            format!("    rm -f {db}-wal {db}-shm"),
            format!("    systemctl --user start {label}"),
        ]
    };
    let printed: Vec<&str> = out.lines().collect();
    assert!(
        printed.windows(want.len()).any(|w| w == want.as_slice()),
        "the restore block is not in the output:\n{out}\n--- wanted ---\n{}",
        want.join("\n")
    );
    assert!(!out.contains("docs/USAGE.md"), "{out}");
    assert!(
        !home.path().join(".local/share/atr/backup").exists(),
        "the folder `atr rollback` reads was written to"
    );
    let out = atr::service::upgrade_cmd(&cfg_path, opts).unwrap();
    assert!(out.contains("nothing changed, nothing reloaded"), "{out}");
    assert!(!out.contains("ATR_INIT_SKIP_LOAD"), "{out}");

    // Uninstall removes both, and the copy the upgrade kept (#289).
    assert!(bak.exists());
    let out = atr::service::uninstall_for(&cfg_path).unwrap();
    assert!(!pair.file(Kind::Hub).exists() && !pair.file(Kind::Worker).exists());
    assert!(!bak.exists(), "{out}");
    assert!(out.contains(&bak.display().to_string()), "{out}");
    let left: Vec<_> = std::fs::read_dir(worker_file.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(left.is_empty(), "left in the service folder: {left:?}");
}

/// #289: the real binary has the command. A temp HOME with no service file:
/// it says so and loads nothing (ATR_INIT_SKIP_LOAD as well, so nothing could).
#[test]
fn service_upgrade_command_exists_and_does_nothing_without_a_service() {
    let home = tempfile::tempdir().unwrap();
    let cfg = home.path().join("cfg/config.toml");
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_atr"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("ATR_INIT_SKIP_LOAD", "1")
            .arg("--config")
            .arg(&cfg)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let (ok, out) = run(&["service", "upgrade"]);
    assert!(ok, "{out}");
    assert!(out.contains("no atr service is installed"), "{out}");
    let (ok, out) = run(&["service", "upgrade", "--dry-run"]);
    assert!(ok, "{out}");
    assert!(out.contains("no atr service is installed"), "{out}");
    let (ok, help) = run(&["service", "upgrade", "--help"]);
    assert!(ok, "{help}");
    assert!(
        help.contains("--dry-run") && help.contains("--force"),
        "{help}"
    );
    assert!(help.contains("worker first"), "{help}");
    let (_, help) = run(&["service", "uninstall", "--help"]);
    assert!(help.contains(".bak"), "{help}");
    assert!(
        !home.path().join("Library").exists() && !home.path().join(".config").exists(),
        "wrote into HOME without a service to upgrade"
    );
}

/// #289: the restore block the real `atr service upgrade` prints, run as a
/// paste into `sh`. `launchctl` (and `systemctl`, `sleep`, `cp`) are the
/// shell functions of tests/fixtures/restore-block-harness.sh: the job stays
/// loaded for three looks after the bootout and the first bootstrap fails
/// with rc 5. The copy must wait for the job to be gone and the bootstrap
/// must be tried again. Nothing is loaded and launchd is never asked: the
/// install and the upgrade run with ATR_INIT_SKIP_LOAD=1 under a temp HOME,
/// and the first `launchctl` and `systemctl` in the PATH of the shell are
/// files that only note that they were reached.
#[test]
fn the_restore_block_of_the_real_service_upgrade_waits_for_the_job_and_tries_the_bootstrap_twice() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("cfg");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("p.md"), "p\n").unwrap();
    let cfg = dir.join("config.toml");
    std::fs::write(
        &cfg,
        format!(
            "listen = \"127.0.0.1:47611\"\nstate_db = \"{d}/data/state.db\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n[log]\npath = \"{d}/atr.log\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/usr/bin/true\"\n",
            d = dir.display()
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_atr"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("ATR_INIT_SKIP_LOAD", "1")
            .arg("--config")
            .arg(&cfg)
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (ok, out, err) = run(&["service", "install", "--role", "both"]);
    assert!(ok, "{out}{err}");

    // The one service file of the install, as an older atr left it.
    let service_dir = if cfg!(target_os = "macos") {
        home.path().join("Library/LaunchAgents")
    } else {
        home.path().join(".config/systemd/user")
    };
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(&service_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let current = std::fs::read_to_string(&files[0]).unwrap();
    let older = current
        .replace("    <key>RunAtLoad</key>\n    <true/>\n", "")
        .replace("Restart=on-failure\n", "");
    assert_ne!(older, current);
    std::fs::write(&files[0], older).unwrap();
    let state_db = dir.join("data/state.db");
    drop(atr::db::Db::open(&state_db).unwrap());

    let (ok, out, err) = run(&["service", "upgrade"]);
    assert!(ok, "{out}{err}");
    // The block: the lines under the db's own line, four spaces in.
    let lines: Vec<&str> = out.lines().collect();
    let head = format!("  {}:", state_db.display());
    let at = lines
        .iter()
        .position(|l| *l == head)
        .unwrap_or_else(|| panic!("no line {head:?} in:\n{out}"));
    let block: Vec<&str> = lines[at + 1..]
        .iter()
        .take_while(|l| l.starts_with("    "))
        .copied()
        .collect();
    assert!(block.len() >= 4, "{out}");
    let block = block.join("\n");

    // The db has moved on since the copy, and has its side files.
    let copy = home
        .path()
        .join(".local/share/atr/service-upgrade-backup/worker/state.db");
    let saved = std::fs::read(&copy).unwrap_or_else(|e| panic!("{}: {e}\n{out}", copy.display()));
    let side = |suffix: &str| std::path::PathBuf::from(format!("{}{suffix}", state_db.display()));
    std::fs::write(&state_db, "tasks since the copy").unwrap();
    std::fs::write(side("-wal"), "wal").unwrap();
    std::fs::write(side("-shm"), "shm").unwrap();

    let w = tempfile::tempdir().unwrap();
    let bin = w.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["launchctl", "systemctl"] {
        let guard = bin.join(name);
        std::fs::write(
            &guard,
            format!(
                "#!/bin/sh\necho \"the real {name} was reached: $*\" >> \"$W/violations\"\nexit 99\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script = format!(
        "{}\n{block}\n",
        include_str!("fixtures/restore-block-harness.sh")
    );
    let sh = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .env_clear()
        .env("PATH", format!("{}:/bin:/usr/bin", bin.display()))
        .env("W", w.path())
        .env("LATE", "3")
        .env("RC5", "1")
        .output()
        .unwrap();
    let read = |name: &str| std::fs::read_to_string(w.path().join(name)).unwrap_or_default();
    let calls = read("calls");
    let at = format!(
        "--- block ---\n{block}\n--- calls ---\n{calls}--- stderr ---\n{}",
        String::from_utf8_lossy(&sh.stderr)
    );
    assert_eq!(read("violations"), "", "{at}");
    assert_eq!(sh.status.code(), Some(0), "{at}");
    assert_eq!(std::fs::read(&state_db).unwrap(), saved, "{at}");
    assert!(!side("-wal").exists() && !side("-shm").exists(), "{at}");
    let calls: Vec<&str> = calls.lines().collect();
    let kinds: Vec<&str> = calls
        .iter()
        .map(|c| {
            let mut words = c.split(' ');
            match (words.next(), words.next(), words.next()) {
                (Some("launchctl"), Some(verb), _) => verb,
                (Some("systemctl"), _, Some(verb)) => verb,
                (Some(other), _, _) => other,
                _ => "",
            }
        })
        .collect();
    if cfg!(target_os = "macos") {
        assert_eq!(
            kinds,
            [
                "bootout",
                "print",
                "sleep",
                "print",
                "sleep",
                "print",
                "sleep",
                "print",
                "print",
                "cp",
                "bootstrap",
                "sleep",
                "bootstrap"
            ],
            "{at}"
        );
        let label = files[0].file_stem().unwrap().to_string_lossy().into_owned();
        assert!(
            label.starts_with("dev.atr.serve."),
            "not a side label: {label}"
        );
        let uid = unsafe { libc::getuid() };
        assert_eq!(
            calls[0],
            format!("launchctl bootout gui/{uid}/{label}"),
            "{at}"
        );
        assert_eq!(
            calls[1],
            format!("launchctl print gui/{uid}/{label}"),
            "{at}"
        );
        assert_eq!(
            calls[10],
            format!("launchctl bootstrap gui/{uid} {}", files[0].display()),
            "{at}"
        );
    } else {
        assert_eq!(kinds, ["stop", "cp", "start"], "{at}");
    }
}

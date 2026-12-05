//! #307: the Android SDK at its default place under the home folder
//! (`~/Library/Android/sdk` on macOS, `~/Android/Sdk` on Linux) counts when
//! nothing names an SDK. A service started by launchd or systemd has no
//! `ANDROID_HOME` and no `adb` on its `PATH`, and a worker on such a host
//! reported `capabilities.android = false` with `adb` installed.
//!
//! The real binary is run under a temp HOME with an environment like a
//! service's: nothing but `HOME` and a `PATH` that holds no `adb`.
//! `atr status --json` builds `capabilities` the way `/status` does.
//! `launchctl` and `systemctl` are stand-ins that only note that they were
//! run, and nothing is loaded (ATR_INIT_SKIP_LOAD).

use std::path::{Path, PathBuf};
use std::process::Command;

struct Host {
    home: tempfile::TempDir,
    cfg: PathBuf,
    bin: PathBuf,
}

/// The default SDK folder under a home folder, on this platform.
fn default_sdk(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Android/sdk")
    } else {
        home.join("Android/Sdk")
    }
}

impl Host {
    fn new(port: u16) -> Self {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("cfg");
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let cfg = dir.join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "listen = \"127.0.0.1:{port}\"\nstate_db = \"{d}/data/state.db\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n[log]\npath = \"{d}/atr.log\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/usr/bin/true\"\n",
                d = dir.display()
            ),
        )
        .unwrap();
        let host = Host { home, cfg, bin };
        for name in ["launchctl", "systemctl"] {
            host.script(name, "echo \"$*\" >> \"$0.asked\"\nexit 113");
        }
        host
    }

    fn script(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin.join(name);
        // Written beside and renamed, so the file that is run was never
        // open for writing in this process.
        let tmp = self.bin.join(format!("{name}.new"));
        std::fs::write(&tmp, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
    }

    fn sdk(&self) -> PathBuf {
        default_sdk(self.home.path())
    }

    /// Put an SDK with `adb` at `dir`.
    fn install_sdk(&self, dir: &Path) -> PathBuf {
        let tools = dir.join("platform-tools");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("adb"), "").unwrap();
        tools.join("adb")
    }

    /// Run atr as a service would be: only `HOME`, a `PATH` without `adb`,
    /// and `extra`.
    fn atr(&self, args: &[&str], extra: &[(&str, &Path)]) -> (bool, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_atr"));
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("PATH", &self.bin)
            .env("ATR_INIT_SKIP_LOAD", "1");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        let out = cmd
            .arg("--config")
            .arg(&self.cfg)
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
    }

    /// `capabilities.android` as this host's `/status` would report it.
    fn android(&self, extra: &[(&str, &Path)]) -> bool {
        let (ok, out) = self.atr(&["status", "--json"], extra);
        assert!(ok, "{out}");
        let v: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
        v["capabilities"]["android"]
            .as_bool()
            .unwrap_or_else(|| panic!("no capabilities.android in {out}"))
    }

    /// The doctor lines whose name starts with `android`: (status, name and text).
    fn doctor(&self, extra: &[(&str, &Path)]) -> Vec<(String, String)> {
        let (_, out) = self.atr(&["doctor"], extra);
        let lines: Vec<(String, String)> = out
            .lines()
            .filter_map(|l| {
                let (status, rest) = l.split_once("  ")?;
                let rest = rest.trim_start();
                rest.starts_with("android")
                    .then(|| (status.trim().to_string(), rest.to_string()))
            })
            .collect();
        assert!(!lines.is_empty(), "no android line in:\n{out}");
        lines
    }

    fn service_file(&self) -> PathBuf {
        let dir = if cfg!(target_os = "macos") {
            self.home.path().join("Library/LaunchAgents")
        } else {
            self.home.path().join(".config/systemd/user")
        };
        let mut found: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|d| d.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        found.retain(|p| !p.to_string_lossy().ends_with(".bak"));
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0)
    }

    fn asked(&self) -> String {
        ["launchctl", "systemctl"]
            .iter()
            .filter_map(|n| std::fs::read_to_string(self.bin.join(format!("{n}.asked"))).ok())
            .collect()
    }
}

fn text_of(line: &(String, String)) -> &str {
    line.1.trim_start_matches("android").trim()
}

#[test]
fn a_service_environment_finds_the_sdk_at_its_default_place() {
    let host = Host::new(47571);
    let sdk = host.sdk();
    let looked = format!(
        "{} (the default SDK location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)",
        sdk.join("platform-tools").display()
    );

    // No SDK: no Android, and doctor says where it looked. Not a problem
    // on a host that watches no Android lane label.
    assert!(!host.android(&[]));
    let lines = host.doctor(&[]);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, "ok");
    assert_eq!(text_of(&lines[0]), format!("no adb on PATH or in {looked}"));

    // Android Studio installs the SDK. Nothing is set, PATH still has no
    // adb: the worker now reports Android.
    let adb = host.install_sdk(&sdk);
    assert!(host.android(&[]));
    let lines = host.doctor(&[]);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, "ok");
    assert_eq!(
        text_of(&lines[0]),
        format!(
            "adb at {} (the default SDK location; ANDROID_HOME and ANDROID_SDK_ROOT are not set)",
            adb.display()
        )
    );

    // A variable that names an SDK is taken at its word, with adb there
    // or without.
    let own = host.home.path().join("own-sdk");
    let own_adb = host.install_sdk(&own);
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        assert!(host.android(&[(var, &own)]));
        let lines = host.doctor(&[(var, &own)]);
        assert_eq!(
            text_of(&lines[0]),
            format!("adb at {} ({var})", own_adb.display())
        );
    }
    let empty = host.home.path().join("no-sdk");
    std::fs::create_dir_all(&empty).unwrap();
    assert!(!host.android(&[("ANDROID_HOME", &empty)]));
    let lines = host.doctor(&[("ANDROID_HOME", &empty)]);
    assert_eq!(
        text_of(&lines[0]),
        format!(
            "no adb on PATH or in {} (ANDROID_HOME)",
            empty.join("platform-tools").display()
        )
    );
    assert_eq!(host.asked(), "", "doctor and status ask no service manager");
}

#[test]
fn service_install_writes_android_home_for_the_default_sdk() {
    // A host without an SDK: the service file has no ANDROID_HOME.
    let bare = Host::new(47572);
    let (ok, out) = bare.atr(&["service", "install", "--role", "both"], &[]);
    assert!(ok, "{out}");
    let text = std::fs::read_to_string(bare.service_file()).unwrap();
    assert!(
        !text.contains("<key>ANDROID_HOME</key>") && !text.contains("ANDROID_HOME="),
        "{text}"
    );

    // A host with the SDK at its default place: the key is in the file.
    let host = Host::new(47573);
    let sdk = host.sdk();
    host.install_sdk(&sdk);
    let (ok, out) = host.atr(&["service", "install", "--role", "both"], &[]);
    assert!(ok, "{out}");
    let text = std::fs::read_to_string(host.service_file()).unwrap();
    let want = if cfg!(target_os = "macos") {
        format!(
            "<key>ANDROID_HOME</key>\n        <string>{}</string>",
            sdk.display()
        )
    } else {
        format!("Environment=\"ANDROID_HOME={}\"", sdk.display())
    };
    assert!(text.contains(&want), "{want}\nnot in\n{text}");
    // The service and the terminal agree: doctor has one android line.
    let lines = host.doctor(&[]);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].0, "ok");

    // The bare host gets its SDK later: `atr service upgrade` says the file
    // changes, and writes the key.
    bare.install_sdk(&bare.sdk());
    let (ok, out) = bare.atr(&["service", "upgrade", "--dry-run"], &[]);
    assert!(ok, "{out}");
    let (ok, out) = bare.atr(&["service", "upgrade"], &[]);
    assert!(ok, "{out}");
    let text = std::fs::read_to_string(bare.service_file()).unwrap();
    assert!(
        text.contains(&bare.sdk().display().to_string()) && text.contains("ANDROID_HOME"),
        "{out}\n{text}"
    );
}

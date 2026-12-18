//! #289: the `desktop login` line of the real `atr doctor`, once per answer
//! `defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser`
//! can give. The binary is run under a temp HOME with a LaunchAgent that
//! `atr service install` wrote there without loading it
//! (ATR_INIT_SKIP_LOAD=1). `defaults` is a stand-in script, the first in
//! PATH, so no test needs a Mac whose automatic login is on. `launchctl` is
//! a stand-in too and must never be run: doctor asks launchd nothing here.
//!
//! macOS only: the line is about LaunchAgents, and doctor prints none on
//! Linux.
#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Mac {
    home: tempfile::TempDir,
    cfg: PathBuf,
    bin: PathBuf,
}

impl Mac {
    /// A temp HOME with a config that is not the default one, so the
    /// service gets a side label (`dev.atr.serve.<8 hex>`), and the
    /// LaunchAgent of `atr service install --role both` in it.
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
        let mac = Mac { home, cfg, bin };
        // Never the real one: it only notes that it was run.
        mac.script(
            "launchctl",
            "echo \"$*\" >> \"$0.asked\"\necho 'Could not find service' >&2\nexit 113",
        );
        mac.defaults("echo 'no answer was set' >&2\nexit 70");
        let (ok, out) = mac.atr(&["service", "install", "--role", "both"]);
        assert!(ok, "{out}");
        assert!(mac.plist().exists(), "{out}");
        mac
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.bin.join(name);
        // Written beside and renamed, so the file that is run was never
        // open for writing in this process.
        let tmp = self.bin.join(format!("{name}.new"));
        std::fs::write(&tmp, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        path
    }

    /// The stand-in for `defaults`: `answer` is what it does once it has
    /// seen the arguments of the real question. Each run is counted.
    fn defaults(&self, answer: &str) {
        self.script(
            "defaults",
            &format!(
                "if [ \"$*\" != \"read /Library/Preferences/com.apple.loginwindow autoLoginUser\" ]; then\n  echo \"unexpected arguments: $*\" >&2\n  exit 64\nfi\necho asked >> \"$0.asked\"\n{answer}"
            ),
        );
        let _ = std::fs::remove_file(self.bin.join("defaults.asked"));
    }

    fn asked(&self, name: &str) -> usize {
        std::fs::read_to_string(self.bin.join(format!("{name}.asked")))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn atr(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_atr"))
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("ATR_INIT_SKIP_LOAD", "1")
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

    fn plist(&self) -> PathBuf {
        let dir = self.home.path().join("Library/LaunchAgents");
        let mut found: Vec<PathBuf> = std::fs::read_dir(&dir)
            .map(|d| d.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default();
        found.retain(|p| p.extension().is_some_and(|e| e == "plist"));
        assert_eq!(found.len(), 1, "{found:?}");
        found.remove(0)
    }

    fn label(&self) -> String {
        let label = self
            .plist()
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            label.starts_with("dev.atr.serve.") && label.len() == "dev.atr.serve.".len() + 8,
            "not a side label: {label}"
        );
        label
    }

    /// `atr doctor` with `defaults` answering `answer`: the `desktop login`
    /// line (status and text) and the `fix:` line under it, if any.
    fn doctor(&self, answer: &str) -> (Option<(String, String)>, Option<String>, String) {
        self.defaults(answer);
        let (_, out) = self.atr(&["doctor"]);
        let lines: Vec<&str> = out.lines().collect();
        // The summary repeats the name. The report line is unindented, and
        // its next line is the `fix:` hint.
        let at = lines
            .iter()
            .position(|l| !l.starts_with(' ') && l.contains("desktop login"));
        let line = at.map(|i| {
            let (status, rest) = lines[i].split_once("desktop login").unwrap();
            (status.trim().to_string(), rest.trim().to_string())
        });
        let fix = at
            .and_then(|i| lines.get(i + 1))
            .and_then(|l| l.trim_start().strip_prefix("fix: "))
            .map(str::to_string);
        assert!(
            out.lines().filter(|l| l.contains("desktop login")).count() <= 2,
            "{out}"
        );
        (line, fix, out)
    }
}

const QUESTION: &str = "defaults read /Library/Preferences/com.apple.loginwindow autoLoginUser";

fn user() -> String {
    atr::service::user_name().expect("a login name for the user the tests run as")
}

fn assert_fix(fix: &Option<String>, user: &str, out: &str) {
    let fix = fix
        .as_deref()
        .unwrap_or_else(|| panic!("no fix line:\n{out}"));
    assert!(
        fix.contains(&format!("turn on automatic login for {user}")),
        "{out}"
    );
    assert!(
        fix.contains(&format!("`{QUESTION}` prints {user}")),
        "{out}"
    );
    assert!(fix.contains("docs/INSTALL.md, Headless Mac"), "{out}");
}

/// Answer 1: `defaults` prints this user's name. `ok`, and no fix line.
#[test]
fn doctor_says_ok_when_automatic_login_is_on_for_this_user() {
    let mac = Mac::new(47620);
    let (user, label) = (user(), mac.label());
    let (line, fix, out) = mac.doctor(&format!("echo '{user}'"));
    assert_eq!(
        line,
        Some((
            "ok".to_string(),
            format!("automatic login is on for {user}: {label} starts after a reboot by itself")
        )),
        "{out}"
    );
    assert_eq!(fix, None, "{out}");
    assert_eq!(mac.asked("defaults"), 1, "{out}");
    assert_eq!(mac.asked("launchctl"), 0, "doctor asked launchd:\n{out}");
}

/// Answer 2: `defaults` prints another user's name. A warning that names
/// both users, and the fix.
#[test]
fn doctor_warns_when_automatic_login_is_on_for_another_user() {
    let mac = Mac::new(47621);
    let (user, label) = (user(), mac.label());
    let other = format!("not-{user}");
    let (line, fix, out) = mac.doctor(&format!("echo '{other}'"));
    assert_eq!(
        line,
        Some((
            "warn".to_string(),
            format!(
                "automatic login is on for {other}, not for {user}: {label} loads only in the desktop (Aqua) session of {user}, so after a reboot nothing of atr runs until {user} logs in at the desktop"
            )
        )),
        "{out}"
    );
    assert_fix(&fix, &user, &out);
    assert_eq!(mac.asked("defaults"), 1, "{out}");
    assert_eq!(mac.asked("launchctl"), 0, "doctor asked launchd:\n{out}");
}

/// Answer 3: the key is not set, in the words of macOS 27 and in the older
/// ones, and an empty answer. A warning that says automatic login is off.
#[test]
fn doctor_warns_when_automatic_login_is_off() {
    let mac = Mac::new(47622);
    let (user, label) = (user(), mac.label());
    for answer in [
        "echo \"Error: Could not find key 'autoLoginUser' in domain 'com.apple.loginwindow'.\" >&2\nexit 1",
        "echo '2026-12-04 10:00:00.000 defaults[123:456] ' >&2\necho 'The domain/default pair of (/Library/Preferences/com.apple.loginwindow, autoLoginUser) does not exist' >&2\nexit 1",
        "echo ''",
    ] {
        let (line, fix, out) = mac.doctor(answer);
        assert_eq!(
            line,
            Some((
                "warn".to_string(),
                format!(
                    "{label} loads only in the desktop (Aqua) session and automatic login is off: after a reboot nothing of atr runs until {user} logs in at the desktop (an SSH login does not count)"
                )
            )),
            "{answer}\n{out}"
        );
        assert_fix(&fix, &user, &out);
        assert_eq!(mac.asked("defaults"), 1, "{out}");
    }
    assert_eq!(mac.asked("launchctl"), 0, "doctor asked launchd");
}

/// Answer 4: `defaults` fails with something else. A warning that says the
/// setting could not be read, with the first line of what `defaults` said.
#[test]
fn doctor_warns_when_automatic_login_cannot_be_read() {
    let mac = Mac::new(47623);
    let (user, label) = (user(), mac.label());
    let (line, fix, out) = mac.doctor("echo 'defaults: permission denied' >&2\nexit 1");
    assert_eq!(
        line,
        Some((
            "warn".to_string(),
            format!(
                "{label} loads only in the desktop (Aqua) session, and whether automatic login is on could not be read (defaults: permission denied): without it nothing of atr runs after a reboot until {user} logs in at the desktop"
            )
        )),
        "{out}"
    );
    assert_fix(&fix, &user, &out);
    assert_eq!(mac.asked("launchctl"), 0, "doctor asked launchd:\n{out}");
}

/// No answer is asked for when the plist is not limited to the desktop
/// session: no line, and `defaults` is not run.
#[test]
fn doctor_prints_no_desktop_login_line_for_a_plist_that_is_not_aqua_only() {
    let mac = Mac::new(47624);
    let plist = mac.plist();
    let text = std::fs::read_to_string(&plist).unwrap();
    let limit = "    <key>LimitLoadToSessionType</key>\n    <array>\n        <string>Aqua</string>\n    </array>\n";
    assert!(text.contains(limit), "{text}");
    // First with the limit, so the next result is about the limit only.
    let (line, _, out) = mac.doctor("echo ''");
    assert!(line.is_some(), "{out}");
    write(&plist, &text.replace(limit, ""));
    let (line, _, out) = mac.doctor("echo 'nobody'");
    assert_eq!(line, None, "{out}");
    assert_eq!(mac.asked("defaults"), 0, "{out}");
    assert_eq!(mac.asked("launchctl"), 0, "doctor asked launchd:\n{out}");
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
}

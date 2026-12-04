//! #229: a test run stays inside its own temp dirs.
//!
//! - No test process runs with the user's real `HOME` (the cargo runner
//!   `tests/run-isolated.sh` gives each test binary an empty one), so a test
//!   cannot find the pid file or state db of a live `atr serve`.
//! - The fake CLIs write only into their harness temp dir. `edit_success`
//!   used to append `shadow-edit` to the checkout's own README.md when atr
//!   ran a side call (`grok usage <sid>`) from the test's cwd.
//! - The runner fails a test binary that changed README.md.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn checkout() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn install(src: &Path, dest: &Path) {
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::copy(src, dest).unwrap();
    make_executable(dest);
}

fn write_script(dest: &Path, body: &str) {
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, body).unwrap();
    make_executable(dest);
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Run to the end, or kill and fail after 60s (a fake CLI that stalls must
/// not hang the suite).
fn run(cmd: &mut Command) -> Output {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = atr::util::retry_exec_busy(|| cmd.spawn()).unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if Instant::now() >= end {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{cmd:?} was still running after 60s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

#[test]
fn test_binaries_do_not_run_in_the_real_home() {
    assert!(
        !atr::service::home_is_real(),
        "HOME is this user's real home ({}). Run the tests with `cargo test` from the checkout (the runner in .cargo/config.toml gives each test binary an empty HOME), or set HOME to an empty temp dir",
        atr::service::home_dir().display()
    );
}

/// The runner decides by the binary's name. If cargo changes how it names or
/// starts test binaries, this fails instead of the isolation going away
/// unnoticed.
#[test]
fn this_test_binary_was_started_through_the_runner() {
    assert_eq!(
        std::env::var("ATR_TEST_RUNNER").as_deref(),
        Ok("1"),
        "{} was not started by tests/run-isolated.sh (see .cargo/config.toml)",
        std::env::current_exe().unwrap().display()
    );
}

#[test]
fn cargo_starts_test_binaries_through_the_runner() {
    let cfg = fs::read_to_string(checkout().join(".cargo/config.toml")).unwrap();
    assert!(
        cfg.lines()
            .any(|l| l.trim() == r#"runner = "tests/run-isolated.sh""#),
        "{cfg}"
    );
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(checkout().join("tests/run-isolated.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "run-isolated.sh must be executable");
}

/// A harness temp dir with the fake agent installed as `grok`, the state
/// folder `fake/`, and `elsewhere/`: a folder with a README.md that is not a
/// harness worktree, standing in for the developer's checkout.
fn fake_agent_dir(behavior: &str) -> (TempDir, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let grok = dir.path().join("bin/grok");
    install(&checkout().join("tests/fixtures/fake-agent.sh"), &grok);
    fs::create_dir_all(dir.path().join("fake")).unwrap();
    fs::write(dir.path().join("fake/grok.behavior"), behavior).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(elsewhere.join("README.md"), "# readme\n").unwrap();
    (dir, grok, elsewhere)
}

#[test]
fn fake_agent_edit_modes_write_nothing_outside_a_harness_worktree() {
    for mode in [
        "edit_success",
        "edit_stall",
        "edit_scratch",
        "edit_docs_unasked",
        "edit_main",
        "edit_lines",
        "weaken_tests",
    ] {
        let (_dir, grok, elsewhere) = fake_agent_dir(mode);
        // What atr does after a grok run, from the test's own cwd.
        let out = run(Command::new(&grok)
            .args(["usage", "sid-1"])
            .current_dir(&elsewhere));
        assert!(
            out.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(names(&elsewhere), ["README.md"], "{mode} left files");
        assert_eq!(
            fs::read_to_string(elsewhere.join("README.md")).unwrap(),
            "# readme\n",
            "{mode} changed README.md"
        );
    }
}

#[test]
fn fake_agent_still_edits_inside_a_harness_worktree() {
    let (dir, grok, _elsewhere) = fake_agent_dir("edit_success");
    let wt = dir.path().join("work/demo-1");
    fs::create_dir_all(&wt).unwrap();
    fs::write(wt.join("README.md"), "# readme\n").unwrap();
    let out = run(Command::new(&grok).arg("-p").current_dir(&wt));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(wt.join("README.md")).unwrap(),
        "# readme\n\nshadow-edit\n"
    );
    assert_eq!(names(&wt), ["ATR_A.md", "ATR_B.md", "README.md"]);
}

#[test]
fn fake_clis_without_a_state_dir_refuse_to_run() {
    for (fixture, name, args) in [
        ("fake-agent.sh", "claude", vec!["-p"]),
        ("fake-gh.sh", "gh", vec!["issue", "list"]),
    ] {
        let dir = TempDir::new().unwrap();
        let cli = dir.path().join("bin").join(name);
        install(&checkout().join("tests/fixtures").join(fixture), &cli);
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let out = run(Command::new(&cli)
            .args(&args)
            .env_remove("ATR_FAKE_DIR")
            .current_dir(&cwd));
        assert_eq!(out.status.code(), Some(97), "{fixture}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("ATR_FAKE_DIR"),
            "{fixture}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(names(dir.path()), ["bin", "cwd"], "{fixture}");
        assert!(names(&cwd).is_empty(), "{fixture}");
    }
}

/// A stand-in checkout with a copy of the runner: `tests/run-isolated.sh`,
/// `README.md`, and `tmp/` for the runner's temp HOME.
struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        install(
            &checkout().join("tests/run-isolated.sh"),
            &dir.path().join("tests/run-isolated.sh"),
        );
        fs::write(dir.path().join("README.md"), "# readme\n").unwrap();
        fs::create_dir_all(dir.path().join("tmp")).unwrap();
        fs::create_dir_all(dir.path().join("home")).unwrap();
        Sandbox { dir }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Write `body` as the program at `rel` and start it through the runner,
    /// the way cargo does. `$ROOT` is the stand-in checkout, `$OUT` a file
    /// the program can write to.
    fn start(&self, rel: &str, body: &str) -> Output {
        let program = self.root().join(rel);
        write_script(&program, &format!("#!/bin/sh\n{body}\n"));
        run(Command::new(self.root().join("tests/run-isolated.sh"))
            .arg(&program)
            // Cargo's own environment: this test binary's marker is not in it.
            .env_remove("ATR_TEST_RUNNER")
            .env("HOME", self.root().join("home"))
            .env("TMPDIR", self.root().join("tmp"))
            .env("ROOT", self.root())
            .env("OUT", self.root().join("out.txt"))
            .current_dir(self.root()))
    }

    fn out(&self) -> String {
        fs::read_to_string(self.root().join("out.txt")).unwrap_or_default()
    }
}

/// Where cargo has put test binaries: `deps/` and, with the newer build
/// layout, `build/<package>/<hash>/out/`.
const TEST_BIN: &str = "target/debug/deps/e2e-0123456789abcdef";
const TEST_BIN_NEW_LAYOUT: &str =
    "target/debug/build/atr/0ec42f86fa3380db/out/atr-0ec42f86fa3380db";

#[test]
fn runner_gives_a_test_binary_an_empty_home_and_removes_it() {
    let s = Sandbox::new();
    let out = s.start(
        TEST_BIN,
        r#"printf '%s\n' "$HOME" > "$OUT"; ls -A "$HOME" >> "$OUT"; : > "$HOME/state.db""#,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = s.out();
    let home = Path::new(seen.trim_end());
    assert_eq!(seen.lines().count(), 1, "the new HOME is empty: {seen}");
    assert_eq!(home.parent(), Some(s.root().join("tmp").as_path()));
    assert!(
        home.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("atr-test-home."),
        "{seen}"
    );
    assert!(!home.exists(), "the temp HOME is removed after the run");
    assert!(
        names(&s.root().join("home")).is_empty(),
        "real HOME untouched"
    );

    // The lib's own unit-test binary is `atr-<hash>`: isolated like the rest.
    let out = s.start(
        TEST_BIN_NEW_LAYOUT,
        r#"printf '%s %s\n' "$HOME" "$ATR_TEST_RUNNER" > "$OUT""#,
    );
    assert!(out.status.success());
    let seen = s.out();
    assert!(seen.trim_end().ends_with(" 1"), "{seen}");
    assert!(
        seen.starts_with(&format!(
            "{}/atr-test-home.",
            s.root().join("tmp").display()
        )),
        "{seen}"
    );
}

#[test]
fn runner_keeps_the_exit_status_of_the_test_binary() {
    let s = Sandbox::new();
    assert_eq!(s.start(TEST_BIN, "exit 0").status.code(), Some(0));
    assert_eq!(s.start(TEST_BIN, "exit 101").status.code(), Some(101));
    assert!(names(&s.root().join("tmp")).is_empty());
}

#[test]
fn runner_fails_a_test_binary_that_changed_the_readme() {
    let s = Sandbox::new();
    let out = s.start(TEST_BIN, r#"printf '\nshadow-edit\n' >> "$ROOT/README.md""#);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("changed README.md"), "{err}");
    assert!(err.contains(TEST_BIN), "{err}");

    // A failing binary keeps its own status.
    let out = s.start(
        TEST_BIN,
        r#"printf 'again\n' >> "$ROOT/README.md"; exit 101"#,
    );
    assert_eq!(out.status.code(), Some(101));
    assert!(String::from_utf8_lossy(&out.stderr).contains("changed README.md"));
}

#[test]
fn runner_fails_a_test_binary_that_left_fake_agent_files() {
    for litter in ["ATR_A.md", "ATR_B.md", "ATR_NEW.md", "NOTES.md"] {
        let s = Sandbox::new();
        let out = s.start(TEST_BIN, &format!(r#": > "$ROOT/{litter}""#));
        assert_eq!(out.status.code(), Some(1), "{litter}");
    }
}

#[test]
fn runner_passes_anything_but_a_test_binary_through_untouched() {
    let s = Sandbox::new();
    // `cargo run`: target/debug/atr.
    let out = s.start(
        "target/debug/atr",
        r#"printf '%s %s\n' "$HOME" "${ATR_TEST_RUNNER:-unset}" > "$OUT"; printf 'edited\n' >> "$ROOT/README.md"; exit 7"#,
    );
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(
        s.out().trim_end(),
        format!("{} unset", s.root().join("home").display()),
        "HOME is not replaced for `cargo run`"
    );
    assert!(names(&s.root().join("tmp")).is_empty());
    assert!(out.stderr.is_empty(), "no README check for `cargo run`");
}

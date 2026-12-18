//! #263: the file a service manager sends atr's stderr to is kept small.
//!
//! The real `atr serve` and the real launcher script, each with its stderr
//! appended to a file in the test's temp dir, the way launchd does it.

mod serve_child;

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

const MIB: u64 = 1024 * 1024;

/// Fill `path` with numbered lines until it is at least `bytes` long.
/// Returns the text written.
fn fill(path: &Path, bytes: u64) -> String {
    let mut text = String::new();
    let mut i = 0u64;
    while (text.len() as u64) < bytes {
        text.push_str(&format!(
            "old line {i:07} xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"
        ));
        i += 1;
    }
    std::fs::write(path, &text).unwrap();
    text
}

/// A handle for a child's stderr, opened the way launchd opens
/// `StandardErrorPath`: for append.
fn appending(path: &Path) -> Stdio {
    Stdio::from(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap(),
    )
}

fn dot_1(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.1", path.display()))
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn atr() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_atr"));
    c.env("ATR_PLAN_USAGE", "off")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .env_remove("ATR_BOOT_LOG")
        .env_remove("ATR_GH_TOKEN")
        .env_remove("ATR_SHADOW_GH_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("ATR_TELEGRAM_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    c
}

/// The kept file is the end of what was there, from the start of a line.
fn assert_kept_tail(err: &Path, old: &str) {
    let kept = std::fs::read_to_string(dot_1(err)).unwrap();
    assert!(
        kept.len() as u64 <= MIB && kept.len() as u64 > MIB - 200,
        "{} bytes kept",
        kept.len()
    );
    assert!(
        old.ends_with(&kept),
        "the kept part is not the end of the old file"
    );
    assert!(kept.starts_with("old line "), "{:?}", &kept[..40]);
}

/// A service that cannot start (no config) is started again and again by
/// launchd. Every try must cut the file before it adds its error to it.
#[test]
fn serve_that_fails_at_start_still_cuts_its_stderr_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let err = dir.join("atr.boot.err");
    let old = fill(&err, 3 * MIB);

    let run = || {
        atr()
            .arg("--config")
            .arg(dir.join("missing.toml"))
            .arg("serve")
            .env("HOME", dir.join("home"))
            .stderr(appending(&err))
            .status()
            .unwrap()
    };
    assert!(!run().success());

    let now = std::fs::read_to_string(&err).unwrap();
    assert!(now.len() < 2000, "{} bytes left", now.len());
    let first = now.lines().next().unwrap_or("");
    assert!(
        first.starts_with("atr: ") && first.contains("was 3 MiB, over the 1 MiB limit"),
        "{first}"
    );
    assert!(first.contains("atr.boot.err.1"), "{first}");
    assert!(
        now.contains("run atr init"),
        "the start error is kept: {now}"
    );
    assert_kept_tail(&err, &old);

    // Later tries only add their own lines: nothing is cut below the limit.
    assert!(!run().success());
    let again = std::fs::read_to_string(&err).unwrap();
    assert!(again.starts_with(&now), "{again}");
    assert_eq!(again.matches("run atr init").count(), 2, "{again}");
    assert_kept_tail(&err, &old);
}

/// A running `atr serve`, stopped when dropped.
struct Serve {
    child: Child,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Start `atr serve` on a config whose every path is inside `dir`, with its
/// stderr appended to `err`, and wait until it answers.
fn serve(dir: &Path, err: &Path) -> Serve {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    let port = free_port();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:{port}"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[github]
enabled = false
[mcp]
token_file = "{d}/http.token"
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/atr.log"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            d = dir.display(),
        ),
    )
    .unwrap();
    let child = atr()
        .arg("--config")
        .arg(dir.join("config.toml"))
        .arg("serve")
        .env("HOME", dir.join("home"))
        .stderr(appending(err))
        .spawn()
        .expect("start atr serve");
    let mut s = Serve { child };
    serve_child::wait_listening(
        &mut s.child,
        &format!("http://127.0.0.1:{port}"),
        "atr serve",
        &serve_child::Said {
            stderr: err.to_path_buf(),
            log: dir.join("atr.log"),
        },
    );
    s
}

/// What the M1 had: a stderr file of several MiB. The service cuts it when
/// it starts and goes on logging into the same file.
#[test]
fn serve_cuts_an_oversized_stderr_file_and_keeps_logging_into_it() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let err = dir.join("atr.boot.err");
    let old = fill(&err, 5 * MIB - 4096);
    let _serve = serve(dir, &err);

    let now = std::fs::read_to_string(&err).unwrap();
    assert!(
        (now.len() as u64) < 64 * 1024,
        "{} bytes: the file was not cut, or has a hole",
        now.len()
    );
    assert!(!now.contains('\0'), "a hole: writes went to the old offset");
    let first = now.lines().next().unwrap_or("");
    assert!(
        first.starts_with("atr: ") && first.contains("over the 1 MiB limit"),
        "{first}"
    );
    // The log lines of this start follow the note, in the same file.
    assert!(now.lines().count() > 1, "{now}");
    assert!(!now.contains("old line "), "{now}");
    assert_kept_tail(&err, &old);
}

/// Below the limit nothing is touched and no `.1` appears.
#[test]
fn serve_leaves_a_small_stderr_file_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let err = dir.join("atr.boot.err");
    let old = fill(&err, 200 * 1024);
    let _serve = serve(dir, &err);
    let now = std::fs::read_to_string(&err).unwrap();
    assert!(now.starts_with(&old), "the old lines are gone");
    assert!(
        !now.contains("over the 1 MiB limit"),
        "{}",
        &now[old.len()..]
    );
    assert!(!dot_1(&err).exists());
}

// ---------------------------------------------------------------- launcher

/// The launcher as `atr service install` writes it, with a stand-in for atr
/// that says one line on stderr.
fn launcher(dir: &Path) -> PathBuf {
    let fake = dir.join("fake-atr");
    std::fs::write(&fake, "#!/bin/sh\necho \"fake atr $*\" >&2\n").unwrap();
    let script = dir.join("atr-serve.sh");
    std::fs::write(&script, atr::service::render_serve_sh(&fake)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in [&fake, &script] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    script
}

fn run_launcher(dir: &Path, err: &Path, boot_log: Option<&Path>) {
    let script = launcher(dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let mut c = Command::new("/bin/sh");
    c.arg(&script)
        .env("HOME", dir.join("home"))
        .env_remove("ATR_BIN")
        .env_remove("ATR_BOOT_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(appending(err));
    if let Some(p) = boot_log {
        c.env("ATR_BOOT_LOG", p);
    }
    // `retry_exec_busy` covers spawning this script. The script then execs
    // the stand-in binary, which can still be Text file busy under llvm-cov.
    // That failure is printed into `err`, so a retry has to put the file back.
    let before = std::fs::metadata(err).map(|m| m.len()).unwrap_or(0);
    let mut status = None;
    for attempt in 0..8 {
        let ran = atr::util::retry_exec_busy(|| c.status()).unwrap();
        if ran.success() {
            status = Some(ran);
            break;
        }
        let said = std::fs::read_to_string(err).unwrap_or_default();
        if said.contains("Text file busy") && attempt + 1 < 8 {
            let f = OpenOptions::new().write(true).open(err).unwrap();
            f.set_len(before).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        }
        status = Some(ran);
        break;
    }
    let status = status.unwrap();
    assert!(
        status.success(),
        "{}",
        std::fs::read_to_string(err).unwrap()
    );
}

/// The launcher cuts the file before atr runs, so a service whose atr cannot
/// start at all is covered too.
#[test]
fn launcher_cuts_the_file_named_in_atr_boot_log() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let err = dir.join("atr.boot.err");
    let old = fill(&err, 3 * MIB);
    run_launcher(dir, &err, Some(&err));
    assert_eq!(
        std::fs::read_to_string(&err).unwrap(),
        "fake atr serve\n",
        "the file starts again with what atr says"
    );
    let kept = std::fs::read(dot_1(&err)).unwrap();
    assert_eq!(kept.len() as u64, MIB);
    assert!(old.as_bytes().ends_with(&kept));

    // Under the limit: only appended to, and the kept file stays as it was.
    let mut f = OpenOptions::new().append(true).open(&err).unwrap();
    f.write_all(b"between runs\n").unwrap();
    drop(f);
    run_launcher(dir, &err, Some(&err));
    assert_eq!(
        std::fs::read_to_string(&err).unwrap(),
        "fake atr serve\nbetween runs\nfake atr serve\n"
    );
    assert_eq!(size(&dot_1(&err)), MIB);
}

/// No `ATR_BOOT_LOG` (systemd, or a plist from before this change): the
/// launcher touches nothing; `atr serve` still cuts its own stderr.
#[test]
fn launcher_without_atr_boot_log_touches_no_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let err = dir.join("atr.boot.err");
    let old = fill(&err, 2 * MIB);
    run_launcher(dir, &err, None);
    let now = std::fs::read_to_string(&err).unwrap();
    assert_eq!(now, format!("{old}fake atr serve\n"));
    assert!(!dot_1(&err).exists());
    // A path that is not there is not created.
    let gone = dir.join("nothing.err");
    run_launcher(dir, &err, Some(&gone));
    assert!(!gone.exists() && !dot_1(&gone).exists());
}

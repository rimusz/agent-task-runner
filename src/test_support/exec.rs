//! Fake executables for tests, without the `ETXTBSY` race.
//!
//! Writing a script in-process and then running it is racy when tests run on
//! several threads: while one thread holds the write fd, another thread may
//! fork, and the forked child keeps a copy of that fd until it execs. Running
//! the script during that window fails with "Text file busy" (os error 26).
//! These helpers write the file from a short-lived `sh` child instead, so the
//! test process never holds a write fd to an executable it later runs.
//!
//! Compiled into the library tests (`crate::test_exec`) and included by the
//! integration tests with `#[path = "../src/test_support/exec.rs"] mod test_exec;`.
#![allow(dead_code)]

use std::path::Path;

/// Write `body` to `path` and make it executable (mode 0755).
pub fn write_exec(path: impl AsRef<Path>, body: impl AsRef<[u8]>) {
    let path = path.as_ref();
    try_write_exec(path, body.as_ref())
        .unwrap_or_else(|e| panic!("write fake executable {}: {e}", path.display()));
}

/// Copy `from` to `to` and make the copy executable (mode 0755).
pub fn copy_exec(from: impl AsRef<Path>, to: impl AsRef<Path>) {
    let from = from.as_ref();
    let body = std::fs::read(from).unwrap_or_else(|e| panic!("read {}: {e}", from.display()));
    write_exec(to, body);
}

/// Fallible form of [`write_exec`].
#[cfg(unix)]
pub fn try_write_exec(path: &Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"cat > "$1" && chmod 755 "$1""#)
        .arg("sh")
        .arg(path)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let wrote = stdin.write_all(body);
    drop(stdin);
    let status = child.wait()?;
    wrote?;
    if status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!("sh exited with {status}")))
    }
}

/// Fallible form of [`write_exec`].
#[cfg(not(unix))]
pub fn try_write_exec(path: &Path, body: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, body)
}

//! Tests for the shared fake-executable helper.
use crate::test_exec::{copy_exec, write_exec};

#[test]
fn writes_runnable_script_and_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("fake");
    write_exec(&p, "#!/bin/sh\necho one\n");
    write_exec(&p, "#!/bin/sh\necho two\n");
    let out = std::process::Command::new(&p).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "two\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }
}

#[test]
fn copy_exec_copies_body() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::write(&src, "#!/bin/sh\necho copied\n").unwrap();
    let dst = dir.path().join("dst");
    copy_exec(&src, &dst);
    let out = std::process::Command::new(&dst).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "copied\n");
}

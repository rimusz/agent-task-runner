//! #692: a doctor child process that never exits must not freeze `atr serve`.
//!
//! One test in its own binary: it puts a fake `ssh` first on `PATH` and
//! shortens the GitHub probe limit, both process-wide.

mod common;
#[path = "../src/test_support/exec.rs"]
mod test_exec;

use common::Harness;
use std::time::{Duration, Instant};

/// The runtime has one thread, so a check that blocks it anywhere stops the
/// health endpoint (and this test) for as long as it blocks.
#[tokio::test(flavor = "current_thread")]
async fn health_answers_while_ssh_hangs_and_the_check_is_unknown() {
    // No token from the environment: nothing here may reach GitHub.
    for k in [
        "ATR_GH_TOKEN",
        "ATR_SHADOW_GH_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
    ] {
        std::env::remove_var(k);
    }
    let bin = tempfile::tempdir().unwrap();
    let pid_file = bin.path().join("ssh.pid");
    test_exec::write_exec(
        bin.path().join("ssh"),
        "#!/bin/sh\necho $$ > \"$0.pid.tmp\"\nmv \"$0.pid.tmp\" \"$0.pid\"\nexec sleep 600\n",
    );
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var("PATH", format!("{}:{path}", bin.path().display()));

    let h = Harness::with_providers(&[("claude", true, "success")], "127.0.0.1:0").await;
    h.shared.config.write().github.enabled = true;
    let url = format!("http://{}/health", h.addr);

    // Health has to answer while ssh still hangs, so the probe limit bounds
    // how slow the host may be: a round that was too slow is repeated with a
    // longer limit. With a check that blocks the runtime no limit is enough.
    let mut limit = Duration::from_secs(1);
    let snap = loop {
        atr::doctor::set_github_probe_limit(limit);
        let _ = std::fs::remove_file(&pid_file);
        let shared = h.shared.clone();
        let check = tokio::spawn(async move { atr::selfheal::check_and_write(&shared).await });
        while !pid_file.exists() && !check.is_finished() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pid = std::fs::read_to_string(&pid_file).ok();
        // Only ssh is timed, from its start, not the rest of doctor. The slack
        // is for a loaded host, far below a limit that is ignored.
        let end = Instant::now() + limit + Duration::from_secs(30);
        let get = url.clone();
        let code = tokio::task::spawn_blocking(move || {
            ureq::get(&get)
                // Inside `end`, so the wait below sees an ssh that outlives it.
                .timeout(Duration::from_secs(20))
                .call()
                .map(|r| r.status())
                .map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        let hung = pid.as_deref().is_some_and(alive);
        loop {
            // Read first: doctor may not come back before ssh is gone.
            let returned = check.is_finished();
            if !pid.as_deref().is_some_and(alive) {
                break;
            }
            assert!(!returned, "doctor came back and left ssh running");
            assert!(Instant::now() < end, "ssh outlived the limit {limit:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let snap = check.await.unwrap().unwrap();
        if let (true, Ok(code)) = (hung, &code) {
            assert_eq!(*code, 200);
            break snap;
        }
        limit *= 2;
        assert!(
            limit <= Duration::from_secs(16),
            "health never answered while ssh hung: {code:?}"
        );
    };

    let ssh = snap["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "ssh github")
        .expect("ssh github check");
    assert_eq!(ssh["status"], "warn", "{ssh}");
    assert!(
        ssh["detail"].as_str().unwrap().starts_with("unknown: "),
        "{ssh}"
    );
}

/// True while the process (or its zombie) exists.
fn alive(pid: &str) -> bool {
    let pid: libc::pid_t = pid.trim().parse().unwrap();
    unsafe { libc::kill(pid, 0) == 0 }
}

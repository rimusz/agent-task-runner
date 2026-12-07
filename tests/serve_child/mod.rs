//! Start the real `atr serve` as a child process and wait until it answers
//! (#280, #285). Shared by the tests that run the binary itself.
//!
//! A start error (a config that does not load, a port that is taken) is on
//! the node's stderr only, and `atr.log` ends after `CLI version`. With
//! stderr on `/dev/null` such a node "never listened in 90 s" and nothing
//! said why. So a node's stderr goes to a file, the wait looks at the child
//! and fails at once when it has exited, and every failure prints the end of
//! that stderr and of the log.

use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

/// How long a wait may take before the test gives up. Every wait is on a
/// condition and returns the moment it holds, so this is only the limit for
/// a broken test: far above what a loaded host needs (#280).
#[allow(dead_code)]
pub const WAIT_LIMIT: Duration = Duration::from_secs(300);

/// Where a node's stderr goes, inside its own folder.
#[allow(dead_code)]
pub const STDERR_FILE: &str = "serve.stderr";

/// The stderr and log of one node, for the failure text.
pub struct Said {
    pub stderr: PathBuf,
    pub log: PathBuf,
}

impl Said {
    /// `<dir>/serve.stderr` and `<dir>/atr.log`, the layout of most tests.
    #[allow(dead_code)]
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            stderr: dir.join(STDERR_FILE),
            log: dir.join("atr.log"),
        }
    }

    /// The end of the node's stderr and of its log.
    pub fn tail(&self) -> String {
        let tail = |file: &Path| {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            let lines: Vec<&str> = text.lines().rev().take(40).collect();
            let lines: Vec<&str> = lines.into_iter().rev().collect();
            lines.join("\n")
        };
        format!(
            "--- stderr ---\n{}\n--- atr.log ---\n{}",
            tail(&self.stderr),
            tail(&self.log)
        )
    }
}

/// A new `<dir>/serve.stderr` for the child's stderr.
#[allow(dead_code)]
pub fn stderr_file(dir: &Path) -> Stdio {
    Stdio::from(std::fs::File::create(dir.join(STDERR_FILE)).expect("create serve.stderr"))
}

/// Wait until `base` answers `/health`. A node that has exited never will:
/// fail at once with `<what> exited before it listened: <status>` and what
/// it said, instead of waiting out the limit. Each try has its own limit: a
/// port that something else holds can take the connection and never answer.
pub fn wait_listening(child: &mut Child, base: &str, what: &str, said: &Said) {
    let probe = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .build();
    let health = format!("{base}/health");
    let start = Instant::now();
    while probe.get(&health).call().is_err() {
        if let Some(status) = child.try_wait().expect("look at atr serve") {
            panic!(
                "{what} exited before it listened: {status}\n{}",
                said.tail()
            );
        }
        if start.elapsed() > WAIT_LIMIT {
            panic!(
                "{what} is still running but did not listen in {WAIT_LIMIT:?}\n{}",
                said.tail()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

//! #257: `atr ui` opens the hub dashboard on a host with a hub, and the
//! worker's own page on a worker-only host, and says which one.
//!
//! Every run here is `atr ui --print` (it only reads files: no probe, no
//! browser), or a plain `atr ui` against a port nothing listens on (the probe
//! fails, so no browser either).

use atr::service::{Kind, Pair};
use std::path::{Path, PathBuf};
use std::process::Command;

const PROVIDER: &str = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";

struct Host {
    dir: tempfile::TempDir,
}

struct Ran {
    stdout: String,
    stderr: String,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".config/atr")).unwrap();
        Host { dir }
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    fn worker_cfg(&self) -> PathBuf {
        self.home().join(".config/atr/config.toml")
    }

    fn hub_cfg(&self) -> PathBuf {
        self.home().join(".config/atr/hub.toml")
    }

    fn write(&self, path: &Path, listen: &str, extra: &str) {
        let state = self.home().join(format!(
            "{}.db",
            path.file_stem().unwrap().to_string_lossy()
        ));
        std::fs::write(
            path,
            format!(
                "listen = \"{listen}\"\nstate_db = \"{}\"\n{extra}\n{PROVIDER}",
                state.display()
            ),
        )
        .unwrap();
    }

    /// The service file `atr service install` would leave for the worker,
    /// reduced to the line `atr ui` reads. A file in the temp home only.
    fn install_worker(&self, role: &str) {
        let pair = Pair::at(self.home(), &self.worker_cfg(), &self.worker_cfg());
        let file = pair.file(Kind::Worker);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, format!("Environment=\"ATR_ROLE={role}\"\n")).unwrap();
    }

    /// `atr <args>` with this host's home and no config from the caller's
    /// environment.
    fn atr(&self, args: &[&str]) -> Ran {
        let out = Command::new(env!("CARGO_BIN_EXE_atr"))
            .args(args)
            .env("HOME", self.home())
            .env_remove("ATR_CONFIG")
            .env_remove("ATR_ROLE")
            .output()
            .expect("run atr");
        let ran = Ran {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        };
        assert!(
            out.status.success(),
            "atr {args:?}: {}{}",
            ran.stdout,
            ran.stderr
        );
        ran
    }
}

/// A port nothing listens on: bind, read the number, drop.
fn dead_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn ui_on_a_host_with_a_hub_prints_the_hub_dashboard() {
    let h = Host::new();
    h.write(
        &h.worker_cfg(),
        "127.0.0.1:47420",
        "[hub_report]\nhub_url = \"http://127.0.0.1:47421\"\nworker = \"here\"\n",
    );
    h.write(
        &h.hub_cfg(),
        "127.0.0.1:47421",
        "[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nstatus_url = \"http://127.0.0.1:47420/status\"\n",
    );
    h.install_worker("worker");

    // The default config of this home is the worker's; the page is the hub's.
    let ran = h.atr(&["ui", "--print"]);
    assert_eq!(ran.stdout, "http://127.0.0.1:47421/\n", "{}", ran.stderr);
    assert!(
        ran.stderr.contains("the hub dashboard") && ran.stderr.contains("hub.toml"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr
            .contains("this machine's worker page: http://127.0.0.1:47420/"),
        "{}",
        ran.stderr
    );

    // Naming either file of the pair gives the same address.
    for cfg in [h.worker_cfg(), h.hub_cfg()] {
        let ran = h.atr(&["--config", cfg.to_str().unwrap(), "ui", "--print"]);
        assert_eq!(ran.stdout, "http://127.0.0.1:47421/\n", "{cfg:?}");
        assert!(ran.stderr.contains("the hub dashboard"), "{}", ran.stderr);
    }
}

#[test]
fn ui_on_a_worker_only_host_prints_the_worker_page() {
    let h = Host::new();
    h.write(
        &h.worker_cfg(),
        "127.0.0.1:47420",
        "[hub_report]\nhub_url = \"https://mhost.example.ts.net\"\nworker = \"here\"\n",
    );
    h.install_worker("worker");
    let ran = h.atr(&["ui", "--print"]);
    assert_eq!(ran.stdout, "http://127.0.0.1:47420/\n", "{}", ran.stderr);
    assert!(
        ran.stderr.contains("this worker's own small page"),
        "{}",
        ran.stderr
    );
    assert!(
        ran.stderr
            .contains("on this worker's hub: https://mhost.example.ts.net/"),
        "{}",
        ran.stderr
    );
}

#[test]
fn ui_on_a_plain_host_prints_this_machines_dashboard() {
    let h = Host::new();
    h.write(&h.worker_cfg(), "127.0.0.1:47420", "");
    let ran = h.atr(&["ui", "--print"]);
    assert_eq!(ran.stdout, "http://127.0.0.1:47420/\n", "{}", ran.stderr);
    assert!(
        ran.stderr.contains("this machine's dashboard"),
        "{}",
        ran.stderr
    );
}

/// Without `--print` the page is named on stdout, and a hub that is down is
/// called the hub.
#[test]
fn ui_names_the_hub_when_the_hub_is_not_running() {
    let h = Host::new();
    let (worker, hub) = (dead_port(), dead_port());
    h.write(&h.worker_cfg(), &format!("127.0.0.1:{worker}"), "");
    h.write(
        &h.hub_cfg(),
        &format!("127.0.0.1:{hub}"),
        &format!("[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nstatus_url = \"http://127.0.0.1:{worker}/status\"\n"),
    );
    let ran = h.atr(&["ui"]);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(
        lines[0],
        format!("http://127.0.0.1:{hub}/"),
        "{}",
        ran.stdout
    );
    assert!(lines[1].starts_with("the hub dashboard"), "{}", ran.stdout);
    assert!(
        ran.stdout.contains("the hub is not running at"),
        "{}",
        ran.stdout
    );
}

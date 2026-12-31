//! `atr ui`: open the dashboard of this host in a browser.
//!
//! Which page that is depends on the host (#257). A host with a hub service
//! (`hub.toml` beside the config, what `atr service install` sets up) has the
//! dashboard on the hub's port; the worker's own port there only has the
//! worker's small page. [`target`] picks the address, [`Target::explain`] says
//! which page it is.

use crate::app::Role;
use crate::config::{load_config, Config};
use crate::service::{Kind, Pair};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The page an atr process serves at `/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// The hub dashboard: every machine, the queue and usage.
    Hub,
    /// A worker's own small page (`atr serve --role worker`).
    Worker,
    /// The dashboard of one process that is not a hub.
    Machine,
}

impl Page {
    pub fn words(self) -> &'static str {
        match self {
            Page::Hub => "the hub dashboard (every machine, the queue and usage)",
            Page::Worker => "this worker's own small page (load, slots and what runs now)",
            Page::Machine => "this machine's dashboard",
        }
    }
}

/// What `atr ui` opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub page: Page,
    /// `listen` of the process that serves the page.
    pub listen: String,
    /// The config that `listen` was read from.
    pub config: PathBuf,
    /// The hub is its own service on this host (`hub.toml` beside the
    /// worker's config), not the process of the config that was passed.
    pub hub_service: bool,
    /// More lines for the operator: where the other page of this host is, or
    /// why the hub's page was not picked.
    pub notes: Vec<String>,
}

impl Target {
    pub fn url(&self) -> String {
        dashboard_url(&self.listen)
    }

    /// Which page [`Self::url`] is and whose config it came from, then the
    /// notes, one per line.
    pub fn explain(&self) -> String {
        let mut out = format!("{}, from {}", self.page.words(), self.config.display());
        for n in &self.notes {
            out.push('\n');
            out.push_str(n);
        }
        out
    }
}

/// The page `atr ui` opens for `config_path` on this host.
pub fn target(config_path: &Path) -> Target {
    target_in(&Pair::for_config(config_path), config_path)
}

/// The role the installed service of this config runs in. `Both` without a
/// service file, or without `ATR_ROLE` in it (what `atr serve` defaults to).
fn installed_role(pair: &Pair, kind: Kind) -> Role {
    match pair.installed(kind).and_then(|i| i.role).as_deref() {
        Some("worker") => Role::Worker,
        Some("hub") => Role::Hub,
        _ => Role::Both,
    }
}

/// The page a process on `cfg` in `role` serves at `/` (as
/// `dashboard::surface`, without the off switch: a page that is off is still
/// the page that would be there).
fn page_of(cfg: &Config, role: Role) -> Page {
    if cfg.hub.enabled && role.runs_hub() {
        Page::Hub
    } else if role == Role::Worker {
        Page::Worker
    } else {
        Page::Machine
    }
}

/// [`target`] with the host's service files and config pair passed in.
///
/// 1. `hub.toml` beside the config, with the hub on: the hub's page.
/// 2. Else the page of the config itself: the hub dashboard when that one
///    process is the hub, the worker's small page when its service runs with
///    `ATR_ROLE=worker`, else this machine's dashboard.
pub fn target_in(pair: &Pair, config_path: &Path) -> Target {
    let given_hub = crate::service::is_hub_config_path(config_path);
    let own = load_config(config_path);
    let mut notes = Vec::new();
    if !given_hub && pair.hub_cfg.exists() {
        let hub_file = pair.hub_cfg.display();
        match load_config(&pair.hub_cfg) {
            Ok(h) if h.hub.enabled && h.dashboard.enabled => {
                if let Ok(w) = &own {
                    if w.dashboard.enabled {
                        notes.push(format!(
                            "this machine's worker page: {}",
                            dashboard_url(&w.listen)
                        ));
                    }
                }
                return Target {
                    page: Page::Hub,
                    listen: h.listen,
                    config: pair.hub_cfg.clone(),
                    hub_service: true,
                    notes,
                };
            }
            Ok(h) if !h.hub.enabled => notes.push(format!(
                "{hub_file} has [hub] enabled = false, so there is no hub dashboard on this host"
            )),
            Ok(_) => notes.push(format!(
                "{hub_file} has [dashboard] enabled = false, so the hub serves no page"
            )),
            Err(e) => notes.push(format!(
                "{hub_file} could not be read ({e:#}), so the hub dashboard's address is not known"
            )),
        }
    }
    let role = if given_hub {
        Role::Hub
    } else {
        installed_role(pair, Kind::Worker)
    };
    let (page, listen) = match &own {
        Ok(c) => {
            let page = page_of(c, role);
            if page == Page::Worker && !c.hub_report.hub_url.is_empty() {
                notes.push(format!(
                    "the dashboard for every machine is on this worker's hub: {}/",
                    c.hub_report.hub_url.trim_end_matches('/')
                ));
            }
            if !c.dashboard.enabled {
                notes.push(format!(
                    "{} has [dashboard] enabled = false, so no page is served there",
                    config_path.display()
                ));
            }
            (page, c.listen.clone())
        }
        Err(e) => {
            notes.push(format!(
                "{} could not be read ({e:#}); this is the default address",
                config_path.display()
            ));
            (Page::Machine, "127.0.0.1:7420".to_string())
        }
    };
    Target {
        page,
        listen,
        config: config_path.to_path_buf(),
        hub_service: false,
        notes,
    }
}

/// Dashboard URL for a `listen` value such as `127.0.0.1:7420` or `0.0.0.0:7420`.
/// Wildcard binds are reached through loopback.
pub fn dashboard_url(listen: &str) -> String {
    let listen = listen.trim();
    let (host, port) = match listen.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => (h, p),
        _ if listen.is_empty() => ("", "7420"),
        _ => (listen, "7420"),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host = match host {
        "" | "0.0.0.0" | "::" | "localhost" => "127.0.0.1".to_string(),
        h if h.contains(':') => format!("[{h}]"),
        h => h.to_string(),
    };
    format!("http://{host}:{port}/")
}

/// The dashboard link to share with other devices, and whether it is
/// local-only. Order: `[dashboard] public_url`, then a Tailscale Serve
/// HTTPS URL proxying to the `listen` port, then the local `atr ui` URL.
pub fn shareable_url(public_url: &str, listen: &str) -> (String, bool) {
    let p = public_url.trim();
    if !p.is_empty() {
        return (p.to_string(), false);
    }
    let port = listen_port(listen);
    if let Some(u) = tailscale_serve_json().and_then(|j| serve_url_from_json(&j, &port)) {
        return (u, false);
    }
    (dashboard_url(listen), true)
}

/// Whose dashboard a host hands out as a link (Telegram `/ui`, the `/help`
/// button): the `public_url` to send and the `listen` of the process that
/// serves the dashboard (#258).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSource {
    /// `[dashboard] public_url` to send. Empty = none set.
    pub public_url: String,
    /// `listen` of the process whose `/` is the dashboard.
    pub listen: String,
    /// `Some`: both come from the hub service's config beside this process's
    /// own (`hub.toml`), not from the process that answers.
    pub hub_config: Option<std::path::PathBuf>,
}

impl LinkSource {
    /// [`shareable_url`] for this source.
    pub fn shareable(&self) -> (String, bool) {
        shareable_url(&self.public_url, &self.listen)
    }
}

/// The dashboard link source for the process on `config_path` in `role`.
///
/// On a host that runs a hub as its own service, the Telegram bot lives in
/// the worker (one bot token has one poller), but the dashboard is the hub's:
/// the worker's port serves only its own small page, on the machine itself.
/// So a process that is not the hub reads the `hub.toml` beside its config
/// and, when the hub and its dashboard are on there, uses that file's
/// `public_url` and `listen`. A `hub.toml` with no `public_url` falls back to
/// this process's own key, for a host that was set up before this rule.
pub fn link_source(
    cfg: &crate::config::Config,
    config_path: &std::path::Path,
    role: crate::app::Role,
) -> LinkSource {
    let own = || LinkSource {
        public_url: cfg.dashboard.public_url.trim().to_string(),
        listen: cfg.listen.clone(),
        hub_config: None,
    };
    let is_the_hub =
        crate::service::is_hub_config_path(config_path) || (cfg.hub.enabled && role.runs_hub());
    let hub_path = config_path.with_file_name(crate::service::HUB_CONFIG_NAME);
    if is_the_hub || !hub_path.exists() {
        return own();
    }
    match crate::config::load_config(&hub_path) {
        Ok(h) if h.hub.enabled && h.dashboard.enabled => {
            let hub_url = h.dashboard.public_url.trim();
            LinkSource {
                public_url: if hub_url.is_empty() {
                    cfg.dashboard.public_url.trim().to_string()
                } else {
                    hub_url.to_string()
                },
                listen: h.listen,
                hub_config: Some(hub_path),
            }
        }
        Ok(_) => own(),
        Err(e) => {
            tracing::warn!(
                "dashboard link: {} could not be read ({e:#}); using this process's own [dashboard] public_url",
                hub_path.display()
            );
            own()
        }
    }
}

fn listen_port(listen: &str) -> String {
    match listen.trim().rsplit_once(':') {
        Some((_, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => p.to_string(),
        _ => "7420".into(),
    }
}

fn tailscale_serve_json() -> Option<String> {
    for cli in [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    ] {
        let Ok(out) = crate::util::output_within(
            std::process::Command::new(cli)
                .args(["serve", "status", "--json"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()),
            crate::util::LOCAL_CMD_TIMEOUT,
        ) else {
            continue;
        };
        if out.status.success() {
            return Some(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    None
}

/// `https://<host>/` for the first Serve web handler that proxies to `port`
/// on loopback, from `tailscale serve status --json`.
pub fn serve_url_from_json(json: &str, port: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let web = v.get("Web")?.as_object()?;
    let mut hosts: Vec<&String> = web.keys().collect();
    hosts.sort();
    for host in hosts {
        let handlers = web[host].get("Handlers").and_then(|h| h.as_object());
        let Some(handlers) = handlers else { continue };
        let hits = handlers.values().any(|h| {
            h.get("Proxy").and_then(|p| p.as_str()).is_some_and(|p| {
                let p = p.trim_end_matches('/');
                ["127.0.0.1", "localhost", "[::1]"]
                    .iter()
                    .any(|lo| p.ends_with(&format!("{lo}:{port}")))
                    || p == port
            })
        });
        if !hits {
            continue;
        }
        let name = host.strip_suffix(":443").unwrap_or(host);
        return Some(format!("https://{name}/"));
    }
    None
}

fn opener() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        return Some("open");
    }
    let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if !has_display {
        return None;
    }
    Some("xdg-open")
}

fn is_ssh() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
}

/// What to print when nothing answers at the page's address.
fn not_running(t: &Target, url: &str) -> String {
    if t.hub_service {
        format!(
            "the hub is not running at {url} — start it with `atr service install` (or `ATR_CONFIG={} atr serve --role hub` by hand)",
            t.config.display()
        )
    } else {
        format!("atr is not running at {url} — start it with `atr serve` or `atr service install`")
    }
}

/// Returns the lines to print: the address first, then which page it is.
/// Opens a browser unless `print_only` or headless. `print_only` returns the
/// address alone (`atr ui --print` sends [`Target::explain`] to stderr, so a
/// script still reads one line).
pub fn run(t: &Target, print_only: bool) -> String {
    let url = t.url();
    if print_only {
        return url;
    }
    let what = t.explain();
    let up = ureq::get(&format!("{url}health"))
        .timeout(Duration::from_secs(2))
        .call()
        .is_ok();
    if !up {
        return format!("{url}\n{what}\n{}", not_running(t, &url));
    }
    let opener = if cfg!(target_os = "macos") || !is_ssh() {
        opener()
    } else {
        None
    };
    match opener {
        Some(cmd) => match std::process::Command::new(cmd)
            .arg(&url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
        {
            Ok(s) if s.success() => format!("opened {url}\n{what}"),
            _ => format!("{url}\n{what}\n(could not run {cmd}; open the URL yourself)"),
        },
        None => format!("{url}\n{what}"),
    }
}

#[cfg(test)]
mod tests {
    use super::dashboard_url;

    #[test]
    fn url_from_listen() {
        assert_eq!(dashboard_url("127.0.0.1:7420"), "http://127.0.0.1:7420/");
        assert_eq!(dashboard_url("0.0.0.0:7421"), "http://127.0.0.1:7421/");
        assert_eq!(dashboard_url("[::]:7420"), "http://127.0.0.1:7420/");
        assert_eq!(dashboard_url("localhost:8000"), "http://127.0.0.1:8000/");
        assert_eq!(dashboard_url("100.64.0.5:7420"), "http://100.64.0.5:7420/");
        assert_eq!(dashboard_url("[::1]:7420"), "http://[::1]:7420/");
        assert_eq!(dashboard_url(""), "http://127.0.0.1:7420/");
    }
    use super::{target_in, Page, Target};
    use crate::service::{Kind, Pair};
    use std::path::{Path, PathBuf};

    const PROVIDER: &str = "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";

    /// A host: a temp home with `.config/atr/`, nothing installed.
    struct Host {
        dir: tempfile::TempDir,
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
        fn pair(&self) -> Pair {
            Pair::at(self.home(), &self.worker_cfg(), &self.worker_cfg())
        }
        /// A config that listens on `port`; `extra` goes before the provider.
        fn write(&self, path: &Path, port: u16, extra: &str) {
            let state = self.home().join(format!("state-{port}.db"));
            std::fs::write(
                path,
                format!(
                    "listen = \"127.0.0.1:{port}\"\nstate_db = \"{}\"\n{extra}\n{PROVIDER}",
                    state.display()
                ),
            )
            .unwrap();
        }
        /// The worker's config (port 47420) and, with `hub`, a `hub.toml`
        /// (port 47421) that lists that worker: what `atr service install`
        /// leaves on a host.
        fn split(&self) {
            self.write(
                &self.worker_cfg(),
                47420,
                "[hub_report]\nhub_url = \"http://127.0.0.1:47421\"\nworker = \"here\"\n",
            );
            self.write(
                &self.hub_cfg(),
                47421,
                "[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nstatus_url = \"http://127.0.0.1:47420/status\"\n",
            );
        }
        /// An installed service file of `kind` with `ATR_ROLE=role`. Only a
        /// file in the temp home: nothing is loaded.
        fn install(&self, kind: Kind, role: &str) {
            let pair = self.pair();
            let file = pair.file(kind);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let text = crate::service::render_for(&pair, kind, role, Path::new("/usr/bin/atr"));
            std::fs::write(file, text).unwrap();
        }
        fn target(&self) -> Target {
            target_in(&self.pair(), &self.worker_cfg())
        }
    }

    /// #257: the default two-service host. A plain `atr ui` reads the
    /// worker's config; the page it opens is the hub's.
    #[test]
    fn a_host_with_a_hub_service_opens_the_hub_dashboard() {
        let h = Host::new();
        h.split();
        h.install(Kind::Worker, "worker");
        h.install(Kind::Hub, "hub");
        let t = h.target();
        assert_eq!(t.page, Page::Hub);
        assert_eq!(t.url(), "http://127.0.0.1:47421/");
        assert_eq!(t.config, h.hub_cfg());
        assert!(t.hub_service);
        let said = t.explain();
        assert!(said.starts_with("the hub dashboard"), "{said}");
        assert!(said.contains("hub.toml"), "{said}");
        assert!(
            said.contains("this machine's worker page: http://127.0.0.1:47420/"),
            "{said}"
        );
        // The same without service files (`atr serve` started by hand twice):
        // hub.toml beside the config is what makes it a host with a hub.
        let bare = Host::new();
        bare.split();
        assert_eq!(bare.target().page, Page::Hub);
        assert_eq!(bare.target().url(), "http://127.0.0.1:47421/");
    }

    /// Passing the hub's config gives the same page, with no second lookup.
    #[test]
    fn the_hub_config_itself_opens_the_hub_dashboard() {
        let h = Host::new();
        h.split();
        let t = target_in(&h.pair(), &h.hub_cfg());
        assert_eq!(t.page, Page::Hub);
        assert_eq!(t.url(), "http://127.0.0.1:47421/");
        assert_eq!(t.config, h.hub_cfg());
        assert!(!t.hub_service && t.notes.is_empty(), "{t:?}");
    }

    /// #257: a worker whose hub is on another machine has no hub.toml: the
    /// page is the worker's own, and the hub's address is named.
    #[test]
    fn a_worker_only_host_opens_the_worker_page() {
        let h = Host::new();
        h.write(
            &h.worker_cfg(),
            47420,
            "[hub_report]\nhub_url = \"https://mhost.example.ts.net/\"\nworker = \"here\"\n",
        );
        h.install(Kind::Worker, "worker");
        let t = h.target();
        assert_eq!(t.page, Page::Worker);
        assert_eq!(t.url(), "http://127.0.0.1:47420/");
        assert_eq!(t.config, h.worker_cfg());
        let said = t.explain();
        assert!(said.starts_with("this worker's own small page"), "{said}");
        assert!(
            said.contains("on this worker's hub: https://mhost.example.ts.net/"),
            "{said}"
        );
        assert!(!said.contains("ts.net//"), "{said}");
    }

    /// One process with no hub, with or without a service: unchanged.
    #[test]
    fn a_plain_host_opens_this_machines_dashboard() {
        let h = Host::new();
        h.write(&h.worker_cfg(), 47420, "");
        let t = h.target();
        assert_eq!(t.page, Page::Machine);
        assert_eq!(t.url(), "http://127.0.0.1:47420/");
        assert_eq!(
            t.explain(),
            format!(
                "this machine's dashboard, from {}",
                h.worker_cfg().display()
            )
        );
        h.install(Kind::Worker, "both");
        assert_eq!(h.target().page, Page::Machine);
    }

    /// One process that is hub and worker (`--role both`): its own port is
    /// the hub dashboard. The same config under `ATR_ROLE=worker` is not.
    #[test]
    fn a_single_process_hub_opens_its_own_port() {
        let h = Host::new();
        h.write(
            &h.worker_cfg(),
            47420,
            "[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nlocal = true\n",
        );
        let t = h.target();
        assert_eq!(t.page, Page::Hub);
        assert_eq!(t.url(), "http://127.0.0.1:47420/");
        assert!(!t.hub_service);
        h.install(Kind::Worker, "worker");
        assert_eq!(h.target().page, Page::Worker);
    }

    /// A hub.toml that cannot give the hub's address does not hide the page
    /// that is there: the config's own page, with the reason.
    #[test]
    fn a_hub_config_that_is_off_or_broken_falls_back_with_a_reason() {
        let h = Host::new();
        h.write(&h.worker_cfg(), 47420, "");
        h.install(Kind::Worker, "worker");
        h.write(&h.hub_cfg(), 47421, "");
        let t = h.target();
        assert_eq!(t.page, Page::Worker);
        assert_eq!(t.url(), "http://127.0.0.1:47420/");
        assert!(t.explain().contains("[hub] enabled = false"), "{t:?}");

        h.write(
            &h.hub_cfg(),
            47421,
            "[dashboard]\nenabled = false\n[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nstatus_url = \"http://127.0.0.1:47420/status\"\n",
        );
        let t = h.target();
        assert_eq!(t.page, Page::Worker);
        assert!(t.explain().contains("the hub serves no page"), "{t:?}");

        std::fs::write(h.hub_cfg(), "listen = [not toml").unwrap();
        let t = h.target();
        assert_eq!(t.page, Page::Worker);
        assert!(t.explain().contains("could not be read"), "{t:?}");
    }

    /// No config at all: the default address, as before, and it says so.
    #[test]
    fn a_missing_config_gives_the_default_address() {
        let h = Host::new();
        let t = h.target();
        assert_eq!(t.page, Page::Machine);
        assert_eq!(t.url(), "http://127.0.0.1:7420/");
        assert!(t.explain().contains("this is the default address"), "{t:?}");
    }

    fn at(listen: &str, page: Page, hub_service: bool) -> Target {
        Target {
            page,
            listen: listen.to_string(),
            config: PathBuf::from("/x/hub.toml"),
            hub_service,
            notes: Vec::new(),
        }
    }

    #[test]
    fn print_only_never_probes() {
        let t = at("127.0.0.1:7420", Page::Machine, false);
        assert_eq!(super::run(&t, true), "http://127.0.0.1:7420/");
    }

    #[test]
    fn not_running_prints_hint() {
        // Grab a free port, then release it so nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let listen = format!("127.0.0.1:{port}");
        let url = format!("http://127.0.0.1:{port}/");
        let out = super::run(&at(&listen, Page::Machine, false), false);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], url, "{out}");
        assert_eq!(lines[1], "this machine's dashboard, from /x/hub.toml");
        assert!(lines[2].starts_with("atr is not running"), "{out}");
        // The hub service: the hint names the hub and its config.
        let out = super::run(&at(&listen, Page::Hub, true), false);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], url, "{out}");
        assert!(lines[1].starts_with("the hub dashboard"), "{out}");
        assert!(lines[2].starts_with("the hub is not running"), "{out}");
        assert!(lines[2].contains("ATR_CONFIG=/x/hub.toml"), "{out}");
    }

    #[test]
    fn serve_url_from_status_json() {
        let j = r#"{"TCP":{"443":{"HTTPS":true}},"Web":{"host-a.tail1.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:7420"}}}}}"#;
        assert_eq!(
            super::serve_url_from_json(j, "7420").as_deref(),
            Some("https://host-a.tail1.ts.net/")
        );
        assert_eq!(super::serve_url_from_json(j, "9999"), None);
        assert_eq!(super::serve_url_from_json("{}", "7420"), None);
        assert_eq!(super::serve_url_from_json("not json", "7420"), None);
    }

    #[test]
    fn shareable_url_prefers_public_url() {
        assert_eq!(
            super::shareable_url(" https://x.ts.net/ ", "127.0.0.1:7420"),
            ("https://x.ts.net/".to_string(), false)
        );
    }

    // ---- #258: whose dashboard a link points at ----

    const LINK_PROVIDER: &str =
        "[[provider]]\nname = \"c\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";
    const HUB_ON: &str = "[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nstatus_url = \"http://127.0.0.1:47420/status\"\n";

    /// Write a config in `dir` that listens on `port`; `extra` holds tables.
    fn link_cfg(dir: &std::path::Path, name: &str, port: u16, extra: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let state = dir.join(format!("{name}.db"));
        std::fs::write(
            &path,
            format!(
                "listen = \"127.0.0.1:{port}\"\nstate_db = \"{}\"\n{extra}\n{LINK_PROVIDER}",
                state.display()
            ),
        )
        .unwrap();
        path
    }

    fn link_of(path: &std::path::Path, role: crate::app::Role) -> super::LinkSource {
        let cfg = crate::config::load_config(path).unwrap();
        super::link_source(&cfg, path, role)
    }

    fn public(url: &str) -> String {
        format!("[dashboard]\npublic_url = \"{url}\"\n")
    }

    /// The split host: the bot is in the worker, the link is the hub's.
    #[test]
    fn link_source_reads_public_url_and_listen_from_the_hub_config() {
        use crate::app::Role;
        let dir = tempfile::tempdir().unwrap();
        let worker = link_cfg(
            dir.path(),
            "config.toml",
            47420,
            &public("https://worker.example.ts.net/"),
        );
        let hub = link_cfg(
            dir.path(),
            "hub.toml",
            47421,
            &format!("{}{HUB_ON}", public(" https://hub.example.ts.net:8443/ ")),
        );
        for role in [Role::Worker, Role::Both] {
            let s = link_of(&worker, role);
            assert_eq!(s.public_url, "https://hub.example.ts.net:8443/", "{role:?}");
            assert_eq!(s.listen, "127.0.0.1:47421");
            assert_eq!(s.hub_config.as_deref(), Some(hub.as_path()));
            assert_eq!(
                s.shareable(),
                ("https://hub.example.ts.net:8443/".to_string(), false)
            );
        }
        // The hub process itself reads its own file, with no second lookup.
        let s = link_of(&hub, Role::Hub);
        assert_eq!(s.public_url, "https://hub.example.ts.net:8443/");
        assert_eq!(s.listen, "127.0.0.1:47421");
        assert_eq!(s.hub_config, None);
    }

    /// A hub.toml with no `public_url`: the worker's own key is still the
    /// link (a host set up before #258), but the port is the hub's.
    #[test]
    fn link_source_falls_back_to_the_workers_public_url() {
        let dir = tempfile::tempdir().unwrap();
        let worker = link_cfg(
            dir.path(),
            "config.toml",
            47420,
            &public("https://set-on-the-worker.example.ts.net/"),
        );
        link_cfg(dir.path(), "hub.toml", 47421, HUB_ON);
        let s = link_of(&worker, crate::app::Role::Worker);
        assert_eq!(s.public_url, "https://set-on-the-worker.example.ts.net/");
        assert_eq!(s.listen, "127.0.0.1:47421");
        assert!(s.hub_config.is_some());
        // Neither file has one: nothing to send, the hub's port to look up.
        let bare = link_cfg(dir.path(), "config.toml", 47420, "");
        let s = link_of(&bare, crate::app::Role::Worker);
        assert_eq!(s.public_url, "");
        assert_eq!(s.listen, "127.0.0.1:47421");
    }

    /// No hub service on this host, or a hub.toml that serves no dashboard:
    /// this process's own keys, as before.
    #[test]
    fn link_source_is_this_process_without_a_usable_hub_config() {
        use crate::app::Role;
        let dir = tempfile::tempdir().unwrap();
        let own = public("https://own.example.ts.net/");
        let worker = link_cfg(dir.path(), "config.toml", 47420, &own);
        let mine = |s: super::LinkSource| {
            assert_eq!(s.public_url, "https://own.example.ts.net/");
            assert_eq!(s.listen, "127.0.0.1:47420");
            assert_eq!(s.hub_config, None);
        };
        // No hub.toml.
        mine(link_of(&worker, Role::Worker));
        mine(link_of(&worker, Role::Both));
        let hub_url = public("https://hub.example.ts.net/");
        // hub.toml with the hub off.
        link_cfg(dir.path(), "hub.toml", 47421, &hub_url);
        mine(link_of(&worker, Role::Worker));
        // hub.toml with the dashboard off.
        link_cfg(
            dir.path(),
            "hub.toml",
            47421,
            &format!("[dashboard]\nenabled = false\npublic_url = \"https://hub.example.ts.net/\"\n{HUB_ON}"),
        );
        mine(link_of(&worker, Role::Worker));
        // hub.toml that does not parse.
        std::fs::write(dir.path().join("hub.toml"), "listen = [not toml").unwrap();
        mine(link_of(&worker, Role::Worker));
    }

    /// One process that is the hub (`--role both`, `[hub] enabled`): its own
    /// port is the dashboard, whatever lies beside its config.
    #[test]
    fn link_source_of_a_single_process_hub_is_its_own() {
        use crate::app::Role;
        let dir = tempfile::tempdir().unwrap();
        let both = link_cfg(
            dir.path(),
            "config.toml",
            47420,
            &format!(
                "{}[hub]\nenabled = true\n[[worker]]\nname = \"here\"\nlocal = true\n",
                public("https://own.example.ts.net/")
            ),
        );
        link_cfg(
            dir.path(),
            "hub.toml",
            47421,
            &format!("{}{HUB_ON}", public("https://hub.example.ts.net/")),
        );
        let s = link_of(&both, Role::Both);
        assert_eq!(s.public_url, "https://own.example.ts.net/");
        assert_eq!(s.listen, "127.0.0.1:47420");
        assert_eq!(s.hub_config, None);
        // The same file under `--role worker` serves no hub dashboard.
        let s = link_of(&both, Role::Worker);
        assert_eq!(s.public_url, "https://hub.example.ts.net/");
        assert_eq!(s.listen, "127.0.0.1:47421");
    }
}

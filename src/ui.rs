//! `atr ui`: open the local dashboard in a browser.

use std::time::Duration;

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
        let Ok(out) = std::process::Command::new(cli)
            .args(["serve", "status", "--json"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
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

/// Returns the lines to print. Opens a browser unless `print_only` or headless.
pub fn run(listen: &str, print_only: bool) -> String {
    let url = dashboard_url(listen);
    if print_only {
        return url;
    }
    let up = ureq::get(&format!("{url}health"))
        .timeout(Duration::from_secs(2))
        .call()
        .is_ok();
    if !up {
        return format!(
            "{url}\natr is not running at {url} — start it with `atr serve` or `atr service install`"
        );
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
            Ok(s) if s.success() => format!("opened {url}"),
            _ => format!("{url}\n(could not run {cmd}; open the URL yourself)"),
        },
        None => url,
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
    #[test]
    fn print_only_never_probes() {
        assert_eq!(super::run("127.0.0.1:7420", true), "http://127.0.0.1:7420/");
    }

    #[test]
    fn not_running_prints_hint() {
        // Grab a free port, then release it so nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let out = super::run(&format!("127.0.0.1:{port}"), false);
        assert!(
            out.starts_with(&format!("http://127.0.0.1:{port}/")),
            "{out}"
        );
        assert!(out.contains("not running"), "{out}");
    }

    #[test]
    fn serve_url_from_status_json() {
        let j = r#"{"TCP":{"443":{"HTTPS":true}},"Web":{"ai-stack.tail1.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:7420"}}}}}"#;
        assert_eq!(
            super::serve_url_from_json(j, "7420").as_deref(),
            Some("https://ai-stack.tail1.ts.net/")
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

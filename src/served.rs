//! What only the serving process knows, read by `atr status` (#252).
//!
//! `atr status` is its own short process: it opens the config and the state
//! db and builds the same snapshot `/status` serves. Most of that snapshot is
//! in the state db. The hub's placement view is not: which worker is free,
//! blocked or over its limits, and why an issue waits, are worked out on
//! every hub pass and kept in the memory of `atr serve`
//! (`hub::placement::Memo`, `hub::router::Memo`). The command's own copy of
//! those is empty, so `atr status` printed no `hub workers:` / `hub waiting:`
//! line while `/status`, the dashboard and the hub log all had the reason.
//!
//! On a hub the command now asks the serving process for its `/status` and
//! takes those parts from the answer. It reads nothing else from it: the rest
//! of the snapshot is the command's own, as before. When nothing answers, the
//! status text says so instead of leaving the lines out.
//!
//! Every `atr serve`, hub or not, also keeps its run counters in memory
//! (`run_metrics`, #557), so the command asks on every host for that one
//! field ([`overlay_runs`]).

use serde_json::{json, Value};
use std::time::Duration;

/// The `/status` fields that exist only in the memory of a hub's `atr serve`.
/// The run counters, which every `atr serve` keeps, are [`RUN_KEY`].
pub const KEYS: [&str; 3] = ["hub_placement", "hub_routing", "hub_versions"];

/// Long enough for a busy hub to build its `/status`; a hub that is not
/// running refuses the connection at once.
pub const TIMEOUT: Duration = Duration::from_secs(5);

/// The address this host reaches its own `atr serve` at: `listen`, with a
/// bind-everything host (`0.0.0.0`, `::`) turned into loopback.
pub fn local_addr(listen: &str) -> String {
    let l = listen.trim();
    let Some((host, port)) = l.rsplit_once(':') else {
        return l.to_string();
    };
    match host.trim_matches(|c| c == '[' || c == ']') {
        "" | "0.0.0.0" | "::" => format!("127.0.0.1:{port}"),
        _ => l.to_string(),
    }
}

/// GET `/status` from the `atr serve` of this config. Blocking. The error is
/// one short line for the status text.
pub fn fetch(listen: &str, timeout: Duration) -> Result<Value, String> {
    let url = format!("http://{}/status", local_addr(listen));
    let resp = crate::util::ureq_agent(timeout)
        .get(&url)
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(code, _) => format!("HTTP {code}"),
            ureq::Error::Transport(t) => {
                // `<url>: Connection Failed: Connect error: Connection refused`
                let text = t.to_string();
                text.strip_prefix(&format!("{url}: "))
                    .unwrap_or(&text)
                    .to_string()
            }
        })?;
    crate::util::read_json::<Value>(resp).map_err(|e| format!("its /status is not JSON ({e})"))
}

/// The `/status` field every `atr serve` keeps in memory: its run counters
/// and phase times (#557).
pub const RUN_KEY: &str = "run_metrics";

/// Put the served [`RUN_KEY`] into the command's own snapshot `v`, whose own
/// copy counts this short process (all zero). When the serving process did
/// not answer, or runs an older atr without it, it is marked `unread` with why.
pub fn overlay_runs(v: &mut Value, served: &Result<Value, String>, listen: &str) {
    v[RUN_KEY] = match served {
        Ok(live) => match live.get(RUN_KEY).filter(|x| !x.is_null()) {
            Some(x) => x.clone(),
            None => {
                json!({"unread": "the running atr serve does not send them; it runs an older atr"})
            }
        },
        Err(e) => json!({
            "unread": format!("atr serve does not answer on {}: {e}", local_addr(listen)),
        }),
    };
}

/// Put the served [`KEYS`] into the command's own snapshot `v`. `served` is
/// what [`fetch`] returned. When it failed, `hub_placement` is left empty and
/// marked `unread` with why, so the text and `--json` both say that the lines
/// are missing, not that nothing waits. `hub_versions` is marked `unread` too,
/// and also when the serving hub did not send it (an older atr): this
/// process's own view has no worker reads, so its summary would be wrong.
pub fn overlay(v: &mut Value, served: Result<Value, String>, listen: &str) {
    match served {
        Ok(live) => {
            for key in KEYS {
                if let Some(x) = live.get(key).filter(|x| !x.is_null()) {
                    v[key] = x.clone();
                }
            }
            if live.get("hub_versions").is_none_or(Value::is_null) {
                v["hub_versions"] = json!({
                    "unread": "the running hub does not send them; it runs an older atr",
                });
            }
        }
        Err(e) => {
            let why = format!("atr serve does not answer on {}: {e}", local_addr(listen));
            v["hub_placement"] = json!({"workers": [], "waiting": [], "unread": why});
            v["hub_versions"] = json!({"unread": why});
        }
    }
}

/// `atr status` lines for a `hub_placement` object: the `hub workers:` and
/// `hub waiting:` lines, or one line saying they could not be read.
pub fn hub_lines(hp: &Value) -> Vec<String> {
    match hp.get("unread").and_then(Value::as_str) {
        Some(why) => vec![format!("hub workers: unknown ({why})")],
        None => crate::hub::placement::status_lines(hp),
    }
}

/// Stand-ins for a serving `atr` in tests of this module and of `atr status`.
#[cfg(test)]
pub(crate) mod testing {
    use std::io::{Read, Write};

    /// A one-request HTTP server on a loopback port: answers `body` to the
    /// first request and returns the request line it got.
    pub(crate) fn serve_once(body: String) -> (String, std::thread::JoinHandle<String>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            // Read the whole request head before answering: a reply that
            // closes the socket with request bytes still unread makes the
            // kernel send a reset, and the client then sees "connection reset"
            // instead of the body (seen on macOS CI).
            let mut got = Vec::new();
            let mut buf = [0u8; 2048];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            let head = String::from_utf8_lossy(&got).to_string();
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            head.lines().next().unwrap_or_default().to_string()
        });
        (addr, h)
    }

    /// A loopback port nothing listens on.
    pub(crate) fn closed_port() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{closed_port, serve_once};
    use super::*;

    #[test]
    fn local_addr_turns_a_bind_all_host_into_loopback() {
        assert_eq!(local_addr("127.0.0.1:7420"), "127.0.0.1:7420");
        assert_eq!(local_addr("0.0.0.0:7420"), "127.0.0.1:7420");
        assert_eq!(local_addr("[::]:7421"), "127.0.0.1:7421");
        assert_eq!(local_addr(" 100.64.0.7:7420 "), "100.64.0.7:7420");
        assert_eq!(local_addr("[::1]:7420"), "[::1]:7420");
        assert_eq!(
            local_addr("mhost.example.ts.net:7420"),
            "mhost.example.ts.net:7420"
        );
    }

    #[test]
    fn fetch_reads_status_from_the_serving_process() {
        let (addr, h) =
            serve_once(r#"{"version":"x","hub_placement":{"workers":[],"waiting":[]}}"#.into());
        let v = fetch(&addr, Duration::from_secs(5)).unwrap();
        assert_eq!(v["version"], "x");
        assert_eq!(h.join().unwrap(), "GET /status HTTP/1.1");
    }

    #[test]
    fn fetch_says_why_in_one_line_when_nothing_answers() {
        let e = fetch(&closed_port(), Duration::from_secs(5)).unwrap_err();
        assert!(!e.contains('\n') && !e.contains("http://"), "{e}");
        assert!(e.to_lowercase().contains("refused"), "{e}");
        let (addr, h) = serve_once("not json".into());
        let e = fetch(&addr, Duration::from_secs(5)).unwrap_err();
        assert!(e.starts_with("its /status is not JSON"), "{e}");
        h.join().unwrap();
    }

    #[test]
    fn overlay_takes_only_the_served_hub_parts() {
        let mut v = json!({
            "version": "mine",
            "running": [],
            "hub_placement": {"workers": [], "waiting": []},
            "hub_routing": {"waiting": []},
        });
        let live = json!({
            "version": "theirs",
            "running": ["app-7"],
            "hub_placement": {
                "workers": [{"name": "w1", "state": "coding_busy", "reason": null}],
                "waiting": [{"issue": "acme/app#8",
                             "reason": "no worker under limits (w1: busy (coding))"}],
            },
            "hub_routing": {"waiting": [{"issue": "acme/app#8"}]},
        });
        overlay(&mut v, Ok(live.clone()), "127.0.0.1:7421");
        assert_eq!(v["hub_placement"], live["hub_placement"]);
        assert_eq!(v["hub_routing"], live["hub_routing"]);
        // Everything else stays the command's own.
        assert_eq!(v["version"], "mine");
        assert_eq!(v["running"], json!([]));
        assert_eq!(
            hub_lines(&v["hub_placement"]),
            [
                "hub workers: w1 coding_busy",
                "hub waiting: acme/app#8 — no worker under limits (w1: busy (coding))",
            ]
        );

        // The serving process's run counters replace the command's zeros,
        // hub or not (`overlay_runs`); an older serve without them, or none
        // answering, is marked unread.
        let mut mine = json!({"run_metrics": {"runs": {"started": 0}}});
        overlay_runs(
            &mut mine,
            &Ok(json!({"run_metrics": {"runs": {"started": 3}}})),
            "127.0.0.1:7421",
        );
        assert_eq!(mine["run_metrics"]["runs"]["started"], 3);
        overlay_runs(&mut mine, &Ok(json!({})), "127.0.0.1:7421");
        assert!(mine["run_metrics"]["unread"]
            .as_str()
            .is_some_and(|w| w.contains("older atr")));
        overlay_runs(&mut mine, &Err("refused".into()), "0.0.0.0:7421");
        assert_eq!(
            mine["run_metrics"]["unread"],
            "atr serve does not answer on 127.0.0.1:7421: refused"
        );

        // A serving process that is not a hub (older config still loaded)
        // sends null: the command's own, empty view stays.
        let mut mine = json!({"hub_placement": {"workers": [], "waiting": []}});
        overlay(
            &mut mine,
            Ok(json!({"hub_placement": null})),
            "127.0.0.1:7421",
        );
        assert_eq!(mine["hub_placement"], json!({"workers": [], "waiting": []}));
        assert!(hub_lines(&mine["hub_placement"]).is_empty());
        // A hub that does not send `hub_versions` (an older atr): the
        // release line says it is unknown, not this process's empty view.
        let mut mine = json!({"hub_versions": {"text": "all hosts on 0.1.82 · 2 unknown"}});
        overlay(
            &mut mine,
            Ok(json!({"hub_placement": {}})),
            "127.0.0.1:7421",
        );
        assert_eq!(
            crate::versions::status_line(&mine["hub_versions"]).unwrap(),
            "hub versions: unknown (the running hub does not send them; it runs an older atr)"
        );
        // A hub that sends it: taken as it is.
        let sent = crate::versions::summary("0.1.82", &[("w1".into(), "0.1.82".into())]);
        overlay(
            &mut mine,
            Ok(json!({"hub_versions": sent})),
            "127.0.0.1:7421",
        );
        assert_eq!(mine["hub_versions"], sent);
    }

    #[test]
    fn overlay_marks_the_lines_unread_when_the_service_does_not_answer() {
        let mut v = json!({"hub_placement": {"workers": [], "waiting": []}});
        overlay(&mut v, Err("Connection refused".into()), "0.0.0.0:7421");
        assert_eq!(
            v["hub_placement"]["unread"],
            "atr serve does not answer on 127.0.0.1:7421: Connection refused"
        );
        assert_eq!(v["hub_placement"]["waiting"], json!([]));
        assert_eq!(
            hub_lines(&v["hub_placement"]),
            [
                "hub workers: unknown (atr serve does not answer on 127.0.0.1:7421: \
              Connection refused)"
            ]
        );
    }
}

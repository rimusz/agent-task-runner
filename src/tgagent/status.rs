//! Compact live hub and swarm text. Built from `status_json` and the hub's
//! last `/status` poll. No shell and no extra remote call.

use crate::config::Config;
use crate::github_auth::redact_secrets;
use crate::hub::{view_for_at, Avail};
use crate::tgagent::memory;
use jiff::{SignedDuration, Timestamp};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Clone, Debug)]
pub struct PolledWorker {
    pub name: String,
    pub reachable: bool,
    pub healthy: bool,
    pub running: Vec<(String, String)>,
    pub runner_lock: String,
    pub capabilities: String,
    pub why: String,
    /// `13.1 of 48 GB available (27%)` (`13.1 GB available` from a worker that does not
    /// report its RAM); `None` when it reports no memory (#484).
    pub memory: Option<String>,
}

#[derive(Clone)]
struct Cache {
    at: Timestamp,
    workers: Vec<PolledWorker>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
/// Serialises cache writers with [`with_worker_cache_for_test`] so a test can
/// read a stable snapshot. Readers (`swarm`) take only `CACHE`.
static CACHE_OPS: Mutex<()> = Mutex::new(());

/// Record a poll the hub already made. No-op when the hub is off.
pub fn note_worker_poll(cfg: &Config, statuses: &HashMap<String, Option<Value>>) {
    if !cfg.hub.enabled {
        return;
    }
    let _ops = crate::util::lock_or_recover(&CACHE_OPS);
    let now = Timestamp::now();
    let mut workers = Vec::new();
    for w in cfg.workers.iter().filter(|w| w.enabled) {
        let st = statuses.get(&w.name).and_then(|s| s.as_ref());
        let view = view_for_at(w, st, &[], w.zone_hm(now, &cfg.display_timezone), Some(now));
        let (healthy, why) = match &view.avail {
            Avail::Blocked(why) => (false, why.clone()),
            _ => (true, String::new()),
        };
        workers.push(PolledWorker {
            name: w.name.clone(),
            reachable: st.is_some(),
            healthy,
            running: running_of(st),
            runner_lock: lock_line(w.runner_lock, st),
            capabilities: worker_caps(w, st),
            why,
            memory: worker_memory(st),
        });
    }
    *crate::util::lock_or_recover(&CACHE) = Some(Cache {
        at: Timestamp::now(),
        workers,
    });
}

/// The memory cell of a worker in `/hosts` (#484).
fn worker_memory(st: Option<&Value>) -> Option<String> {
    crate::hub::placement::compute_from_status(st?)?.memory_text()
}

fn running_of(st: Option<&Value>) -> Vec<(String, String)> {
    let Some(st) = st else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    if let Some(arr) = st.get("running").and_then(|v| v.as_array()) {
        for k in arr {
            if let Some(k) = k.as_str() {
                keys.push(k.to_string());
            }
        }
    }
    if let Some(tasks) = st.get("tasks").and_then(|v| v.as_array()) {
        for t in tasks {
            if t.get("status").and_then(|s| s.as_str()) == Some("running") {
                if let Some(k) = t.get("key").and_then(|k| k.as_str()) {
                    if !keys.iter().any(|r| r == k) {
                        keys.push(k.to_string());
                    }
                }
            }
        }
    }
    keys.into_iter()
        .map(|k| {
            let provider = st
                .get("tasks")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .find(|t| t.get("key").and_then(|x| x.as_str()) == Some(k.as_str()))
                })
                .and_then(|t| t.get("provider").and_then(|p| p.as_str()))
                .unwrap_or("-")
                .to_string();
            (k, provider)
        })
        .collect()
}

fn lock_line(honour: bool, st: Option<&Value>) -> String {
    if !honour {
        return "not honoured".into();
    }
    match st
        .and_then(|s| s.pointer("/runner_lock/held"))
        .and_then(|v| v.as_bool())
    {
        Some(true) => "held".into(),
        Some(false) => "free".into(),
        None => "unknown".into(),
    }
}

/// The capability cell of a worker in `/hosts`: `coding-only` for
/// `[[worker]] proof = false` (#466), else [`caps_line`].
fn worker_caps(w: &crate::hub_config::WorkerEntry, st: Option<&Value>) -> String {
    if w.proof {
        caps_line(&w.capabilities, st)
    } else {
        "coding-only".into()
    }
}

fn caps_line(caps: &[String], st: Option<&Value>) -> String {
    if caps.is_empty() {
        return "-".into();
    }
    caps.iter()
        .map(|c| {
            match st
                .and_then(|s| s.pointer(&format!("/capabilities/{c}")))
                .and_then(|v| v.as_bool())
            {
                Some(false) => format!("{c}:no"),
                _ => c.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[doc(hidden)]
pub fn set_worker_cache_for_test(at: Timestamp, workers: Vec<PolledWorker>) {
    let _ops = crate::util::lock_or_recover(&CACHE_OPS);
    *crate::util::lock_or_recover(&CACHE) = Some(Cache { at, workers });
}

#[doc(hidden)]
pub fn clear_worker_cache_for_test() {
    let _ops = crate::util::lock_or_recover(&CACHE_OPS);
    *crate::util::lock_or_recover(&CACHE) = None;
}

/// Hold the writer lock, install `workers`, run `f`, then restore the previous cache.
#[doc(hidden)]
pub fn with_worker_cache_for_test<R>(
    at: Timestamp,
    workers: Vec<PolledWorker>,
    f: impl FnOnce() -> R,
) -> R {
    let _ops = crate::util::lock_or_recover(&CACHE_OPS);
    let prev = crate::util::lock_or_recover(&CACHE).clone();
    *crate::util::lock_or_recover(&CACHE) = Some(Cache { at, workers });
    let out = f();
    *crate::util::lock_or_recover(&CACHE) = prev;
    out
}

pub fn fmt_utc_dubai(ts: Timestamp) -> String {
    let dubai = ts.checked_add(SignedDuration::from_hours(4)).unwrap_or(ts);
    format!(
        "{} UTC ({} Dubai)",
        ts.strftime("%Y-%m-%d %H:%M"),
        dubai.strftime("%H:%M")
    )
}

struct Swarm {
    hub: bool,
    note: String,
    workers: Vec<PolledWorker>,
}

fn swarm(cfg: &Config) -> Swarm {
    if !cfg.hub.enabled {
        return Swarm {
            hub: false,
            note: crate::hub_command::not_hub_here(cfg),
            workers: Vec::new(),
        };
    }
    let cache = crate::util::lock_or_recover(&CACHE).clone();
    let Some(c) = cache else {
        return Swarm {
            hub: true,
            note: "worker status not cached yet (no new remote call)".into(),
            workers: Vec::new(),
        };
    };
    let age = Timestamp::now().duration_since(c.at);
    let stale = age > SignedDuration::from_mins(5);
    let note = if stale {
        format!(
            "worker status cache is older than 5 min (last poll {})",
            fmt_utc_dubai(c.at)
        )
    } else {
        String::new()
    };
    Swarm {
        hub: true,
        note,
        workers: c.workers,
    }
}

fn recent(updated: &str, now: Timestamp) -> bool {
    let Some(t) = crate::rfc3339::parse(updated) else {
        return false;
    };
    let age = now.duration_since(t);
    age >= SignedDuration::ZERO && age <= SignedDuration::from_hours(24)
}

fn elapsed(started: &str, now: Timestamp) -> String {
    let Some(t) = crate::rfc3339::parse(started) else {
        return "-".into();
    };
    let secs = now.duration_since(t).as_secs().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn skip_key(key: &str) -> bool {
    crate::telegram::is_assistant_key(key) || crate::tui::is_tui_key(key)
}

/// Full `## atr status (live)` block, capped.
pub fn live_block(shared: &crate::app::Shared) -> String {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    if !cfg.telegram.agent.enabled {
        return String::new();
    }
    let text = redact_secrets(&format_full(shared));
    memory::truncate_end(&text, cfg.telegram.agent.status_inject_chars.max(1))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Human `/hosts` card as Telegram HTML: hub, the queue (done and failed in
/// the last 24 hours, the shared default window of #403), host load,
/// workers and providers. The robotic `enabled=true inflight 1/2 ok` text
/// stays in [`live_block`] for the LLM only.
pub fn hosts_html(shared: &crate::app::Shared) -> String {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let now = Timestamp::now();
    let since = crate::period::DEFAULT.since(now).unwrap_or(now);
    let mut out = format!("<b>🖥 Hosts &amp; Hub · {}</b>\n", esc(&fmt_utc_dubai(now)));
    let hub = if cfg.hub.enabled {
        "enabled".to_string()
    } else if cfg.hub_report.hub_url.trim().is_empty() {
        "off (this host is not a hub)".to_string()
    } else {
        format!(
            "in another process (this one reports to {})",
            cfg.hub_report.hub_url.trim()
        )
    };
    out.push_str(&format!("Hub: {}\n", esc(&hub)));
    // #418: the same release summary as the hub dashboard and `atr status`.
    let summary = cfg
        .hub
        .enabled
        .then(|| crate::hub::dash::host_versions(shared, &cfg));
    let link_hub = shared
        .status_json()
        .pointer("/hub_report/hub_version")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    for line in crate::versions::hosts_lines(summary.as_ref(), crate::VERSION, &link_hub) {
        out.push_str(&format!("{}\n", esc(&line)));
    }
    let (mut queued, mut running, mut done, mut failed) = (0usize, 0usize, 0usize, 0usize);
    let mut run_lines = Vec::new();
    let opens = shared.db.open_runs().unwrap_or_default();
    for t in shared.db.list_tasks().unwrap_or_default() {
        if skip_key(&t.key) {
            continue;
        }
        let is_today = crate::rfc3339::parse(&t.updated)
            .map(|u| u >= since)
            .unwrap_or(false);
        match t.status.as_str() {
            "queued" | "held" => queued += 1,
            "running" => {
                running += 1;
                let started = opens
                    .iter()
                    .find(|r| r.task_key == t.key)
                    .map(|r| r.started.as_str())
                    .unwrap_or("");
                run_lines.push(format!(
                    "• <code>{}</code> — {} · {}",
                    esc(&t.key),
                    esc(t.provider.as_deref().unwrap_or("-")),
                    elapsed(started, now)
                ));
            }
            "done" | "waiting" if is_today => done += 1,
            "failed" | "needs_attention" if is_today => failed += 1,
            _ => {}
        }
    }
    out.push_str(&format!(
        "Queue: {queued} queued · {running} running · {done} done · {failed} failed in the {}\n",
        crate::period::DEFAULT.phrase()
    ));
    let v = shared.status_json();
    if let Some(line) = v
        .pointer("/host/line")
        .and_then(|x| x.as_str())
        .filter(|l| !l.trim().is_empty())
    {
        out.push_str(&format!("{}\n", esc(line)));
    }
    if !run_lines.is_empty() {
        out.push_str("\n<b>Running</b>\n");
        out.push_str(&run_lines.join("\n"));
        out.push('\n');
    }
    let s = swarm(&cfg);
    if s.hub {
        out.push_str("\n<b>Workers</b>\n");
        if !s.note.is_empty() {
            out.push_str(&format!("<i>{}</i>\n", esc(&s.note)));
        }
        for w in &s.workers {
            let dot = if !w.reachable || !w.healthy {
                "🔴"
            } else if w.running.is_empty() {
                "🟢"
            } else {
                "🟡"
            };
            let reach = if !w.reachable {
                " · unreachable".to_string()
            } else if !w.healthy && !w.why.is_empty() {
                format!(" · {}", esc(&w.why))
            } else {
                String::new()
            };
            let memory = match &w.memory {
                Some(m) if w.reachable => format!(" · {}", esc(m)),
                _ => String::new(),
            };
            out.push_str(&format!(
                "{dot} {} · {} · lock {}{memory}{reach}\n",
                esc(&w.name),
                esc(&w.capabilities),
                esc(&w.runner_lock)
            ));
            if w.running.is_empty() {
                out.push_str("   idle\n");
            } else {
                let jobs: Vec<String> = w
                    .running
                    .iter()
                    .map(|(k, p)| format!("<code>{}</code> ({})", esc(k), esc(p)))
                    .collect();
                out.push_str(&format!("   running: {}\n", jobs.join(", ")));
            }
        }
    }
    out.push_str("\n<b>Providers</b>\n");
    let mut any = false;
    if let Some(arr) = v.get("providers").and_then(|p| p.as_array()) {
        for p in arr {
            any = true;
            let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("-");
            let enabled = p.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            let inflight = p.get("inflight").and_then(|x| x.as_u64()).unwrap_or(0);
            let max = p.get("max_parallel").and_then(|x| x.as_u64()).unwrap_or(0);
            let cooling = p.get("cooling").and_then(|x| x.as_bool()).unwrap_or(false);
            let limited = p.get("skip_new").and_then(|x| x.as_bool()).unwrap_or(false);
            let (dot, note) = if !enabled {
                ("🔴", " · off")
            } else if cooling {
                ("🟡", " · cooling")
            } else if limited {
                ("🟡", " · limited")
            } else {
                ("🟢", "")
            };
            out.push_str(&format!(
                "{dot} {} · {inflight}/{max} busy{note}\n",
                esc(name)
            ));
        }
    }
    if !any {
        out.push_str("(no providers)\n");
    }
    redact_secrets(&out)
}

fn header(cfg: &Config) -> String {
    format!("as of {}", fmt_utc_dubai(Timestamp::now()))
        .trim()
        .to_string()
        + &format!("\n({})", cfg.display_timezone.label)
}

fn format_full(shared: &crate::app::Shared) -> String {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    format!(
        "## atr status (live)\n{}\n{}\n{}",
        header(&cfg),
        queue_and_providers(shared),
        swarm_section(&cfg)
    )
}

fn queue_and_providers(shared: &crate::app::Shared) -> String {
    let now = Timestamp::now();
    let tasks = shared.db.list_tasks().unwrap_or_default();
    let mut queued = 0usize;
    let mut running = 0usize;
    let mut done = 0usize;
    let mut failed = 0usize;
    let mut attn = 0usize;
    let mut run_lines = Vec::new();
    let opens = shared.db.open_runs().unwrap_or_default();
    for t in &tasks {
        if skip_key(&t.key) {
            continue;
        }
        match t.status.as_str() {
            "queued" | "held" => queued += 1,
            "running" => {
                running += 1;
                let started = opens
                    .iter()
                    .find(|r| r.task_key == t.key)
                    .map(|r| r.started.as_str())
                    .unwrap_or("");
                let provider = t.provider.as_deref().unwrap_or("-");
                run_lines.push(format!("- {} {provider} {}", t.key, elapsed(started, now)));
            }
            "needs_attention" => attn += 1,
            "done" | "waiting" if recent(&t.updated, now) => done += 1,
            "failed" if recent(&t.updated, now) => failed += 1,
            _ => {}
        }
    }
    let v = shared.status_json();
    let mut providers = String::new();
    if let Some(arr) = v.get("providers").and_then(|p| p.as_array()) {
        for p in arr {
            let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("-");
            let enabled = p.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
            let inflight = p.get("inflight").and_then(|x| x.as_u64()).unwrap_or(0);
            let max = p.get("max_parallel").and_then(|x| x.as_u64()).unwrap_or(0);
            let cooling = p.get("cooling").and_then(|x| x.as_bool()).unwrap_or(false);
            let limited = p.get("skip_new").and_then(|x| x.as_bool()).unwrap_or(false);
            let flag = if cooling {
                "cooling"
            } else if limited {
                "limited"
            } else {
                "ok"
            };
            providers.push_str(&format!(
                "- {name}: enabled={enabled} inflight {inflight}/{max} {flag}\n"
            ));
        }
    }
    if providers.is_empty() {
        providers.push_str("(no providers)\n");
    }
    let runs = if run_lines.is_empty() {
        "(none)\n".into()
    } else {
        format!("{}\n", run_lines.join("\n"))
    };
    format!(
        "queue: {queued} queued, {running} running, {done} done / {failed} failed in the last 24h, {attn} needs_attention\n\
running:\n{runs}\
providers:\n{providers}"
    )
}

fn swarm_section(cfg: &Config) -> String {
    let s = swarm(cfg);
    let mut out = String::from("swarm:\n");
    if !s.note.is_empty() {
        out.push_str(&s.note);
        out.push('\n');
    }
    if !s.hub {
        return out;
    }
    if s.workers.is_empty() && s.note.is_empty() {
        out.push_str("(no workers)\n");
    }
    for w in &s.workers {
        let reach = if w.reachable {
            "reachable"
        } else {
            "unreachable"
        };
        let health = if w.healthy { "healthy" } else { "unhealthy" };
        let jobs = if w.running.is_empty() {
            "idle".into()
        } else {
            w.running
                .iter()
                .map(|(k, p)| format!("{k} ({p})"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let why = if w.why.is_empty() {
            String::new()
        } else {
            format!(" ({})", w.why)
        };
        out.push_str(&format!(
            "- {}: {reach}, {health}{why}, jobs {jobs}, runner_lock {}, caps {}\n",
            w.name, w.runner_lock, w.capabilities
        ));
    }
    out
}

#[cfg(test)]
mod caps_tests {
    /// #484: `13.1 of 48 GB available (27%)` from a worker that reports its RAM, the
    /// short form from one that does not, nothing without memory.
    #[test]
    fn worker_memory_says_free_of_total_or_the_short_form() {
        let st = |compute: serde_json::Value| serde_json::json!({"host": {"load": 1.0, "cores": 8, "compute": compute}});
        let full = st(serde_json::json!({"cores": 8, "load1": 1.0,
            "available_memory_mb": 13414, "total_memory_mb": 49152}));
        assert_eq!(
            super::worker_memory(Some(&full)).as_deref(),
            Some("13.1 of 48 GB available (27%)")
        );
        let old = st(serde_json::json!({"cores": 8, "load1": 1.0, "available_memory_mb": 10240}));
        assert_eq!(
            super::worker_memory(Some(&old)).as_deref(),
            Some("10.0 GB available")
        );
        let none = st(serde_json::json!({"cores": 8, "load1": 1.0}));
        assert_eq!(super::worker_memory(Some(&none)), None);
        assert_eq!(super::worker_memory(None), None);
    }

    #[test]
    fn hosts_says_coding_only_for_proof_false() {
        let cfg = crate::config::parse_config_toml(
            "[[provider]]\nname=\"c\"\nkind=\"claude\"\ncli=\"/bin/true\"\n\
             [[worker]]\nname=\"host-a\"\n[[worker]]\nname=\"host-b\"\nproof=false\n",
        )
        .unwrap();
        let st = serde_json::json!({"capabilities": {"ios": true, "android": false}});
        assert_eq!(
            super::worker_caps(&cfg.workers[0], Some(&st)),
            "ios,android:no"
        );
        assert_eq!(
            super::worker_caps(&cfg.workers[1], Some(&st)),
            "coding-only"
        );
    }
}

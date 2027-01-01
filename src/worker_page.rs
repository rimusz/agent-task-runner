//! The worker's own page (#242): one small read-only page at `/` of every
//! `atr serve --role worker`, for someone sitting at that machine.
//!
//! It says who the machine is, whether it is up or draining, its atr version,
//! load and memory, slot use, what it runs right now and when the hub last
//! heard from it. The queue, usage and logs are the hub dashboard's.
//!
//! The page is server-rendered HTML with no JSON route: without JavaScript
//! the full page still renders and provides a manual Refresh link. A small
//! inline script fetches `/?fragment=1` every 10 seconds to update the content
//! in place while the tab is visible (pausing on `visibilitychange`) instead
//! of reloading the whole document. [`build`] is pure (this process's
//! `/status`, the hub report state and a clock in, words out) and [`render`]
//! only escapes and lays out, so the wording is tested without a network.
//! `dashboard::page` serves it to local requests only.

use crate::app::Shared;
use crate::hub::dash::{clip, http_url, key_lane, span_text, When};
use crate::hub_report::Link;
use crate::tz::DisplayTz;
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use jiff::Timestamp;
use serde_json::Value;
use std::sync::Arc;

/// Seconds between in-place updates of the page while the tab is visible.
const REFRESH_SECS: u32 = 10;
/// Running tasks listed; the rest is a count.
const RUNNING_CAP: usize = 5;

pub struct Input<'a> {
    pub now: Timestamp,
    pub tz: &'a DisplayTz,
    /// What `hostname` prints on this machine.
    pub host: &'a str,
    /// This process's `/status` (secret values already blanked).
    pub status: &'a Value,
    /// Where this worker reports and how the last report went. `None` when
    /// it reports to no hub.
    pub link: Option<&'a Link>,
    /// `[hub_report] heartbeat_interval`, to tell a late heartbeat.
    pub interval_secs: u64,
    /// When this `atr serve` started.
    pub started: Option<Timestamp>,
    /// `[dashboard] worker_page = true`: the full page answers at `/machine`.
    pub full_page: bool,
}

/// A line with how it should look: `ok`, `info`, `warn`, `fail` or `muted`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub level: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub title: String,
    /// `app #7 · iOS`; empty when the title already says it.
    pub what: String,
    /// `12 min`; empty when the start is not known.
    pub since: String,
    /// The issue or pull request, when there is one.
    pub url: String,
}

/// Everything the page says, already in words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The name the hub knows this worker by, else the computer's name.
    pub name: String,
    /// `Up`, `Draining`, `Paused`, `Busy` or `Needs attention`.
    pub word: &'static str,
    pub level: &'static str,
    pub note: String,
    pub as_of: String,
    /// Label and value, in page order.
    pub facts: Vec<(&'static str, String)>,
    pub heartbeat: Line,
    /// The error of the last report when it failed, else empty.
    pub heartbeat_why: String,
    pub running: Vec<Running>,
    /// Running tasks beyond the ones listed.
    pub more_running: usize,
    /// Tasks that have not started yet. A count: the queue is the hub's.
    pub waiting: usize,
    /// Tasks someone put on hold.
    pub held: usize,
    pub full_page: bool,
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A chat turn (Telegram, Slack, the TUI): it holds a slot but is not a task.
fn is_chat(key: &str) -> bool {
    crate::telegram::is_assistant_key(key) || key.starts_with("cli-")
}

fn load_text(st: &Value) -> Option<String> {
    let c = crate::hub::placement::compute_from_status(st)?;
    let load = c.load_milli as f64 / 1000.0;
    let pct = (load / c.cores.max(1) as f64 * 100.0).round() as i64;
    Some(format!(
        "{pct}% ({load:.1} on {})",
        plural(c.cores as usize, "core", "cores")
    ))
}

fn memory_text(st: &Value) -> Option<String> {
    // The same words as hub cards, `/hosts` and `atr status`.
    let c = crate::hub::placement::compute_from_status(st)?;
    Some(crate::host::memory_free_text(c.available_mb?, c.total_mb))
}

/// `1 of 4 in use (coding 1 of 2, testing 0 of 1); research 0 of 3`. The
/// total is coding plus testing; research has a limit of its own.
fn slots_text(st: &Value, running: usize) -> String {
    let pair = |key: &str| -> Option<(u64, u64)> {
        let o = st.pointer(&format!("/host/slots/{key}"))?;
        Some((o.get("inflight")?.as_u64()?, o.get("max")?.as_u64()?))
    };
    let kind = |k: &str| -> Option<String> {
        let (used, max) = pair(k)?;
        (max > 0).then(|| format!("{k} {used} of {max}"))
    };
    let heavy: Vec<String> = ["coding", "testing"]
        .iter()
        .filter_map(|k| kind(k))
        .collect();
    let mut text = match pair("total") {
        Some((used, max)) if max > 0 => {
            let mut t = format!("{used} of {max} in use");
            if !heavy.is_empty() {
                t.push_str(&format!(" ({})", heavy.join(", ")));
            }
            t
        }
        _ if !heavy.is_empty() => format!("in use: {}", heavy.join(", ")),
        _ => String::new(),
    };
    // Research without a limit still shows while some runs, so the line never
    // reads "0 in use" beside a running task.
    let research = match pair("research") {
        Some((used, max)) if max > 0 => Some(format!("research {used} of {max}")),
        Some((used, _)) if used > 0 => Some(format!("research {used}")),
        _ => None,
    };
    if let Some(research) = research {
        if !text.is_empty() {
            text.push_str("; ");
        }
        text.push_str(&research);
    }
    if text.is_empty() {
        format!("{running} in use, no limit set")
    } else {
        text
    }
}

fn heartbeat(i: &Input<'_>, when: &When<'_>) -> Line {
    let Some(link) = i.link else {
        return Line {
            text: "this machine does not report to a hub".into(),
            level: "muted",
        };
    };
    let last = crate::rfc3339::parse(&link.last_ok);
    let at = |t: Timestamp| format!("{}, at {}", when.ago(t), when.stamp(t));
    if !link.last_error.is_empty() {
        return Line {
            text: match last {
                Some(t) => format!("the hub is not answering; it last answered {}", at(t)),
                None => "the hub has not answered yet".to_string(),
            },
            level: "fail",
        };
    }
    match last {
        None => Line {
            text: "nothing sent yet".into(),
            level: "muted",
        },
        Some(t)
            if when.secs_since(t) as u64
                > crate::hub_report::stale_after(i.interval_secs as i64) =>
        {
            Line {
                text: format!("late: {}", at(t)),
                level: "warn",
            }
        }
        Some(t) => Line {
            text: at(t),
            level: "ok",
        },
    }
}

pub fn build(i: &Input<'_>) -> View {
    let when = When {
        tz: i.tz,
        now: i.now,
    };
    let st = i.status;
    let groups = crate::status::groups_view(st);
    let items = |bucket: &str| -> Vec<Value> {
        groups
            .get(bucket)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let mut running: Vec<Running> = items("running")
        .iter()
        .filter(|t| !s(t, "key").is_empty())
        .map(|t| {
            let key = s(t, "key");
            let issue = t.get("issue").and_then(Value::as_i64).filter(|n| *n > 0);
            let repo = s(t, "repo");
            let mut what = match issue {
                Some(n) if !repo.is_empty() => format!("{repo} #{n}"),
                Some(n) => format!("#{n}"),
                None => repo.to_string(),
            };
            let lane = key_lane(key);
            if !lane.is_empty() {
                what = format!("{what} · {lane}")
                    .trim_start_matches(" · ")
                    .to_string();
            }
            let title = clip(s(t, "title"), 110);
            // No title: an issue reads as `repo #N`, a chat turn as that, and
            // anything else has only the name its owner gave it.
            let (title, what) = if !title.is_empty() {
                (title, what)
            } else if is_chat(key) {
                ("A chat session".to_string(), String::new())
            } else if issue.is_some() {
                (what, String::new())
            } else {
                (key.to_string(), what)
            };
            Running {
                title,
                what,
                since: t
                    .get("elapsed_s")
                    .and_then(Value::as_i64)
                    .map(span_text)
                    .unwrap_or_default(),
                url: http_url(s(t, "pr_url"))
                    .or_else(|| http_url(s(t, "issue_url")))
                    .unwrap_or("")
                    .to_string(),
            }
        })
        .collect();
    let running_total = running.len();
    running.truncate(RUNNING_CAP);
    let not_started: Vec<Value> = items("waiting")
        .into_iter()
        .filter(|t| !is_chat(s(t, "key")))
        .collect();
    let held = not_started
        .iter()
        .filter(|t| s(t, "status") == "held")
        .count();
    let waiting = not_started.len() - held;

    let host_wait = st
        .pointer("/host/waiting")
        .and_then(Value::as_str)
        .is_some_and(|w| !w.trim().is_empty());
    let (word, level, note): (&'static str, &'static str, &str) =
        if i.link.and_then(|l| l.drain) == Some(true) {
            (
                "Draining",
                "info",
                "finishing its work; the hub gives it nothing new",
            )
        } else if st.pointer("/github_auth/level").and_then(Value::as_str) == Some("fail") {
            (
                "Needs attention",
                "warn",
                "GitHub sign-in is failing on this machine",
            )
        } else if st.pointer("/github_intake/state").and_then(Value::as_str) == Some("off") {
            // The hub dashboard's words; without a hub only the fact.
            (
                "Limited",
                "info",
                if i.link.is_some() {
                    "GitHub intake is off on this machine, so the hub cannot hand it work"
                } else {
                    "GitHub intake is off on this machine, so labelled issues are not picked up"
                },
            )
        } else if st.get("intake_paused").and_then(Value::as_bool) == Some(true) {
            ("Paused", "info", "new work is paused on this machine")
        } else if host_wait {
            (
                "Busy",
                "ok",
                "under heavy load; new work waits until it calms down",
            )
        } else if running_total > 0 {
            ("Up", "ok", "working")
        } else {
            ("Up", "ok", "idle")
        };

    let name = i
        .link
        .map(|l| l.worker.trim())
        .filter(|n| !n.is_empty())
        .unwrap_or(i.host)
        .to_string();
    let mut facts: Vec<(&'static str, String)> = Vec::new();
    if name != i.host {
        facts.push(("Computer", i.host.to_string()));
    }
    facts.push(("atr version", s(st, "version").to_string()));
    if let Some(t) = i.started {
        facts.push((
            "Running since",
            format!("{}, {}", when.stamp(t), when.ago(t)),
        ));
    }
    facts.push(("Load", load_text(st).unwrap_or_else(|| "not known".into())));
    facts.push((
        "Memory",
        memory_text(st).unwrap_or_else(|| "not known".into()),
    ));
    facts.push(("Slots", slots_text(st, running_total)));
    if let Some(hub) = i
        .link
        .map(|l| l.target.trim_end_matches(crate::hub_report::ROUTE))
        .filter(|t| !t.is_empty())
    {
        facts.push(("Its hub", hub.to_string()));
    }
    if let Some(l) = i.link.filter(|l| !l.hub_version.trim().is_empty()) {
        let release = l.hub_version.split_whitespace().next().unwrap_or("");
        facts.push((
            "Hub's atr version",
            match crate::hub::dash::version_skew(s(st, "version"), &l.hub_version) {
                Some(k) => format!("{release} (this one is {})", k.word()),
                None => release.to_string(),
            },
        ));
    }
    View {
        name,
        word,
        level,
        note: note.to_string(),
        as_of: when.stamp(i.now),
        facts,
        heartbeat: heartbeat(i, &when),
        heartbeat_why: i.link.map(|l| clip(&l.last_error, 200)).unwrap_or_default(),
        more_running: running_total - running.len(),
        running,
        waiting,
        held,
        full_page: i.full_page,
    }
}

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const STYLE: &str = r#":root{color-scheme:light dark;--page:#f9f9f7;--surface:#fcfcfb;--ink:#0b0b0b;--ink-2:#52514e;--muted:#6f6d68;--border:rgba(11,11,11,.10);--good:#0ca30c;--info:#2a78d6;--warning:#b47b00;--critical:#d03b3b}
@media (prefers-color-scheme:dark){:root{--page:#0d0d0d;--surface:#1a1a19;--ink:#f0efec;--ink-2:#c3c2b7;--muted:#9a9892;--border:rgba(255,255,255,.10);--info:#3987e5;--warning:#fab219}}
*{box-sizing:border-box}
body{margin:0;background:var(--page);color:var(--ink);font:15px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif}
a{color:inherit;text-underline-offset:2px}
.page{max-width:680px;margin:0 auto;padding:16px 16px 40px}
h1{font-size:1.3rem;font-weight:650;margin:0}
h2{font-size:1rem;font-weight:650;margin:24px 0 8px}
.top{display:flex;flex-wrap:wrap;align-items:baseline;gap:6px 12px;margin:0 0 4px}
.pill{font-weight:650;border-radius:999px;padding:2px 12px;border:1px solid currentColor}
.note,.when,.foot{color:var(--ink-2)}
.ok{color:var(--good)}.info{color:var(--info)}.warn{color:var(--warning)}.fail{color:var(--critical)}.muted{color:var(--muted)}
.when,.foot{font-size:.9rem}
.card{background:var(--surface);border:1px solid var(--border);border-radius:10px;padding:6px 16px;margin:12px 0 0}
dl{margin:0}
.row{display:flex;flex-wrap:wrap;gap:2px 16px;padding:8px 0;border-top:1px solid var(--border)}
.row:first-child{border-top:0}
dt{flex:0 0 190px;color:var(--ink-2)}
dd{flex:1 1 240px;margin:0;overflow-wrap:anywhere}
ul{list-style:none;margin:0;padding:0}
li{padding:8px 0;border-top:1px solid var(--border)}
li:first-child{border-top:0}
.sub{color:var(--ink-2);font-size:.9rem}"#;

/// The inner HTML fragment replaced in place by `GET /?fragment=1`, and also
/// embedded directly into [`render`] so the page renders in full without JS.
pub fn render_fragment(v: &View) -> String {
    let mut h = String::with_capacity(3072);
    h.push_str(&format!(
        "<div data-title=\"atr worker {}\">\n<div class=\"top\">\n",
        esc(&v.name)
    ));
    h.push_str(&format!("<h1>{}</h1>\n", esc(&v.name)));
    h.push_str(&format!(
        "<span class=\"pill {}\">{}</span>\n<span class=\"note\">{}</span>\n</div>\n",
        v.level,
        esc(v.word),
        esc(&v.note)
    ));
    h.push_str(&format!(
        "<p class=\"when\">As of {}. <span class=\"auto-note\">Updates every {REFRESH_SECS} seconds while visible.</span> <a href=\"./\">Refresh</a></p>\n",
        esc(&v.as_of)
    ));

    h.push_str("<div class=\"card\"><dl>\n");
    let mut row = |label: &str, value: &str, level: &str| {
        let class = if level.is_empty() {
            String::new()
        } else {
            format!(" class=\"{level}\"")
        };
        h.push_str(&format!(
            "<div class=\"row\"><dt>{}</dt><dd{class}>{}</dd></div>\n",
            esc(label),
            esc(value)
        ));
    };
    for (label, value) in &v.facts {
        row(label, value, "");
    }
    row(
        "Last heartbeat to the hub",
        &v.heartbeat.text,
        v.heartbeat.level,
    );
    if !v.heartbeat_why.is_empty() {
        row("Why the last report failed", &v.heartbeat_why, "muted");
    }
    h.push_str("</dl></div>\n");

    h.push_str("<h2>Running now</h2>\n<div class=\"card\">\n");
    if v.running.is_empty() {
        h.push_str("<ul><li class=\"sub\">Nothing is running.</li></ul>\n");
    } else {
        h.push_str("<ul>\n");
        for r in &v.running {
            let title = if r.url.is_empty() {
                esc(&r.title)
            } else {
                format!(
                    "<a href=\"{}\" rel=\"noreferrer noopener\">{}</a>",
                    esc(&r.url),
                    esc(&r.title)
                )
            };
            let mut sub: Vec<String> = Vec::new();
            if !r.what.is_empty() {
                sub.push(esc(&r.what));
            }
            if !r.since.is_empty() {
                sub.push(format!("for {}", esc(&r.since)));
            }
            h.push_str(&format!("<li>{title}"));
            if !sub.is_empty() {
                h.push_str(&format!("<div class=\"sub\">{}</div>", sub.join(" · ")));
            }
            h.push_str("</li>\n");
        }
        if v.more_running > 0 {
            h.push_str(&format!(
                "<li class=\"sub\">and {} more</li>\n",
                v.more_running
            ));
        }
        h.push_str("</ul>\n");
    }
    h.push_str("</div>\n");
    let mut counts: Vec<String> = Vec::new();
    if v.waiting > 0 {
        counts.push(format!(
            "{} to start",
            plural(v.waiting, "task is waiting", "tasks are waiting")
        ));
    }
    if v.held > 0 {
        counts.push(plural(v.held, "task is on hold", "tasks are on hold"));
    }
    if !counts.is_empty() {
        h.push_str(&format!(
            "<p class=\"note\">{}.</p>\n",
            esc(&counts.join("; "))
        ));
    }

    h.push_str("<p class=\"foot\">This page answers on this machine only. The queue, usage and logs are on the hub dashboard.");
    if v.full_page {
        h.push_str(" <a href=\"/machine\">This machine's full page</a>");
    }
    h.push_str("</p>\n</div>\n");
    h
}

/// The full page as HTML. Every value is escaped; a small inline script
/// updates `#content` in place while visible instead of reloading the page.
pub fn render(v: &View) -> String {
    let mut h = String::with_capacity(4096);
    h.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    h.push_str("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    h.push_str(&format!("<title>atr worker {}</title>\n", esc(&v.name)));
    h.push_str(&format!("<style>\n{STYLE}\n</style>\n"));
    h.push_str("<noscript><style>.auto-note{display:none}</style></noscript>\n</head>\n<body>\n");
    h.push_str("<div class=\"page\">\n<p id=\"err\" class=\"when fail\" role=\"status\" hidden></p>\n<noscript><p class=\"when\">JavaScript is off; use <a href=\"./\">Refresh</a> to update.</p></noscript>\n<div id=\"content\">\n");
    h.push_str(&render_fragment(v));
    h.push_str("</div>\n</div>\n");
    h.push_str(&crate::dashboard::fragment_refresh_script(REFRESH_SECS));
    h.push_str("</body>\n</html>\n");
    h
}

fn hostname() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(crate::selfheal::hostname)
}

fn view_for(shared: &Shared, full_page: bool) -> View {
    let cfg = shared.config.snapshot();
    // The same blanking `/status` gets, before anything is laid out.
    let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config.path));
    let raw = crate::dashboard::redact_secret_values(&shared.status_json().to_string(), &secrets);
    let status: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let link = crate::hub_report::delivery(&cfg, &shared.db);
    build(&Input {
        now: Timestamp::now(),
        tz: &cfg.display_timezone,
        host: hostname(),
        status: &status,
        link: link.as_ref(),
        interval_secs: cfg.hub_report.heartbeat_interval.as_secs(),
        started: crate::dashboard::started(),
        full_page,
    })
}

/// The page for this process, as HTML.
pub fn html(shared: &Shared, full_page: bool) -> String {
    render(&view_for(shared, full_page))
}

/// The inner fragment for this process (`GET /?fragment=1`).
pub fn fragment_html(shared: &Shared, full_page: bool) -> String {
    render_fragment(&view_for(shared, full_page))
}

/// `GET /` on a worker, for a request made on the machine itself.
pub async fn response(shared: Arc<Shared>, full_page: bool, fragment: bool) -> Response {
    // State db reads and host sampling are blocking work.
    match tokio::task::spawn_blocking(move || {
        if fragment {
            fragment_html(&shared, full_page)
        } else {
            html(&shared, full_page)
        }
    })
    .await
    {
        Ok(page) if fragment => (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::X_FRAME_OPTIONS, "DENY"),
                (header::REFERRER_POLICY, "no-referrer"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; frame-ancestors 'none'",
                ),
                (crate::dashboard::FRAGMENT_HEADER, "1"),
            ],
            Html(page),
        )
            .into_response(),
        Ok(page) => (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                (header::X_FRAME_OPTIONS, "DENY"),
                (header::REFERRER_POLICY, "no-referrer"),
                (
                    header::CONTENT_SECURITY_POLICY,
                    "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'",
                ),
            ],
            Html(page),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("worker page: {e}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests;

//! The hub dashboard: one page for every worker, built from each worker's
//! `/status`. Read-only.
//!
//! [`build`] is pure (config, the last read per worker, the hub's lane rows and
//! events in, one JSON model out) so the wording and the grouping are tested
//! without a network. [`Cache`] holds the last read per worker; the "last
//! heartbeat" on a card is the last time that worker's `/status` answered.

use super::placement::compute_from_status;
use super::policy::{view_for, Avail};
use crate::app::Shared;
use crate::config::Config;
use crate::db::{HubEvent, HubLane, HubWorkerSample};
use crate::hub_config::WorkerEntry;
use crate::status::Bucket;
use crate::tz::DisplayTz;
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PAGE: &str = include_str!("../hub_dashboard.html");
/// A worker read older than this is fetched again when the page asks.
pub const REFRESH: Duration = Duration::from_secs(10);
/// Per-worker timeout for a page-driven read (the hub loop keeps its own).
const FETCH_TIMEOUT: Duration = Duration::from_secs(4);
/// Failed tasks and hub events older than this leave the main view.
const RECENT_HOURS: i64 = 24;
/// Rows shown per group; the rest is a count.
const GROUP_CAP: usize = 40;
const LOG_LINES: usize = 40;
/// Issues named in the "cannot be taken" problem line; the rest are counted.
const UNTAKEN_NAMED: usize = 3;

/// The last `/status` read of one worker.
#[derive(Debug, Clone, Default)]
pub struct Snap {
    /// The worker's `/status`; `None` when the last read failed.
    pub status: Option<Value>,
    /// Last read that answered: the heartbeat.
    pub ok_at: Option<Timestamp>,
    pub tried_at: Option<Timestamp>,
    pub error: String,
}

/// Last read per worker name. One per process (`Shared::hub_view`).
#[derive(Default)]
pub struct Cache {
    snaps: Mutex<HashMap<String, Snap>>,
    /// One page-driven refresh at a time; others use what is cached.
    refreshing: Mutex<()>,
}

impl Cache {
    /// Record a read. A failure keeps the last heartbeat time.
    pub fn note(&self, worker: &str, res: Result<&Value, &str>, at: Timestamp) {
        let mut m = crate::util::lock_or_recover(&self.snaps);
        let s = m.entry(worker.to_string()).or_default();
        s.tried_at = Some(at);
        match res {
            Ok(v) => {
                s.status = Some(v.clone());
                s.ok_at = Some(at);
                s.error.clear();
            }
            Err(e) => {
                s.status = None;
                s.error = e.to_string();
            }
        }
    }

    pub fn snapshot(&self) -> HashMap<String, Snap> {
        crate::util::lock_or_recover(&self.snaps).clone()
    }
}

/// Read every enabled worker whose last read is older than `max_age`, in
/// parallel. Blocking. A second caller returns at once and uses the cache.
pub fn refresh(shared: &Arc<Shared>, cfg: &Config, max_age: Duration) {
    let Ok(_one) = shared.hub_view.refreshing.try_lock() else {
        return;
    };
    let now = Timestamp::now();
    let seen = shared.hub_view.snapshot();
    let due: Vec<&WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled)
        .filter(|w| {
            seen.get(&w.name)
                .and_then(|s| s.tried_at)
                .is_none_or(|t| (now - t).as_secs() >= max_age.as_secs() as i64)
        })
        .collect();
    std::thread::scope(|scope| {
        for w in due {
            scope.spawn(move || {
                let _ = super::io::fetch_worker(shared, w, FETCH_TIMEOUT);
            });
        }
    });
}

pub async fn page() -> Response {
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
            ),
        ],
        Html(PAGE),
    )
        .into_response()
}

pub async fn json_response(shared: Arc<Shared>) -> Response {
    // The local worker's meters (remote workers refresh theirs on `/status`).
    crate::plan_usage::refresh_in_background(shared.clone());
    let built = tokio::task::spawn_blocking(move || {
        let cfg = crate::util::read_or_recover(&shared.config).clone();
        refresh(&shared, &cfg, REFRESH);
        let v = snapshot(&shared, &cfg);
        // Remote workers redact their own `/status`; the local worker's is raw.
        let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config_path));
        crate::dashboard::redact_secret_values(&v.to_string(), &secrets)
    })
    .await;
    match built {
        Ok(body) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("hub dashboard: {e}")})),
        )
            .into_response(),
    }
}

/// The model for this process: cached worker reads plus the hub's own rows.
pub fn snapshot(shared: &Shared, cfg: &Config) -> Value {
    let snaps = shared.hub_view.snapshot();
    let lanes = shared.db.hub_all_lanes().unwrap_or_default();
    let events = shared.db.hub_recent_events(50).unwrap_or_default();
    let now = Timestamp::now();
    let mut samples: HashMap<String, Vec<HubWorkerSample>> = HashMap::new();
    let since = crate::rfc3339::secs(now - jiff::SignedDuration::from_secs(SERIES_HOURS * 3600));
    for x in shared
        .db
        .hub_worker_samples_since(&since)
        .unwrap_or_default()
    {
        samples.entry(x.worker.clone()).or_default().push(x);
    }
    let placement = super::placement::status_json();
    let waiting: Vec<(String, String)> = placement
        .get("waiting")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some((
                w.get("issue")?.as_str()?.to_string(),
                w.get("reason")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let mut v = build(&Input {
        cfg,
        now,
        samples: &samples,
        snaps: &snaps,
        lanes: &lanes,
        events: &events,
        waiting: &waiting,
        intake_paused: shared
            .intake_paused
            .load(std::sync::atomic::Ordering::Relaxed),
    });
    v["version"] = json!(crate::VERSION);
    let secrets = crate::dashboard::collect_secrets_with_path(cfg, Some(&shared.config_path));
    let mut logs = crate::dashboard::tail_logs(cfg, &secrets);
    if logs.len() > LOG_LINES {
        logs.drain(..logs.len() - LOG_LINES);
    }
    v["logs"] = json!(logs);
    v
}

pub struct Input<'a> {
    pub cfg: &'a Config,
    pub now: Timestamp,
    pub snaps: &'a HashMap<String, Snap>,
    pub lanes: &'a [HubLane],
    pub events: &'a [HubEvent],
    /// Issues the hub could not place: (`owner/repo#N`, reason).
    pub waiting: &'a [(String, String)],
    pub intake_paused: bool,
    /// Load/memory samples of the last 24 h, per worker, oldest first.
    pub samples: &'a HashMap<String, Vec<HubWorkerSample>>,
}

/// How long `hub_worker_samples` rows are kept.
pub const SAMPLE_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// The window the cards draw.
const SERIES_HOURS: i64 = 24;
/// Points drawn per card at most.
const SERIES_POINTS: usize = 144;

/// One load/memory reading from a worker `/status`; `None` when it reports
/// no load.
pub fn worker_sample(worker: &str, st: &Value, at: Timestamp) -> Option<HubWorkerSample> {
    let c = compute_from_status(st)?;
    let cores = c.cores.max(1) as f64;
    let load = (c.load_milli as f64 / 1000.0 / cores * 1000.0).round() / 1000.0;
    let mem_free_pct = match (c.available_mb, c.total_mb) {
        (Some(a), Some(t)) if t > 0 => Some((a as f64 / t as f64 * 1000.0).round() / 10.0),
        _ => None,
    };
    let slots: serde_json::Map<String, Value> = ["coding", "testing", "research", "total"]
        .iter()
        .filter_map(|k| {
            let o = st.pointer(&format!("/host/slots/{k}"))?;
            Some((
                k.to_string(),
                json!([o.get("inflight")?.as_u64()?, o.get("max")?.as_u64()?]),
            ))
        })
        .collect();
    Some(HubWorkerSample {
        worker: worker.to_string(),
        at: crate::rfc3339::secs(at),
        load_per_core: load,
        mem_avail_mb: c.available_mb.map(|m| m as i64),
        mem_free_pct,
        slots_json: if slots.is_empty() {
            String::new()
        } else {
            Value::Object(slots).to_string()
        },
    })
}

/// What a card draws: the last 24 h of load per core and memory free, at
/// most `SERIES_POINTS` points (bucket averages), with the `max_load` gate.
/// `Null` with fewer than two samples.
pub fn card_series(samples: &[HubWorkerSample], now: Timestamp, max_load: Option<f64>) -> Value {
    let from = now.as_second() - SERIES_HOURS * 3600;
    let pts: Vec<(i64, &HubWorkerSample)> = samples
        .iter()
        .filter_map(|s| Some((crate::rfc3339::parse(&s.at)?.as_second(), s)))
        .filter(|(t, _)| *t >= from && *t <= now.as_second())
        .collect();
    if pts.len() < 2 {
        return Value::Null;
    }
    let bucket = (SERIES_HOURS * 3600) / SERIES_POINTS as i64;
    let mut out: Vec<(i64, f64)> = Vec::new(); // (bucket, load sum)
    let mut counts: Vec<(usize, usize, f64)> = Vec::new(); // (n, mem n, mem sum)
    for (t, s) in &pts {
        let b = (t - from) / bucket;
        if out.last().map(|o| o.0) != Some(b) {
            out.push((b, 0.0));
            counts.push((0, 0, 0.0));
        }
        let (o, c) = (out.last_mut().unwrap(), counts.last_mut().unwrap());
        o.1 += s.load_per_core;
        c.0 += 1;
        if let Some(m) = s.mem_free_pct {
            c.1 += 1;
            c.2 += m;
        }
    }
    let load: Vec<Value> = out
        .iter()
        .zip(&counts)
        .map(|(o, c)| {
            json!([
                from + o.0 * bucket,
                (o.1 / c.0 as f64 * 100.0).round() / 100.0
            ])
        })
        .collect();
    let memory: Vec<Value> = out
        .iter()
        .zip(&counts)
        .filter(|(_, c)| c.1 > 0)
        .map(|(o, c)| {
            json!([
                from + o.0 * bucket,
                (c.2 / c.1 as f64 * 10.0).round() / 10.0
            ])
        })
        .collect();
    json!({
        "from": from,
        "to": now.as_second(),
        "load": load,
        "memory": memory,
        "max_load": max_load,
    })
}

// ------------------------------------------------------------------ time

/// Times as the pages show them. Shared with the worker's own page
/// (`crate::worker_page`), so both read the same.
pub(crate) struct When<'a> {
    pub(crate) tz: &'a DisplayTz,
    pub(crate) now: Timestamp,
}

/// `Asia/Dubai` -> `Dubai`; `None` for UTC (nothing to add in brackets).
fn place_name(label: &str) -> Option<String> {
    let l = label.trim();
    if l.is_empty() || matches!(l.to_ascii_uppercase().as_str(), "UTC" | "ETC/UTC" | "Z") {
        return None;
    }
    Some(l.rsplit('/').next().unwrap_or(l).replace('_', " "))
}

/// `45 s`, `12 min`, `2 h 5 min`, `3 d 4 h`.
pub fn span_text(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else if s < 86_400 {
        let (h, m) = (s / 3600, (s % 3600) / 60);
        if m == 0 {
            format!("{h} h")
        } else {
            format!("{h} h {m} min")
        }
    } else {
        let (d, h) = (s / 86_400, (s % 86_400) / 3600);
        if h == 0 {
            format!("{d} d")
        } else {
            format!("{d} d {h} h")
        }
    }
}

impl When<'_> {
    /// `11:05 UTC (15:05 Dubai)`; the UTC date goes in front when it is not today.
    pub(crate) fn stamp(&self, t: Timestamp) -> String {
        let utc = t.to_zoned_datetime(jiff::tz::TimeZone::UTC);
        let today = self.now.to_zoned_datetime(jiff::tz::TimeZone::UTC);
        let date = if utc.date() == today.date() {
            String::new()
        } else {
            format!("{} {} ", utc.strftime("%b"), utc.day())
        };
        let mut s = format!("{date}{:02}:{:02} UTC", utc.hour(), utc.minute());
        if let Some(place) = place_name(&self.tz.label) {
            let (h, m) = self.tz.hm(t);
            s.push_str(&format!(" ({h:02}:{m:02} {place})"));
        }
        s
    }

    pub(crate) fn secs_since(&self, t: Timestamp) -> i64 {
        (self.now - t).as_secs().max(0)
    }

    pub(crate) fn ago(&self, t: Timestamp) -> String {
        let s = self.secs_since(t);
        if s < 5 {
            "just now".into()
        } else {
            format!("{} ago", span_text(s))
        }
    }

    fn is_today(&self, t: Timestamp) -> bool {
        self.tz.day(t) == self.tz.day(self.now)
    }

    fn recent(&self, t: Timestamp) -> bool {
        self.secs_since(t) <= RECENT_HOURS * 3600
    }
}

// ------------------------------------------------------------------ wording

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    crate::status::first_line(text, max)
}

pub(crate) fn http_url(u: &str) -> Option<&str> {
    let u = u.trim();
    (u.starts_with("https://") || u.starts_with("http://")).then_some(u)
}

/// Why a queued task has not started, in plain words. `name_of` turns a task
/// name it waits for into something readable (`repo #N`) when it can.
pub fn waiting_reason(why: &str, machine: &str, name_of: &dyn Fn(&str) -> String) -> String {
    let w = why.trim();
    if w.is_empty() {
        return format!("waiting for a free slot on {machine}");
    }
    if let Some(rest) = w.strip_prefix("after ") {
        let names: Vec<String> = rest
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(name_of)
            .collect();
        return format!("waiting for {} to finish", names.join(", "));
    }
    if let Some(rest) = w.strip_prefix("waiting: ") {
        return format!("{machine} is busy: {rest}");
    }
    if let Some(rest) = w.strip_prefix("retry ") {
        return format!("will try again {rest}");
    }
    w.to_string()
}

/// True for an issue the hub holds because no machine could take it even if
/// all of them were idle: waiting does not end it (#254).
pub fn nobody_can_take(reason: &str) -> bool {
    reason.trim().starts_with(super::placement::NO_TAKER)
}

/// Why the hub has not placed an issue, in plain words. "yet" is only said
/// for a wait that ends by itself (machines busy or over their limits).
pub fn unplaced_reason(reason: &str) -> String {
    let r = reason.trim();
    let inner = |lead: &str| {
        r.strip_prefix(lead)
            .and_then(|x| x.strip_prefix(" ("))
            .and_then(|x| x.strip_suffix(')'))
    };
    // The page says "machine" for what the hub's own words call a worker.
    let words = |inner: &str| {
        inner
            .replace("this worker's", "this machine's")
            .replace("this worker", "this machine")
    };
    if let Some(inner) = inner(super::placement::NO_TAKER) {
        return format!("no machine can take it: {}", words(inner));
    }
    match inner("no worker under limits") {
        Some(inner) => format!("no machine can take it yet: {}", words(inner)),
        None if r.is_empty() => "no machine can take it yet".into(),
        None => r.to_string(),
    }
}

/// One hub event in plain words. `detail` is the hub's own short note.
pub fn event_text(kind: &str, detail: &str) -> String {
    let d = detail.trim();
    let with = |lead: &str| {
        if d.is_empty() {
            lead.to_string()
        } else {
            format!("{lead} ({d})")
        }
    };
    match kind {
        "ack_timeout_reassigned" => {
            with("the machine did not start it in time, so the hub moved it")
        }
        "ack_timeout_released" => with("no machine started it in time; the hub gave it back"),
        "lane_moved" => with("it failed and the hub moved it to another machine"),
        "lane_reassigned" => with("moved to another machine on request"),
        "cycle_expired" => with("open too long; the hub closed it"),
        "cycle_superseded" => with("labels or commits changed; the hub started over"),
        "cycle_reset" => with("reset by hand"),
        "issue_closed" => with("no longer open on GitHub; the hub dropped it and woke nobody"),
        "worker_not_allowed" => with("a machine that may not take this repo was removed"),
        other => with(&other.replace('_', " ")),
    }
}

fn lane_word(lane: &str) -> &'static str {
    match lane {
        "ios" => "iOS",
        "android" => "Android",
        _ => "",
    }
}

pub(crate) fn key_lane(key: &str) -> &'static str {
    if key.ends_with("-ios") || key.contains("-ios-r") {
        "iOS"
    } else if key.ends_with("-android") || key.contains("-android-r") {
        "Android"
    } else {
        ""
    }
}

/// `5h` -> `5 hours`, `gemini_7d` -> `Gemini, 7 days`.
pub fn window_label(name: &str) -> String {
    let n = name.trim();
    let (prefix, period) = match n.rsplit_once('_') {
        Some((p, last)) => (p, last),
        None => ("", n),
    };
    let period_text = match period {
        "5h" => "5 hours",
        "7d" | "weekly" | "week" => "7 days",
        "daily" | "1d" | "24h" => "24 hours",
        "monthly" | "30d" => "30 days",
        _ => return n.replace('_', " "),
    };
    if prefix.is_empty() {
        return period_text.to_string();
    }
    let family = match prefix {
        "gemini" => "Gemini".to_string(),
        "claude_gpt" => "Claude and GPT".to_string(),
        other => other.replace('_', " "),
    };
    format!("{family}, {period_text}")
}

// ------------------------------------------------------------------ model

#[derive(Default)]
struct Groups {
    running: Vec<Value>,
    waiting: Vec<Value>,
    held: Vec<Value>,
    stuck: Vec<Value>,
    done: Vec<Value>,
    /// Failed tasks older than `RECENT_HOURS`, left out of the main view.
    older_failed: usize,
}

struct Problem {
    fail: bool,
    text: String,
}

fn pairs(rows: Vec<(&str, String)>) -> Value {
    json!(rows
        .into_iter()
        .filter(|(_, v)| !v.trim().is_empty() && v != "-")
        .map(|(k, v)| json!([k, v]))
        .collect::<Vec<_>>())
}

pub fn build(i: &Input<'_>) -> Value {
    let when = When {
        tz: &i.cfg.display_timezone,
        now: i.now,
    };
    let active: Vec<HubLane> = i
        .lanes
        .iter()
        .filter(|l| l.state == "assigned")
        .cloned()
        .collect();
    let mut problems: Vec<Problem> = Vec::new();
    let mut groups = Groups::default();
    // (worker, task key) of every task a reachable worker reports.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut cards = Vec::new();
    let (mut up, mut expected) = (0usize, 0usize);
    // The hub's own version of the shared lists, when it publishes them.
    let lists_version = i
        .cfg
        .shared_config
        .serve
        .then(|| crate::shared_config::Published::from_config(i.cfg).version);

    for w in &i.cfg.workers {
        let snap = i.snaps.get(&w.name).cloned().unwrap_or_default();
        let first = groups.running.len();
        if let Some(st) = snap.status.as_ref().filter(|_| w.enabled) {
            worker_rows(i, &when, &w.name, st, &mut groups, &mut seen);
        }
        let mine = &groups.running[first..];
        let card = worker_card(
            &when,
            w,
            &snap,
            &active,
            mine,
            i.samples.get(&w.name).map(Vec::as_slice).unwrap_or(&[]),
            lists_version.as_deref(),
            &mut problems,
        );
        match card.get("state").and_then(Value::as_str) {
            Some("off") | Some("resting") => {}
            Some("down") => expected += 1,
            _ => {
                expected += 1;
                up += 1;
            }
        }
        cards.push(card);
    }

    lane_rows(i, &when, &mut groups, &seen);
    // Issues no machine could take even if all were idle (#254).
    let mut untaken: Vec<String> = Vec::new();
    for (issue, reason) in i.waiting {
        let row = unplaced_row(issue, reason);
        if nobody_can_take(reason) {
            untaken.push(s(&row, "title").to_string());
        }
        groups.waiting.push(row);
    }
    if !untaken.is_empty() {
        let n = untaken.len();
        let mut names = untaken
            .iter()
            .take(UNTAKEN_NAMED)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if n > UNTAKEN_NAMED {
            names.push_str(&format!(" and {} more", n - UNTAKEN_NAMED));
        }
        problems.push(Problem {
            fail: false,
            text: if n == 1 {
                format!("1 issue cannot be taken by any machine: {names}")
            } else {
                format!("{n} issues cannot be taken by any machine: {names}")
            },
        });
    }
    let limited = cards
        .iter()
        .filter(|c| c.get("state").and_then(Value::as_str) == Some("limited"))
        .count();

    if i.intake_paused {
        problems.push(Problem {
            fail: false,
            text: "New work is paused on the hub (resume with `atr resume` or /resume)".into(),
        });
    }
    if !groups.stuck.is_empty() {
        let n = groups.stuck.len();
        problems.push(Problem {
            fail: false,
            text: if n == 1 {
                "1 task is stuck".into()
            } else {
                format!("{n} tasks are stuck")
            },
        });
    }
    let all_down = expected > 0 && up == 0;
    let none = i.cfg.workers.iter().filter(|w| w.enabled).count() == 0;
    if none {
        problems.insert(
            0,
            Problem {
                fail: true,
                text: "No machine is set up to run tasks (add one with `atr worker add`)".into(),
            },
        );
    }
    let (level, headline) = if none || all_down {
        ("down", "Down")
    } else if problems.is_empty() {
        ("ok", "All good")
    } else {
        ("attention", "Needs attention")
    };
    let count = |n: usize, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    // The two counts behind a "Needs attention" that is not about a machine
    // being down are part of the one-line summary, only when there are any.
    let extra = |n: usize, text: &str| {
        if n == 0 {
            String::new()
        } else {
            format!(", {n} {text}")
        }
    };
    let summary = format!(
        "{up} of {expected} machines up{} · {} · {}{} · {}",
        extra(limited, "limited"),
        count(groups.running.len(), "task running", "tasks running"),
        format_args!("{} waiting", groups.waiting.len() + groups.held.len()),
        extra(untaken.len(), "cannot be taken"),
        format_args!("{} stuck", groups.stuck.len()),
    );
    let sub = if all_down && !none {
        "No machine is answering the hub.".to_string()
    } else if expected == 0 && !none {
        "No machine is due to be up right now (all resting or turned off).".to_string()
    } else {
        summary
    };

    let cap = |rows: Vec<Value>| -> Value {
        let total = rows.len();
        json!({
            "total": total,
            "rows": rows.into_iter().take(GROUP_CAP).collect::<Vec<_>>(),
        })
    };
    let hub_events: Vec<Value> = i
        .events
        .iter()
        .filter_map(|e| {
            let at = crate::rfc3339::parse(&e.at)?;
            when.recent(at).then(|| {
                json!({
                    "when": when.stamp(at),
                    "ago": when.ago(at),
                    "issue": format!("{} #{}", e.repo, e.issue),
                    "url": format!("https://github.com/{}/issues/{}", e.repo, e.issue),
                    "text": event_text(&e.kind, &e.detail),
                })
            })
        })
        .collect();
    json!({
        "ok": true,
        "refresh_s": REFRESH.as_secs(),
        "now": when.stamp(i.now),
        "now_utc": crate::rfc3339::secs(i.now),
        "overall": {
            "level": level,
            "headline": headline,
            "summary": sub,
            "problems": problems.iter().map(|p| json!({
                "level": if p.fail { "fail" } else { "warn" },
                "text": p.text,
            })).collect::<Vec<_>>(),
        },
        "workers": cards,
        "tasks": {
            "running": cap(groups.running),
            "waiting": cap(groups.waiting),
            "held": cap(groups.held),
            "stuck": cap(groups.stuck),
            "done": cap(groups.done),
            "older_failed": groups.older_failed,
        },
        "usage": usage(i, &when),
        "hub": {
            "events": hub_events,
            "intake_paused": i.intake_paused,
            "about": pairs(vec![
                ("Picks up issues labelled", i.cfg.hub.intake_labels.join(", ")),
                ("Looks for new issues every", span_text(i.cfg.hub.poll_interval.as_secs() as i64)),
                ("Checks each machine every", span_text(i.cfg.hub.status_poll_interval.as_secs() as i64)),
                ("Moves a task nobody started after", if i.cfg.hub.ack_timeout.is_zero() {
                    "never (off)".into()
                } else {
                    span_text(i.cfg.hub.ack_timeout.as_secs() as i64)
                }),
                ("Tells this agent when work ends", i.cfg.hub.notify_agent.clone()),
            ]),
        },
    })
}

fn worker_card(
    when: &When<'_>,
    w: &WorkerEntry,
    snap: &Snap,
    active: &[HubLane],
    running: &[Value],
    samples: &[HubWorkerSample],
    lists_version: Option<&str>,
    problems: &mut Vec<Problem>,
) -> Value {
    let hm = when.tz.hm(when.now);
    let st = snap.status.as_ref();
    let view = view_for(w, st, active, hm);
    let last = snap.ok_at.map(|t| when.ago(t));
    // (state, word, level, note)
    let (state, word, level, note): (&str, &str, &str, String) = if !w.enabled {
        ("off", "Off", "muted", "turned off in the hub's list".into())
    } else if !w.in_window(hm) {
        (
            "resting",
            "Resting",
            "muted",
            format!(
                "outside its working hours ({})",
                if w.window_raw.is_empty() {
                    "08:00-20:00"
                } else {
                    w.window_raw.as_str()
                }
            ),
        )
    } else if st.is_none() {
        let note = match &last {
            Some(a) => format!("not answering; last answered {a}"),
            None => "has not answered the hub yet".into(),
        };
        problems.push(Problem {
            fail: true,
            text: match &last {
                Some(a) => format!("{} is not answering (last answered {a})", w.name),
                None => format!("{} has not answered the hub yet", w.name),
            },
        });
        ("down", "Down", "fail", note)
    } else if w.drain {
        (
            "draining",
            "Draining",
            "info",
            "finishing its work; gets nothing new".into(),
        )
    } else {
        match &view.avail {
            Avail::Free => ("up", "Up", "ok", "idle".into()),
            Avail::CodingBusy | Avail::ProofBusy => ("up", "Up", "ok", "working".into()),
            Avail::Blocked(r) => match r.as_str() {
                "GitHub auth failing" => {
                    problems.push(Problem {
                        fail: false,
                        text: format!("GitHub sign-in is failing on {}", w.name),
                    });
                    (
                        "attention",
                        "Needs attention",
                        "warn",
                        "GitHub sign-in is failing on this machine".into(),
                    )
                }
                "intake paused" => (
                    "paused",
                    "Paused",
                    "info",
                    "new work is paused on this machine".into(),
                ),
                "runner lock held" => (
                    "busy",
                    "Busy",
                    "ok",
                    "another runner is using this machine".into(),
                ),
                "host gate (load or memory)" => (
                    "busy",
                    "Busy",
                    "ok",
                    "under heavy load; new work waits until it calms down".into(),
                ),
                // Up, but the hub can give it nothing until someone changes
                // that: not "All good" (#254).
                "GitHub intake off" => {
                    problems.push(Problem {
                        fail: false,
                        text: format!(
                            "GitHub intake is off on {}, so the hub cannot hand it work",
                            w.name
                        ),
                    });
                    (
                        "limited",
                        "Limited",
                        "warn",
                        "GitHub intake is off on this machine, so the hub cannot hand it work"
                            .into(),
                    )
                }
                other => {
                    problems.push(Problem {
                        fail: false,
                        text: format!("{} cannot take work: {other}", w.name),
                    });
                    ("limited", "Limited", "warn", other.to_string())
                }
            },
        }
    };

    // Shared provider and repo lists: does this machine have the hub's version?
    let mut lists = Value::Null;
    let mut lists_detail = String::new();
    if let (Some(version), Some(_)) = (lists_version, st.filter(|_| w.enabled)) {
        use crate::shared_config::DriftState;
        let d = crate::worker_cmd::shared_drift(w, st, version);
        let (text, warn) = match d.state {
            DriftState::Drift => ("older than the hub's", true),
            DriftState::NotFollowing => ("its own (does not follow the hub)", true),
            _ => ("same as the hub", false),
        };
        if warn {
            problems.push(Problem {
                fail: false,
                text: match d.state {
                    DriftState::Drift => format!(
                        "{} has not taken the hub's current provider and repo lists yet",
                        w.name
                    ),
                    _ => format!(
                        "{} keeps its own provider and repo lists (it does not follow the hub)",
                        w.name
                    ),
                },
            });
            lists_detail = d.text(version);
        }
        lists = json!({"text": text, "level": if warn { "warn" } else { "ok" }});
    }
    let slots = st.map(slots_json).unwrap_or(Value::Null);
    let (cpu, memory) = st.map(compute_texts).unwrap_or((None, None));
    let now_running: Vec<Value> = running
        .iter()
        .take(3)
        .map(|r| {
            json!({
                "title": r.get("title").cloned().unwrap_or_default(),
                "since": r.get("since").cloned().unwrap_or_default(),
                "url": r.pointer("/links/0/url").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let caps = w.capabilities.join(", ");
    let live_caps = st
        .and_then(|v| v.get("capabilities"))
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter(|(_, v)| v.as_bool() == Some(true))
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let version = st.map(|v| s(v, "version").to_string()).unwrap_or_default();
    let lanes_here = active.iter().filter(|l| l.worker == w.name).count();
    json!({
        "name": w.name,
        "state": state,
        "word": word,
        "level": level,
        "note": note,
        "heartbeat": match snap.ok_at {
            Some(t) => json!({"text": when.ago(t), "at": when.stamp(t), "utc": crate::rfc3339::secs(t)}),
            None => Value::Null,
        },
        "slots": slots,
        "lists": lists,
        "running": now_running,
        "running_total": running.len(),
        "cpu": cpu,
        "memory": memory,
        "history": if state == "down" || state == "off" || state == "resting" {
            Value::Null
        } else {
            card_series(
                samples,
                when.now,
                st.and_then(compute_from_status)
                    .and_then(|c| c.max_load_milli)
                    .map(|m| m as f64 / 1000.0),
            )
        },
        "details": pairs(vec![
            ("atr version", version),
            ("Where it runs", if w.local { "in the hub's own process".into() } else { "its own service".to_string() }),
            ("Label the hub writes", w.label.clone()),
            ("Can test", caps),
            ("Ready to test right now", live_caps),
            ("Tasks handed over, not finished", if lanes_here == 0 { String::new() } else { lanes_here.to_string() }),
            ("GitHub sign-in", st.and_then(|v| v.pointer("/github_auth/level")).and_then(Value::as_str).unwrap_or("").to_string()),
            ("Shared lists", lists_detail),
            ("Why the last check failed", snap.error.clone()),
        ]),
    })
}

fn slots_json(st: &Value) -> Value {
    let pair = |key: &str| -> Option<(u64, u64)> {
        let o = st.pointer(&format!("/host/slots/{key}"))?;
        Some((o.get("inflight")?.as_u64()?, o.get("max")?.as_u64()?))
    };
    let rows: Vec<Value> = ["coding", "testing", "research"]
        .iter()
        .filter_map(|k| {
            let (used, max) = pair(k)?;
            (max > 0).then(
                || json!({"name": k, "used": used, "max": max, "free": max.saturating_sub(used)}),
            )
        })
        .collect();
    let text = match pair("total") {
        Some((used, max)) if max > 0 => {
            let free = max.saturating_sub(used);
            format!("{free} of {max} slots free")
        }
        _ if !rows.is_empty() => rows
            .iter()
            .map(|r| {
                format!(
                    "{} {} of {} free",
                    r["name"].as_str().unwrap_or(""),
                    r["free"],
                    r["max"]
                )
            })
            .collect::<Vec<_>>()
            .join(" · "),
        _ => "no slot limit set".to_string(),
    };
    json!({"text": text, "rows": rows})
}

/// (`45%`, `22 of 48 GB free`) from the compute a worker reports.
fn compute_texts(st: &Value) -> (Option<String>, Option<String>) {
    let Some(c) = compute_from_status(st) else {
        return (None, None);
    };
    let cores = c.cores.max(1) as f64;
    let load = (c.load_milli as f64 / 1000.0 / cores * 100.0).round() as i64;
    let gb = |mb: u64| format!("{:.0}", mb as f64 / 1024.0);
    let memory = match (c.available_mb, c.total_mb.filter(|t| *t > 0)) {
        (Some(free), Some(total)) => Some(format!("{} of {} GB free", gb(free), gb(total))),
        _ => None,
    };
    (Some(format!("{load}%")), memory)
}

/// Task rows of one reachable worker, from the groups its `/status` reports.
fn worker_rows(
    i: &Input<'_>,
    when: &When<'_>,
    machine: &str,
    st: &Value,
    out: &mut Groups,
    seen: &mut HashSet<(String, String)>,
) {
    // `groups` carries display times; the RFC 3339 ones are on `tasks[]`:
    // `finished_at` for a task that rests, else `updated` (#246).
    let updated: HashMap<&str, Timestamp> = st
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t.get("key")?.as_str()?, super::policy::task_time(t)?)))
        .collect();
    // A task this one waits for reads as `repo #N` when the machine lists it.
    let issue_names: HashMap<&str, String> = st
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let n = t.get("issue")?.as_i64().filter(|n| *n > 0)?;
            Some((
                t.get("key")?.as_str()?,
                format!("{} #{n}", s(t, "repo")).trim().to_string(),
            ))
        })
        .collect();
    let name_of = |key: &str| {
        issue_names
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_string())
    };
    let groups = crate::status::groups_view(st);
    for bucket in [
        Bucket::Running,
        Bucket::Waiting,
        Bucket::Failing,
        Bucket::Done,
    ] {
        let Some(items) = groups.get(bucket.json_key()).and_then(Value::as_array) else {
            continue;
        };
        for t in items {
            let key = s(t, "key");
            if key.is_empty() {
                continue;
            }
            seen.insert((machine.to_string(), key.to_string()));
            // Chat sessions (Telegram, Slack, the TUI) are not hub work; a
            // running turn still shows, since it holds a slot.
            let chat = crate::telegram::is_assistant_key(key) || key.starts_with("cli-");
            if chat && bucket != Bucket::Running {
                continue;
            }
            let at = updated
                .get(key)
                .copied()
                .or_else(|| super::policy::task_time(t));
            let status = s(t, "status");
            let why = clip(s(t, "why"), 160);
            let (group, reason, since): (&mut Vec<Value>, String, String) = match bucket {
                Bucket::Running => {
                    let since = t
                        .get("elapsed_s")
                        .and_then(Value::as_i64)
                        .map(span_text)
                        .unwrap_or_default();
                    let progress = clip(s(t, "progress"), 160);
                    let reason = if progress.is_empty() {
                        "working".to_string()
                    } else {
                        progress
                    };
                    (&mut out.running, reason, since)
                }
                Bucket::Waiting if status == "held" => (
                    &mut out.held,
                    if why.is_empty() {
                        "on hold".into()
                    } else {
                        why.clone()
                    },
                    at.map(|a| when.ago(a)).unwrap_or_default(),
                ),
                Bucket::Waiting => (
                    &mut out.waiting,
                    waiting_reason(&why, machine, &name_of),
                    at.map(|a| when.ago(a)).unwrap_or_default(),
                ),
                Bucket::Failing => {
                    if status == "cancelled" {
                        continue;
                    }
                    if at.is_some_and(|a| !when.recent(a)) {
                        out.older_failed += 1;
                        continue;
                    }
                    let lead = if status == "needs_attention" {
                        "needs you"
                    } else {
                        "failed"
                    };
                    let reason = if why.is_empty() {
                        lead.to_string()
                    } else {
                        format!("{lead}: {why}")
                    };
                    (
                        &mut out.stuck,
                        reason,
                        at.map(|a| when.ago(a)).unwrap_or_default(),
                    )
                }
                Bucket::Done => {
                    if !at.is_some_and(|a| when.is_today(a)) {
                        continue;
                    }
                    let outcome = s(t, "last_outcome");
                    let reason = match outcome {
                        "" | "success" => "finished".to_string(),
                        other => format!("finished ({})", other.replace('_', " ")),
                    };
                    (
                        &mut out.done,
                        reason,
                        at.map(|a| when.stamp(a)).unwrap_or_default(),
                    )
                }
                Bucket::Other => continue,
            };
            let issue = t.get("issue").and_then(Value::as_i64).filter(|n| *n > 0);
            let repo = s(t, "repo");
            let lane = key_lane(key);
            let mut what = match issue {
                Some(n) if !repo.is_empty() => format!("{repo} #{n}"),
                Some(n) => format!("#{n}"),
                None => repo.to_string(),
            };
            if !lane.is_empty() {
                what = format!("{what} · {lane}")
                    .trim_start_matches(" · ")
                    .to_string();
            }
            let title = clip(s(t, "title"), 110);
            let mut links = Vec::new();
            if let Some(u) = http_url(s(t, "pr_url")) {
                links.push(json!({"text": "pull request", "url": u}));
            }
            if let Some(u) = http_url(s(t, "issue_url")) {
                links.push(json!({"text": match issue { Some(n) => format!("issue #{n}"), None => "issue".into() }, "url": u}));
            }
            let provider = match (s(t, "provider"), s(t, "model")) {
                ("", _) => String::new(),
                (p, "") | (p, "-") => p.to_string(),
                (p, m) => format!("{p} / {m}"),
            };
            let hub_note = hub_note_for(i, when, machine, key);
            // No title: an issue reads as `repo #N`; anything else has only its name.
            let (shown_title, shown_what) = if !title.is_empty() {
                (title, what)
            } else if issue.is_some() {
                (what, String::new())
            } else {
                (key.to_string(), what)
            };
            group.push(json!({
                "id": format!("{machine}/{key}"),
                "title": shown_title,
                "what": shown_what,
                "machine": machine,
                "reason": reason,
                "since": since,
                "note": hub_note,
                "links": links,
                "details": pairs(vec![
                    ("Task name on the machine", key.to_string()),
                    ("State on the machine", crate::status::display_status(status).to_string()),
                    ("Provider", provider),
                    ("Why this provider", s(t, "route_reason").to_string()),
                    ("Last change", at.map(|a| when.stamp(a)).unwrap_or_default()),
                ]),
            }));
        }
    }
}

/// The hub's last move for the lane a worker task belongs to, if recent.
fn hub_note_for(i: &Input<'_>, when: &When<'_>, machine: &str, key: &str) -> String {
    let Some(lane) = i
        .lanes
        .iter()
        .find(|l| l.worker == machine && l.task_key == key)
    else {
        return String::new();
    };
    last_event(i, when, &lane.repo, lane.issue)
        .map(|t| format!("Earlier: {t}."))
        .unwrap_or_default()
}

fn last_event(i: &Input<'_>, when: &When<'_>, repo: &str, issue: i64) -> Option<String> {
    // `events` is newest first.
    i.events
        .iter()
        .filter(|e| e.repo == repo && e.issue == issue)
        .filter(|e| {
            matches!(
                e.kind.as_str(),
                "ack_timeout_reassigned"
                    | "ack_timeout_released"
                    | "lane_moved"
                    | "lane_reassigned"
            )
        })
        .find(|e| crate::rfc3339::parse(&e.at).is_some_and(|t| when.recent(t)))
        .map(|e| event_text(&e.kind, &e.detail))
}

fn issue_links(repo: &str, issue: i64) -> Vec<Value> {
    vec![json!({
        "text": format!("issue #{issue}"),
        "url": format!("https://github.com/{repo}/issues/{issue}"),
    })]
}

fn lane_what(l: &HubLane) -> String {
    let lane = lane_word(&l.lane);
    let kind = match l.kind.as_str() {
        "proof" => "test",
        "coding" => "code",
        "research" => "research",
        other => other,
    };
    let mut parts = vec![format!("{} #{}", l.repo, l.issue)];
    if !lane.is_empty() {
        parts.push(lane.to_string());
    }
    if !kind.is_empty() {
        parts.push(kind.to_string());
    }
    parts.join(" · ")
}

/// Rows for hub lanes no worker task stands for yet (handed over and not
/// started, on a machine that is not answering, or finally failed unseen).
fn lane_rows(i: &Input<'_>, when: &When<'_>, out: &mut Groups, seen: &HashSet<(String, String)>) {
    for l in i.lanes {
        let snap = i.snaps.get(&l.worker);
        let st = snap.and_then(|x| x.status.as_ref());
        let created = crate::rfc3339::parse(&l.created);
        // The worker already shows a task for this lane: that row stands for it.
        let shown = if !l.task_key.is_empty() {
            seen.contains(&(l.worker.clone(), l.task_key.clone()))
        } else {
            st.is_some_and(|st| {
                // Same match the hub's own ack uses: the hub's `[[repo]]` name,
                // the slug, and the worker's own name for that GitHub repo.
                let mut names: Vec<String> = vec![l.repo.clone()];
                names.extend(
                    i.cfg
                        .repos
                        .iter()
                        .filter(|r| r.github.eq_ignore_ascii_case(&l.repo))
                        .map(|r| r.name.clone()),
                );
                names.extend(super::policy::status_repo_names(st, &l.repo));
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                let lane = (!l.lane.is_empty()).then_some(l.lane.as_str());
                let since =
                    (!l.intake.is_empty() && !l.created.is_empty()).then_some(l.created.as_str());
                super::lane_outcome_any(st, &names, l.issue, lane, since)
                    .0
                    .is_some()
            })
        };
        if shown {
            continue;
        }
        let earlier = last_event(i, when, &l.repo, l.issue)
            .map(|t| format!("Earlier: {t}."))
            .unwrap_or_default();
        let row = |reason: String, since: String| {
            json!({
                "id": format!("hub/{}#{}/{}", l.repo, l.issue, l.lane),
                "title": lane_what(l),
                "what": "",
                "machine": l.worker,
                "reason": reason,
                "since": since,
                "note": earlier,
                "links": issue_links(&l.repo, l.issue),
                "details": pairs(vec![
                    ("Label on the issue", l.label.clone()),
                    ("Hub state", l.state.clone()),
                    ("Hub note", l.detail.clone()),
                    ("Moved or retried", if l.tries > 0 { "once".into() } else { String::new() }),
                    ("Why this provider", l.route_reason.clone()),
                    ("Handed over", created.map(|c| when.stamp(c)).unwrap_or_default()),
                ]),
            })
        };
        let since = created.map(|c| when.ago(c)).unwrap_or_default();
        match l.state.as_str() {
            "assigned" if l.detail == crate::db::HUB_REASSIGN_MARK => out.waiting.push(row(
                "a move was asked for; the hub moves it at its next check".into(),
                since,
            )),
            "assigned" if st.is_none() => out.stuck.push(row(
                format!(
                    "{} is not answering ({} of {} checks missed); the hub moves or fails it after that",
                    l.worker,
                    l.misses.clamp(0, super::MISS_LIMIT),
                    super::MISS_LIMIT
                ),
                since,
            )),
            "assigned" => {
                let limit = i.cfg.hub.ack_timeout;
                let mut reason = format!("handed to {}, not started yet", l.worker);
                if !limit.is_zero() && !l.intake.is_empty() {
                    reason.push_str(&format!(
                        "; the hub moves it if it has not started within {}",
                        span_text(limit.as_secs() as i64)
                    ));
                }
                out.waiting.push(row(reason, since));
            }
            "failed" | "expired" if created.is_some_and(|c| when.recent(c)) => {
                let d = l.detail.trim();
                let reason = if d.contains("no ack") {
                    "no machine started it in time; the hub gave it back".to_string()
                } else if d.contains("unreachable") {
                    format!("{} stopped answering while it had this task", l.worker)
                } else if l.state == "expired" {
                    "open too long; the hub closed it".to_string()
                } else if d.is_empty() {
                    "failed".to_string()
                } else {
                    format!("failed: {}", clip(d, 160))
                };
                out.stuck.push(row(reason, since));
            }
            _ => {}
        }
    }
}

fn unplaced_row(issue: &str, reason: &str) -> Value {
    let (repo, n) = issue.rsplit_once('#').unwrap_or((issue, ""));
    let links = match n.parse::<i64>() {
        Ok(num) if repo.contains('/') => issue_links(repo, num),
        _ => Vec::new(),
    };
    json!({
        "id": format!("hub/{issue}"),
        "title": format!("{repo} #{n}"),
        "what": "",
        "machine": "",
        "reason": unplaced_reason(reason),
        "since": "",
        "note": "",
        "links": links,
        "details": pairs(vec![("What the hub recorded", reason.to_string())]),
    })
}

/// Provider usage across machines: one row per provider, one bar per limit.
/// Machines that agree share a bar; machines that differ get one each.
fn usage(i: &Input<'_>, when: &When<'_>) -> Value {
    struct Read {
        machine: String,
        pct: f64,
        resets: Option<Timestamp>,
    }
    // provider -> window -> reads, in first-seen order.
    let mut order: Vec<String> = i.cfg.providers.iter().map(|p| p.name.clone()).collect();
    let mut by: BTreeMap<String, Vec<(String, Vec<Read>)>> = BTreeMap::new();
    let mut notes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut owned: HashSet<String> = HashSet::new();
    let mut reporting = 0usize;
    for w in i.cfg.workers.iter().filter(|w| w.enabled) {
        let Some(st) = i.snaps.get(&w.name).and_then(|x| x.status.as_ref()) else {
            continue;
        };
        reporting += 1;
        // Only what this machine has: its own providers and plan meters.
        let own: HashSet<&str> = st
            .get("providers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| p.get("name")?.as_str())
            .collect();
        for p in super::router::states_from_status(i.cfg, st, &[]) {
            if !own.contains(p.name.as_str()) {
                continue;
            }
            owned.insert(p.name.clone());
            if !order.contains(&p.name) {
                order.push(p.name.clone());
            }
            if let Some(r) = &p.unavailable_reason {
                notes.entry(p.name.clone()).or_default().push(format!(
                    "{} on {}",
                    match r.as_str() {
                        "cooling" => "cooling down",
                        "disabled" => "turned off",
                        other => other,
                    },
                    w.name
                ));
            }
            let wins = by.entry(p.name.clone()).or_default();
            for win in &p.windows {
                let Some(ratio) = win.used_ratio.filter(|_| !win.unknown) else {
                    continue;
                };
                // A window whose reset time has passed holds an old number.
                if win.resets_at.is_some_and(|t| t <= i.now) {
                    continue;
                }
                let read = Read {
                    machine: w.name.clone(),
                    pct: (ratio * 100.0).clamp(0.0, 100.0),
                    resets: win.resets_at,
                };
                match wins.iter_mut().find(|(n, _)| n == &win.name) {
                    Some((_, v)) => v.push(read),
                    None => wins.push((win.name.clone(), vec![read])),
                }
            }
        }
    }
    let bar = |label: String, pct: f64, resets: Option<Timestamp>, machines: Vec<String>| {
        let level = if pct >= 90.0 {
            "fail"
        } else if pct >= 70.0 {
            "warn"
        } else {
            "ok"
        };
        json!({
            "label": label,
            "pct": pct.round() as i64,
            "level": level,
            "word": match level { "fail" => "almost used up", "warn" => "getting full", _ => "" },
            "resets": resets.map(|t| format!("resets {} ({})", when.stamp(t), format_args!("in {}", span_text((t - i.now).as_secs())))),
            "machines": machines,
        })
    };
    let mut rows = Vec::new();
    let mut silent = Vec::new();
    for name in order.into_iter().filter(|n| owned.contains(n)) {
        let wins = by.remove(&name).unwrap_or_default();
        let mut bars = Vec::new();
        for (win, reads) in wins {
            if reads.is_empty() {
                continue;
            }
            let label = window_label(&win);
            let (lo, hi) = reads.iter().fold((f64::MAX, f64::MIN), |(lo, hi), r| {
                (lo.min(r.pct), hi.max(r.pct))
            });
            let soonest = |rs: &[&Read]| rs.iter().filter_map(|r| r.resets).min();
            if hi - lo <= 1.0 {
                let all: Vec<&Read> = reads.iter().collect();
                bars.push(bar(
                    label,
                    hi,
                    soonest(&all),
                    reads.iter().map(|r| r.machine.clone()).collect(),
                ));
            } else {
                for r in &reads {
                    bars.push(bar(
                        format!("{label} on {}", r.machine),
                        r.pct,
                        r.resets,
                        vec![r.machine.clone()],
                    ));
                }
            }
        }
        let note = notes.remove(&name).unwrap_or_default().join("; ");
        if bars.is_empty() && note.is_empty() {
            silent.push(name);
            continue;
        }
        rows.push(json!({"provider": name, "bars": bars, "note": note}));
    }
    json!({
        "rows": rows,
        "no_numbers": silent,
        "machines_reporting": reporting,
    })
}

#[cfg(test)]
mod tests;

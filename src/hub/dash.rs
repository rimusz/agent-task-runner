//! The hub dashboard: one page for every worker, built from each worker's
//! `/status`. Read-only.
//!
//! [`build`] is pure (config, the last read per worker, the hub's lane rows and
//! events in, one JSON model out) so the wording and the grouping are tested
//! without a network. [`Cache`] holds the last read per worker; the "last
//! heartbeat" on a card is the last time that worker's `/status` answered.

use super::placement::compute_from_status;
use super::policy::Avail;
use super::view_for_at;
use crate::app::{FleetState, Shared};
use crate::config::Config;
use crate::db::{Db, HubEvent, HubHeartbeat, HubLane, HubWorkerSample, QuotaSample};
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
/// The roster link goes in front of this, first in the top bar's tools.
const ROSTER_LINK_BEFORE: &str = "<span class=\"rangepick\" id=\"range\">";
/// A worker read older than this is fetched again when the page asks.
pub const REFRESH: Duration = Duration::from_secs(10);
/// How long a page waits for its worker reads before it answers with what
/// is cached. A read still running then records its answer when it ends.
pub const PAGE_WAIT: Duration = Duration::from_secs(4);
/// Per-worker timeout for a page-driven read (the hub loop's is the same).
/// A busy worker can take several seconds to answer `/status`; that is slow,
/// not down.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Failed tasks and hub events older than this leave the main view.
pub(super) const RECENT_HOURS: i64 = 24;
/// The Failed tab reaches back this many days: the page picks the window by
/// its range (#366: Last 24 hours 1, Last 7 days 7, anything longer 30).
const FAILED_DAYS: [i64; 3] = [1, 7, 30];
/// The longest Failed window, in days.
pub(super) const FAILED_KEEP_DAYS: i64 = FAILED_DAYS[2];
/// Rows shown per group; the rest is a count.
const GROUP_CAP: usize = 40;
/// Rows the Done tab sends at most (#345): enough for the filters to work
/// over a long range, newest first; the rest is a count.
const DONE_CAP: usize = 100;
const RECENT_CAP: usize = 5;
const LOG_LINES: usize = 40;
/// Issues named in the "cannot be taken" problem line; the rest are counted.
const UNTAKEN_NAMED: usize = 3;

/// The last `/status` read of one worker.
#[derive(Debug, Clone, Default)]
pub struct Snap {
    /// The worker's last good `/status`. A failed read keeps it: one slow or
    /// missed read does not make a worker down; [`settle`] drops it once
    /// the worker counts as not answering.
    pub status: Option<Value>,
    /// Last read that answered: the heartbeat.
    pub ok_at: Option<Timestamp>,
    pub tried_at: Option<Timestamp>,
    pub error: String,
    /// Failed reads in a row since the last answer.
    pub misses: u32,
    /// When a read that has not ended yet started.
    pub reading_since: Option<Timestamp>,
    /// How long the last answered read took.
    pub took: Option<Duration>,
    /// Last known `/host/slots` and `/host/heavy` from a successful `/status` read.
    pub last_slots: Option<Value>,
    pub last_heavy: Option<Value>,
}

/// Last read per worker name. One per process (`Shared::hub_view`).
#[derive(Default)]
pub struct Cache {
    snaps: Mutex<HashMap<String, Snap>>,
    /// One page-driven refresh at a time; others use what is cached.
    refreshing: Mutex<()>,
    /// Usage history reads, one cache per worker (#316).
    pub history: super::history::HistoryCache,
}

impl Cache {
    /// Record a read. A failure keeps the last good `/status`, heartbeat
    /// time and slot sizes, and counts one more miss.
    pub fn note(&self, worker: &str, res: Result<&Value, &str>, at: Timestamp) {
        self.record(worker, res, at, None);
    }

    /// [`Cache::note`] with how long the read took.
    pub fn record(
        &self,
        worker: &str,
        res: Result<&Value, &str>,
        at: Timestamp,
        took: Option<Duration>,
    ) {
        let mut m = crate::util::lock_or_recover(&self.snaps);
        let s = m.entry(worker.to_string()).or_default();
        s.tried_at = Some(at);
        match res {
            Ok(v) => {
                if let Some(slots) = v.pointer("/host/slots").filter(|x| x.is_object()) {
                    s.last_slots = Some(slots.clone());
                }
                if let Some(heavy) = v.pointer("/host/heavy").filter(|x| x.is_object()) {
                    s.last_heavy = Some(heavy.clone());
                }
                s.status = Some(v.clone());
                s.ok_at = Some(at);
                s.error.clear();
                s.misses = 0;
                s.took = took;
            }
            Err(e) => {
                s.error = e.to_string();
                s.misses = s.misses.saturating_add(1);
            }
        }
    }

    /// Mark a read of `worker` as started. False when one is already
    /// running (started within [`FETCH_TIMEOUT`] and a little), so a page
    /// does not stack reads of a slow worker.
    pub fn begin(&self, worker: &str, at: Timestamp) -> bool {
        let mut m = crate::util::lock_or_recover(&self.snaps);
        let s = m.entry(worker.to_string()).or_default();
        let limit = FETCH_TIMEOUT.as_secs() as i64 + 5;
        if s.reading_since.is_some_and(|t| (at - t).as_secs() < limit) {
            return false;
        }
        s.reading_since = Some(at);
        true
    }

    /// The read [`Cache::begin`] started at `at` has ended (after its
    /// [`Cache::record`]). Only that read clears the mark: a hub poll that
    /// ends meanwhile does not, nor does an old read that outlived the
    /// [`Cache::begin`] window after a newer read took the mark.
    pub fn end(&self, worker: &str, at: Timestamp) {
        let mut m = crate::util::lock_or_recover(&self.snaps);
        if let Some(s) = m.get_mut(worker).filter(|s| s.reading_since == Some(at)) {
            s.reading_since = None;
        }
    }

    pub fn snapshot(&self) -> HashMap<String, Snap> {
        crate::util::lock_or_recover(&self.snaps).clone()
    }
}

/// Read every enabled worker whose last read is older than `max_age`, in
/// parallel, and wait up to [`PAGE_WAIT`] for the answers. Blocking. A read
/// still running then goes on in the background and records its answer when
/// it ends, so a slow worker is never cut off at the page's wait. A second
/// caller returns at once and uses the cache.
pub fn refresh(shared: &Arc<Shared>, cfg: &Config, max_age: Duration) {
    refresh_waiting(shared, cfg, max_age, PAGE_WAIT);
}

pub(crate) fn refresh_waiting(
    shared: &Arc<Shared>,
    cfg: &Config,
    max_age: Duration,
    wait: Duration,
) {
    let Ok(_one) = shared.fleet.hub_view.refreshing.try_lock() else {
        return;
    };
    let now = Timestamp::now();
    let seen = shared.fleet.hub_view.snapshot();
    let due: Vec<WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled)
        .filter(|w| {
            seen.get(&w.name)
                .and_then(|s| s.tried_at)
                .is_none_or(|t| (now - t).as_secs() >= max_age.as_secs() as i64)
        })
        .filter(|w| shared.fleet.hub_view.begin(&w.name, now))
        .cloned()
        .collect();
    // Usage history: its own 5 min cache per worker, so this is mostly a no-op.
    super::history::refresh(&shared.db, &shared.fleet.hub_view.history, cfg);
    let (tx, rx) = std::sync::mpsc::channel();
    let n = due.len();
    for w in due {
        let (shared, tx) = (shared.clone(), tx.clone());
        std::thread::spawn(move || {
            read_then_signal(
                &shared.fleet.hub_view,
                &w.name,
                now,
                || {
                    let _ = super::io::fetch_worker(&shared, &w, FETCH_TIMEOUT);
                },
                || {
                    let _ = tx.send(());
                },
            );
        });
    }
    let deadline = std::time::Instant::now() + wait;
    for _ in 0..n {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if rx.recv_timeout(left).is_err() {
            break;
        }
    }
}

/// Run one page-driven read that [`Cache::begin`] started at `at`, end it,
/// and only then call `done`. A page that stops waiting on `done` must not
/// still see the read running: the card would say "Checking" for a worker
/// whose read already failed. The read ends even if `read` panics.
fn read_then_signal(
    cache: &Cache,
    worker: &str,
    at: Timestamp,
    read: impl FnOnce(),
    done: impl FnOnce(),
) {
    struct End<'a>(&'a Cache, &'a str, Timestamp);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            self.0.end(self.1, self.2);
        }
    }
    {
        let _end = End(cache, worker, at);
        read();
    }
    done();
}

/// Failed reads in a row after which a worker shows as down: the same count
/// the hub allows a handed-over task ([`super::MISS_LIMIT`]).
pub const DOWN_AFTER_MISSES: u32 = super::MISS_LIMIT as u32;

/// A worker whose last answer is older than this, with no read running,
/// shows as down even before [`DOWN_AFTER_MISSES`]: three of the slower of
/// the hub's own status poll and the page's refresh.
pub fn down_after(cfg: &Config) -> Duration {
    cfg.hub.status_poll_interval.max(REFRESH) * 3
}

/// Drop the kept `/status` of each worker that counts as not answering:
/// [`DOWN_AFTER_MISSES`] failed reads in a row, or a failed read and a last
/// answer older than `down_after` with no read running. A worker that only
/// missed a read or two, or is still answering a slow one, keeps its last
/// good `/status` (the card says it is slow instead).
pub fn settle(snaps: &mut HashMap<String, Snap>, now: Timestamp, down_after: Duration) {
    for s in snaps.values_mut() {
        if s.misses == 0 {
            continue;
        }
        let old = s
            .ok_at
            .is_none_or(|t| (now - t).as_secs() >= down_after.as_secs() as i64);
        if s.misses >= DOWN_AFTER_MISSES || (old && s.reading_since.is_none()) {
            s.status = None;
        }
    }
}

/// The hub dashboard; `roster` adds the link to the assistant roster (#673).
pub fn page(roster: bool) -> Response {
    let page = crate::roster_page::with_link(PAGE, ROSTER_LINK_BEFORE, roster).into_owned();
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
        Html(page),
    )
        .into_response()
}

/// `/hub.json`. `query` picks the usage range (`?period=`, #338).
pub async fn json_response(shared: Arc<Shared>, query: Option<String>) -> Response {
    // The local worker's meters (remote workers refresh theirs on `/status`).
    crate::plan_usage::refresh_in_background(shared.clone());
    crate::poolslots::refresh_held_in_background(shared.clone());
    let built = tokio::task::spawn_blocking(move || {
        let cfg = shared.config.snapshot();
        refresh(&shared, &cfg, REFRESH);
        let now = Timestamp::now();
        let (range, range_error) = match super::history::Range::from_query(query.as_deref(), now) {
            Ok(r) => (r, None),
            Err(e) => (
                super::history::Range::from_query(None, now).expect("the default range is valid"),
                Some(format!("{e:#}")),
            ),
        };
        if matches!(range, super::history::Range::Hours(_)) {
            super::history::refresh_hourly(&shared.db, &shared.fleet.hub_view.history, &cfg);
        }
        let mut v = snapshot(&shared, &cfg, &range);
        if let Some(e) = range_error {
            v["history"]["error"] = json!(e);
        }
        // Remote workers redact their own `/status`; the local worker's is raw.
        let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config.path));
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

/// The model for this process: cached worker reads plus the hub's own rows,
/// with usage history over `range`.
pub fn snapshot(shared: &Shared, cfg: &Config, range: &super::history::Range) -> Value {
    let now = Timestamp::now();
    let mut snaps = shared.fleet.hub_view.snapshot();
    settle(&mut snaps, now, down_after(cfg));
    let lanes = shared.db.hub_all_lanes().unwrap_or_default();
    let events = shared.db.hub_recent_events(50).unwrap_or_default();
    let samples = shared
        .db
        .hub_quota_samples_since(&crate::rfc3339::millis(now - TREND_SPAN))
        .unwrap_or_default();
    let heartbeats = shared.db.hub_heartbeats().unwrap_or_default();
    let same_host = same_host_workers(&cfg.workers, hub_host_name(), &address_is_here);
    let mut worker_samples: HashMap<String, Vec<HubWorkerSample>> = HashMap::new();
    let since = crate::rfc3339::secs(now - jiff::SignedDuration::from_secs(SERIES_HOURS * 3600));
    for x in shared
        .db
        .hub_worker_samples_since(&since)
        .unwrap_or_default()
    {
        worker_samples.entry(x.worker.clone()).or_default().push(x);
    }
    let gh_ended = gh_ended_of(
        &shared
            .db
            .hub_notes_kind(super::NOTE_ATTENTION_GH)
            .unwrap_or_default(),
    );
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
        snaps: &snaps,
        lanes: &lanes,
        events: &events,
        samples: &samples,
        waiting: &waiting,
        heartbeats: &heartbeats,
        hub_host: hub_host_name(),
        same_host: &same_host,
        worker_samples: &worker_samples,
        range,
        gh_ended: &gh_ended,
        hub_version: crate::VERSION,
        intake_paused: shared
            .intake
            .paused
            .load(std::sync::atomic::Ordering::Relaxed),
    });
    v["version"] = json!(crate::VERSION);
    v["history"] =
        super::history::build_range(&shared.db, cfg, &shared.fleet.hub_view.history, now, range);
    let secrets = crate::dashboard::collect_secrets_with_path(cfg, Some(&shared.config.path));
    let mut logs = crate::dashboard::tail_logs(cfg, &secrets);
    if logs.len() > LOG_LINES {
        logs.drain(..logs.len() - LOG_LINES);
    }
    v["logs"] = json!(logs);
    let when = When {
        tz: &cfg.display_timezone,
        now,
    };
    // Items (#402): the hub's own (its bot's) items, only while on.
    if crate::items::enabled(cfg) {
        v["items"] = crate::items::dashboard_view(&shared.db, now, &|t| when.stamp(t));
    }
    // Per-PR watch (#511): only while on or records exist.
    if let Some(pw) = super::pr_watch::dashboard_view(&shared.db, cfg, now, &|t| when.stamp(t)) {
        v["pr_watch"] = pw;
    }
    v
}

pub struct Input<'a> {
    pub cfg: &'a Config,
    pub now: Timestamp,
    pub snaps: &'a HashMap<String, Snap>,
    pub lanes: &'a [HubLane],
    pub events: &'a [HubEvent],
    /// Quota readings of the last 7 days (`hub_quota_samples`).
    pub samples: &'a [QuotaSample],
    /// Issues the hub could not place: (`owner/repo#N`, reason).
    pub waiting: &'a [(String, String)],
    pub heartbeats: &'a [HubHeartbeat],
    /// This host's name, to tell which `[[worker]]` runs beside the hub.
    pub hub_host: Option<&'a str>,
    /// Names of the `[[worker]]`s on the hub's own host ([`same_host_workers`]).
    pub same_host: &'a HashSet<String>,
    pub hub_version: &'a str,
    pub intake_paused: bool,
    /// Load/memory samples of the last 24 h, per worker, oldest first.
    pub worker_samples: &'a HashMap<String, Vec<HubWorkerSample>>,
    /// The range the page picked (`?period=`): the Done tab lists what
    /// finished in it (#345).
    pub range: &'a super::history::Range,
    /// Pull requests and issues of tasks that ended needs_attention which
    /// GitHub has merged or closed since: (`owner/repo` in lower case,
    /// number) to `merged` or `closed` (see [`super::NOTE_ATTENTION_GH`]).
    pub gh_ended: &'a HashMap<(String, i64), String>,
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

/// What a card draws: the last 24 h of load per core and memory available, at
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

/// Plain-word token count for hub dashboard summaries (`1.4 M tokens`, `970 tokens`).
pub fn tokens_text(tokens: i64) -> String {
    let n = tokens.max(0);
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        if m >= 100.0 {
            format!("{m:.0} M tokens")
        } else {
            format!("{m:.1} M tokens")
        }
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        if k >= 100.0 {
            format!("{k:.0} k tokens")
        } else {
            format!("{k:.1} k tokens")
        }
    } else if n == 1 {
        "1 token".into()
    } else {
        format!("{n} tokens")
    }
}

/// Plain-word USD cost for hub dashboard summaries (`$1.10`, `$0.0040`).
pub fn cost_text(usd: f64) -> String {
    if !usd.is_finite() || usd < 0.0 {
        return String::new();
    }
    if usd > 0.0 && usd < 0.01 {
        format!("${usd:.4}")
    } else {
        format!("${usd:.2}")
    }
}

fn metrics_summary(elapsed_s: Option<i64>, tokens: Option<i64>, cost_usd: Option<f64>) -> String {
    let mut parts = Vec::new();
    if let Some(secs) = elapsed_s.filter(|&s| s >= 0) {
        parts.push(span_text(secs));
    }
    if let Some(tok) = tokens.filter(|&n| n > 0) {
        parts.push(tokens_text(tok));
    }
    if let Some(cost) = cost_usd.filter(|c| c.is_finite() && *c >= 0.0) {
        let text = cost_text(cost);
        if !text.is_empty() {
            parts.push(text);
        }
    }
    parts.join(" · ")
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
        "ack_prior_outcome" => with(
            "the machine ran it before this hand-over and has not run it since, so the hub ended it",
        ),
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
        "review-cli" => "CLI review",
        "review-agy" => "agy review",
        _ => "",
    }
}

pub(crate) fn key_lane(key: &str) -> &'static str {
    if key.ends_with("-ios") || key.contains("-ios-r") {
        "iOS"
    } else if key.ends_with("-android") || key.contains("-android-r") {
        "Android"
    } else if key.ends_with("-review-cli") {
        "CLI review"
    } else if key.ends_with("-review-agy") {
        "agy review"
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
    /// What the headline counts as stuck: failed in the last `RECENT_HOURS`,
    /// or handed to a machine that is not answering. Each row is also in
    /// `failed` and carries `stuck` (why, in words) for the page's badge.
    stuck: Vec<Value>,
    /// needs_attention rows sent back to their repo owner (#424): counted
    /// per owner in a neutral line, never a "Needs attention" headline.
    sent_back: Vec<Value>,
    /// Every failed task of the last 30 days; each row has `age_s` (or null).
    failed: Vec<Value>,
    done: Vec<Value>,
}

/// Failed rows no older than `days`, newest first, capped like the other groups.
/// A stuck row is always kept and comes first, so the headline's "stuck"
/// line always leads to its rows (#365).
fn failed_window(rows: &[Value], days: i64) -> Value {
    let mut keep: Vec<&Value> = rows
        .iter()
        .filter(|r| is_stuck(r) || r["age_s"].as_i64().is_none_or(|a| a <= days * 86_400))
        .collect();
    keep.sort_by_key(|r| (!is_stuck(r), r["age_s"].as_i64().unwrap_or(0)));
    json!({
        "total": keep.len(),
        "rows": keep.into_iter().take(GROUP_CAP).cloned().collect::<Vec<_>>(),
    })
}

fn is_stuck(row: &Value) -> bool {
    row.get("stuck").is_some_and(|v| v.is_string())
}

/// Why a row counts as stuck, as its badge says it (#365). Each kind has its
/// own line under the headline, in this order: (row reason, one, many with
/// `{n}`).
const STUCK_FAILED: &str = "failed in the last 24 hours";
const STUCK_NEEDS: &str = "needed a look in the last 24 hours";
const STUCK_SILENT: &str = "its machine stopped answering";
const STUCK_CLOSED: &str = "the hub closed it: open too long";
const STUCK_LINES: [(&str, &str, &str); 4] = [
    (
        STUCK_FAILED,
        "1 task failed in the last 24 hours",
        "{n} tasks failed in the last 24 hours",
    ),
    (
        STUCK_NEEDS,
        "1 task needed a look in the last 24 hours",
        "{n} tasks needed a look in the last 24 hours",
    ),
    (
        STUCK_SILENT,
        "1 task is stuck on a machine that stopped answering",
        "{n} tasks are stuck on machines that stopped answering",
    ),
    (
        STUCK_CLOSED,
        "1 task was closed by the hub (open too long)",
        "{n} tasks were closed by the hub (open too long)",
    ),
];

/// What finished in the picked range (#345), newest first, capped at
/// [`DONE_CAP`], with the range in words for the tab.
fn done_window(mut rows: Vec<Value>, range: &super::history::Range) -> Value {
    rows.sort_by_key(|r| r["age_s"].as_i64().unwrap_or(i64::MAX));
    let total = rows.len();
    rows.truncate(DONE_CAP);
    json!({
        "total": total,
        "rows": rows,
        "range": range.label(),
        "short": range.short(),
    })
}

struct Problem {
    fail: bool,
    /// The Work tab that holds the rows behind this line (#365): the page
    /// turns the line into a button that opens that tab.
    tab: Option<&'static str>,
    text: String,
}

/// The run counters of a worker's `atr serve` (`run_metrics` of its last
/// `/status`, #557), as the `atr status` lines, put in the card's Details:
/// they name lanes, outcomes and phases as atr does (`verify_failed`), and
/// the card's face keeps plain words. Nothing for a worker that has not
/// answered or runs an older atr.
fn add_run_details(card: &mut Value, st: Option<&Value>, when: &When<'_>) {
    let Some(rm) = st
        .and_then(|v| v.get("run_metrics"))
        .filter(|rm| rm.get("runs").is_some())
    else {
        return;
    };
    let lines = crate::scheduler::metrics::status_lines(rm, &|t| when.stamp(t));
    let Some(details) = card.get_mut("details").and_then(Value::as_array_mut) else {
        return;
    };
    for line in lines {
        // `run lanes: code 3` -> ["Run lanes", "code 3"]
        let (k, v) = line.split_once(": ").unwrap_or(("Runs", line.as_str()));
        let mut chars = k.chars();
        let label = match chars.next() {
            Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        };
        details.push(json!([label, v]));
    }
}

fn pairs(rows: Vec<(&str, String)>) -> Value {
    json!(rows
        .into_iter()
        .filter(|(_, v)| !v.trim().is_empty() && v != "-")
        .map(|(k, v)| json!([k, v]))
        .collect::<Vec<_>>())
}

/// How far back the quota trend lines reach.
const TREND_SPAN: jiff::SignedDuration = jiff::SignedDuration::from_hours(24 * 7);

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
    let (mut up, mut down, mut expected) = (0usize, 0usize, 0usize);
    // The hub's own version of the shared lists, when it publishes them.
    let lists_version = i
        .cfg
        .shared_config
        .serve
        .then(|| crate::shared_config::Published::from_config(i.cfg).version);

    // One worker on the hub's own host carries the hub role on its card (an
    // enabled one that answers, else an enabled one, else the first); when
    // none is on that host the hub gets a card of its own below.
    let carrier: Option<&str> = i
        .cfg
        .workers
        .iter()
        .filter(|w| i.same_host.contains(&w.name))
        .min_by_key(|w| {
            let answers = i.snaps.get(&w.name).is_some_and(|s| s.status.is_some());
            match (w.enabled, answers) {
                (true, true) => 0,
                (true, false) => 1,
                _ => 2,
            }
        })
        .map(|w| w.name.as_str());
    let hub_shares_a_card = carrier.is_some();
    for w in &i.cfg.workers {
        let on_hub_host = carrier == Some(w.name.as_str());
        let snap = i.snaps.get(&w.name).cloned().unwrap_or_default();
        let hb = i.heartbeats.iter().find(|h| h.worker == w.name);
        if let Some(st) = snap.status.as_ref().filter(|_| w.enabled) {
            worker_rows(i, &when, &w.name, st, &mut groups, &mut seen);
        }
        let mut card = worker_card(
            i,
            &when,
            w,
            &snap,
            hb,
            &active,
            i.worker_samples
                .get(&w.name)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            lists_version.as_deref(),
            on_hub_host,
            &mut problems,
        );
        add_run_details(&mut card, snap.status.as_ref(), &when);
        match card.get("state").and_then(Value::as_str) {
            Some("off") | Some("resting") => {}
            Some("down") => {
                expected += 1;
                down += 1;
            }
            // Not known to be up until its first read answers, nor down.
            Some("checking") => expected += 1,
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
            tab: None,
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
            tab: None,
            fail: false,
            text: "New work is paused on the hub (resume with `atr resume` or /resume)".into(),
        });
    }
    // The stuck count, split by why, each line leading to the Failed tab
    // where those rows carry a "stuck" badge (#365).
    for (kind, one, many) in STUCK_LINES {
        let n = groups.stuck.iter().filter(|r| r["stuck"] == kind).count();
        if n > 0 {
            problems.push(Problem {
                tab: Some("failed"),
                fail: false,
                text: if n == 1 {
                    one.to_string()
                } else {
                    many.replace("{n}", &n.to_string())
                },
            });
        }
    }
    let sent_back = sent_back_line(&groups.sent_back);
    // Every expected machine is down; one still on its first read is not.
    let all_down = expected > 0 && down == expected;
    let none = i.cfg.workers.iter().filter(|w| w.enabled).count() == 0;
    if none {
        problems.insert(
            0,
            Problem {
                tab: None,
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
    } else if let Some(sb) = &sent_back {
        format!("{summary} · {sb}")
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
    // The hub on a host of its own: the hub answered this request, so its card
    // is up. It is not a worker, so it is not in the machines-up summary.
    let hub_card = (!hub_shares_a_card).then(|| hub_only_card(i));
    json!({
        "ok": true,
        "refresh_s": REFRESH.as_secs(),
        "now": when.stamp(i.now),
        "now_utc": crate::rfc3339::secs(i.now),
        "overall": {
            "level": level,
            "headline": headline,
            "summary": sub,
            "sent_back": sent_back,
            "problems": problems.iter().map(|p| {
                let mut v = json!({
                    "level": if p.fail { "fail" } else { "warn" },
                    "text": p.text,
                });
                if let Some(tab) = p.tab {
                    v["tab"] = json!(tab);
                }
                v
            }).collect::<Vec<_>>(),
        },
        "versions": crate::versions::summary(
            i.hub_version,
            &cards
                .iter()
                .filter(|c| c["state"] != "off")
                .map(|c| {
                    (
                        c["name"].as_str().unwrap_or("").to_string(),
                        c["version"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect::<Vec<_>>(),
        ),
        "workers": hub_card.into_iter().chain(cards).collect::<Vec<_>>(),
        "tasks": {
            "running": cap(groups.running),
            "waiting": cap(groups.waiting),
            "held": cap(groups.held),
            "failed_1d": failed_window(&groups.failed, FAILED_DAYS[0]),
            "failed_7d": failed_window(&groups.failed, FAILED_DAYS[1]),
            "failed_30d": failed_window(&groups.failed, FAILED_DAYS[2]),
            "done": done_window(groups.done, i.range),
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

#[allow(clippy::too_many_arguments)]
fn worker_card(
    i: &Input<'_>,
    when: &When<'_>,
    w: &WorkerEntry,
    snap: &Snap,
    hb: Option<&HubHeartbeat>,
    active: &[HubLane],
    samples: &[HubWorkerSample],
    lists_version: Option<&str>,
    hub_here: bool,
    problems: &mut Vec<Problem>,
) -> Value {
    let hm = w.zone_hm(when.now, when.tz);
    let st = snap.status.as_ref();
    let view = view_for_at(w, st, active, hm, Some(when.now));
    let push_at = hb.and_then(|h| crate::rfc3339::parse(&h.at));
    let pull_at = snap.ok_at;
    let hb_stale = hb.zip(push_at).is_some_and(|(h, t)| {
        when.secs_since(t) as u64 > crate::hub_report::stale_after(h.interval_secs)
    });
    let window_str = (w.daytime_only || !w.window_raw.is_empty()).then(|| {
        if w.window_raw.is_empty() {
            "08:00-20:00".to_string()
        } else {
            w.window_raw.clone()
        }
    });
    let off_hours = || -> Option<String> {
        if w.weekend_off(when.now) {
            Some("weekend off (Saturday and Sunday, UTC)".into())
        } else if !w.in_window(hm) {
            Some(format!(
                "outside its working hours ({})",
                window_str.as_deref().unwrap_or("08:00-20:00")
            ))
        } else {
            None
        }
    };
    // (state, word, level, note)
    let (state, word, level, note): (&str, &str, &str, String) = if !w.enabled {
        ("off", "Off", "muted", "turned off in the hub's list".into())
    } else if let Some(note) = off_hours().filter(|_| st.is_none()) {
        ("resting", "Off hours", "muted", note)
    } else if st.is_none() && pull_at.is_none() && snap.reading_since.is_some() {
        // The hub's first read of it is still running: not down yet.
        (
            "checking",
            "Checking",
            "muted",
            "the hub's first read of it is still running".into(),
        )
    } else if st.is_none() {
        let (note, prob) = if let Some(t) = pull_at {
            let a = when.ago(t);
            let missed = if snap.misses > 1 {
                format!(", {} checks in a row missed", snap.misses)
            } else {
                String::new()
            };
            (
                format!("not answering; last answered {a}{missed}"),
                format!("{} is not answering (last answered {a}{missed})", w.name),
            )
        } else if let Some(t) = push_at {
            let a = when.ago(t);
            (
                format!("not answering; last heartbeat {a}"),
                format!("{} is not answering (last heartbeat {a})", w.name),
            )
        } else {
            (
                "has not answered the hub yet".into(),
                format!("{} has not answered the hub yet", w.name),
            )
        };
        problems.push(Problem {
            tab: None,
            fail: true,
            text: prob,
        });
        ("down", "Down", "fail", note)
    } else if w.held() {
        (
            "draining",
            "Draining",
            "info",
            "finishing its work; gets nothing new".into(),
        )
    } else if let Some(note) = off_hours() {
        ("resting", "Off hours", "muted", note)
    } else {
        match &view.avail {
            Avail::Free => ("up", "Up", "ok", "idle".into()),
            Avail::CodingBusy | Avail::ProofBusy => ("up", "Up", "ok", "working".into()),
            Avail::Blocked(r) => match r.as_str() {
                "GitHub auth failing" => {
                    problems.push(Problem {
                        tab: None,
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
                        tab: None,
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
                        tab: None,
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
                tab: None,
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
    let hb_detail = hb.and_then(|h| serde_json::from_str::<Value>(&h.detail).ok());
    let slots = if let Some(st) = st {
        slots_from_parts(st.pointer("/host/slots"), st.pointer("/host/heavy"), false)
    } else {
        let last_slots = snap
            .last_slots
            .as_ref()
            .or_else(|| hb_detail.as_ref().and_then(|d| d.get("slots")));
        slots_from_parts(last_slots, snap.last_heavy.as_ref(), true)
    };
    let (cpu, memory) = st.map(compute_texts).unwrap_or((None, None));
    let compute = st.and_then(|v| compute_json(v, i.cfg.hub.placement_max_load));
    let hardware = st.and_then(hardware_text);
    let disk = st
        .and_then(|v| v.pointer("/host/compute/free_disk_mb"))
        .and_then(Value::as_u64)
        .map(format_disk_free);
    let (now_running, running_total) = st
        .map(|v| worker_running_rows(i, &w.name, v))
        .unwrap_or_default();
    let recent = st
        .map(|v| worker_recent_rows(i, when, v))
        .unwrap_or_default();
    // #466: a coding-only worker says so instead of an empty "Can test".
    let (caps, cap_text) = if w.proof {
        (
            w.capabilities.join(", "),
            capabilities_text(&w.capabilities, st),
        )
    } else {
        (
            "nothing: coding only (proof = false)".to_string(),
            CODING_ONLY.to_string(),
        )
    };
    let live_caps = st
        .filter(|_| w.proof)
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
    let version = worker_version(st, hb);
    let skew = version_skew(&version, i.hub_version);
    let behind = skew == Some(Skew::Behind);
    let lanes_here = active.iter().filter(|l| l.worker == w.name).count();
    let push_heartbeat = push_at.map(|t| {
        json!({
            "text": when.ago(t),
            "at": when.stamp(t),
            "utc": crate::rfc3339::secs(t),
            "stale": hb_stale,
        })
    });
    let status_read = pull_at.map(|t| {
        json!({
            "text": when.ago(t),
            "at": when.stamp(t),
            "utc": crate::rfc3339::secs(t),
        })
    });
    let heartbeat = match (push_at, pull_at) {
        (Some(pu), Some(pl)) => {
            if pu >= pl {
                json!({"text": when.ago(pu), "at": when.stamp(pu), "utc": crate::rfc3339::secs(pu), "source": "push"})
            } else {
                json!({"text": when.ago(pl), "at": when.stamp(pl), "utc": crate::rfc3339::secs(pl), "source": "status"})
            }
        }
        (Some(pu), None) => {
            json!({"text": when.ago(pu), "at": when.stamp(pu), "utc": crate::rfc3339::secs(pu), "source": "push"})
        }
        (None, Some(pl)) => {
            json!({"text": when.ago(pl), "at": when.stamp(pl), "utc": crate::rfc3339::secs(pl), "source": "status"})
        }
        (None, None) => Value::Null,
    };
    let error = (st.is_none() && !snap.error.trim().is_empty()).then(|| clip(&snap.error, 160));
    let slow = st.and_then(|_| slow_hint(snap, when));
    json!({
        "name": w.name,
        "roles": if hub_here { json!(["hub", "worker"]) } else { json!(["worker"]) },
        "roles_text": if hub_here { "hub and worker" } else { "worker" },
        "state": state,
        "word": word,
        "level": level,
        "note": note,
        "heartbeat": heartbeat,
        "push_heartbeat": push_heartbeat,
        "status_read": status_read,
        "hardware": hardware,
        "disk": disk,
        "capabilities": cap_text,
        "version": version,
        // The same words as `atr status` and /hosts: `atr 0.1.81 (behind the hub)`.
        "version_label": crate::versions::label(&version, i.hub_version),
        "version_behind": behind,
        "version_ahead": skew == Some(Skew::Ahead),
        "window": window_str,
        "drain": w.held(),
        "error": error,
        "slow": slow,
        "compute": compute,
        "slots": slots,
        "lists": lists,
        "running": now_running,
        "running_total": running_total,
        "recent": recent,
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
            ("Where it runs", match (w.local, hub_here, i.same_host.contains(&w.name)) {
                (true, _, _) => "in the hub's own process".to_string(),
                (false, true, _) => "its own service, on the hub's host (this card is both roles)".to_string(),
                (false, false, true) => "its own service, on the hub's host".to_string(),
                (false, false, false) => "its own service".to_string(),
            }),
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

/// The host part of a `status_url`, lower case, no brackets or port.
fn url_host(url: &str) -> String {
    let url = url.trim();
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let host = if let Some(v6) = auth.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        auth.split(':').next().unwrap_or("")
    };
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The names of the `[[worker]]`s that run on the hub's own host: the
/// in-process worker, one reached by `localhost` or a loopback address, one
/// whose `status_url` names the hub's host in full (not by its first label
/// only), and one whose address `here` says belongs to this host (a
/// non-loopback address of it, by number or by name).
pub(crate) fn same_host_workers(
    workers: &[WorkerEntry],
    hub_host: Option<&str>,
    here: &dyn Fn(&str) -> bool,
) -> HashSet<String> {
    let mine = hub_host.map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase());
    workers
        .iter()
        .filter(|w| {
            if w.local {
                return true;
            }
            let host = url_host(&w.status_url);
            host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|a| a.is_loopback())
                || mine.as_deref().is_some_and(|m| !m.is_empty() && m == host)
                || (!host.is_empty() && here(&host))
        })
        .map(|w| w.name.clone())
        .collect()
}

/// Whether `host` (an address or a name) is an address of this machine: a
/// loopback address, or one a socket can bind here. A name is resolved on a
/// thread of its own that records its answer for [`HERE_TTL`] when it ends, so
/// a slow resolver costs the page at most [`RESOLVE_LIMIT`] once, never starts
/// a second lookup of the same name while one runs, and a late answer is used
/// by the next call.
pub(crate) fn address_is_here(host: &str) -> bool {
    static MEMO: std::sync::LazyLock<HereMemo> = std::sync::LazyLock::new(Default::default);
    here_with(
        &MEMO,
        host,
        RESOLVE_LIMIT,
        std::sync::Arc::new(|name: &str| -> Vec<std::net::IpAddr> {
            use std::net::ToSocketAddrs;
            (name, 0u16)
                .to_socket_addrs()
                .map(|it| it.map(|sa| sa.ip()).collect())
                .unwrap_or_default()
        }),
    )
}

#[derive(Default, Clone)]
struct HereEntry {
    /// The last finished answer and when it ended.
    done: Option<HereAnswer>,
    /// A lookup is running since then.
    pending: Option<std::time::Instant>,
    /// Counts the lookups started for this name; only the newest one may
    /// record its answer or end `pending`.
    generation: u64,
}

/// When an answer ended, what it said and how long it holds.
#[derive(Clone, Copy)]
struct HereAnswer {
    at: std::time::Instant,
    here: bool,
    ttl: Duration,
}

/// Name -> the addresses it resolves to.
type Resolver = std::sync::Arc<dyn Fn(&str) -> Vec<std::net::IpAddr> + Send + Sync>;

type HereMemo = std::sync::Mutex<std::collections::HashMap<String, HereEntry>>;

fn ip_is_here(a: std::net::IpAddr) -> bool {
    let a = a.to_canonical();
    // The unspecified address binds anywhere: it is nobody's address.
    !a.is_unspecified() && (a.is_loopback() || std::net::UdpSocket::bind((a, 0)).is_ok())
}

fn here_with(memo: &'static HereMemo, host: &str, wait: Duration, resolve: Resolver) -> bool {
    use std::time::Instant;
    if let Ok(a) = host.parse::<std::net::IpAddr>() {
        return ip_is_here(a);
    }
    let (stale, generation) = {
        let mut m = crate::util::lock_or_recover(memo);
        let e = m.entry(host.to_string()).or_default();
        if let Some(d) = e.done.filter(|d| d.at.elapsed() < d.ttl) {
            return d.here;
        }
        let stale = e.done.is_some_and(|d| d.here);
        if e.pending.is_some_and(|t| t.elapsed() < RESOLVE_STUCK) {
            // One lookup of a name at a time; its answer lands in the memo.
            return stale;
        }
        e.pending = Some(Instant::now());
        e.generation += 1;
        (stale, e.generation)
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let name = host.to_string();
    std::thread::spawn(move || {
        let ips = resolve(&name);
        // A name that gave no address (an error) is asked again soon, so a
        // brief failure does not hide a co-located worker for long.
        let ttl = if ips.is_empty() {
            HERE_NEGATIVE_TTL
        } else {
            HERE_TTL
        };
        let v = ips.into_iter().any(ip_is_here);
        if let Some(e) = crate::util::lock_or_recover(memo).get_mut(&name) {
            // A lookup that was given up on must not undo a newer one.
            if e.generation == generation {
                e.done = Some(HereAnswer {
                    at: Instant::now(),
                    here: v,
                    ttl,
                });
                e.pending = None;
            }
        }
        let _ = tx.send(v);
    });
    rx.recv_timeout(wait).unwrap_or(stale)
}

const HERE_TTL: Duration = Duration::from_secs(300);
/// How long a lookup that gave no address holds.
const HERE_NEGATIVE_TTL: Duration = Duration::from_secs(15);
/// The longest a page waits for one name to resolve.
const RESOLVE_LIMIT: Duration = Duration::from_secs(1);
/// A lookup that has not ended after this long is taken for lost and may be
/// started again.
const RESOLVE_STUCK: Duration = Duration::from_secs(60);

/// This host's name, looked up once. `None` when `hostname` fails or says
/// nothing: nothing is then matched by name and the card is just `hub`.
pub(crate) fn hub_host_name() -> Option<&'static str> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(crate::selfheal::hostname_opt).as_deref()
}

/// The card of a hub that runs on a host with no worker of this hub.
fn hub_only_card(i: &Input<'_>) -> Value {
    // Never the name of a worker card: the page keys open cards by name.
    let taken = |n: &str| i.cfg.workers.iter().any(|w| w.name == n);
    let base = i
        .hub_host
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .unwrap_or("hub");
    // `base`, `base (hub)`, `base (hub 2)`, `base (hub 3)`, …: the first free.
    let name = (0usize..)
        .map(|n| match n {
            0 => base.to_string(),
            1 => format!("{base} (hub)"),
            n => format!("{base} (hub {n})"),
        })
        .find(|c| !taken(c))
        .unwrap_or_default();
    json!({
        "name": name,
        "hub_only": true,
        "roles": ["hub"],
        "roles_text": "hub",
        "state": "up",
        "word": "Up",
        "level": "ok",
        "note": "runs the hub",
        "version": i.hub_version,
        "version_label": format!("atr {}", i.hub_version),
        "version_behind": false,
        "version_ahead": false,
        "drain": false,
        "running": [],
        "running_total": 0,
        "recent": [],
        "history": Value::Null,
        "details": pairs(vec![
            ("atr version", i.hub_version.to_string()),
            ("Where it runs", "the hub's own host, with no worker of this hub".to_string()),
        ]),
    })
}

/// A worker that still counts as answering but was slow about it (the card
/// stays up and says this instead of down): a read or two missed, a read
/// running longer than the page waits, or a last answer that took that long.
fn slow_hint(snap: &Snap, when: &When<'_>) -> Option<String> {
    let wait = PAGE_WAIT.as_secs() as i64;
    if snap.misses > 0 {
        let last = snap
            .ok_at
            .map(|t| format!("; last answered {}", when.ago(t)))
            .unwrap_or_default();
        return Some(format!(
            "slow to answer: {} of {} checks missed{last}",
            snap.misses.min(DOWN_AFTER_MISSES),
            DOWN_AFTER_MISSES
        ));
    }
    if let Some(t) = snap.reading_since.filter(|t| when.secs_since(*t) >= wait) {
        return Some(format!(
            "slow to answer: a read has been running for {}",
            span_text(when.secs_since(t))
        ));
    }
    snap.took.filter(|d| d.as_secs() as i64 >= wait).map(|d| {
        format!(
            "slow to answer: the last read took {:.1} s",
            d.as_secs_f64()
        )
    })
}

pub(crate) fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let s = v.trim();
    let s = s
        .strip_prefix('v')
        .or_else(|| s.strip_prefix('V'))
        .unwrap_or(s);
    let core = s.split([' ', '-', '+']).next()?.trim();
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next()?.parse().ok()?;
    let patch: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// A worker's atr release: its last `/status` read, else its last heartbeat.
fn worker_version(st: Option<&Value>, hb: Option<&HubHeartbeat>) -> String {
    st.map(|v| s(v, "version").to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| hb.map(|h| h.version.clone()).filter(|v| !v.is_empty()))
        .unwrap_or_default()
}

/// The hub's `/status` `hub_versions` (#418): every enabled worker's release
/// against this hub's, by [`crate::versions::summary`], from the same reads
/// the dashboard uses (last `/status`, else last heartbeat).
pub fn host_versions(db: &Db, fleet: &FleetState, cfg: &Config) -> Value {
    let snaps = fleet.hub_view.snapshot();
    let heartbeats = db.hub_heartbeats().unwrap_or_default();
    let hosts: Vec<(String, String)> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled)
        .map(|w| {
            let st = snaps.get(&w.name).and_then(|x| x.status.as_ref());
            let hb = heartbeats.iter().find(|h| h.worker == w.name);
            (w.name.clone(), worker_version(st, hb))
        })
        .collect();
    crate::versions::summary(crate::VERSION, &hosts)
}

/// True when `worker` parses as a lower `major.minor.patch` version than `hub`.
pub fn version_behind(worker: &str, hub: &str) -> bool {
    version_skew(worker, hub) == Some(Skew::Behind)
}

/// How a worker's atr version stands against its hub's (#418).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skew {
    /// The worker runs an older release than the hub.
    Behind,
    /// The worker runs a newer release than the hub.
    Ahead,
}

impl Skew {
    pub fn word(self) -> &'static str {
        match self {
            Skew::Behind => "behind",
            Skew::Ahead => "ahead",
        }
    }

    /// `behind the hub` / `ahead of the hub`.
    pub fn of_hub(self) -> &'static str {
        match self {
            Skew::Behind => "behind the hub",
            Skew::Ahead => "ahead of the hub",
        }
    }
}

/// `Some` when both versions parse as `major.minor.patch` and differ. The git
/// sha in brackets is not compared: two builds of one release are the same
/// version. `None` when they match or either one does not parse.
pub fn version_skew(worker: &str, hub: &str) -> Option<Skew> {
    match (parse_semver(worker), parse_semver(hub)) {
        (Some(w), Some(h)) if w < h => Some(Skew::Behind),
        (Some(w), Some(h)) if w > h => Some(Skew::Ahead),
        _ => None,
    }
}

fn format_disk_free(mb: u64) -> String {
    if mb < 1024 {
        format!("{mb} MB free")
    } else if mb < 10 * 1024 {
        format!("{:.1} GB free", mb as f64 / 1024.0)
    } else {
        format!("{:.0} GB free", mb as f64 / 1024.0)
    }
}

fn hardware_text(st: &Value) -> Option<String> {
    let c = compute_from_status(st)?;
    let mut parts = vec![if c.cores == 1 {
        "1 core".to_string()
    } else {
        format!("{} cores", c.cores)
    }];
    if let Some(total) = c.total_mb.filter(|t| *t > 0) {
        parts.push(format!("{:.0} GB", total as f64 / 1024.0));
    }
    Some(parts.join(" · "))
}

/// The "Can test" line of a worker card for `[[worker]] proof = false`.
const CODING_ONLY: &str = "nothing, coding only";

fn capabilities_text(configured: &[String], st: Option<&Value>) -> String {
    if configured.is_empty() {
        return String::new();
    }
    let Some(obj) = st
        .and_then(|v| v.get("capabilities"))
        .and_then(Value::as_object)
    else {
        return configured.join(", ");
    };
    let states: Vec<Option<bool>> = configured
        .iter()
        .map(|c| obj.get(c.as_str()).and_then(Value::as_bool))
        .collect();
    if states.iter().all(|s| *s == Some(true)) {
        let joined = configured.join(", ");
        return match configured.len() {
            1 => format!("{joined} (ready)"),
            2 => format!("{joined} (both ready)"),
            _ => format!("{joined} (all ready)"),
        };
    }
    if states.iter().any(|s| s.is_some()) {
        return configured
            .iter()
            .zip(states)
            .map(|(c, ready)| match ready {
                Some(true) => format!("{c} (ready)"),
                Some(false) => format!("{c} (not ready)"),
                None => c.clone(),
            })
            .collect::<Vec<_>>()
            .join(", ");
    }
    configured.join(", ")
}

fn compute_json(st: &Value, fallback_max_load: f64) -> Option<Value> {
    let c = compute_from_status(st)?;
    let cores = c.cores.max(1);
    let load1 = c.load_milli as f64 / 1000.0;
    let load_per_core = load1 / cores as f64;
    let load_pct = (load_per_core * 100.0).round() as i64;
    let max_load = c
        .max_load_milli
        .map(|m| m as f64 / 1000.0)
        .unwrap_or(fallback_max_load);
    let load_level = if max_load > 0.0 && load_per_core >= max_load {
        "fail"
    } else if max_load > 0.0 && load_per_core >= max_load * 0.75 {
        "warn"
    } else {
        "ok"
    };
    let load_text = format!("{load1:.2} · {load_pct}%");
    let pressure = st
        .pointer("/host/memory_pressure")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "unknown");
    let swap_used_mb = st.pointer("/host/swap_used_mb").and_then(Value::as_u64);
    let (mem_used_pct, mem_text, mem_level) = match (c.available_mb, c.total_mb.filter(|t| *t > 0))
    {
        (Some(avail), Some(total)) => {
            let used_mb = total.saturating_sub(avail);
            let pct = ((used_mb as f64 / total as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u64;
            let text = crate::host::memory_free_text(avail, Some(total));
            let lvl = if pressure == Some("critical") || pct >= 90 {
                "fail"
            } else if pressure == Some("warn") || pct >= 80 {
                "warn"
            } else {
                "ok"
            };
            (Some(pct), Some(text), Some(lvl))
        }
        _ => (None, None, None),
    };
    let mut mem_parts = Vec::new();
    if let Some(p) = pressure {
        mem_parts.push(format!("pressure {p}"));
    }
    if let Some(swap) = swap_used_mb {
        let swap_s = if swap == 0 {
            "swap 0".to_string()
        } else if swap >= 1024 {
            format!("swap {:.1} GB", swap as f64 / 1024.0)
        } else {
            format!("swap {swap} MB")
        };
        mem_parts.push(swap_s);
    }
    let mem_note = (!mem_parts.is_empty()).then(|| mem_parts.join(" · "));
    Some(json!({
        "cores": cores,
        "load1": load1,
        "load_per_core": load_per_core,
        "load_pct": load_pct,
        "load_text": load_text,
        "max_load": max_load,
        "load_level": load_level,
        "mem_avail_mb": c.available_mb,
        "mem_total_mb": c.total_mb,
        "mem_used_pct": mem_used_pct,
        "mem_text": mem_text,
        "mem_level": mem_level,
        "mem_pressure": pressure,
        "swap_used_mb": swap_used_mb,
        "mem_note": mem_note,
        "free_disk_mb": st.pointer("/host/compute/free_disk_mb").and_then(Value::as_u64),
    }))
}

fn slots_from_parts(slots: Option<&Value>, heavy: Option<&Value>, last_known: bool) -> Value {
    let pair = |root: Option<&Value>, key: &str| -> Option<(u64, u64)> {
        let o = root?.get(key)?;
        Some((o.get("inflight")?.as_u64()?, o.get("max")?.as_u64()?))
    };
    let mut rows: Vec<Value> = ["coding", "testing", "research", "total"]
        .iter()
        .filter_map(|k| {
            let (used, max) = pair(slots, k)?;
            (max > 0).then(|| {
                let shown_used = if last_known { 0 } else { used };
                json!({
                    "name": k,
                    "used": shown_used,
                    "max": max,
                    "free": max.saturating_sub(shown_used),
                })
            })
        })
        .collect();
    if let Some(h) = heavy {
        let max = h.get("max").and_then(Value::as_u64).unwrap_or(0);
        if max > 0 {
            let atr = h.get("atr").and_then(Value::as_u64).unwrap_or(0);
            let ext = h.get("external").and_then(Value::as_u64).unwrap_or(0);
            let used = if last_known {
                0
            } else {
                atr.saturating_add(ext)
            };
            rows.push(json!({
                "name": "heavy",
                "used": used,
                "max": max,
                "free": max.saturating_sub(used),
            }));
        }
    }
    if last_known {
        if rows.is_empty() {
            return Value::Null;
        }
        return json!({
            "text": "last known slots",
            "rows": rows,
            "last_known": true,
        });
    }
    let text = match pair(slots, "total") {
        Some((used, max)) if max > 0 => {
            let free = max.saturating_sub(used);
            format!("{free} of {max} slots free")
        }
        _ if !rows.is_empty() => rows
            .iter()
            .filter(|r| r["name"] != "total" && r["name"] != "heavy")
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
    let text = if text.is_empty() {
        "no slot limit set".to_string()
    } else {
        text
    };
    json!({"text": text, "rows": rows})
}

fn pr_label(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if let Some((_, num)) = trimmed.rsplit_once("/pull/") {
        if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
            return format!("PR #{num}");
        }
    }
    "PR".to_string()
}

fn task_class(t: &Value, lane_kind: Option<&str>) -> &'static str {
    match lane_kind {
        Some("proof") => return "testing",
        Some("research" | "review") => return "research",
        Some("coding") => return "coding",
        _ => {}
    }
    let key = s(t, "key");
    if crate::telegram::is_assistant_key(key) || key.starts_with("cli-") {
        return "";
    }
    if crate::hub::is_proof_key(key) {
        return "testing";
    }
    let output = s(t, "output");
    if matches!(output, "pr" | "branch" | "patch") {
        return "coding";
    }
    let workspace = s(t, "workspace");
    if matches!(output, "text" | "triage" | "issue_comment") || workspace == "none" {
        return "research";
    }
    "coding"
}

fn task_display(t: &Value) -> (String, String) {
    let key = s(t, "key");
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
    if !title.is_empty() {
        (title, what)
    } else if issue.is_some() {
        (what, String::new())
    } else {
        (key.to_string(), what)
    }
}

fn worker_running_rows(i: &Input<'_>, machine: &str, st: &Value) -> (Vec<Value>, usize) {
    let groups = crate::status::groups_view(st);
    let Some(items) = groups.get("running").and_then(Value::as_array) else {
        return (Vec::new(), 0);
    };
    let mut out = Vec::new();
    for t in items {
        let key = s(t, "key");
        if key.is_empty() {
            continue;
        }
        let lane_kind = i
            .lanes
            .iter()
            .find(|l| l.worker == machine && l.task_key == key)
            .map(|l| l.kind.as_str());
        let (title, what) = task_display(t);
        let since = t
            .get("elapsed_s")
            .and_then(Value::as_i64)
            .map(span_text)
            .unwrap_or_default();
        let url = http_url(s(t, "pr_url")).or_else(|| http_url(s(t, "issue_url")));
        out.push(json!({
            "title": title,
            "what": what,
            "since": since,
            "url": url,
            "provider": s(t, "provider"),
            "class": task_class(t, lane_kind),
            "progress": clip(s(t, "progress"), 160),
        }));
    }
    let total = out.len();
    out.truncate(RECENT_CAP);
    (out, total)
}

fn worker_recent_rows(i: &Input<'_>, when: &When<'_>, st: &Value) -> Vec<Value> {
    let cfg = i.cfg;
    let updated: HashMap<&str, Timestamp> = st
        .get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t.get("key")?.as_str()?, super::policy::task_time(t)?)))
        .collect();
    let groups = crate::status::groups_view(st);
    struct RecentRow {
        at: Option<Timestamp>,
        val: Value,
    }
    let mut rows = Vec::new();
    for (bucket_key, is_fail) in [("done", false), ("failing", true)] {
        let Some(items) = groups.get(bucket_key).and_then(Value::as_array) else {
            continue;
        };
        for t in items {
            let key = s(t, "key");
            if key.is_empty() || crate::telegram::is_assistant_key(key) || key.starts_with("cli-") {
                continue;
            }
            let status = s(t, "status");
            if is_fail && status == "cancelled" {
                continue;
            }
            let at = updated
                .get(key)
                .copied()
                .or_else(|| super::policy::task_time(t));
            let (title, what) = task_display(t);
            let pr_url = http_url(s(t, "pr_url"));
            let issue_url = http_url(s(t, "issue_url"));
            let url = pr_url.or(issue_url);
            let pr_text = pr_url.map(pr_label);
            let level = if !is_fail {
                "ok"
            } else if status == "needs_attention" {
                "warn"
            } else {
                "fail"
            };
            let why = if is_fail {
                let w = clip(s(t, "why"), 160);
                if status == "needs_attention" {
                    // #424: say who has it; a merged or closed item waits on nobody.
                    let ended = ended_since(i, t);
                    let lead = match (sent_back_owner(cfg, t), &ended) {
                        (Some(o), _) => Some(format!("sent back to {o}")),
                        (None, Some(_)) => Some("needed a look".to_string()),
                        (None, None) if w.is_empty() => Some("needs a look".to_string()),
                        (None, None) => None,
                    };
                    let lead = match (lead, ended) {
                        (Some(l), Some(e)) => Some(format!("{l}, {e}")),
                        (l, _) => l,
                    };
                    match (lead, w.is_empty()) {
                        (Some(l), true) => l,
                        (Some(l), false) => format!("{l}: {w}"),
                        (None, _) => w,
                    }
                } else if w.is_empty() {
                    "failed".to_string()
                } else {
                    w
                }
            } else {
                String::new()
            };
            rows.push(RecentRow {
                at,
                val: json!({
                    "level": level,
                    "title": title,
                    "what": what,
                    "provider": s(t, "provider"),
                    "when": at.map(|a| when.stamp(a)),
                    "ago": at.map(|a| when.ago(a)),
                    "url": url,
                    "pr_url": pr_url,
                    "pr_text": pr_text,
                    "why": why,
                }),
            });
        }
    }
    rows.sort_by_key(|a| std::cmp::Reverse(a.at));
    rows.into_iter().take(RECENT_CAP).map(|r| r.val).collect()
}

/// (`45%`, `21.0 of 48 GB available (43%)`) from the compute a worker reports; the
/// memory is `21.0 GB available` from a worker that does not report its RAM.
fn compute_texts(st: &Value) -> (Option<String>, Option<String>) {
    let Some(c) = compute_from_status(st) else {
        return (None, None);
    };
    let cores = c.cores.max(1) as f64;
    let load = (c.load_milli as f64 / 1000.0 / cores * 100.0).round() as i64;
    (Some(format!("{load}%")), c.memory_text())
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
    let proof_miss = proof_misses(st);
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
            let mut recent_failure = false;
            let missed = (bucket == Bucket::Done)
                .then(|| proof_miss.get(key))
                .flatten();
            // A needs_attention task whose pull request (or issue) GitHub has
            // merged or closed since waits on nobody: listed, never stuck.
            let ended = (bucket == Bucket::Failing && status == "needs_attention")
                .then(|| ended_since(i, t))
                .flatten();
            let (group, reason, since): (&mut Vec<Value>, String, String) = match bucket {
                // A proof lane that did not pass is listed with the failures.
                Bucket::Done if missed.is_some() => {
                    if at.is_some_and(|a| when.secs_since(a) > FAILED_DAYS[2] * 86_400) {
                        continue;
                    }
                    recent_failure = at.is_none_or(|a| when.recent(a));
                    (
                        &mut out.failed,
                        missed.cloned().unwrap_or_default(),
                        at.map(|a| when.ago(a)).unwrap_or_default(),
                    )
                }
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
                    if at.is_some_and(|a| when.secs_since(a) > FAILED_DAYS[2] * 86_400) {
                        continue;
                    }
                    recent_failure = at.is_none_or(|a| when.recent(a));
                    let lead = if status == "needs_attention" {
                        let lead = match sent_back_owner(i.cfg, t) {
                            Some(o) => format!("sent back to {o}"),
                            None if ended.is_some() => "needed a look".to_string(),
                            None => "needs a look".to_string(),
                        };
                        match &ended {
                            Some(e) => format!("{lead}, {e}"),
                            None => lead,
                        }
                    } else {
                        "failed".to_string()
                    };
                    let reason = if why.is_empty() {
                        lead
                    } else {
                        format!("{lead}: {why}")
                    };
                    (
                        &mut out.failed,
                        reason,
                        at.map(|a| when.ago(a)).unwrap_or_default(),
                    )
                }
                Bucket::Done => {
                    if !at.is_some_and(|a| i.range.holds(i.now, a)) {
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
            let finished = matches!(bucket, Bucket::Done | Bucket::Failing);
            let elapsed_s = finished
                .then(|| {
                    t.get("elapsed_s")
                        .and_then(Value::as_i64)
                        .filter(|&s| s >= 0)
                })
                .flatten();
            let tokens = finished
                .then(|| t.get("tokens").and_then(Value::as_i64).filter(|&n| n > 0))
                .flatten();
            let cost_usd = finished
                .then(|| {
                    t.get("cost_usd")
                        .and_then(Value::as_f64)
                        .filter(|c| c.is_finite() && *c >= 0.0)
                })
                .flatten();
            let metrics = metrics_summary(elapsed_s, tokens, cost_usd);
            let note = match (metrics.is_empty(), hub_note.is_empty()) {
                (true, _) => hub_note,
                (false, true) => metrics,
                (false, false) => format!("{metrics} · {hub_note}"),
            };
            // No title: an issue reads as `repo #N`; anything else has only its name.
            let (shown_title, shown_what) = if !title.is_empty() {
                (title, what)
            } else if issue.is_some() {
                (what, String::new())
            } else {
                (key.to_string(), what)
            };
            let class = match (lane, s(t, "role")) {
                ("", "" | "worker") => "coding".to_string(),
                ("", role) => role.to_string(),
                _ => "testing".to_string(),
            };
            let mut row = json!({
                "id": format!("{machine}/{key}"),
                "title": shown_title,
                "what": shown_what,
                "machine": machine,
                "provider": s(t, "provider"),
                "repo": repo,
                "class": class,
                "age_s": at.map(|a| when.secs_since(a)),
                "reason": reason,
                "since": since,
                "note": note,
                "links": links,
                "details": pairs(vec![
                    ("Task name on the machine", key.to_string()),
                    ("State on the machine", crate::status::display_status(status).to_string()),
                    ("Provider", provider),
                    ("Why this provider", s(t, "route_reason").to_string()),
                    ("Duration", elapsed_s.map(span_text).unwrap_or_default()),
                    ("Tokens", tokens.map(tokens_text).unwrap_or_default()),
                    ("Cost", cost_usd.map(cost_text).unwrap_or_default()),
                    ("Last change", at.map(|a| when.stamp(a)).unwrap_or_default()),
                ]),
            });
            // The Time column sorts on seconds, not on its text: a running
            // row counts from its start, the others from their last change.
            row["since_s"] = if matches!(bucket, Bucket::Running) {
                t.get("elapsed_s")
                    .and_then(Value::as_i64)
                    .filter(|&s| s >= 0)
                    .into()
            } else {
                row["age_s"].clone()
            };
            if finished {
                row["elapsed_s"] = json!(elapsed_s);
                row["tokens"] = json!(tokens);
                row["cost_usd"] = json!(cost_usd);
            }
            // #424: a needs_attention task its repo owner handles is not
            // stuck on a person; it is counted as sent back to that owner.
            let owner = (status == "needs_attention")
                .then(|| sent_back_owner(i.cfg, t))
                .flatten();
            if let Some(o) = &owner {
                row["sent_back_to"] = json!(o);
            }
            if let Some(e) = &ended {
                row["ended"] = json!(e);
            }
            if recent_failure && ended.is_none() {
                if let Some(o) = owner {
                    row["sent_back"] = json!(o);
                    out.sent_back.push(row.clone());
                } else {
                    row["stuck"] = json!(if status == "needs_attention" {
                        STUCK_NEEDS
                    } else {
                        STUCK_FAILED
                    });
                    out.stuck.push(row.clone());
                }
            }
            group.push(row);
        }
    }
}

/// #362: a proof lane that ended green without `VERDICT: PASS` did not
/// pass. Only a row with a `verdict` field (a proof lane on a worker that
/// reads verdicts) is judged.
fn proof_misses(st: &Value) -> HashMap<&str, String> {
    st.get("tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let verdict = t.get("verdict")?;
            let key = t.get("key")?.as_str()?;
            use crate::lane_verdict::Verdict;
            let word = verdict.as_str().unwrap_or("").trim();
            let parsed = Verdict::from_word(word);
            if parsed == Some(Verdict::Pass) {
                return None;
            }
            let line = clip(s(t, "verdict_line"), 160);
            let reason = match (parsed, line.is_empty()) {
                _ if word.is_empty() => "not proven: its last message has no verdict".to_string(),
                (Some(Verdict::Fail), true) => "proof failed".to_string(),
                (Some(Verdict::Fail), false) => format!("proof failed: {line}"),
                (_, true) => format!("not proven: {}", word.to_lowercase()),
                (_, false) => format!("not proven: {line}"),
            };
            Some((key, reason))
        })
        .collect()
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
                    | "ack_prior_outcome"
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
        "review" => "",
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
                "provider": "",
                "repo": l.repo,
                "class": "",
                "age_s": created.map(|c| when.secs_since(c)),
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
            "assigned" if crate::db::reassign_mark(&l.detail).is_some() => out.waiting.push(row(
                "a move was asked for; the hub moves it at its next check".into(),
                since,
            )),
            "assigned" if st.is_none() => {
                let mut r = row(
                    format!(
                        "{} is not answering ({} of {} checks missed); the hub moves or fails it after that",
                        l.worker,
                        l.misses.clamp(0, super::MISS_LIMIT),
                        super::MISS_LIMIT
                    ),
                    since,
                );
                r["stuck"] = json!(STUCK_SILENT);
                out.stuck.push(r.clone());
                out.failed.push(r);
            }
            "assigned" => {
                let limit = i.cfg.hub.ack_timeout;
                let mut reason = format!("handed to {}, not started yet", l.worker);
                // #363: the machine still has a run from before the hand-over.
                if l.detail.starts_with("waiting: ") {
                    reason = format!(
                        "handed to {}, which is still busy with a run of it from before; only a new run counts",
                        l.worker
                    );
                } else if !limit.is_zero() && !l.intake.is_empty() {
                    reason.push_str(&format!(
                        "; the hub moves it if it has not started within {}",
                        span_text(limit.as_secs() as i64)
                    ));
                }
                out.waiting.push(row(reason, since));
            }
            "failed" | "expired" | "not_proven" if created.is_some_and(|c| when.recent(c)) => {
                let d = l.detail.trim();
                let (reason, kind) = if l.state == super::policy::NOT_PROVEN {
                    let r = if d.is_empty() {
                        "not proven".to_string()
                    } else {
                        format!("not proven: {}", clip(d, 160))
                    };
                    (r, STUCK_FAILED)
                } else if d.contains("no ack") {
                    (
                        "no machine started it in time; the hub gave it back".to_string(),
                        STUCK_FAILED,
                    )
                } else if d.contains("unreachable") {
                    (
                        format!("{} stopped answering while it had this task", l.worker),
                        STUCK_SILENT,
                    )
                } else if l.state == "expired" {
                    ("open too long; the hub closed it".to_string(), STUCK_CLOSED)
                } else if d.is_empty() {
                    ("failed".to_string(), STUCK_FAILED)
                } else {
                    (format!("failed: {}", clip(d, 160)), STUCK_FAILED)
                };
                let mut r = row(reason, since);
                r["stuck"] = json!(kind);
                out.stuck.push(r.clone());
                out.failed.push(r);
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
        "provider": "",
        "repo": repo,
        "class": "",
        "age_s": Value::Null,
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
        /// The reset time has passed: the number is an old read.
        stale: bool,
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
                // A window whose reset time has passed holds an old number:
                // kept, but flagged "stale read", never shown as current.
                let read = Read {
                    machine: w.name.clone(),
                    pct: (ratio * 100.0).clamp(0.0, 100.0),
                    resets: win.resets_at,
                    stale: win.resets_at.is_some_and(|t| t <= i.now),
                };
                match wins.iter_mut().find(|(n, _)| n == &win.name) {
                    Some((_, v)) => v.push(read),
                    None => wins.push((win.name.clone(), vec![read])),
                }
            }
        }
    }
    let stale_bar = |label: String, r: &Read| {
        json!({
            "label": label,
            "pct": r.pct.round() as i64,
            "level": "warn",
            "word": "stale read",
            "stale": true,
            "resets": r.resets.map(|t| format!("reset time passed ({}); last read {}%", when.stamp(t), r.pct.round() as i64)),
            "machines": [r.machine.clone()],
        })
    };
    let bar = |provider: &str,
               window: &str,
               label: String,
               pct: f64,
               resets: Option<Timestamp>,
               machines: Vec<String>| {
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
            "stale": false,
            "resets": resets.map(|t| format!("resets {} ({})", when.stamp(t), format_args!("in {}", span_text((t - i.now).as_secs())))),
            "trend": machines.first().and_then(|m| {
                super::quota_trend::series(i.samples, m, provider, window, i.now - TREND_SPAN, i.now)
            }),
            "machines": machines,
        })
    };
    let mut rows = Vec::new();
    let mut silent = Vec::new();
    let mut why: BTreeMap<String, &'static str> = BTreeMap::new();
    for name in order.into_iter().filter(|n| owned.contains(n)) {
        let wins = by.remove(&name).unwrap_or_default();
        let mut bars = Vec::new();
        let mut stale_bars = Vec::new();
        for (win, all_reads) in wins {
            let label = window_label(&win);
            let (stale, reads): (Vec<Read>, Vec<Read>) =
                all_reads.into_iter().partition(|r| r.stale);
            for r in &stale {
                stale_bars.push(stale_bar(format!("{label} · {}", r.machine), r));
            }
            if reads.is_empty() {
                continue;
            }
            let (lo, hi) = reads.iter().fold((f64::MAX, f64::MIN), |(lo, hi), r| {
                (lo.min(r.pct), hi.max(r.pct))
            });
            let soonest = |rs: &[&Read]| rs.iter().filter_map(|r| r.resets).min();
            if hi - lo <= 1.0 {
                let all: Vec<&Read> = reads.iter().collect();
                bars.push(bar(
                    &name,
                    &win,
                    label,
                    hi,
                    soonest(&all),
                    reads.iter().map(|r| r.machine.clone()).collect(),
                ));
            } else {
                for r in &reads {
                    bars.push(bar(
                        &name,
                        &win,
                        format!("{label} · {}", r.machine),
                        r.pct,
                        r.resets,
                        vec![r.machine.clone()],
                    ));
                }
            }
        }
        bars.extend(stale_bars);
        let note = notes.remove(&name).unwrap_or_default().join("; ");
        if bars.is_empty() && note.is_empty() {
            why.insert(name.clone(), no_meter_reason(i.cfg, &name));
            silent.push(name);
            continue;
        }
        rows.push(json!({"provider": name, "bars": bars, "note": note}));
    }
    json!({
        "rows": rows,
        "no_numbers": silent,
        "no_numbers_why": why,
        "machines_reporting": reporting,
        "providers": provider_summary(i, when),
    })
}

/// `1st`, `2nd`, `3rd`, `4th`, `11th`, `21st`, `112th`.
pub(crate) fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// One provider on one machine, from its `/status` `providers[]`.
struct ProvOn {
    machine: String,
    state: &'static str,
    inflight: u64,
    max: u64,
    model: String,
    reset: Option<Timestamp>,
}

/// How bad a provider state is: lower needs attention first (#403).
fn prov_rank(state: &str) -> u8 {
    match state {
        "cooling" => 0,
        "limited" => 1,
        "degraded" => 2,
        "ready" => 3,
        _ => 4,
    }
}

/// One compact row per provider for the Providers section (#403): one state
/// across the machines (the worst one that is not off, and where when only
/// some machines have it), running n/max, the models, the class lists that
/// name it, and the reset time only while it is limited or cooling down.
/// Sorted by what needs attention, then config order.
fn provider_summary(i: &Input<'_>, when: &When<'_>) -> Value {
    let mut order: Vec<String> = i.cfg.providers.iter().map(|p| p.name.clone()).collect();
    let mut on: BTreeMap<String, Vec<ProvOn>> = BTreeMap::new();
    for w in i.cfg.workers.iter().filter(|w| w.enabled) {
        let Some(st) = i.snaps.get(&w.name).and_then(|x| x.status.as_ref()) else {
            continue;
        };
        let states = super::router::states_from_status(i.cfg, st, &[]);
        for p in st
            .get("providers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(name) = p.get("name").and_then(Value::as_str) else {
                continue;
            };
            let flag = |k: &str| p.get(k).and_then(Value::as_bool) == Some(true);
            let state = if p.get("enabled").and_then(Value::as_bool) == Some(false) {
                "off"
            } else if flag("cooling") {
                "cooling"
            } else if flag("skip_new") {
                "limited"
            } else if flag("degraded") {
                "degraded"
            } else {
                "ready"
            };
            // The window that holds it back resets first.
            let reset = states.iter().find(|s| s.name == name).and_then(|s| {
                s.windows
                    .iter()
                    .filter(|w| w.rejected || w.used_ratio.is_some_and(|r| r >= w.threshold))
                    .filter_map(|w| w.resets_at)
                    .filter(|t| *t > i.now)
                    .min()
            });
            if !order.iter().any(|n| n == name) {
                order.push(name.to_string());
            }
            on.entry(name.to_string()).or_default().push(ProvOn {
                machine: w.name.clone(),
                state,
                inflight: p.get("inflight").and_then(Value::as_u64).unwrap_or(0),
                max: p.get("max_parallel").and_then(Value::as_u64).unwrap_or(0),
                // A worker's `-` means "no model set": not a model (#527).
                model: p
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|m| *m != "-")
                    .unwrap_or("")
                    .to_string(),
                reset,
            });
        }
    }
    let classes = i.cfg.class_lists();
    let mut rows: Vec<(u8, usize, Value)> = Vec::new();
    for (idx, name) in order.iter().enumerate() {
        let Some(list) = on.get(name) else {
            continue;
        };
        let live: Vec<&ProvOn> = list.iter().filter(|p| p.state != "off").collect();
        let state = live
            .iter()
            .map(|p| p.state)
            .min_by_key(|s| prov_rank(s))
            .unwrap_or("off");
        let with: Vec<&str> = list
            .iter()
            .filter(|p| p.state == state)
            .map(|p| p.machine.as_str())
            .collect();
        let shared_by_all = with.len()
            == if state == "off" {
                list.len()
            } else {
                live.len()
            };
        let (word, level) = match state {
            "cooling" => ("Cooling down", "warn"),
            "limited" => ("Limited", "warn"),
            "degraded" => ("Degraded", "warn"),
            "ready" => ("Ready", "ok"),
            _ => ("Off", "muted"),
        };
        let reset = list
            .iter()
            .filter(|p| p.state == state)
            .filter_map(|p| p.reset)
            .min();
        let mut models: Vec<String> = Vec::new();
        for p in list {
            if !p.model.is_empty() && !models.contains(&p.model) {
                models.push(p.model.clone());
            }
        }
        let max = (!live.is_empty() && live.iter().all(|p| p.max > 0))
            .then(|| live.iter().map(|p| p.max).sum::<u64>());
        let class_order: Vec<String> = classes
            .iter()
            .filter_map(|c| {
                let at = c.providers.iter().position(|p| p == name)?;
                Some(format!("{} {}", c.name, ordinal(at + 1)))
            })
            .collect();
        let attention = matches!(state, "cooling" | "limited");
        rows.push((
            prov_rank(state),
            idx,
            json!({
                "name": name,
                "state": state,
                "word": word,
                "level": level,
                "where": if shared_by_all || list.len() < 2 { Value::Null } else { json!(with) },
                "inflight": live.iter().map(|p| p.inflight).sum::<u64>(),
                "max": max,
                "models": models,
                "classes": class_order,
                "resets": if attention {
                    reset.map(|t| format!(
                        "resets {} (in {})",
                        when.stamp(t),
                        span_text((t - i.now).as_secs())
                    ))
                } else {
                    None
                },
                "machines": list.iter().map(|p| json!({
                    "name": p.machine,
                    "state": p.state,
                    "inflight": p.inflight,
                    "max": p.max,
                    "model": p.model,
                })).collect::<Vec<_>>(),
            }),
        ));
    }
    rows.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    Value::Array(rows.into_iter().map(|(_, _, v)| v).collect())
}

/// Why a provider has no quota meter, in a few words.
fn no_meter_reason(cfg: &Config, name: &str) -> &'static str {
    match cfg.providers.iter().find(|p| p.name == name) {
        Some(p) if p.kind == "agy" => "usage output not recognised",
        Some(p) if p.is_ollama() => "local model, no plan quota",
        _ => "this provider reports no usage numbers",
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// `sent back to app-bot (2), other-bot (1)` over the rows' `sent_back`
/// owners; `None` when there are none (#424).
fn sent_back_line(rows: &[Value]) -> Option<String> {
    crate::notify::sent_back_summary(
        rows.iter()
            .filter_map(|r| r.get("sent_back").and_then(Value::as_str)),
    )
}

/// The owner a worker's needs_attention row went back to (#424); see
/// [`crate::notify::row_sent_back_to`].
fn sent_back_owner(cfg: &Config, t: &Value) -> Option<String> {
    crate::notify::row_sent_back_to(Some(cfg), t)
}

/// The GitHub item a task that ended needs_attention is about: its pull
/// request, else its issue, as (`owner/repo`, number, is a pull request).
/// Read from the `pr_url` / `issue_url` of its `/status` row.
pub(crate) fn attention_item(t: &Value) -> Option<(String, i64, bool)> {
    let parse = |url: &str, part: &str| {
        let rest = url.trim().strip_prefix("https://github.com/")?;
        let (slug, tail) = rest.split_once(part)?;
        let (owner, name) = slug.split_once('/')?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return None;
        }
        let n = tail.split(['/', '?', '#']).next()?.parse::<i64>().ok()?;
        (n > 0).then(|| (slug.to_string(), n))
    };
    parse(s(t, "pr_url"), "/pull/")
        .map(|(r, n)| (r, n, true))
        .or_else(|| parse(s(t, "issue_url"), "/issues/").map(|(r, n)| (r, n, false)))
}

/// [`Input::gh_ended`] from the hub's [`super::NOTE_ATTENTION_GH`] notes
/// (repo, number, GitHub's word, when): the merged and closed ones.
pub(crate) fn gh_ended_of(
    notes: &[(String, i64, String, String)],
) -> HashMap<(String, i64), String> {
    notes
        .iter()
        .filter(|(_, _, word, _)| word == "merged" || word == "closed")
        .map(|(repo, n, word, _)| ((repo.to_ascii_lowercase(), *n), word.clone()))
        .collect()
}

/// `pull request merged since` when GitHub has merged or closed the item of
/// a needs_attention row: it no longer waits on anyone, so it is not stuck.
fn ended_since(i: &Input<'_>, t: &Value) -> Option<String> {
    let (repo, n, pr) = attention_item(t)?;
    let word = i.gh_ended.get(&(repo.to_ascii_lowercase(), n))?;
    let thing = if pr { "pull request" } else { "issue" };
    Some(format!("{thing} {word} since"))
}

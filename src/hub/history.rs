//! Usage history on the hub dashboard (#316): each worker's
//! `GET /usage/daily` read every [`INTERVAL`], rolled up into
//! `hub_usage_daily` (so 30 days survive worker-side gc and a machine that is
//! down), and merged into `/hub.json` as `history`. Read-only.

use crate::config::Config;
use crate::db::{Db, HubUsageDay};
use crate::hub_config::WorkerEntry;
use anyhow::{anyhow, Result};
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

/// A worker is read again no sooner than this.
pub const INTERVAL: Duration = Duration::from_secs(300);
/// Days kept in `history` (the worker's own cap is 35).
pub const DAYS: u32 = 30;
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);

/// Why a worker gave no history.
#[derive(Debug)]
pub enum FetchError {
    /// 404: a worker older than `/usage/daily`.
    NotFound,
    Other(String),
}

/// What the last read of one worker came to.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Ok,
    NoHistory,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct Note {
    pub tried_at: Timestamp,
    pub outcome: Outcome,
}

/// Last read per worker. One per process (inside `dash::Cache`).
#[derive(Default)]
pub struct HistoryCache {
    notes: Mutex<HashMap<String, Note>>,
    /// One refresh at a time; a second caller uses what is cached.
    refreshing: Mutex<()>,
    /// "Last 24 hours" (#338): the last hourly read per worker and its rows,
    /// kept in memory only (`day` holds the hour).
    hourly: Mutex<HashMap<String, (Note, Vec<HubUsageDay>)>>,
    refreshing_hourly: Mutex<()>,
}

impl HistoryCache {
    pub fn notes(&self) -> HashMap<String, Note> {
        crate::util::lock_or_recover(&self.notes).clone()
    }

    fn put(&self, worker: &str, note: Note) {
        crate::util::lock_or_recover(&self.notes).insert(worker.to_string(), note);
    }

    fn hourly(&self) -> HashMap<String, (Note, Vec<HubUsageDay>)> {
        crate::util::lock_or_recover(&self.hourly).clone()
    }
}

/// What the usage section covers (#338): `?period=` on `/hub.json`, one of
/// the shared choices ([`crate::period::CHOICES`]: `24h`, `7d`, `30d`, or
/// `custom` with `from` and `to`). Old words are read as their shared choice
/// (`month` as `30d`), so an old page or a bookmark still gets an answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Range {
    /// The last N hours, one bucket per UTC hour, read live from the workers.
    Hours(u32),
    /// UTC days from `hub_usage_daily`, both ends included.
    Days {
        period: String,
        from: jiff::civil::Date,
        to: jiff::civil::Date,
    },
}

/// Hours in "Last 24 hours".
pub const HOURS: u32 = 24;
/// The longest day range the page asks for (a custom range is cut to this).
pub const MAX_RANGE_DAYS: i64 = 92;
/// A worker's hourly rows are read again no sooner than this.
pub const HOURLY_INTERVAL: Duration = Duration::from_secs(60);

impl Range {
    /// `?period=` (and `from`/`to` for `custom`) of a `/hub.json` request.
    /// No period is the last 24 hours (#403: the page opens on it); a bad one
    /// is an error the page shows.
    pub fn from_query(query: Option<&str>, now: Timestamp) -> Result<Range> {
        let (mut period, mut from, mut to) = (None, None, None);
        for part in query.unwrap_or("").split('&') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            match k {
                "period" => period = Some(v.trim().to_ascii_lowercase()),
                "from" => from = Some(v.trim().to_string()),
                "to" => to = Some(v.trim().to_string()),
                _ => {}
            }
        }
        use crate::period::Choice;
        let choice = match period.as_deref() {
            None => crate::period::DEFAULT,
            Some(p) => Choice::parse(p).ok_or_else(|| {
                anyhow::anyhow!("unknown period {p:?} ({})", crate::period::tokens_line())
            })?,
        };
        let utc = crate::tz::DisplayTz::parse("UTC")?;
        let today = crate::usage::parse_ymd(&utc.day(now))?;
        let p = match choice {
            Choice::Hours24 => return Ok(Range::Hours(HOURS)),
            Choice::Custom if from.is_none() && to.is_none() => {
                anyhow::bail!("custom needs a from and a to date")
            }
            Choice::Custom => crate::usage::resolve(None, None, from.as_deref(), to.as_deref())?,
            fixed => crate::usage::Period::from_choice(fixed).expect("a fixed window"),
        };
        let word = choice.token().to_string();
        let (from, to) = p.range(&utc, now)?;
        let to = to.min(today);
        if from > to {
            anyhow::bail!("the range starts after today");
        }
        let longest = to.checked_sub(jiff::Span::new().days(MAX_RANGE_DAYS - 1))?;
        Ok(Range::Days {
            period: word,
            from: from.max(longest),
            to,
        })
    }

    pub fn period(&self) -> &str {
        match self {
            Range::Hours(_) => "24h",
            Range::Days { period, .. } => period,
        }
    }

    /// The instants the range covers, `from` included and `to` (when there is
    /// one) left out (#345). Days are whole UTC days, so `to` is the start of
    /// the day after the last; the last N hours have no end, so a worker clock
    /// a little ahead of the hub's still counts.
    pub fn window(&self, now: Timestamp) -> (Timestamp, Option<Timestamp>) {
        let midnight = |d: jiff::civil::Date| {
            d.to_datetime(jiff::civil::Time::midnight())
                .in_tz("UTC")
                .map(|z| z.timestamp())
        };
        match self {
            Range::Hours(h) => (now - jiff::SignedDuration::from_hours(i64::from(*h)), None),
            Range::Days { from, to, .. } => {
                let start = midnight(*from).unwrap_or(now);
                let end = to.tomorrow().and_then(midnight).ok();
                (start, end)
            }
        }
    }

    /// Whether `t` falls in [`Range::window`].
    pub fn holds(&self, now: Timestamp, t: Timestamp) -> bool {
        let (from, to) = self.window(now);
        t >= from && to.is_none_or(|end| t < end)
    }

    /// The short form a tab or a total says: "24 h", "7 d", "16 d".
    pub fn short(&self) -> String {
        match self {
            Range::Hours(h) => format!("{h} h"),
            Range::Days { from, to, .. } => {
                let days = to.since(*from).map(|s| s.get_days()).unwrap_or(0) + 1;
                format!("{days} d")
            }
        }
    }

    /// What the section heading says: "last 7 days", "1 to 14 Nov 2026".
    pub fn label(&self) -> String {
        match self {
            Range::Hours(24) => crate::period::Choice::Hours24.phrase().into(),
            Range::Hours(h) => format!("last {h} hours"),
            Range::Days { period, from, to } => match period.as_str() {
                "7d" | "30d" => crate::period::Choice::parse(period)
                    .map(|c| c.phrase().to_string())
                    .unwrap_or_default(),
                _ if from == to => format!("{from}"),
                _ => format!("{from} to {to}"),
            },
        }
    }
}

/// `/status` URL of a worker -> its `/usage/daily` URL.
pub fn usage_url(status_url: &str, days: u32) -> String {
    format!("{}?days={days}", daily_base(status_url))
}

/// `/status` URL of a worker -> its hourly `/usage/daily?hours=N` URL (#338).
pub fn hourly_url(status_url: &str, hours: u32) -> String {
    format!("{}?hours={hours}", daily_base(status_url))
}

fn daily_base(status_url: &str) -> String {
    let base = status_url.trim_end_matches('/');
    let base = base.strip_suffix("/status").unwrap_or(base);
    format!("{base}/usage/daily")
}

/// The rows of one `/usage/daily` body, tagged with `worker`.
pub fn parse_rows(worker: &str, body: &Value) -> Result<Vec<HubUsageDay>> {
    parse_rows_by(worker, body, "day")
}

/// The rows of one `/usage/daily?hours=N` body; `day` holds the hour. A
/// worker older than `?hours=` answers with days and no `hours`: `None`.
pub fn parse_hourly(worker: &str, body: &Value) -> Result<Option<Vec<HubUsageDay>>> {
    if body.get("hours").and_then(Value::as_u64).is_none() {
        return Ok(None);
    }
    parse_rows_by(worker, body, "hour").map(Some)
}

fn parse_rows_by(worker: &str, body: &Value, bucket: &str) -> Result<Vec<HubUsageDay>> {
    let rows = body
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("no rows in the answer"))?;
    let int = |r: &Value, k: &str| r.get(k).and_then(Value::as_i64).unwrap_or(0);
    let text = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Ok(rows
        .iter()
        .filter_map(|r| {
            let (day, provider) = (text(r, bucket), text(r, "provider"));
            if day.is_empty() || provider.is_empty() {
                return None;
            }
            Some(HubUsageDay {
                worker: worker.to_string(),
                provider,
                day,
                kind: text(r, "kind"),
                runs: int(r, "runs"),
                successes: int(r, "successes"),
                input: int(r, "input"),
                cached: int(r, "cached"),
                cache_write: int(r, "cache_write"),
                output: int(r, "output"),
                cost_usd: r.get("cost_usd").and_then(Value::as_f64),
            })
        })
        .collect())
}

/// Read every enabled worker whose last read is older than `interval`
/// (in parallel), upsert what answered into `hub_usage_daily` and note the
/// outcome per worker. `fetch` is the transport, so tests need no network.
/// Returns how many workers were read.
pub fn refresh_with(
    db: &Db,
    cache: &HistoryCache,
    workers: &[WorkerEntry],
    now: Timestamp,
    interval: Duration,
    fetch: &(dyn Fn(&WorkerEntry) -> Result<Value, FetchError> + Sync),
) -> usize {
    let Ok(_one) = cache.refreshing.try_lock() else {
        return 0;
    };
    let seen = cache.notes();
    let due: Vec<&WorkerEntry> = workers
        .iter()
        .filter(|w| w.enabled)
        .filter(|w| {
            seen.get(&w.name)
                .is_none_or(|n| (now - n.tried_at).as_secs() >= interval.as_secs() as i64)
        })
        .collect();
    let got: Vec<(&WorkerEntry, Result<Value, FetchError>)> = std::thread::scope(|scope| {
        let hs: Vec<_> = due
            .iter()
            .map(|w| scope.spawn(move || (*w, fetch(w))))
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let at = crate::rfc3339::secs(now);
    for (w, res) in &got {
        let outcome = match res {
            Ok(body) => match parse_rows(&w.name, body) {
                Ok(rows) => match db.hub_upsert_usage_daily(&rows, &at) {
                    Ok(()) => Outcome::Ok,
                    Err(e) => Outcome::Error(format!("{e:#}")),
                },
                Err(e) => Outcome::Error(format!("{e:#}")),
            },
            Err(FetchError::NotFound) => Outcome::NoHistory,
            Err(FetchError::Other(e)) => Outcome::Error(e.clone()),
        };
        cache.put(
            &w.name,
            Note {
                tried_at: now,
                outcome,
            },
        );
    }
    got.len()
}

/// The real transport: this process for the local worker, `GET` for the rest.
pub fn fetch_real(
    db: &Db,
    cfg: &Config,
    w: &WorkerEntry,
    now: Timestamp,
) -> Result<Value, FetchError> {
    if w.local {
        return crate::usage::daily_json(db, cfg, DAYS, now)
            .map_err(|e| FetchError::Other(format!("{e:#}")));
    }
    get_json(&usage_url(&w.status_url, DAYS))
}

fn get_json(url: &str) -> Result<Value, FetchError> {
    match ureq::AgentBuilder::new()
        .timeout(FETCH_TIMEOUT)
        .redirects(0)
        .build()
        .get(url)
        .call()
    {
        Ok(resp) => resp
            .into_json::<Value>()
            .map_err(|e| FetchError::Other(format!("GET {url}: {e}"))),
        Err(ureq::Error::Status(404, _)) => Err(FetchError::NotFound),
        Err(e) => Err(FetchError::Other(format!("GET {url}: {e}"))),
    }
}

/// Refresh with the real transport. Blocking.
pub fn refresh(db: &Db, cache: &HistoryCache, cfg: &Config) -> usize {
    let now = Timestamp::now();
    refresh_with(db, cache, &cfg.workers, now, INTERVAL, &|w| {
        fetch_real(db, cfg, w, now)
    })
}

/// "Last 24 hours" (#338): read every enabled worker whose last hourly read
/// is older than `interval` (in parallel) and keep its rows in memory. A
/// worker older than `?hours=` is noted as having no hourly data; one that
/// fails keeps the rows it gave before. Returns how many workers were read.
pub fn refresh_hourly_with(
    cache: &HistoryCache,
    workers: &[WorkerEntry],
    now: Timestamp,
    interval: Duration,
    fetch: &(dyn Fn(&WorkerEntry) -> Result<Value, FetchError> + Sync),
) -> usize {
    let Ok(_one) = cache.refreshing_hourly.try_lock() else {
        return 0;
    };
    let seen = cache.hourly();
    let due: Vec<&WorkerEntry> = workers
        .iter()
        .filter(|w| w.enabled)
        .filter(|w| {
            seen.get(&w.name)
                .is_none_or(|(n, _)| (now - n.tried_at).as_secs() >= interval.as_secs() as i64)
        })
        .collect();
    let got: Vec<(&WorkerEntry, Result<Value, FetchError>)> = std::thread::scope(|scope| {
        let hs: Vec<_> = due
            .iter()
            .map(|w| scope.spawn(move || (*w, fetch(w))))
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut map = crate::util::lock_or_recover(&cache.hourly);
    for (w, res) in &got {
        let before = map.get(&w.name).map(|(_, r)| r.clone()).unwrap_or_default();
        let (outcome, rows) = match res {
            Ok(body) => match parse_hourly(&w.name, body) {
                Ok(Some(rows)) => (Outcome::Ok, rows),
                Ok(None) => (Outcome::NoHistory, Vec::new()),
                Err(e) => (Outcome::Error(format!("{e:#}")), before),
            },
            Err(FetchError::NotFound) => (Outcome::NoHistory, Vec::new()),
            Err(FetchError::Other(e)) => (Outcome::Error(e.clone()), before),
        };
        let note = Note {
            tried_at: now,
            outcome,
        };
        map.insert(w.name.clone(), (note, rows));
    }
    got.len()
}

/// The real hourly transport: this process for the local worker, `GET` for the rest.
pub fn fetch_hourly_real(
    db: &Db,
    cfg: &Config,
    w: &WorkerEntry,
    now: Timestamp,
) -> Result<Value, FetchError> {
    if w.local {
        return crate::usage::hourly_json(db, cfg, HOURS, now)
            .map_err(|e| FetchError::Other(format!("{e:#}")));
    }
    get_json(&hourly_url(&w.status_url, HOURS))
}

/// Refresh the hourly rows with the real transport. Blocking.
pub fn refresh_hourly(db: &Db, cache: &HistoryCache, cfg: &Config) -> usize {
    let now = Timestamp::now();
    refresh_hourly_with(cache, &cfg.workers, now, HOURLY_INTERVAL, &|w| {
        fetch_hourly_real(db, cfg, w, now)
    })
}

#[derive(Default, Clone)]
struct Cell {
    runs: i64,
    successes: i64,
    input: i64,
    cached: i64,
    cache_write: i64,
    output: i64,
    cost: Option<f64>,
}

/// The share served from cache in percent, by the same rule as `atr usage`
/// and `/usage` (`hit_ratio_from_sums`); `None` when nothing was read.
fn kind_hit(kind: &str, c: &Cell) -> Option<i64> {
    crate::providers::hit_ratio_from_sums(kind, c.input, c.cached, c.cache_write)
        .map(|h| (h * 100.0).round() as i64)
}

impl Cell {
    fn sum(cells: &[Cell]) -> Cell {
        let mut t = Cell::default();
        for c in cells {
            t.merge(c);
        }
        t
    }

    fn merge(&mut self, c: &Cell) {
        self.runs += c.runs;
        self.successes += c.successes;
        self.input += c.input;
        self.cached += c.cached;
        self.cache_write += c.cache_write;
        self.output += c.output;
        if let Some(v) = c.cost {
            self.cost = Some(self.cost.unwrap_or(0.0) + v);
        }
    }

    /// One provider's range totals (#403): tokens read and written, the share
    /// served from cache (`hit_pct`, cached over everything read, as the page
    /// shows it) and the money caching saved (`saved_usd`, the same estimate
    /// as `atr usage` and `/usage`; `null` without a reported cost).
    fn totals(&self, kind: &str) -> Value {
        json!({
            "runs": self.runs,
            "successes": self.successes,
            "input": self.input,
            "cached": self.cached,
            "cache_write": self.cache_write,
            "output": self.output,
            // Everything read, by the provider kind's rule (`prompt_tokens`:
            // a codex input already holds its cache writes).
            "read": crate::usage::prompt_tokens(kind, self.input, self.cached, self.cache_write),
            "cost_usd": self.cost,
            "hit_pct": kind_hit(kind, self),
            "saved_usd": self.cost.and_then(|c| {
                crate::usage::estimated_usd_saved(kind, self.input, self.cached, self.cache_write, c)
            }),
        })
    }

    fn add(&mut self, r: &HubUsageDay) {
        self.runs += r.runs;
        self.successes += r.successes;
        self.input += r.input;
        self.cached += r.cached;
        self.cache_write += r.cache_write;
        self.output += r.output;
        if let Some(c) = r.cost_usd {
            self.cost = Some(self.cost.unwrap_or(0.0) + c);
        }
    }

    fn json(&self) -> Value {
        json!({
            "runs": self.runs,
            "successes": self.successes,
            "input": self.input,
            "cached": self.cached,
            "cache_write": self.cache_write,
            "output": self.output,
            "cost_usd": self.cost,
        })
    }
}

/// The `history` object for `/hub.json` over the last [`DAYS`] days.
pub fn build(db: &Db, cfg: &Config, cache: &HistoryCache, now: Timestamp) -> Value {
    let range = Range::from_query(Some("period=30d"), now).expect("30d is a valid range");
    build_range(db, cfg, cache, now, &range)
}

/// A row of atr's own marker runs (`task_timeout`, `arm_unavailable`) that a
/// worker older than #527 still reports under the provider `atr`: runs but no
/// tokens, as no provider CLI ran. Not a provider of the Providers box.
fn is_marker_row(r: &HubUsageDay) -> bool {
    r.provider == crate::providers::INTERNAL_PROVIDER
        && r.input == 0
        && r.cached == 0
        && r.cache_write == 0
        && r.output == 0
}

/// The `history` object for `/hub.json` (#338): `days[]` (the buckets, UTC,
/// oldest first: days, or hours when `unit` is `hour`),
/// `providers[{name, kind, by_day[], by_worker{}}]` aligned to `days`,
/// `period` and `label` of the range, and `workers[]` with what the last read
/// of each came to. Day rows come from the roll-up, so a worker that is down
/// or gc'd keeps its days; hour rows are the last hourly read of each worker.
pub fn build_range(
    db: &Db,
    cfg: &Config,
    cache: &HistoryCache,
    now: Timestamp,
    range: &Range,
) -> Value {
    let (unit, days, rows, notes, what) = match range {
        Range::Hours(h) => {
            let this = crate::rfc3339::parse(&crate::db::hour_of(now)).unwrap_or(now);
            let days: Vec<String> = (0..i64::from(*h))
                .rev()
                .map(|n| crate::rfc3339::secs(this - jiff::SignedDuration::from_hours(n)))
                .collect();
            let hourly = cache.hourly();
            let rows: Vec<HubUsageDay> = hourly.values().flat_map(|(_, r)| r.clone()).collect();
            let notes: HashMap<String, Note> =
                hourly.into_iter().map(|(w, (n, _))| (w, n)).collect();
            ("hour", days, rows, notes, "hourly data")
        }
        Range::Days { from, to, .. } => {
            let mut days = Vec::new();
            let mut d = *from;
            while d <= *to {
                days.push(d.to_string());
                match d.tomorrow() {
                    Ok(n) => d = n,
                    Err(_) => break,
                }
            }
            let last = to.to_string();
            let rows: Vec<HubUsageDay> = db
                .hub_usage_daily_since(&from.to_string())
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.day <= last)
                .collect();
            ("day", days, rows, cache.notes(), "history")
        }
    };
    let index: HashMap<&str, usize> = days
        .iter()
        .enumerate()
        .map(|(i, d)| (d.as_str(), i))
        .collect();

    type PerWorker = BTreeMap<String, Vec<Cell>>;
    let mut provs: BTreeMap<String, (String, Vec<Cell>, PerWorker)> = BTreeMap::new();
    for r in &rows {
        let Some(&i) = index.get(r.day.as_str()) else {
            continue;
        };
        if is_marker_row(r) {
            continue;
        }
        let p = provs.entry(r.provider.clone()).or_insert_with(|| {
            (
                String::new(),
                vec![Cell::default(); days.len()],
                BTreeMap::new(),
            )
        });
        if p.0.is_empty() {
            p.0 = r.kind.clone();
        }
        p.1[i].add(r);
        p.2.entry(r.worker.clone())
            .or_insert_with(|| vec![Cell::default(); days.len()])[i]
            .add(r);
    }
    let mut all = Cell::default();
    let mut saved_all: Option<f64> = None;
    let mut hit_den = 0i64;
    let mut read_all = 0i64;
    let providers: Vec<Value> = provs
        .into_iter()
        .map(|(name, (kind, by_day, by_worker))| {
            let by_worker: serde_json::Map<String, Value> = by_worker
                .into_iter()
                .map(|(w, cells)| (w, Value::Array(cells.iter().map(Cell::json).collect())))
                .collect();
            let sum = Cell::sum(&by_day);
            let totals = sum.totals(&kind);
            all.merge(&sum);
            hit_den += crate::usage::hit_denom(&kind, sum.input, sum.cached, sum.cache_write);
            read_all += crate::usage::prompt_tokens(&kind, sum.input, sum.cached, sum.cache_write);
            if let Some(v) = totals["saved_usd"].as_f64() {
                saved_all = Some(saved_all.unwrap_or(0.0) + v);
            }
            json!({
                "name": name,
                "kind": kind,
                "by_day": by_day.iter().map(Cell::json).collect::<Vec<_>>(),
                "by_worker": by_worker,
                "totals": totals,
            })
        })
        .collect();
    // The section's totals (#403): every provider in the range, with the
    // money caching saved where a provider reports cost.
    let mut totals = all.totals("");
    // Each provider's own "read", summed: merged fields have no kind.
    totals["read"] = json!(read_all);
    // Cached over each provider's own denominator, as the `/usage` total.
    totals["hit_pct"] =
        json!((hit_den > 0).then(|| ((all.cached as f64 / hit_den as f64) * 100.0).round() as i64));
    totals["saved_usd"] = json!(saved_all);

    let workers: Vec<Value> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled)
        .map(|w| {
            let (state, text, at) = match notes.get(&w.name) {
                None => ("pending", String::new(), Value::Null),
                Some(n) => {
                    let at = json!(crate::rfc3339::secs(n.tried_at));
                    match &n.outcome {
                        Outcome::Ok => ("ok", String::new(), at),
                        Outcome::NoHistory => {
                            ("no_history", format!("no {what} from {}", w.name), at)
                        }
                        Outcome::Error(e) => (
                            "error",
                            format!(
                                "no {what} from {}: {}",
                                w.name,
                                crate::hub::dash::clip(e, 120)
                            ),
                            at,
                        ),
                    }
                }
            };
            json!({"name": w.name, "state": state, "text": text, "at": at})
        })
        .collect();
    let missing: Vec<&str> = workers
        .iter()
        .filter(|w| matches!(w["state"].as_str(), Some("no_history" | "error")))
        .filter_map(|w| w["text"].as_str())
        .collect();
    json!({
        "unit": unit,
        "period": range.period(),
        "label": range.label(),
        "days": days,
        "providers": providers,
        "totals": totals,
        "workers": workers,
        "missing": missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NOW: &str = "2026-12-07T10:00:00Z";

    fn now() -> Timestamp {
        crate::rfc3339::parse(NOW).unwrap()
    }

    fn cfg() -> Config {
        crate::config::parse_config_toml(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "r"
path = "/tmp"
github = "acme/r"
label = "atr:mhost"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
[[worker]]
name = "mhost"
status_url = "http://127.0.0.1:1/status"
[[worker]]
name = "m1"
status_url = "http://127.0.0.1:2/status"
"#,
        )
        .unwrap()
    }

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        (dir, db)
    }

    fn body(rows: Vec<Value>) -> Value {
        json!({"ok": true, "days": 30, "rows": rows})
    }

    fn row(day: &str, provider: &str, input: i64, cost: Option<f64>) -> Value {
        json!({"day": day, "provider": provider, "kind": "claude", "runs": 2,
               "successes": 1, "input": input, "cached": 10, "cache_write": 5,
               "output": 7, "cost_usd": cost})
    }

    #[test]
    fn usage_url_follows_the_status_url() {
        assert_eq!(
            usage_url("http://mhost:7420/status", 30),
            "http://mhost:7420/usage/daily?days=30"
        );
        assert_eq!(
            usage_url("http://mhost:7420/status/", 7),
            "http://mhost:7420/usage/daily?days=7"
        );
    }

    #[test]
    fn merge_sums_workers_per_provider_and_day_and_keeps_each_worker() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        let n = refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|w| {
            Ok(match w.name.as_str() {
                "mhost" => body(vec![
                    row("2026-12-07", "claude", 100, Some(1.5)),
                    row("2026-12-06", "claude", 40, None),
                ]),
                _ => body(vec![row("2026-12-07", "claude", 50, Some(0.5))]),
            })
        });
        assert_eq!(n, 2);
        let h = build(&db, &cfg, &cache, now());
        let days = h["days"].as_array().unwrap();
        assert_eq!(days.len(), 30);
        assert_eq!(days[29], "2026-12-07");
        assert_eq!(days[0], "2026-11-08");
        let p = &h["providers"][0];
        assert_eq!(p["name"], "claude");
        assert_eq!(p["by_day"][29]["input"], 150);
        assert_eq!(p["by_day"][29]["runs"], 4);
        assert_eq!(p["by_day"][29]["cost_usd"], 2.0);
        assert_eq!(p["by_day"][28]["input"], 40);
        assert!(p["by_day"][28]["cost_usd"].is_null(), "no cost reported");
        assert_eq!(p["by_day"][0]["input"], 0);
        assert_eq!(p["by_worker"]["mhost"][29]["input"], 100);
        assert_eq!(p["by_worker"]["m1"][29]["input"], 50);
        assert!(p["by_worker"]["m1"][28]["input"] == 0);
        assert!(h["missing"].as_array().unwrap().is_empty());
        assert_eq!(h["workers"][0]["state"], "ok");
    }

    /// #527: fake worker reports with atr's own marker runs (provider `atr`,
    /// runs but no tokens) next to real providers: the Providers box lists
    /// only the real ones, and their totals do not change.
    #[test]
    fn marker_runs_named_atr_are_not_a_provider() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        let marker = |day: &str| {
            json!({"day": day, "provider": "atr", "kind": "", "runs": 3,
                   "successes": 0, "input": 0, "cached": 0, "cache_write": 0,
                   "output": 0, "cost_usd": null})
        };
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|w| {
            Ok(match w.name.as_str() {
                "mhost" => body(vec![
                    row("2026-12-07", "claude", 100, Some(1.5)),
                    marker("2026-12-07"),
                ]),
                _ => body(vec![
                    row("2026-12-06", "grok", 50, None),
                    marker("2026-12-06"),
                ]),
            })
        });
        let h = build(&db, &cfg, &cache, now());
        let names: Vec<&str> = h["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["claude", "grok"], "{h}");
        assert_eq!(h["providers"][0]["totals"]["runs"], 2);
        assert_eq!(h["providers"][1]["totals"]["runs"], 2);
        assert_eq!(h["totals"]["runs"], 4);
        assert_eq!(h["totals"]["input"], 150);
    }

    #[test]
    fn a_404_worker_is_reported_and_the_others_still_merge() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|w| {
            if w.name == "m1" {
                Err(FetchError::NotFound)
            } else {
                Ok(body(vec![row("2026-12-07", "claude", 9, Some(0.1))]))
            }
        });
        let h = build(&db, &cfg, &cache, now());
        assert_eq!(h["missing"], json!(["no history from m1"]));
        let m1 = h["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == "m1")
            .unwrap();
        assert_eq!(m1["state"], "no_history");
        assert_eq!(h["providers"][0]["by_day"][29]["input"], 9);
        // An error is told apart, and a garbled answer is an error too.
        let cache = HistoryCache::default();
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|w| {
            if w.name == "m1" {
                Err(FetchError::Other("timeout".into()))
            } else {
                Ok(json!({"ok": true}))
            }
        });
        let h = build(&db, &cfg, &cache, now());
        let missing = h["missing"].as_array().unwrap();
        assert_eq!(missing.len(), 2);
        assert!(missing[1]
            .as_str()
            .unwrap()
            .starts_with("no history from m1: timeout"));
        assert!(missing[0]
            .as_str()
            .unwrap()
            .starts_with("no history from mhost"));
    }

    #[test]
    fn upsert_replaces_a_day_and_keeps_days_the_worker_no_longer_reports() {
        let (_d, db) = db();
        let cfg = cfg();
        let cache = HistoryCache::default();
        refresh_with(&db, &cache, &cfg.workers[..1], now(), INTERVAL, &|_| {
            Ok(body(vec![
                row("2026-11-20", "claude", 70, Some(1.0)),
                row("2026-12-07", "claude", 10, Some(1.0)),
            ]))
        });
        // The worker gc'd 2026-11-20 and the day count grew on 2026-12-07.
        let later = at_plus(now(), 600);
        refresh_with(&db, &cache, &cfg.workers[..1], later, INTERVAL, &|_| {
            Ok(body(vec![row("2026-12-07", "claude", 25, Some(2.0))]))
        });
        let rows = db.hub_usage_daily_since("2026-11-01").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].day, "2026-11-20");
        assert_eq!(rows[0].input, 70, "kept after worker-side gc");
        assert_eq!(rows[1].input, 25, "replaced, not added");
        let h = build(&db, &cfg, &cache, later);
        assert_eq!(h["providers"][0]["by_day"][29]["input"], 25);
        assert_eq!(h["providers"][0]["by_day"][12]["input"], 70);
    }

    #[test]
    fn a_down_worker_keeps_its_history() {
        let (_d, db) = db();
        let cfg = cfg();
        let cache = HistoryCache::default();
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|_| {
            Ok(body(vec![row("2026-12-06", "claude", 5, None)]))
        });
        refresh_with(
            &db,
            &cache,
            &cfg.workers,
            at_plus(now(), 400),
            INTERVAL,
            &|_| Err(FetchError::Other("connection refused".into())),
        );
        let h = build(&db, &cfg, &cache, at_plus(now(), 400));
        assert_eq!(h["providers"][0]["by_day"][28]["input"], 10);
        assert_eq!(h["missing"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_worker_is_read_at_most_every_five_minutes() {
        let (_d, db) = db();
        let cfg = cfg();
        let cache = HistoryCache::default();
        let calls = AtomicUsize::new(0);
        let fetch = |_: &WorkerEntry| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(body(vec![]))
        };
        assert_eq!(
            refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &fetch),
            2
        );
        let soon = at_plus(now(), 299);
        assert_eq!(
            refresh_with(&db, &cache, &cfg.workers, soon, INTERVAL, &fetch),
            0
        );
        let due = at_plus(now(), 300);
        assert_eq!(
            refresh_with(&db, &cache, &cfg.workers, due, INTERVAL, &fetch),
            2
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert_eq!(INTERVAL, Duration::from_secs(300));
    }

    #[test]
    fn hub_json_carries_history_before_and_after_a_fetch() {
        let (_d, db) = db();
        let cfg = cfg();
        let cache = HistoryCache::default();
        let before = build(&db, &cfg, &cache, now());
        for k in ["days", "providers", "workers", "missing"] {
            assert!(before.get(k).is_some(), "{k}");
        }
        assert!(before["providers"].as_array().unwrap().is_empty());
        assert_eq!(before["workers"][0]["state"], "pending");
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|_| {
            Ok(body(vec![row("2026-12-07", "grok", 3, Some(0.2))]))
        });
        let after = build(&db, &cfg, &cache, now());
        assert_eq!(after["providers"][0]["name"], "grok");
        assert_eq!(after["providers"][0]["kind"], "claude");
        assert_eq!(
            after["providers"][0]["by_day"].as_array().unwrap().len(),
            30
        );
    }

    fn hourly_body(rows: Vec<Value>) -> Value {
        json!({"ok": true, "hours": 24, "rows": rows})
    }

    fn hour_row(hour: &str, provider: &str, input: i64) -> Value {
        json!({"hour": hour, "provider": provider, "kind": "claude", "runs": 1,
               "successes": 1, "input": input, "cached": 0, "cache_write": 0,
               "output": 3, "cost_usd": 0.25})
    }

    #[test]
    fn range_reads_the_period_words_of_the_machine_dashboard() {
        let d = |s: &str| crate::usage::parse_ymd(s).unwrap();
        let days = |q: &str| match Range::from_query(Some(q), now()).unwrap() {
            Range::Days { period, from, to } => (period, from, to),
            other => panic!("{q}: {other:?}"),
        };
        assert_eq!(
            Range::from_query(Some("period=24h"), now()).unwrap(),
            Range::Hours(24)
        );
        assert_eq!(
            days("period=7d"),
            ("7d".into(), d("2026-12-01"), d("2026-12-07"))
        );
        assert_eq!(
            days("period=30d"),
            ("30d".into(), d("2026-11-08"), d("2026-12-07"))
        );
        // `month` left the picker: it is read as the last 30 days.
        assert_eq!(
            days("period=month"),
            ("30d".into(), d("2026-11-08"), d("2026-12-07"))
        );
        assert_eq!(
            days("period=custom&from=2026-11-01&to=2026-11-14"),
            ("custom".into(), d("2026-11-01"), d("2026-11-14"))
        );
        // No period is the last 24 hours (#403; it was 30 days before).
        assert_eq!(Range::from_query(None, now()).unwrap(), Range::Hours(24));
        // A custom end in the future stops today; a long one is cut to 92 days.
        assert_eq!(
            days("period=custom&from=2026-12-05&to=2027-01-01").2,
            d("2026-12-07")
        );
        assert_eq!(
            days("period=custom&from=2025-01-01&to=2026-12-07").1,
            d("2026-09-07")
        );
        for bad in [
            "period=1y",
            "period=custom",
            "period=custom&from=2026-12-05&to=2026-12-01",
            "period=custom&from=2027-01-01&to=2027-01-02",
            "period=custom&from=x&to=2026-12-01",
        ] {
            assert!(Range::from_query(Some(bad), now()).is_err(), "{bad}");
        }
        let label = |q: &str| Range::from_query(Some(q), now()).unwrap().label();
        assert_eq!(label("period=24h"), "last 24 hours");
        assert_eq!(label("period=7d"), "last 7 days");
        assert_eq!(label("period=30d"), "last 30 days");
        assert_eq!(label("period=month"), "last 30 days");
        assert_eq!(
            label("period=custom&from=2026-11-01&to=2026-11-14"),
            "2026-11-01 to 2026-11-14"
        );
    }

    #[test]
    fn a_range_covers_whole_utc_days_or_the_last_hours() {
        let r = |q: &str| Range::from_query(Some(q), now()).unwrap();
        let t = |s: &str| crate::rfc3339::parse(s).unwrap();
        let custom = r("period=custom&from=2026-11-19&to=2026-11-21");
        assert_eq!(
            custom.window(now()),
            (t("2026-11-19T00:00:00Z"), Some(t("2026-11-22T00:00:00Z")))
        );
        assert!(custom.holds(now(), t("2026-11-19T00:00:00Z")));
        assert!(custom.holds(now(), t("2026-11-21T23:59:59Z")));
        assert!(!custom.holds(now(), t("2026-11-22T00:00:00Z")));
        assert!(!custom.holds(now(), t("2026-11-18T23:59:59Z")));
        assert_eq!(custom.short(), "3 d");
        let hours = r("period=24h");
        let from = now() - jiff::SignedDuration::from_hours(24);
        assert_eq!(hours.window(now()), (from, None));
        assert!(hours.holds(now(), from));
        assert!(!hours.holds(now(), from - jiff::SignedDuration::from_secs(1)));
        // A worker clock a little ahead still counts.
        assert!(hours.holds(now(), now() + jiff::SignedDuration::from_secs(30)));
        assert_eq!(hours.short(), "24 h");
        assert_eq!(r("period=7d").short(), "7 d");
        assert_eq!(r("period=30d").short(), "30 d");
        assert_eq!(r("period=month").short(), "30 d");
    }

    #[test]
    fn a_day_range_has_one_bucket_per_day_of_the_range() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|_| {
            Ok(body(vec![
                row("2026-12-07", "claude", 100, Some(1.0)),
                row("2026-12-02", "claude", 40, None),
                row("2026-11-20", "claude", 70, None),
            ]))
        });
        let range = Range::from_query(Some("period=7d"), now()).unwrap();
        let h = build_range(&db, &cfg, &cache, now(), &range);
        assert_eq!(h["unit"], "day");
        assert_eq!(h["period"], "7d");
        assert_eq!(h["label"], "last 7 days");
        assert_eq!(h["days"].as_array().unwrap().len(), 7);
        assert_eq!(h["days"][0], "2026-12-01");
        let by_day = h["providers"][0]["by_day"].as_array().unwrap();
        assert_eq!(by_day.len(), 7);
        assert_eq!(by_day[6]["input"], 200, "two workers");
        assert_eq!(by_day[1]["input"], 80);
        // #403: the range totals per provider and for the section, with the
        // money caching saved by the same estimate as `atr usage`.
        let t = &h["providers"][0]["totals"];
        assert_eq!(t["input"], 280);
        assert_eq!(t["cached"], 40);
        assert_eq!(t["read"], 340);
        assert_eq!(t["runs"], 8);
        assert_eq!(t["hit_pct"], 12);
        assert_eq!(t["cost_usd"], 2.0);
        let saved = crate::usage::estimated_usd_saved("claude", 280, 40, 20, 2.0).unwrap();
        assert_eq!(t["saved_usd"].as_f64(), Some(saved));
        assert_eq!(h["totals"]["read"], 340);
        assert_eq!(h["totals"]["saved_usd"].as_f64(), Some(saved));
        // A custom range that ends before today leaves later days out.
        let range =
            Range::from_query(Some("period=custom&from=2026-11-19&to=2026-11-21"), now()).unwrap();
        let h = build_range(&db, &cfg, &cache, now(), &range);
        assert_eq!(h["days"], json!(["2026-11-19", "2026-11-20", "2026-11-21"]));
        assert_eq!(h["providers"][0]["by_day"][1]["input"], 140);
        assert_eq!(h["providers"].as_array().unwrap().len(), 1);
    }

    /// #403: "in" is everything read by the provider kind's rule. A codex
    /// input already holds its cache writes (stored input 40, cache read 160,
    /// cache write 10 is 200 read, 80% cached, not 210); the section total is
    /// each provider's own read, summed.
    #[test]
    fn read_follows_the_kind_and_the_total_sums_each_provider() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        let first = cfg.workers[0].name.clone();
        let cell = |provider: &str, kind: &str, input: i64, cached: i64, write: i64| {
            json!({"day": "2026-12-07", "provider": provider, "kind": kind, "runs": 1,
                   "successes": 1, "input": input, "cached": cached, "cache_write": write,
                   "output": 5, "cost_usd": null})
        };
        refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|w| {
            Ok(body(if w.name == first {
                vec![
                    cell("codex", "codex", 40, 160, 10),
                    cell("claude", "claude", 100, 800, 20),
                ]
            } else {
                vec![]
            }))
        });
        let range = Range::from_query(Some("period=7d"), now()).unwrap();
        let h = build_range(&db, &cfg, &cache, now(), &range);
        let p = |name: &str| {
            h["providers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["name"] == name)
                .unwrap()["totals"]
                .clone()
        };
        assert_eq!(p("codex")["read"], 200);
        assert_eq!(p("codex")["hit_pct"], 80);
        assert_eq!(p("claude")["read"], 920);
        assert_eq!(p("claude")["hit_pct"], 87);
        let codex = crate::usage::prompt_tokens("codex", 40, 160, 10);
        let claude = crate::usage::prompt_tokens("claude", 100, 800, 20);
        assert_eq!(h["totals"]["read"], codex + claude);
        assert_eq!(h["totals"]["read"], 1120);
        // 960 cached over 200 + 920 read.
        assert_eq!(h["totals"]["hit_pct"], 86);
    }

    #[test]
    fn last_24_hours_merges_hourly_reads_and_names_old_workers() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        let n = refresh_hourly_with(&cache, &cfg.workers, now(), HOURLY_INTERVAL, &|w| {
            Ok(match w.name.as_str() {
                "mhost" => hourly_body(vec![
                    hour_row("2026-12-07T10:00:00Z", "claude", 5),
                    hour_row("2026-12-06T11:00:00Z", "claude", 7),
                    // Outside the 24 buckets: left out.
                    hour_row("2026-12-06T09:00:00Z", "claude", 99),
                ]),
                // A worker older than `?hours=` answers with days.
                _ => body(vec![row("2026-12-07", "claude", 50, None)]),
            })
        });
        assert_eq!(n, 2);
        let h = build_range(&db, &cfg, &cache, now(), &Range::Hours(HOURS));
        assert_eq!(h["unit"], "hour");
        assert_eq!(h["period"], "24h");
        assert_eq!(h["label"], "last 24 hours");
        let days = h["days"].as_array().unwrap();
        assert_eq!(days.len(), 24);
        assert_eq!(days[0], "2026-12-06T11:00:00Z");
        assert_eq!(days[23], "2026-12-07T10:00:00Z");
        let p = &h["providers"][0];
        assert_eq!(p["by_day"][23]["input"], 5);
        assert_eq!(p["by_day"][0]["input"], 7);
        assert_eq!(p["by_day"][0]["cost_usd"], 0.25);
        assert_eq!(p["by_worker"]["mhost"][23]["input"], 5);
        assert!(p["by_worker"].get("m1").is_none());
        assert_eq!(h["missing"], json!(["no hourly data from m1"]));
        // Read again no sooner than a minute; a failed read keeps the rows.
        let soon = at_plus(now(), 59);
        let fail = |_: &WorkerEntry| Err(FetchError::Other("timeout".into()));
        assert_eq!(
            refresh_hourly_with(&cache, &cfg.workers, soon, HOURLY_INTERVAL, &fail),
            0
        );
        let later = at_plus(now(), 60);
        assert_eq!(
            refresh_hourly_with(&cache, &cfg.workers, later, HOURLY_INTERVAL, &fail),
            2
        );
        let h = build_range(&db, &cfg, &cache, later, &Range::Hours(HOURS));
        assert_eq!(h["providers"][0]["by_day"][23]["input"], 5);
        assert!(h["missing"][1]
            .as_str()
            .unwrap()
            .starts_with("no hourly data from m1: timeout"));
        // The daily history is not touched by the hourly reads.
        assert!(db.hub_usage_daily_since("2026-01-01").unwrap().is_empty());
    }

    #[test]
    fn hourly_url_follows_the_status_url() {
        assert_eq!(
            hourly_url("http://mhost:7420/status", 24),
            "http://mhost:7420/usage/daily?hours=24"
        );
    }

    fn at_plus(t: Timestamp, secs: i64) -> Timestamp {
        t + jiff::SignedDuration::from_secs(secs)
    }
}

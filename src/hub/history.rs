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
}

impl HistoryCache {
    pub fn notes(&self) -> HashMap<String, Note> {
        crate::util::lock_or_recover(&self.notes).clone()
    }

    fn put(&self, worker: &str, note: Note) {
        crate::util::lock_or_recover(&self.notes).insert(worker.to_string(), note);
    }
}

/// `/status` URL of a worker -> its `/usage/daily` URL.
pub fn usage_url(status_url: &str, days: u32) -> String {
    let base = status_url.trim_end_matches('/');
    let base = base.strip_suffix("/status").unwrap_or(base);
    format!("{base}/usage/daily?days={days}")
}

/// The rows of one `/usage/daily` body, tagged with `worker`.
pub fn parse_rows(worker: &str, body: &Value) -> Result<Vec<HubUsageDay>> {
    let rows = body
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("no rows in the answer"))?;
    let int = |r: &Value, k: &str| r.get(k).and_then(Value::as_i64).unwrap_or(0);
    let text = |r: &Value, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    Ok(rows
        .iter()
        .filter_map(|r| {
            let (day, provider) = (text(r, "day"), text(r, "provider"));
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
    let url = usage_url(&w.status_url, DAYS);
    match ureq::AgentBuilder::new()
        .timeout(FETCH_TIMEOUT)
        .redirects(0)
        .build()
        .get(&url)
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

impl Cell {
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

/// The `history` object for `/hub.json`: `days[]` (UTC, oldest first, ending
/// today), `providers[{name, kind, by_day[], by_worker{}}]` aligned to `days`,
/// and `workers[]` with what the last read of each came to. Rows come from
/// the roll-up, so a worker that is down or gc'd keeps its days.
pub fn build(db: &Db, cfg: &Config, cache: &HistoryCache, now: Timestamp) -> Value {
    let utc = crate::tz::DisplayTz::parse("UTC").expect("UTC parses");
    let days: Vec<String> = (0..DAYS as i64)
        .rev()
        .map(|n| utc.day(now - jiff::SignedDuration::from_hours(24 * n)))
        .collect();
    let index: HashMap<&str, usize> = days
        .iter()
        .enumerate()
        .map(|(i, d)| (d.as_str(), i))
        .collect();
    let rows = days
        .first()
        .and_then(|d| db.hub_usage_daily_since(d).ok())
        .unwrap_or_default();

    type PerWorker = BTreeMap<String, Vec<Cell>>;
    let mut provs: BTreeMap<String, (String, Vec<Cell>, PerWorker)> = BTreeMap::new();
    for r in &rows {
        let Some(&i) = index.get(r.day.as_str()) else {
            continue;
        };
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
    let providers: Vec<Value> = provs
        .into_iter()
        .map(|(name, (kind, by_day, by_worker))| {
            let by_worker: serde_json::Map<String, Value> = by_worker
                .into_iter()
                .map(|(w, cells)| (w, Value::Array(cells.iter().map(Cell::json).collect())))
                .collect();
            json!({
                "name": name,
                "kind": kind,
                "by_day": by_day.iter().map(Cell::json).collect::<Vec<_>>(),
                "by_worker": by_worker,
            })
        })
        .collect();

    let notes = cache.notes();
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
                            ("no_history", format!("no history from {}", w.name), at)
                        }
                        Outcome::Error(e) => (
                            "error",
                            format!(
                                "no history from {}: {}",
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
        "days": days,
        "providers": providers,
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
label = "atr:mini"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
[[worker]]
name = "mini"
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
            usage_url("http://mini:7420/status", 30),
            "http://mini:7420/usage/daily?days=30"
        );
        assert_eq!(
            usage_url("http://mini:7420/status/", 7),
            "http://mini:7420/usage/daily?days=7"
        );
    }

    #[test]
    fn merge_sums_workers_per_provider_and_day_and_keeps_each_worker() {
        let (_d, db) = db();
        let cache = HistoryCache::default();
        let cfg = cfg();
        let n = refresh_with(&db, &cache, &cfg.workers, now(), INTERVAL, &|w| {
            Ok(match w.name.as_str() {
                "mini" => body(vec![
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
        assert_eq!(p["by_worker"]["mini"][29]["input"], 100);
        assert_eq!(p["by_worker"]["m1"][29]["input"], 50);
        assert!(p["by_worker"]["m1"][28]["input"] == 0);
        assert!(h["missing"].as_array().unwrap().is_empty());
        assert_eq!(h["workers"][0]["state"], "ok");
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
            .starts_with("no history from mini"));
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

    fn at_plus(t: Timestamp, secs: i64) -> Timestamp {
        t + jiff::SignedDuration::from_secs(secs)
    }
}

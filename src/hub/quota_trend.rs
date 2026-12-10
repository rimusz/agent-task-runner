//! Quota % history for the hub page (#318): readings are recorded on the
//! status poll into `hub_quota_samples`, and the 7-day series behind each
//! provider meter is cut from them.

use crate::config::Config;
use crate::db::{Db, QuotaSample};
use jiff::Timestamp;
use serde_json::{json, Value};

/// The readings in one worker's `/status`: every window with a known %
/// whose reset time has not passed (a passed one holds an old number).
pub fn readings(cfg: &Config, worker: &str, status: &Value, now: Timestamp) -> Vec<QuotaSample> {
    let own: Vec<&str> = status
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("name")?.as_str())
        .collect();
    let at = crate::rfc3339::millis(now);
    let mut out = Vec::new();
    for p in super::router::states_from_status(cfg, status, &[]) {
        if !own.contains(&p.name.as_str()) {
            continue;
        }
        for w in &p.windows {
            let Some(ratio) = w.used_ratio.filter(|_| !w.unknown) else {
                continue;
            };
            if w.resets_at.is_some_and(|t| t <= now) {
                continue;
            }
            out.push(QuotaSample {
                worker: worker.to_string(),
                provider: p.name.clone(),
                metric: w.name.clone(),
                pct: (ratio * 100.0).clamp(0.0, 100.0),
                resets_at: w.resets_at.map(crate::rfc3339::millis).unwrap_or_default(),
                at: at.clone(),
            });
        }
    }
    out
}

/// Record what one poll of `worker` read. A db error is logged, never fatal.
pub fn record(db: &Db, cfg: &Config, worker: &str, status: &Value, now: Timestamp) {
    let rows = readings(cfg, worker, status, now);
    if rows.is_empty() {
        return;
    }
    if let Err(e) = db.hub_record_quota_samples(&rows, now) {
        tracing::warn!("hub quota samples: {e:#}");
    }
}

/// The trend of one window on one worker between `from` and `to`:
/// `{"from", "to", "points": [[epoch_secs, pct], ...]}`, oldest first, or
/// `None` with fewer than two samples (no line to draw).
pub fn series(
    samples: &[QuotaSample],
    worker: &str,
    provider: &str,
    metric: &str,
    from: Timestamp,
    to: Timestamp,
) -> Option<Value> {
    let points: Vec<Value> = samples
        .iter()
        .filter(|s| s.worker == worker && s.provider == provider && s.metric == metric)
        .filter_map(|s| {
            let t = crate::rfc3339::parse(&s.at)?;
            (t >= from && t <= to).then(|| json!([t.as_second(), s.pct.round() as i64]))
        })
        .collect();
    (points.len() >= 2)
        .then(|| json!({"from": from.as_second(), "to": to.as_second(), "points": points}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        crate::rfc3339::parse(s).unwrap()
    }
    fn sample(pct: f64, at: &str) -> QuotaSample {
        QuotaSample {
            worker: "mhost".into(),
            provider: "claude".into(),
            metric: "7d".into(),
            pct,
            resets_at: String::new(),
            at: at.into(),
        }
    }

    #[test]
    fn writes_on_change_or_hourly_and_keeps_35_days() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let t0 = ts("2026-12-01T00:00:00Z");
        let put = |pct: f64, t: Timestamp| {
            db.hub_record_quota_samples(&[sample(pct, &crate::rfc3339::millis(t))], t)
                .unwrap()
        };
        assert_eq!(put(10.0, t0), 1);
        // Same %, ten minutes later: nothing.
        assert_eq!(put(10.2, t0 + jiff::SignedDuration::from_mins(10)), 0);
        // Changed %: written at once.
        assert_eq!(put(12.0, t0 + jiff::SignedDuration::from_mins(20)), 1);
        // Same %, an hour after the last sample: written again.
        assert_eq!(put(12.0, t0 + jiff::SignedDuration::from_mins(80)), 1);
        assert_eq!(db.hub_quota_samples_since("").unwrap().len(), 3);
        // 36 days later the old ones are dropped.
        let late = t0 + jiff::SignedDuration::from_hours(24 * 36);
        assert_eq!(put(12.0, late), 1);
        let left = db.hub_quota_samples_since("").unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].at, crate::rfc3339::millis(late));
    }

    #[test]
    fn series_is_oldest_first_and_needs_two_points() {
        let to = ts("2026-12-07T00:00:00Z");
        let from = to - jiff::SignedDuration::from_hours(24 * 7);
        let rows = vec![
            sample(20.0, "2026-12-02T00:00:00Z"),
            sample(30.4, "2026-12-04T00:00:00Z"),
            // Outside the window, and another worker: left out.
            sample(5.0, "2026-11-20T00:00:00Z"),
            QuotaSample {
                worker: "m1".into(),
                ..sample(50.0, "2026-12-03T00:00:00Z")
            },
        ];
        let v = series(&rows, "mhost", "claude", "7d", from, to).unwrap();
        assert_eq!(v["from"], from.as_second());
        assert_eq!(v["to"], to.as_second());
        assert_eq!(
            v["points"],
            json!([
                [ts("2026-12-02T00:00:00Z").as_second(), 20],
                [ts("2026-12-04T00:00:00Z").as_second(), 30]
            ])
        );
        assert!(series(&rows, "m1", "claude", "7d", from, to).is_none());
    }
}

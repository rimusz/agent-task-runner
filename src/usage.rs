//! Token usage periods and cache-savings math.
//!
//! Stored `input` is uncached for every kind. Codex/OpenAI-style CLIs report
//! an inclusive input (cached already inside it); extract subtracts cached so
//! the column is comparable. Hit% and $ saved still use per-kind weights:
//! Claude-style includes cache_write in the hit denominator; Codex does not
//! (write was already inside the original inclusive input).

use crate::app::Shared;
use crate::config::Config;
use crate::db::UsageDay;
use crate::providers::hit_ratio_from_sums;
use crate::tz::DisplayTz;
use anyhow::{bail, Result};
use jiff::civil::Date;
use jiff::Timestamp;
use serde_json::{json, Value};

/// A usage window. The choices a person gets are [`crate::period::CHOICES`];
/// this is what they resolve to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Period {
    /// The last N hours, rolling (`24h`). It replaced the calendar "today".
    Hours(u32),
    /// The last N days in the display timezone, today included (`7d`, `30d`).
    Days(u32),
    Custom {
        from: Date,
        to: Date,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Provider,
    Day,
}

#[derive(Debug, Clone)]
pub struct SavingsRow {
    pub provider: String,
    pub kind: String,
    pub day: Option<String>,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cost_usd: f64,
    pub hit: Option<f64>,
    pub tokens_saved: i64,
    pub saved_usd: Option<f64>,
    pub runs: i64,
}

#[derive(Debug, Clone)]
pub struct DayPoint {
    pub day: String,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub tokens_saved: i64,
}

#[derive(Debug, Clone)]
pub struct SavingsReport {
    pub period: String,
    /// What a heading says: `last 24 hours`, `2026-12-01 to 2026-12-09`.
    pub label: String,
    pub from: String,
    pub to: String,
    pub timezone: String,
    pub by_provider: Vec<SavingsRow>,
    pub by_day_provider: Vec<SavingsRow>,
    pub by_day: Vec<DayPoint>,
    pub total: SavingsRow,
    /// Runs at or above `[cache] headline_min_input` prompt tokens.
    pub headline: SavingsRow,
    pub first_run: SavingsRow,
    pub resume: SavingsRow,
    /// Runs below the headline threshold (shown separately, not in headline hit%).
    pub short: SavingsRow,
    pub headline_min_input: i64,
    /// Per-run cache-miss classification and avoidable idle-gap summary.
    pub cache_misses: crate::cache_miss::CacheMissSummary,
}

impl Period {
    /// The window a shared choice stands for; `None` for custom (it needs dates).
    pub fn from_choice(c: crate::period::Choice) -> Option<Period> {
        use crate::period::Choice;
        match c {
            Choice::Hours24 => Some(Period::Hours(24)),
            Choice::Days7 => Some(Period::Days(7)),
            Choice::Days30 => Some(Period::Days(30)),
            Choice::Custom => None,
        }
    }

    /// The shared choice this window is, when it is one.
    pub fn choice(&self) -> Option<crate::period::Choice> {
        use crate::period::Choice;
        match self {
            Period::Hours(24) => Some(Choice::Hours24),
            Period::Days(7) => Some(Choice::Days7),
            Period::Days(30) => Some(Choice::Days30),
            Period::Custom { .. } => Some(Choice::Custom),
            _ => None,
        }
    }

    /// The token: `24h`, `7d`, `30d`, `custom` (or `14d` / `12h` for another length).
    pub fn label(&self) -> String {
        match self {
            Period::Hours(h) => format!("{h}h"),
            Period::Days(n) => format!("{n}d"),
            Period::Custom { .. } => "custom".into(),
        }
    }

    /// What a heading says: `last 24 hours`, `last 7 days`, `2026-12-01 to 2026-12-09`.
    pub fn phrase(&self) -> String {
        match (self, self.choice()) {
            (Period::Custom { from, to }, _) if from == to => format!("{from}"),
            (Period::Custom { from, to }, _) => format!("{from} to {to}"),
            (_, Some(c)) => c.phrase().to_string(),
            (Period::Hours(h), None) => format!("last {h} hours"),
            (Period::Days(n), None) => format!("last {n} days"),
        }
    }

    /// Where a rolling window starts; `None` for whole days.
    pub fn since(&self, now: Timestamp) -> Option<Timestamp> {
        match self {
            Period::Hours(h) => Some(now - jiff::SignedDuration::from_hours(i64::from(*h))),
            _ => None,
        }
    }

    /// The days the window touches in `tz` (a rolling window: the day it
    /// starts on through today).
    pub fn range(&self, tz: &DisplayTz, now: Timestamp) -> Result<(Date, Date)> {
        let today = parse_ymd(&tz.day(now))?;
        match self {
            Period::Hours(h) => {
                if *h == 0 {
                    bail!("period hours must be > 0");
                }
                let start =
                    parse_ymd(&tz.day(now - jiff::SignedDuration::from_hours(i64::from(*h))))?;
                Ok((start, today))
            }
            Period::Days(n) => {
                if *n == 0 {
                    bail!("period days must be > 0");
                }
                let start =
                    today.checked_sub(jiff::Span::new().days(i64::from(n.saturating_sub(1))))?;
                Ok((start, today))
            }
            Period::Custom { from, to } => {
                if to < from {
                    bail!("--to {to} is before --from {from}");
                }
                Ok((*from, *to))
            }
        }
    }
}

pub fn parse_ymd(raw: &str) -> Result<Date> {
    Date::strptime("%Y-%m-%d", raw.trim())
        .map_err(|_| anyhow::anyhow!("date {raw:?} is not YYYY-MM-DD"))
}

/// A period word: a shared choice ([`crate::period::Choice::parse`], old
/// words included), `YYYY-MM-DD..YYYY-MM-DD`, or `<n>d` for another number of
/// days.
pub fn parse_period(spec: &str) -> Result<Period> {
    let s = spec.trim().to_ascii_lowercase();
    if let Some((a, b)) = s.split_once("..") {
        return Ok(Period::Custom {
            from: parse_ymd(a)?,
            to: parse_ymd(b)?,
        });
    }
    if let Some(c) = crate::period::Choice::parse(&s) {
        return Period::from_choice(c)
            .ok_or_else(|| anyhow::anyhow!("custom needs a from and a to date"));
    }
    if let Some(n) = s.strip_suffix('d').and_then(|n| n.parse::<u32>().ok()) {
        if n == 0 {
            bail!("period days must be > 0");
        }
        return Ok(Period::Days(n));
    }
    bail!(
        "unknown period {spec:?} ({}; custom is YYYY-MM-DD..YYYY-MM-DD)",
        crate::period::tokens_line()
    )
}

pub fn parse_group(raw: &str) -> Result<GroupBy> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "provider" | "providers" => Ok(GroupBy::Provider),
        "day" | "days" => Ok(GroupBy::Day),
        other => bail!("--by {other:?} (provider or day)"),
    }
}

/// `--from`/`--to` is a custom range; else `--period`; else `--days`; else
/// the shared default ([`crate::period::DEFAULT`], the last 24 hours).
pub fn resolve(
    period: Option<&str>,
    days: Option<u32>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Period> {
    if from.is_some() || to.is_some() {
        let f = from.ok_or_else(|| anyhow::anyhow!("--from is required with --to"))?;
        let t = to.ok_or_else(|| anyhow::anyhow!("--to is required with --from"))?;
        return Ok(Period::Custom {
            from: parse_ymd(f)?,
            to: parse_ymd(t)?,
        });
    }
    if let Some(p) = period {
        if crate::period::Choice::parse(p) == Some(crate::period::Choice::Custom) {
            bail!("custom period needs --from and --to");
        }
        return parse_period(p);
    }
    match days {
        Some(0) => bail!("--days must be > 0"),
        Some(1) => Ok(Period::Hours(24)),
        Some(n) => Ok(Period::Days(n)),
        None => Ok(default_period()),
    }
}

/// The window a front end opens on (#403): the last 24 hours.
pub fn default_period() -> Period {
    Period::from_choice(crate::period::DEFAULT).expect("the default is a fixed window")
}

pub fn period_from_query(q: Option<&str>) -> Period {
    let mut period = None;
    let mut from = None;
    let mut to = None;
    if let Some(q) = q {
        for part in q.split('&') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let v = v.replace('+', " ");
            match k {
                "period" => period = Some(v),
                "from" => from = Some(v),
                "to" => to = Some(v),
                _ => {}
            }
        }
    }
    resolve(period.as_deref(), None, from.as_deref(), to.as_deref())
        .unwrap_or_else(|_| default_period())
}

pub fn openai_inclusive_input(kind: &str) -> bool {
    kind == "codex"
}

pub fn tokens_saved(cache_read: i64) -> i64 {
    cache_read.max(0)
}

/// Billed vs full input-token weights. Claude-style: cache read is 0.1× and
/// cache write is 1.25×. Codex: cached input is 0.5×; do not add write
/// (already inside the original inclusive input).
pub fn token_weights(kind: &str, input: f64, cache_read: f64, cache_write: f64) -> (f64, f64) {
    if openai_inclusive_input(kind) {
        (input + 0.5 * cache_read, input + cache_read)
    } else {
        (
            input + 0.1 * cache_read + 1.25 * cache_write,
            input + cache_read + cache_write,
        )
    }
}

/// Est. $ saved vs paying full input price for cached tokens. `None` when
/// there is no positive estimated cost (subscription `plan` rows).
pub fn estimated_usd_saved(
    kind: &str,
    input: i64,
    cache_read: i64,
    cache_write: i64,
    cost_usd: f64,
) -> Option<f64> {
    if cost_usd <= 0.0 {
        return None;
    }
    let (billed, full) = token_weights(
        kind,
        input.max(0) as f64,
        cache_read.max(0) as f64,
        cache_write.max(0) as f64,
    );
    if billed <= 0.0 {
        return None;
    }
    Some((cost_usd * (full / billed - 1.0)).max(0.0))
}

pub fn kind_of(cfg: &Config, provider: &str) -> String {
    cfg.provider(provider)
        .map(|p| p.kind.clone())
        .unwrap_or_else(|| provider.to_string())
}

#[derive(Default)]
struct Acc {
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cost_usd: f64,
    runs: i64,
}

impl Acc {
    fn add(&mut self, input: i64, output: i64, cr: i64, cw: i64, cost: f64, runs: i64) {
        self.input += input;
        self.output += output;
        self.cache_read += cr;
        self.cache_write += cw;
        self.cost_usd += cost;
        self.runs += runs;
    }
}

#[allow(clippy::too_many_arguments)]
fn row_from_sums(
    provider: &str,
    kind: &str,
    day: Option<String>,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    cost_usd: f64,
    runs: i64,
) -> SavingsRow {
    SavingsRow {
        provider: provider.to_string(),
        kind: kind.to_string(),
        day,
        input,
        output,
        cache_read,
        cache_write,
        cost_usd,
        hit: hit_ratio_from_sums(kind, input, cache_read, cache_write),
        tokens_saved: tokens_saved(cache_read),
        saved_usd: estimated_usd_saved(kind, input, cache_read, cache_write, cost_usd),
        runs,
    }
}

/// Full prompt size for the headline threshold.
pub fn prompt_tokens(kind: &str, input: i64, cache_read: i64, cache_write: i64) -> i64 {
    if openai_inclusive_input(kind) {
        input.saturating_add(cache_read)
    } else {
        input.saturating_add(cache_read).saturating_add(cache_write)
    }
}

/// What a cache hit is out of, by kind (codex leaves the cache write out).
pub fn hit_denom(kind: &str, input: i64, cache_read: i64, cache_write: i64) -> i64 {
    let mut d = input.saturating_add(cache_read);
    if !openai_inclusive_input(kind) {
        d = d.saturating_add(cache_write);
    }
    d
}

fn total_row(rows: &[SavingsRow], from: &str, to: &str) -> SavingsRow {
    let mut input = 0i64;
    let mut output = 0i64;
    let mut cache_read = 0i64;
    let mut cache_write = 0i64;
    let mut cost_usd = 0.0;
    let mut runs = 0i64;
    let mut den = 0i64;
    let mut saved_sum = 0.0;
    let mut saved_any = false;
    for r in rows {
        input += r.input;
        output += r.output;
        cache_read += r.cache_read;
        cache_write += r.cache_write;
        cost_usd += r.cost_usd;
        runs += r.runs;
        den += hit_denom(&r.kind, r.input, r.cache_read, r.cache_write);
        if let Some(s) = r.saved_usd {
            saved_sum += s;
            saved_any = true;
        }
    }
    let hit = if den == 0 {
        None
    } else {
        Some(cache_read as f64 / den as f64)
    };
    let day = if from == to {
        Some(from.to_string())
    } else {
        Some(format!("{from}..{to}"))
    };
    SavingsRow {
        provider: "total".into(),
        kind: String::new(),
        day,
        input,
        output,
        cache_read,
        cache_write,
        cost_usd,
        hit,
        tokens_saved: tokens_saved(cache_read),
        saved_usd: if saved_any { Some(saved_sum) } else { None },
        runs,
    }
}

pub fn report_from_days(
    cfg: &Config,
    period: &Period,
    from: Date,
    to: Date,
    days: &[UsageDay],
) -> SavingsReport {
    let tz = &cfg.display_timezone;
    let mut by_prov: std::collections::BTreeMap<String, Acc> = std::collections::BTreeMap::new();
    let mut by_day_prov: std::collections::BTreeMap<(String, String), Acc> =
        std::collections::BTreeMap::new();
    let mut by_day_acc: std::collections::BTreeMap<String, Acc> = std::collections::BTreeMap::new();

    let mut d = from;
    while d <= to {
        by_day_acc.entry(d.to_string()).or_default();
        d = match d.tomorrow() {
            Ok(n) => n,
            Err(_) => break,
        };
    }

    for row in days {
        by_prov.entry(row.provider.clone()).or_default().add(
            row.input,
            row.output,
            row.cache_read,
            row.cache_write,
            row.cost_usd,
            row.runs,
        );
        by_day_prov
            .entry((row.day.clone(), row.provider.clone()))
            .or_default()
            .add(
                row.input,
                row.output,
                row.cache_read,
                row.cache_write,
                row.cost_usd,
                row.runs,
            );
        by_day_acc.entry(row.day.clone()).or_default().add(
            row.input,
            row.output,
            row.cache_read,
            row.cache_write,
            0.0,
            0,
        );
    }

    let by_provider: Vec<SavingsRow> = by_prov
        .into_iter()
        .map(|(name, a)| {
            let kind = kind_of(cfg, &name);
            row_from_sums(
                &name,
                &kind,
                None,
                a.input,
                a.output,
                a.cache_read,
                a.cache_write,
                a.cost_usd,
                a.runs,
            )
        })
        .collect();
    let by_day_provider: Vec<SavingsRow> = by_day_prov
        .into_iter()
        .map(|((day, name), a)| {
            let kind = kind_of(cfg, &name);
            row_from_sums(
                &name,
                &kind,
                Some(day),
                a.input,
                a.output,
                a.cache_read,
                a.cache_write,
                a.cost_usd,
                a.runs,
            )
        })
        .collect();
    let by_day: Vec<DayPoint> = by_day_acc
        .into_iter()
        .map(|(day, a)| DayPoint {
            day,
            input: a.input,
            output: a.output,
            cache_read: a.cache_read,
            cache_write: a.cache_write,
            tokens_saved: tokens_saved(a.cache_read),
        })
        .collect();
    let from_s = from.to_string();
    let to_s = to.to_string();
    let total = total_row(&by_provider, &from_s, &to_s);
    let empty = row_from_sums("none", "", None, 0, 0, 0, 0, 0.0, 0);
    SavingsReport {
        period: period.label(),
        label: period.phrase(),
        from: from_s,
        to: to_s,
        timezone: tz.label.clone(),
        by_provider,
        by_day_provider,
        by_day,
        total,
        headline: empty.clone(),
        first_run: empty.clone(),
        resume: empty.clone(),
        short: empty,
        headline_min_input: cfg.cache.headline_min_input,
        cache_misses: crate::cache_miss::CacheMissSummary::default(),
    }
}

pub fn report(shared: &Shared, period: &Period) -> Result<SavingsReport> {
    report_filtered(shared, period, None)
}

pub fn report_filtered(
    shared: &Shared,
    period: &Period,
    repo: Option<&str>,
) -> Result<SavingsReport> {
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let tz = &cfg.display_timezone;
    let now = Timestamp::now();
    let (from, to) = period.range(tz, now)?;
    let since = period.since(now);
    let paths = repo.map(|f| {
        let mut out = Vec::new();
        if let Some(r) = cfg.resolve_repo_filter(f) {
            out.push(r.path.display().to_string());
            if let Some(n) = r.path.file_name().and_then(|n| n.to_str()) {
                out.push(n.to_string());
            }
            out.push(r.name.clone());
        } else {
            out.push(f.to_string());
        }
        out
    });
    let days = shared.db.usage_by_day_range_since(
        &from.to_string(),
        &to.to_string(),
        tz,
        paths.as_deref(),
        since,
    )?;
    let mut report = report_from_days(&cfg, period, from, to, &days);
    let details = shared.db.usage_detail_range(
        &from.to_string(),
        &to.to_string(),
        tz,
        paths.as_deref(),
        since,
    )?;
    apply_cache_splits(&cfg, &mut report, &details);
    let miss_rows = shared.db.cache_miss_runs_range(
        &from.to_string(),
        &to.to_string(),
        tz,
        paths.as_deref(),
        since,
    )?;
    report.cache_misses = crate::cache_miss::summarize_runs(&miss_rows);
    Ok(report)
}

fn apply_cache_splits(
    cfg: &Config,
    report: &mut SavingsReport,
    details: &[crate::db::UsageDetail],
) {
    let min = cfg.cache.headline_min_input;
    let mut headline = Acc::default();
    let mut first = Acc::default();
    let mut resume = Acc::default();
    let mut short = Acc::default();
    let mut h_den = 0i64;
    let mut f_den = 0i64;
    let mut r_den = 0i64;
    let mut s_den = 0i64;
    let mut h_cr = 0i64;
    let mut f_cr = 0i64;
    let mut r_cr = 0i64;
    let mut s_cr = 0i64;
    for d in details {
        let kind = kind_of(cfg, &d.provider);
        let tokens = prompt_tokens(&kind, d.input, d.cache_read, d.cache_write);
        let den = hit_denom(&kind, d.input, d.cache_read, d.cache_write);
        if tokens >= min {
            headline.add(
                d.input,
                d.output,
                d.cache_read,
                d.cache_write,
                d.cost_usd,
                1,
            );
            h_den += den;
            h_cr += d.cache_read;
            if d.is_resume {
                resume.add(
                    d.input,
                    d.output,
                    d.cache_read,
                    d.cache_write,
                    d.cost_usd,
                    1,
                );
                r_den += den;
                r_cr += d.cache_read;
            } else {
                first.add(
                    d.input,
                    d.output,
                    d.cache_read,
                    d.cache_write,
                    d.cost_usd,
                    1,
                );
                f_den += den;
                f_cr += d.cache_read;
            }
        } else {
            short.add(
                d.input,
                d.output,
                d.cache_read,
                d.cache_write,
                d.cost_usd,
                1,
            );
            s_den += den;
            s_cr += d.cache_read;
        }
    }
    let hit = |cr: i64, den: i64| {
        if den == 0 {
            None
        } else {
            Some(cr as f64 / den as f64)
        }
    };
    report.headline_min_input = min;
    report.headline = row_from_acc("headline", &headline, hit(h_cr, h_den));
    report.first_run = row_from_acc("first-run", &first, hit(f_cr, f_den));
    report.resume = row_from_acc("resume", &resume, hit(r_cr, r_den));
    report.short = row_from_acc("short", &short, hit(s_cr, s_den));
}

fn row_from_acc(name: &str, a: &Acc, hit: Option<f64>) -> SavingsRow {
    SavingsRow {
        provider: name.into(),
        kind: String::new(),
        day: None,
        input: a.input,
        output: a.output,
        cache_read: a.cache_read,
        cache_write: a.cache_write,
        cost_usd: a.cost_usd,
        hit,
        tokens_saved: tokens_saved(a.cache_read),
        saved_usd: None,
        runs: a.runs,
    }
}

pub fn repo_from_query(q: Option<&str>) -> Option<String> {
    let q = q?;
    for part in q.split('&') {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k == "repo" {
            let v = v.replace('+', " ");
            let v = v.trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

pub fn format_cache_lines(report: &SavingsReport) -> String {
    let mut out = format!(
        "headline hit% (runs ≥ {} prompt tokens): {}  first-run {}  resume {}\nshort (<{} tokens) hit% {} ({} runs; excluded from headline)\n",
        report.headline_min_input,
        fmt_hit(report.headline.hit),
        fmt_hit(report.first_run.hit),
        fmt_hit(report.resume.hit),
        report.headline_min_input,
        fmt_hit(report.short.hit),
        report.short.runs,
    );
    out.push_str(&crate::cache_miss::format_usage_lines(&report.cache_misses));
    out
}

fn fmt_hit(h: Option<f64>) -> String {
    h.map(|x| format!("{:.0}%", x * 100.0))
        .unwrap_or_else(|| "-".into())
}

/// One-line cache summary for `atr status` / Telegram from `status_json` cache.
pub fn format_status_cache_line(cache: &Value) -> String {
    let pct = |k: &str| {
        cache
            .get(k)
            .and_then(|v| v.as_f64())
            .map(|x| format!("{:.0}%", x * 100.0))
            .unwrap_or_else(|| "-".into())
    };
    let n = |k: &str| cache.get(k).and_then(|v| v.as_i64()).unwrap_or(0);
    format!(
        "cache headline={} ({} runs ≥ {} tokens)  first-run {}  resume {}  short {} ({} runs excluded)\n",
        pct("headline_hit"),
        n("headline_runs"),
        n("headline_min_input"),
        pct("first_run_hit"),
        pct("resume_hit"),
        pct("short_hit"),
        n("short_runs"),
    )
}

fn fmt_saved_usd(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.4}")).unwrap_or_else(|| "-".into())
}

fn fmt_row_cells(r: &SavingsRow) -> String {
    format!(
        "{:>8} {:>8} {:>11} {:>8} {:>6} {:>8}",
        r.input,
        r.cache_read,
        r.cache_write,
        r.output,
        fmt_hit(r.hit),
        fmt_saved_usd(r.saved_usd)
    )
}

pub fn format_table(report: &SavingsReport, by: GroupBy) -> String {
    let mut out = format!(
        "token savings, {} ({}..{}, {})\n",
        report.label, report.from, report.to, report.timezone
    );
    out.push_str(&format_cache_lines(report));
    match by {
        GroupBy::Provider => {
            out.push_str(&format!(
                "{:<12} {:>8} {:>8} {:>11} {:>8} {:>6} {:>8}\n",
                "provider", "input", "cached", "cache_write", "output", "hit%", "est$"
            ));
            for r in &report.by_provider {
                out.push_str(&format!("{:<12} {}\n", r.provider, fmt_row_cells(r)));
            }
            out.push_str(&format!(
                "{:<12} {}\n",
                report.total.provider,
                fmt_row_cells(&report.total)
            ));
        }
        GroupBy::Day => {
            out.push_str(&format!(
                "{:<12} {:<12} {:>8} {:>8} {:>11} {:>8} {:>6} {:>8}\n",
                "day", "provider", "input", "cached", "cache_write", "output", "hit%", "est$"
            ));
            for r in &report.by_day_provider {
                out.push_str(&format!(
                    "{:<12} {:<12} {}\n",
                    r.day.as_deref().unwrap_or("-"),
                    r.provider,
                    fmt_row_cells(r)
                ));
            }
            out.push_str(&format!(
                "{:<12} {:<12} {}\n",
                report.total.day.as_deref().unwrap_or("-"),
                report.total.provider,
                fmt_row_cells(&report.total)
            ));
        }
    }
    out
}

pub fn format_compact(report: &SavingsReport) -> String {
    let mut out = format!(
        "usage {} {}..{} ({})\n",
        report.period, report.from, report.to, report.timezone
    );
    for r in &report.by_provider {
        out.push_str(&format!(
            "{} in={} cached={} write={} out={} hit={} ${}\n",
            r.provider,
            r.input,
            r.cache_read,
            r.cache_write,
            r.output,
            fmt_hit(r.hit),
            fmt_saved_usd(r.saved_usd)
        ));
    }
    out.push_str(&format!(
        "total in={} cached={} write={} out={} hit={} ${}\n",
        report.total.input,
        report.total.cache_read,
        report.total.cache_write,
        report.total.output,
        fmt_hit(report.total.hit),
        fmt_saved_usd(report.total.saved_usd)
    ));
    out.push_str(&format_cache_lines(report));
    out
}

fn row_json(r: &SavingsRow) -> Value {
    json!({
        "provider": r.provider,
        "kind": r.kind,
        "day": r.day,
        "input": r.input,
        "cached": r.cache_read,
        "cache_write": r.cache_write,
        "output": r.output,
        "hit": fmt_hit(r.hit),
        "tokens_saved": r.tokens_saved,
        "saved_usd": r.saved_usd,
        "cost_usd": r.cost_usd,
        "runs": r.runs,
    })
}

impl SavingsReport {
    pub fn to_json(&self) -> Value {
        json!({
            "period": self.period,
            "label": self.label,
            "from": self.from,
            "to": self.to,
            "timezone": self.timezone,
            "by_provider": self.by_provider.iter().map(row_json).collect::<Vec<_>>(),
            "total": row_json(&self.total),
            "headline_min_input": self.headline_min_input,
            "headline": row_json(&self.headline),
            "first_run": row_json(&self.first_run),
            "resume": row_json(&self.resume),
            "short": row_json(&self.short),
            "cache_misses": self.cache_misses.to_json(),
            "by_day": self.by_day.iter().map(|d| json!({
                "day": d.day,
                "input": d.input,
                "cached": d.cache_read,
                "cache_write": d.cache_write,
                "output": d.output,
                "tokens_saved": d.tokens_saved,
            })).collect::<Vec<_>>(),
        })
    }
}

pub const DAILY_DEFAULT_DAYS: u32 = 30;
pub const DAILY_MAX_DAYS: u32 = 35;
/// Most hours `GET /usage/daily?hours=N` answers for.
pub const HOURLY_MAX_HOURS: u32 = 48;

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct DailyUsageRow {
    pub day: String,
    pub provider: String,
    pub kind: String,
    pub runs: i64,
    pub successes: i64,
    pub input: i64,
    pub cached: i64,
    pub cache_write: i64,
    pub output: i64,
    pub cost_usd: Option<f64>,
}

/// Parse `?days=N` for `GET /usage/daily`, defaulting to 30 and rejecting values outside `1..=35`.
pub fn daily_days_from_query(query: Option<&str>) -> std::result::Result<u32, String> {
    let err = || format!("days must be an integer between 1 and {DAILY_MAX_DAYS}");
    let mut found: Option<u32> = None;
    for part in query.unwrap_or("").split('&') {
        if part.is_empty() {
            continue;
        }
        if part == "days" {
            return Err(err());
        }
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        if k != "days" {
            continue;
        }
        let n = v.trim().parse::<u32>().map_err(|_| err())?;
        if n == 0 || n > DAILY_MAX_DAYS {
            return Err(err());
        }
        found = Some(n);
    }
    Ok(found.unwrap_or(DAILY_DEFAULT_DAYS))
}

/// Build the per-provider per-day JSON payload for `GET /usage/daily?days=N`.
pub fn daily_json(db: &crate::db::Db, cfg: &Config, days: u32, now: Timestamp) -> Result<Value> {
    if days == 0 || days > DAILY_MAX_DAYS {
        bail!("days must be between 1 and {DAILY_MAX_DAYS}");
    }
    let tz = DisplayTz::parse("UTC")?;
    let (from, to) = Period::Days(days).range(&tz, now)?;
    let from_s = from.to_string();
    let to_s = to.to_string();
    let usage_rows = db.usage_by_day_range_with_cost(&from_s, &to_s, &tz)?;
    let run_rows = db.provider_run_stats_by_day_range(&from_s, &to_s, &tz)?;
    let rows = merge_daily_rows(cfg, usage_rows, run_rows);
    Ok(json!({
        "ok": true,
        "days": days,
        "from": from_s,
        "to": to_s,
        "timezone": tz.label,
        "rows": rows,
    }))
}

/// Runs under `provider` are atr's own marker runs (`task_timeout`,
/// `arm_unavailable` of a task with no provider): no provider ran, so usage
/// views leave them out (#527), unless a configured provider has that name.
pub fn is_marker_provider(cfg: &Config, provider: &str) -> bool {
    provider == crate::providers::INTERNAL_PROVIDER && cfg.provider(provider).is_none()
}

/// One row per (day, provider): usage sums plus run counts. `day` is an hour
/// for [`hourly_json`].
fn merge_daily_rows(
    cfg: &Config,
    usage_rows: Vec<(UsageDay, Option<f64>)>,
    run_rows: Vec<crate::db::ProviderDayRunStats>,
) -> Vec<DailyUsageRow> {
    let mut by_key: std::collections::BTreeMap<(String, String), DailyUsageRow> =
        std::collections::BTreeMap::new();

    for (u, cost_usd) in usage_rows {
        let key = (u.day.clone(), u.provider.clone());
        let entry = by_key.entry(key).or_insert_with(|| DailyUsageRow {
            day: u.day,
            provider: u.provider.clone(),
            kind: kind_of(cfg, &u.provider),
            runs: 0,
            successes: 0,
            input: 0,
            cached: 0,
            cache_write: 0,
            output: 0,
            cost_usd: None,
        });
        entry.input = u.input;
        entry.cached = u.cache_read;
        entry.cache_write = u.cache_write;
        entry.output = u.output;
        entry.cost_usd = cost_usd;
    }

    for r in run_rows {
        if is_marker_provider(cfg, &r.provider) {
            continue;
        }
        let key = (r.day.clone(), r.provider.clone());
        let entry = by_key.entry(key).or_insert_with(|| DailyUsageRow {
            day: r.day,
            provider: r.provider.clone(),
            kind: kind_of(cfg, &r.provider),
            runs: 0,
            successes: 0,
            input: 0,
            cached: 0,
            cache_write: 0,
            output: 0,
            cost_usd: None,
        });
        entry.runs = r.runs;
        entry.successes = r.successes;
    }
    by_key.into_values().collect()
}

/// `?hours=N` on `GET /usage/daily` (#338): `None` without it, else `1..=48`.
pub fn hourly_hours_from_query(query: Option<&str>) -> std::result::Result<Option<u32>, String> {
    let err = || format!("hours must be an integer between 1 and {HOURLY_MAX_HOURS}");
    let mut found = None;
    for part in query.unwrap_or("").split('&') {
        let (k, v) = part.split_once('=').unwrap_or((part, ""));
        if k != "hours" {
            continue;
        }
        let n = v.trim().parse::<u32>().map_err(|_| err())?;
        if n == 0 || n > HOURLY_MAX_HOURS {
            return Err(err());
        }
        found = Some(n);
    }
    Ok(found)
}

/// `GET /usage/daily?hours=N` (#338): the same rows as [`daily_json`], one per
/// UTC hour (`hour`, oldest hour `from`) for the last `hours` hours, this
/// hour included. Read-only, like the daily answer.
pub fn hourly_json(db: &crate::db::Db, cfg: &Config, hours: u32, now: Timestamp) -> Result<Value> {
    if hours == 0 || hours > HOURLY_MAX_HOURS {
        bail!("hours must be between 1 and {HOURLY_MAX_HOURS}");
    }
    let this_hour = crate::rfc3339::parse(&crate::db::hour_of(now)).unwrap_or(now);
    let since = this_hour - jiff::SignedDuration::from_hours(i64::from(hours) - 1);
    let usage_rows = db.usage_by_hour_since(since)?;
    let run_rows = db.provider_run_stats_by_hour_since(since)?;
    let rows: Vec<Value> = merge_daily_rows(cfg, usage_rows, run_rows)
        .into_iter()
        .map(|r| {
            json!({
                "hour": r.day,
                "provider": r.provider,
                "kind": r.kind,
                "runs": r.runs,
                "successes": r.successes,
                "input": r.input,
                "cached": r.cached,
                "cache_write": r.cache_write,
                "output": r.output,
                "cost_usd": r.cost_usd,
            })
        })
        .collect();
    Ok(json!({
        "ok": true,
        "hours": hours,
        "from": crate::rfc3339::secs(since),
        "to": crate::rfc3339::secs(now),
        "timezone": "UTC",
        "rows": rows,
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn period_parse_and_ranges() {
        assert_eq!(parse_period("24h").unwrap(), Period::Hours(24));
        assert_eq!(parse_period("7d").unwrap(), Period::Days(7));
        assert_eq!(parse_period("30d").unwrap(), Period::Days(30));
        // The old words (#403): today is the last 24 hours, month 30 days.
        assert_eq!(parse_period("today").unwrap(), Period::Hours(24));
        assert_eq!(parse_period("month").unwrap(), Period::Days(30));
        assert_eq!(parse_period("14d").unwrap(), Period::Days(14));
        assert!(parse_period("custom").is_err());
        let err = parse_period("1y").unwrap_err().to_string();
        assert!(err.contains("24h, 7d, 30d or custom"), "{err}");
        assert_eq!(
            parse_period("2026-10-01..2026-10-14").unwrap(),
            Period::Custom {
                from: parse_ymd("2026-10-01").unwrap(),
                to: parse_ymd("2026-10-14").unwrap(),
            }
        );
        let tz = DisplayTz::parse("UTC").unwrap();
        let now = crate::clock::utc(2026, 10, 14, 15, 0, 0);
        // The last 24 hours touch yesterday and today; the rows are cut at `since`.
        assert_eq!(
            Period::Hours(24).range(&tz, now).unwrap(),
            (
                parse_ymd("2026-10-13").unwrap(),
                parse_ymd("2026-10-14").unwrap()
            )
        );
        assert_eq!(
            Period::Hours(24).since(now),
            Some(crate::clock::utc(2026, 10, 13, 15, 0, 0))
        );
        assert_eq!(Period::Days(7).since(now), None);
        assert_eq!(
            Period::Days(7).range(&tz, now).unwrap(),
            (
                parse_ymd("2026-10-08").unwrap(),
                parse_ymd("2026-10-14").unwrap()
            )
        );
        assert_eq!(Period::Hours(24).phrase(), "last 24 hours");
        assert_eq!(Period::Days(30).phrase(), "last 30 days");
        assert_eq!(Period::Days(14).phrase(), "last 14 days");
        assert_eq!(
            resolve(Some("month"), None, None, None).unwrap(),
            Period::Days(30)
        );
        // No flag at all is the shared default, the last 24 hours.
        assert_eq!(resolve(None, None, None, None).unwrap(), Period::Hours(24));
        assert_eq!(resolve(None, Some(7), None, None).unwrap(), Period::Days(7));
        assert_eq!(
            resolve(None, Some(1), None, None).unwrap(),
            Period::Hours(24)
        );
        assert!(resolve(Some("custom"), None, None, None).is_err());
        assert_eq!(
            resolve(None, None, Some("2026-10-01"), Some("2026-10-03")).unwrap(),
            Period::Custom {
                from: parse_ymd("2026-10-01").unwrap(),
                to: parse_ymd("2026-10-03").unwrap(),
            }
        );
        assert_eq!(period_from_query(Some("period=month")), Period::Days(30));
        assert_eq!(period_from_query(None), Period::Hours(24));
        assert_eq!(period_from_query(Some("period=nope")), Period::Hours(24));
        assert!(matches!(
            period_from_query(Some("period=custom&from=2026-10-01&to=2026-10-02")),
            Period::Custom { .. }
        ));
    }

    #[test]
    fn claude_hit_and_saved_usd() {
        // uncached 100, cached 800, write 20 → hit = 800/920
        let hit = hit_ratio_from_sums("claude", 100, 800, 20).unwrap();
        assert!((hit - 800.0 / 920.0).abs() < 1e-9);
        // billed = 100 + 80 + 25 = 205; full = 920; cost 2.05 → unit 0.01
        // saved = 2.05 * (920/205 - 1) = 7.15
        let saved = estimated_usd_saved("claude", 100, 800, 20, 2.05).unwrap();
        assert!((saved - 7.15).abs() < 1e-9);
        assert!(estimated_usd_saved("claude", 100, 800, 20, 0.0).is_none());
        assert_eq!(tokens_saved(800), 800);
    }

    #[test]
    fn codex_hit_ignores_write_and_half_price_cache() {
        // stored uncached 40, cached 160, write 10 → hit = 160/200 (not 210)
        let hit = hit_ratio_from_sums("codex", 40, 160, 10).unwrap();
        assert!((hit - 160.0 / 200.0).abs() < 1e-9);
        // billed = 40 + 80 = 120; full = 200; cost 1.20 → saved = 1.20 * (200/120 - 1) = 0.80
        let saved = estimated_usd_saved("codex", 40, 160, 10, 1.20).unwrap();
        assert!((saved - 0.80).abs() < 1e-9);
        let (billed, full) = token_weights("codex", 40.0, 160.0, 10.0);
        assert!((billed - 120.0).abs() < 1e-9);
        assert!((full - 200.0).abs() < 1e-9);
    }

    #[test]
    fn report_groups_and_fills_empty_days() {
        let cfg = empty_cfg();
        let days = vec![
            UsageDay {
                provider: "claude".into(),
                day: "2026-10-02".into(),
                input: 100,
                output: 50,
                cache_read: 800,
                cache_write: 20,
                cost_usd: 2.05,
                runs: 1,
            },
            UsageDay {
                provider: "codex".into(),
                day: "2026-10-02".into(),
                input: 40,
                output: 30,
                cache_read: 160,
                cache_write: 10,
                cost_usd: 0.0,
                runs: 1,
            },
        ];
        let period = Period::Custom {
            from: parse_ymd("2026-10-01").unwrap(),
            to: parse_ymd("2026-10-03").unwrap(),
        };
        let r = report_from_days(
            &cfg,
            &period,
            parse_ymd("2026-10-01").unwrap(),
            parse_ymd("2026-10-03").unwrap(),
            &days,
        );
        assert_eq!(r.by_day.len(), 3);
        assert_eq!(r.by_day[0].day, "2026-10-01");
        assert_eq!(r.by_day[0].tokens_saved, 0);
        assert_eq!(r.by_day[1].tokens_saved, 960);
        assert_eq!(r.by_provider.len(), 2);
        let claude = r
            .by_provider
            .iter()
            .find(|p| p.provider == "claude")
            .unwrap();
        assert_eq!(claude.tokens_saved, 800);
        assert!(claude.saved_usd.unwrap() > 0.0);
        let codex = r
            .by_provider
            .iter()
            .find(|p| p.provider == "codex")
            .unwrap();
        assert_eq!(codex.tokens_saved, 160);
        assert!(codex.saved_usd.is_none());
        assert_eq!(r.total.tokens_saved, 960);
        assert!(r.total.saved_usd.unwrap() > 0.0);
        let text = format_table(&r, GroupBy::Provider);
        assert!(text.contains("claude"), "{text}");
        assert!(text.contains("total"), "{text}");
        let compact = format_compact(&r);
        assert!(compact.contains("usage custom"), "{compact}");
        assert!(compact.contains("cached=800"), "{compact}");
        assert!(!compact.contains("saved=800"), "{compact}");
        assert!(text.contains("est$"), "{text}");
        assert!(!text.contains(" saved"), "{text}");
        assert_eq!(
            repo_from_query(Some("period=7d&repo=demo-1")).as_deref(),
            Some("demo-1")
        );
        assert_eq!(repo_from_query(Some("period=today")), None);
    }

    /// #524: `atr usage` over the recorded agy runs (a cold first run, a
    /// resume, a multi-step run) shows a real hit rate, not 100% with 0 input.
    #[test]
    fn agy_fixture_runs_give_a_plausible_hit_rate() {
        let runs = [
            (
                include_str!("../tests/fixtures/usage/agy-first.json"),
                false,
            ),
            (
                include_str!("../tests/fixtures/usage/agy-resume.jsonl"),
                true,
            ),
            (
                include_str!("../tests/fixtures/usage/agy-tools.jsonl"),
                false,
            ),
        ];
        let details: Vec<_> = runs
            .iter()
            .map(|(text, is_resume)| {
                let u = crate::providers::sum_blob_usage("agy", text);
                crate::db::UsageDetail {
                    provider: "agy".into(),
                    input: u.input as i64,
                    output: u.output as i64,
                    cache_read: u.cache_read as i64,
                    cache_write: 0,
                    cost_usd: 0.0,
                    is_resume: *is_resume,
                }
            })
            .collect();
        let day = UsageDay {
            provider: "agy".into(),
            day: "2026-12-15".into(),
            input: details.iter().map(|d| d.input).sum(),
            output: details.iter().map(|d| d.output).sum(),
            cache_read: details.iter().map(|d| d.cache_read).sum(),
            cache_write: 0,
            cost_usd: 0.0,
            runs: 3,
        };
        assert_eq!(day.input, 21952 + 2290 + 14089);
        assert_eq!(day.cache_read, 19895 + 14924);
        // The fixtures are small prompts: count them all in the headline.
        let mut cfg = empty_cfg();
        cfg.cache.headline_min_input = 0;
        let mut r = report_from_days(
            &cfg,
            &Period::Hours(24),
            parse_ymd("2026-12-15").unwrap(),
            parse_ymd("2026-12-15").unwrap(),
            std::slice::from_ref(&day),
        );
        apply_cache_splits(&cfg, &mut r, &details);
        let agy = r.by_provider.iter().find(|p| p.provider == "agy").unwrap();
        assert_eq!(agy.kind, "agy");
        let hit = agy.hit.unwrap();
        let want = 34819.0 / (38331.0 + 34819.0);
        assert!((hit - want).abs() < 1e-9, "{hit}");
        assert!((0.4..0.6).contains(&hit), "{hit}");
        assert_eq!(r.first_run.runs, 2);
        assert_eq!(r.resume.runs, 1);
        assert!(r.resume.hit.unwrap() > 0.85 && r.resume.hit.unwrap() < 1.0);
        let text = format_table(&r, GroupBy::Provider);
        assert!(text.contains("agy"), "{text}");
        assert!(!text.contains("100%"), "{text}");
    }

    #[test]
    fn headline_excludes_short_and_splits_first_vs_resume() {
        let cfg = empty_cfg();
        let details = vec![
            crate::db::UsageDetail {
                provider: "claude".into(),
                input: 5_000,
                output: 10,
                cache_read: 1_000,
                cache_write: 0,
                cost_usd: 0.0,
                is_resume: false,
            },
            crate::db::UsageDetail {
                provider: "claude".into(),
                input: 10_000,
                output: 20,
                cache_read: 40_000,
                cache_write: 0,
                cost_usd: 0.0,
                is_resume: false,
            },
            crate::db::UsageDetail {
                provider: "claude".into(),
                input: 2_000,
                output: 20,
                cache_read: 80_000,
                cache_write: 0,
                cost_usd: 0.0,
                is_resume: true,
            },
        ];
        let mut report = report_from_days(
            &cfg,
            &Period::Hours(24),
            parse_ymd("2026-10-14").unwrap(),
            parse_ymd("2026-10-14").unwrap(),
            &[],
        );
        apply_cache_splits(&cfg, &mut report, &details);
        assert_eq!(report.short.runs, 1);
        assert_eq!(report.headline.runs, 2);
        assert_eq!(report.first_run.runs, 1);
        assert_eq!(report.resume.runs, 1);
        // headline = first 50k + resume 82k; cache_read 40k+80k over den 50k+82k
        let h = report.headline.hit.unwrap();
        assert!((h - 120_000.0 / 132_000.0).abs() < 1e-9);
        let f = report.first_run.hit.unwrap();
        assert!((f - 40_000.0 / 50_000.0).abs() < 1e-9);
        let r = report.resume.hit.unwrap();
        assert!((r - 80_000.0 / 82_000.0).abs() < 1e-9);
        assert!(prompt_tokens("claude", 10_000, 40_000, 0) >= 40_000);
        assert!(prompt_tokens("claude", 5_000, 1_000, 0) < 40_000);
        let text = format_table(&report, GroupBy::Provider);
        assert!(text.contains("headline"), "{text}");
        assert!(text.contains("first-run"), "{text}");
        assert!(text.contains("excluded from headline"), "{text}");
    }

    #[test]
    fn daily_days_from_query_validates_and_caps() {
        assert_eq!(daily_days_from_query(None), Ok(30));
        assert_eq!(daily_days_from_query(Some("")), Ok(30));
        assert_eq!(daily_days_from_query(Some("foo=bar")), Ok(30));
        assert_eq!(daily_days_from_query(Some("days=1")), Ok(1));
        assert_eq!(daily_days_from_query(Some("days=7")), Ok(7));
        assert_eq!(daily_days_from_query(Some("days=30")), Ok(30));
        assert_eq!(daily_days_from_query(Some("days=35")), Ok(35));
        assert_eq!(daily_days_from_query(Some("a=1&days=14&b=2")), Ok(14));

        for bad in [
            "days=0",
            "days=36",
            "days=999",
            "days=-1",
            "days=abc",
            "days=",
            "days",
            "days=99&days=5",
        ] {
            assert!(
                daily_days_from_query(Some(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn hourly_hours_from_query_is_optional_and_capped() {
        assert_eq!(hourly_hours_from_query(None), Ok(None));
        assert_eq!(hourly_hours_from_query(Some("days=7")), Ok(None));
        assert_eq!(hourly_hours_from_query(Some("hours=24")), Ok(Some(24)));
        assert_eq!(
            hourly_hours_from_query(Some("days=7&hours=48")),
            Ok(Some(48))
        );
        for bad in ["hours=0", "hours=49", "hours=x", "hours=", "hours"] {
            assert!(hourly_hours_from_query(Some(bad)).is_err(), "{bad}");
        }
    }

    /// #527: atr's own marker runs (`task_timeout`, `arm_unavailable` of a
    /// task with no provider) are recorded under `atr`; no provider ran, so
    /// `/usage/daily` (daily and hourly) has no `atr` row. A provider really
    /// named `atr` in the config keeps its rows.
    #[test]
    fn daily_rows_leave_out_atr_marker_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        let now = crate::clock::utc(2026, 10, 14, 15, 20, 0);
        let at = crate::rfc3339::secs(crate::clock::utc(2026, 10, 14, 15, 5, 0));
        db.upsert_task("u-1", "/tmp", None).unwrap();
        for (provider, outcome) in [
            ("claude", "success"),
            ("atr", "task_timeout"),
            ("atr", "arm_unavailable"),
        ] {
            let r = db.start_run("u-1", provider, "").unwrap();
            db.finish_run(r, outcome, Some(0)).unwrap();
            db.set_run_times(r, &at, &at).unwrap();
        }
        let names = |v: &Value| -> Vec<String> {
            v["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["provider"].as_str().unwrap().to_string())
                .collect()
        };
        let cfg = empty_cfg();
        let daily = daily_json(&db, &cfg, 7, now).unwrap();
        assert_eq!(names(&daily), ["claude"], "{daily}");
        assert_eq!(daily["rows"][0]["runs"], 1);
        let hourly = hourly_json(&db, &cfg, 24, now).unwrap();
        assert_eq!(names(&hourly), ["claude"], "{hourly}");

        let mut named = cfg.clone();
        named.providers[0].name = "atr".into();
        let daily = daily_json(&db, &named, 7, now).unwrap();
        assert_eq!(names(&daily), ["atr", "claude"], "{daily}");
        assert_eq!(daily["rows"][0]["runs"], 2);
    }

    /// #338: `GET /usage/daily?hours=24` buckets usage and runs by UTC hour,
    /// this hour included, and leaves out what is older.
    #[test]
    fn hourly_json_buckets_usage_and_runs_by_utc_hour() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        let cfg = empty_cfg();
        let now = crate::clock::utc(2026, 10, 14, 15, 20, 0);
        db.upsert_task("u-1", "/tmp", None).unwrap();
        let run = |provider: &str, outcome: &str, at: Timestamp, input: Option<u64>| {
            let r = db.start_run("u-1", provider, "m").unwrap();
            db.finish_run(r, outcome, Some(0)).unwrap();
            let t = crate::rfc3339::secs(at);
            db.set_run_times(r, &t, &t).unwrap();
            if let Some(input) = input {
                db.insert_usage_at(
                    r,
                    None,
                    provider,
                    input,
                    5,
                    10,
                    1,
                    Some(0.5),
                    Some("est"),
                    "{}",
                    &t,
                )
                .unwrap();
            }
        };
        // This hour: two claude runs, one failed with no usage.
        run(
            "claude",
            "success",
            crate::clock::utc(2026, 10, 14, 15, 5, 0),
            Some(100),
        );
        run(
            "claude",
            "failed",
            crate::clock::utc(2026, 10, 14, 15, 10, 0),
            None,
        );
        // The first of the 24 hours (16:00 yesterday) and just before it.
        run(
            "codex",
            "success",
            crate::clock::utc(2026, 10, 13, 16, 0, 0),
            Some(7),
        );
        run(
            "codex",
            "success",
            crate::clock::utc(2026, 10, 13, 15, 59, 59),
            Some(9),
        );

        let v = hourly_json(&db, &cfg, 24, now).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["hours"], 24);
        assert_eq!(v["from"], "2026-10-13T16:00:00Z");
        assert_eq!(v["timezone"], "UTC");
        let rows = v["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{v}");
        assert_eq!(rows[0]["hour"], "2026-10-13T16:00:00Z");
        assert_eq!(rows[0]["provider"], "codex");
        assert_eq!(rows[0]["input"], 7);
        assert_eq!(rows[0]["runs"], 1);
        assert_eq!(rows[1]["hour"], "2026-10-14T15:00:00Z");
        assert_eq!(rows[1]["provider"], "claude");
        assert_eq!(rows[1]["runs"], 2);
        assert_eq!(rows[1]["successes"], 1);
        assert_eq!(rows[1]["input"], 100);
        assert_eq!(rows[1]["cached"], 10);
        assert_eq!(rows[1]["cache_write"], 1);
        assert_eq!(rows[1]["output"], 5);
        assert_eq!(rows[1]["cost_usd"], 0.5);
        assert!(rows[1].get("day").is_none());
        assert!(hourly_json(&db, &cfg, 0, now).is_err());
        assert!(hourly_json(&db, &cfg, 49, now).is_err());
    }

    #[test]
    fn daily_json_merges_usage_and_run_stats_across_days() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
        let cfg = empty_cfg();
        let now = crate::clock::utc(2026, 10, 14, 15, 0, 0);
        let two_days_ago = crate::clock::utc(2026, 10, 12, 10, 0, 0);
        let too_old = crate::clock::utc(2026, 9, 1, 10, 0, 0);

        db.upsert_task("u-1", "/tmp", None).unwrap();

        // Today: claude has 1 success with usage and 1 failure with no usage row.
        let r1 = db.start_run("u-1", "claude", "m").unwrap();
        db.finish_run(r1, "success", Some(0)).unwrap();
        db.set_run_times(r1, &crate::rfc3339::secs(now), &crate::rfc3339::secs(now))
            .unwrap();
        db.insert_usage_at(
            r1,
            None,
            "claude",
            100,
            25,
            800,
            20,
            Some(2.05),
            Some("est"),
            "{}",
            &crate::rfc3339::secs(now),
        )
        .unwrap();

        let r2 = db.start_run("u-1", "claude", "m").unwrap();
        db.finish_run(r2, "failed", Some(1)).unwrap();
        db.set_run_times(r2, &crate::rfc3339::secs(now), &crate::rfc3339::secs(now))
            .unwrap();

        // 2 days ago: codex has 1 success with None cost_usd.
        let r3 = db.start_run("u-1", "codex", "m").unwrap();
        db.finish_run(r3, "success", Some(0)).unwrap();
        db.set_run_times(
            r3,
            &crate::rfc3339::secs(two_days_ago),
            &crate::rfc3339::secs(two_days_ago),
        )
        .unwrap();
        db.insert_usage_at(
            r3,
            None,
            "codex",
            40,
            10,
            160,
            5,
            None,
            Some("plan"),
            "{}",
            &crate::rfc3339::secs(two_days_ago),
        )
        .unwrap();

        // Outside 7-day range: must be excluded.
        let r4 = db.start_run("u-1", "claude", "m").unwrap();
        db.finish_run(r4, "success", Some(0)).unwrap();
        db.set_run_times(
            r4,
            &crate::rfc3339::secs(too_old),
            &crate::rfc3339::secs(too_old),
        )
        .unwrap();
        db.insert_usage_at(
            r4,
            None,
            "claude",
            500,
            50,
            0,
            0,
            Some(5.0),
            Some("est"),
            "{}",
            &crate::rfc3339::secs(too_old),
        )
        .unwrap();

        let v = daily_json(&db, &cfg, 7, now).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["days"], 7);
        assert_eq!(v["from"], "2026-10-08");
        assert_eq!(v["to"], "2026-10-14");
        assert_eq!(v["timezone"], "UTC");

        let rows = v["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{v}");
        // Chronological order: 2026-10-12 first, then 2026-10-14.
        assert_eq!(rows[0]["day"], "2026-10-12");
        assert_eq!(rows[0]["provider"], "codex");
        assert_eq!(rows[0]["kind"], "codex");
        assert_eq!(rows[0]["runs"], 1);
        assert_eq!(rows[0]["successes"], 1);
        assert_eq!(rows[0]["input"], 40);
        assert_eq!(rows[0]["cached"], 160);
        assert_eq!(rows[0]["cache_write"], 5);
        assert_eq!(rows[0]["output"], 10);
        assert_eq!(rows[0]["cost_usd"], Value::Null);

        assert_eq!(rows[1]["day"], "2026-10-14");
        assert_eq!(rows[1]["provider"], "claude");
        assert_eq!(rows[1]["kind"], "claude");
        assert_eq!(rows[1]["runs"], 2);
        assert_eq!(rows[1]["successes"], 1);
        assert_eq!(rows[1]["input"], 100);
        assert_eq!(rows[1]["cached"], 800);
        assert_eq!(rows[1]["cache_write"], 20);
        assert_eq!(rows[1]["output"], 25);
        assert!((rows[1]["cost_usd"].as_f64().unwrap() - 2.05).abs() < 1e-9);

        assert!(daily_json(&db, &cfg, 0, now).is_err());
        assert!(daily_json(&db, &cfg, 36, now).is_err());
    }

    fn empty_cfg() -> Config {
        let raw: crate::config::RawConfig = toml::from_str(
            r#"
listen = "127.0.0.1:0"
state_db = "/tmp/atr-usage-test.db"
worktree_root = "/tmp"
repo_path = "/tmp"
system_prompt_file = "/tmp/p.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "codex"
kind = "codex"
cli = "/bin/true"
"#,
        )
        .unwrap();
        Config::from_raw(raw).unwrap()
    }
}

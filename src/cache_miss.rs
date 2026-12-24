//! Per-run prompt-cache miss classification, request signatures, and idle-gap reporting.
//!
//! Classifies each finished run into one of four classes:
//! - `hit`: cache hit ratio met or exceeded the threshold.
//! - `expected_cold`: first run or fresh session with no warm prior prefix.
//! - `avoidable`: resumed session missed the cache because the idle gap exceeded
//!   the provider cache lifetime, the request prefix changed (system prompt,
//!   `--mcp-config`, model, or extra args), or the cache missed unexpectedly
//!   inside the lifetime.
//! - `unknown`: the provider reported no prompt-cache numbers for the run.

use crate::config::Provider;
use crate::providers::{cache_hit_ratio, UsageNumbers};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// Default minimum hit ratio for a run to be classified as a cache hit.
#[cfg(test)]
pub const DEFAULT_HIT_THRESHOLD: f64 = 0.70;

/// Classification of one run's prompt-cache outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheClass {
    Hit,
    ExpectedCold,
    Avoidable,
    Unknown,
}

impl CacheClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::ExpectedCold => "expected_cold",
            Self::Avoidable => "avoidable",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hit" => Some(Self::Hit),
            "expected_cold" => Some(Self::ExpectedCold),
            "avoidable" => Some(Self::Avoidable),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

impl std::fmt::Display for CacheClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Non-secret fingerprint of the cache-relevant parts of a CLI request.
///
/// Only SHA-256 hashes (never raw arg values or MCP file contents) are stored
/// for prompt, MCP config, and extra args so no secrets can leak into SQLite
/// or dashboard JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestSignature {
    pub provider: String,
    pub model: String,
    pub system_prompt_hash: String,
    pub mcp_config_hash: String,
    pub extra_args_hash: String,
}

impl RequestSignature {
    /// Build a signature for a run on `provider` with pre-computed `prefix_hash`.
    pub fn from_run(provider: &Provider, prefix_hash: &str) -> Self {
        Self {
            provider: provider.name.clone(),
            model: provider.model.clone(),
            system_prompt_hash: short_hash(prefix_hash),
            mcp_config_hash: hash_mcp_config(&provider.args, &provider.extra_args),
            extra_args_hash: hash_extra_args(provider),
        }
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn from_json_str(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }

    /// Reconstruct a best-effort signature from a pre-migration run row that
    /// only stored `prefix_hash` and `model`. Missing MCP/extra-arg hashes
    /// inherit `current` so upgrading does not trigger false prefix-changed
    /// warnings on the first resume after upgrade.
    pub fn fallback_from_legacy(
        current: &Self,
        prev_model: Option<&str>,
        prev_prefix_hash: Option<&str>,
    ) -> Option<Self> {
        let has_prefix = prev_prefix_hash.is_some_and(|s| !s.is_empty());
        let has_model = prev_model.is_some_and(|s| !s.is_empty());
        if !has_prefix && !has_model {
            return None;
        }
        Some(Self {
            provider: current.provider.clone(),
            model: prev_model
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| current.model.clone()),
            system_prompt_hash: prev_prefix_hash
                .filter(|s| !s.is_empty())
                .map(short_hash)
                .unwrap_or_else(|| current.system_prompt_hash.clone()),
            mcp_config_hash: current.mcp_config_hash.clone(),
            extra_args_hash: current.extra_args_hash.clone(),
        })
    }

    /// Return the human-readable names of request-prefix components that differ
    /// from `previous` (same provider).
    pub fn changed_fields(&self, previous: &Self) -> Vec<&'static str> {
        let mut changed = Vec::new();
        if self.system_prompt_hash != previous.system_prompt_hash {
            changed.push("system prompt");
        }
        if self.mcp_config_hash != previous.mcp_config_hash {
            changed.push("mcp config");
        }
        if self.model != previous.model {
            changed.push("model");
        }
        if self.extra_args_hash != previous.extra_args_hash {
            changed.push("extra args");
        }
        changed
    }
}

fn short_hash(hex: &str) -> String {
    hex.chars().take(16).collect()
}

/// Extract `--mcp-config` / `--strict-mcp-config` entries from argv and hash
/// both the flag values and, when a value points to an existing file, its bytes.
pub fn hash_mcp_config(args: &[String], extra_args: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for list in [args, extra_args] {
        let mut i = 0;
        while i < list.len() {
            let a = &list[i];
            if let Some(val) = a.strip_prefix("--mcp-config=") {
                parts.push(hash_mcp_value(val));
            } else if a == "--mcp-config" {
                if let Some(val) = list.get(i + 1) {
                    parts.push(hash_mcp_value(val));
                    i += 1;
                } else {
                    parts.push("--mcp-config".into());
                }
            } else if a == "--strict-mcp-config" {
                parts.push("--strict-mcp-config".into());
            }
            i += 1;
        }
    }
    if parts.is_empty() {
        return "none".into();
    }
    short_hash(&crate::util::sha256_hex(parts.join("\0").as_bytes()))
}

fn hash_mcp_value(val: &str) -> String {
    let p = Path::new(val);
    if p.is_file() {
        if let Ok(bytes) = std::fs::read(p) {
            let content_hash = crate::util::sha256_hex(&bytes);
            return format!("file:{val}:{content_hash}");
        }
    }
    format!("val:{val}")
}

/// Hash non-MCP `extra_args` plus cache-relevant provider flags.
pub fn hash_extra_args(provider: &Provider) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!("perm={}", provider.permission_mode));
    parts.push(format!("sysflag={}", provider.system_prompt_flag));
    parts.push(format!("shell={}", provider.allow_shell));
    let mut i = 0;
    while i < provider.extra_args.len() {
        let a = &provider.extra_args[i];
        if a.starts_with("--mcp-config=") || a == "--strict-mcp-config" {
            i += 1;
            continue;
        }
        if a == "--mcp-config" {
            i += 2;
            continue;
        }
        parts.push(a.clone());
        i += 1;
    }
    for o in &provider.config_overrides {
        parts.push(format!("ov={o}"));
    }
    short_hash(&crate::util::sha256_hex(parts.join("\0").as_bytes()))
}

/// Effective prompt-cache lifetime for a provider. Uses `keepwarm_ttl` when
/// keep-warm is configured, otherwise `provider.cache_window`.
pub fn effective_cache_lifetime(provider: &Provider) -> Duration {
    provider
        .keepwarm
        .as_ref()
        .map(|k| k.ttl)
        .unwrap_or(provider.cache_window)
}

/// True when the run reported prompt-cache accounting (either non-zero cache
/// read/write tokens, or an explicit cache token field in the raw usage JSON).
///
/// Providers that report no cache numbers return `false` so their runs classify
/// as `unknown`, never as a miss.
pub fn usage_has_cache_numbers(u: &UsageNumbers, raw: Option<&Value>) -> bool {
    if u.cache_read > 0 || u.cache_write > 0 {
        return true;
    }
    let Some(v) = raw else {
        return false;
    };
    json_has_cache_field(v)
}

fn json_has_cache_field(v: &Value) -> bool {
    const CACHE_KEYS: &[&str] = &[
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "cacheReadTokens",
        "cacheWriteTokens",
        "cacheCreationTokens",
        "cachedReadTokens",
        "cached_input_tokens",
        "cache_read_tokens",
        "cache_write_input_tokens",
        "cache_read",
        "cache_write",
        "cached",
        "cached_tokens",
    ];
    let containers = [
        Some(v),
        v.get("usage"),
        v.get("session"),
        v.pointer("/usage/session"),
        v.pointer("/usage/cache"),
        v.pointer("/part/tokens"),
        v.pointer("/part/tokens/cache"),
        v.get("stats"),
    ];
    for c in containers.into_iter().flatten() {
        if let Some(obj) = c.as_object() {
            if CACHE_KEYS
                .iter()
                .any(|k| obj.get(*k).is_some_and(|x| !x.is_null()))
            {
                return true;
            }
            if obj.get("read").is_some_and(|x| !x.is_null())
                || obj.get("write").is_some_and(|x| !x.is_null())
            {
                return true;
            }
        }
    }
    if let Some(models) = v.pointer("/stats/models").and_then(|m| m.as_object()) {
        for m in models.values() {
            let tokens = m.get("tokens").unwrap_or(m);
            if let Some(obj) = tokens.as_object() {
                if CACHE_KEYS
                    .iter()
                    .any(|k| obj.get(*k).is_some_and(|x| !x.is_null()))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Inputs to the pure per-run prompt-cache classifier.
#[derive(Debug, Clone)]
pub struct ClassifyInput {
    pub kind: String,
    pub usage: UsageNumbers,
    /// Whether the provider reported cache numbers for this run.
    pub reports_cache: bool,
    /// True when this run resumed an existing session on the same provider.
    pub is_resume: bool,
    /// True when the task already had prior runs (e.g. fresh session after
    /// provider switch or retry), used only to refine the `expected_cold` label.
    pub had_prior_runs: bool,
    pub current: RequestSignature,
    pub previous: Option<RequestSignature>,
    /// Idle duration since the previous run of this session ended (or last warm
    /// keep-warm ping, whichever was later).
    pub idle: Option<Duration>,
    /// Provider prompt-cache lifetime.
    pub cache_lifetime: Duration,
    /// Minimum hit ratio to classify a run as `hit` (typically `0.70`).
    pub hit_threshold: f64,
}

/// Result of classifying one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub class: CacheClass,
    pub reason: String,
    /// Idle gap in seconds when `is_resume` and a prior warm timestamp existed.
    pub idle_secs: Option<i64>,
}

impl Classification {
    pub fn event_json(&self, provider: &str, task_key: &str, run_id: i64) -> String {
        json!({
            "task_key": task_key,
            "run_id": run_id,
            "provider": provider,
            "class": self.class.as_str(),
            "reason": self.reason,
            "idle_secs": self.idle_secs,
        })
        .to_string()
    }
}

/// Classify a single run's prompt-cache behavior.
pub fn classify(input: &ClassifyInput) -> Classification {
    let idle_secs = input.idle.map(|d| d.as_secs().min(i64::MAX as u64) as i64);

    if !input.reports_cache {
        return Classification {
            class: CacheClass::Unknown,
            reason: "no cache numbers reported".into(),
            idle_secs: None,
        };
    }

    let Some(ratio) = cache_hit_ratio(&input.kind, &input.usage) else {
        return Classification {
            class: CacheClass::Unknown,
            reason: "no prompt tokens reported".into(),
            idle_secs: None,
        };
    };

    let threshold = input.hit_threshold.clamp(0.0, 1.0);
    if ratio >= threshold {
        return Classification {
            class: CacheClass::Hit,
            reason: format!("hit {:.0}%", ratio * 100.0),
            idle_secs: if input.is_resume { idle_secs } else { None },
        };
    }

    if !input.is_resume {
        let reason = if input.had_prior_runs {
            "session fresh".into()
        } else {
            "first run".into()
        };
        return Classification {
            class: CacheClass::ExpectedCold,
            reason,
            idle_secs: None,
        };
    }

    // Resumed session missed the cache: pinpoint why.
    let changed = input
        .previous
        .as_ref()
        .map(|prev| input.current.changed_fields(prev))
        .unwrap_or_default();

    let idle_expired = input
        .idle
        .is_some_and(|idle| !input.cache_lifetime.is_zero() && idle > input.cache_lifetime);

    if !changed.is_empty() {
        let mut reason = format!("prefix changed ({})", changed.join(", "));
        if idle_expired {
            if let Some(idle) = input.idle {
                reason.push_str(&format!(
                    "; idle {} > {}",
                    format_duration_short(idle),
                    format_duration_short(input.cache_lifetime)
                ));
            }
        }
        return Classification {
            class: CacheClass::Avoidable,
            reason,
            idle_secs,
        };
    }

    if idle_expired {
        let idle = input.idle.unwrap_or_default();
        return Classification {
            class: CacheClass::Avoidable,
            reason: format!(
                "idle {} > {}",
                format_duration_short(idle),
                format_duration_short(input.cache_lifetime)
            ),
            idle_secs,
        };
    }

    if input.previous.is_none() && input.idle.is_none() {
        return Classification {
            class: CacheClass::ExpectedCold,
            reason: "no prior warm run".into(),
            idle_secs: None,
        };
    }

    let reason = match input.idle {
        Some(idle) if !input.cache_lifetime.is_zero() => format!(
            "miss inside lifetime (idle {} <= {}, hit {:.0}%)",
            format_duration_short(idle),
            format_duration_short(input.cache_lifetime),
            ratio * 100.0
        ),
        _ => format!("low hit on resume ({:.0}%)", ratio * 100.0),
    };
    Classification {
        class: CacheClass::Avoidable,
        reason,
        idle_secs,
    }
}

/// Short human-readable duration (`45s`, `12m`, `1h15m`, `3h`).
pub fn format_duration_short(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("{mins}m");
    }
    let hours = mins / 60;
    let rem_m = mins % 60;
    if rem_m == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h{rem_m}m")
    }
}

/// Lightweight run projection used for doctor and usage/dashboard summaries.
#[derive(Debug, Clone)]
pub struct CacheRunRow {
    pub provider: String,
    pub cache_class: Option<String>,
    pub cache_reason: Option<String>,
    pub cache_idle_secs: Option<i64>,
}

/// Bucketed count of idle gaps that caused avoidable misses (for keep-warm tuning).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdleGapBucket {
    pub label: String,
    pub count: i64,
}

/// Per-provider cache-miss summary.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProviderCacheMiss {
    pub provider: String,
    pub hit: i64,
    pub expected_cold: i64,
    pub avoidable: i64,
    pub unknown: i64,
    pub avoidable_idle: i64,
    pub avoidable_prefix: i64,
    pub avoidable_other: i64,
    /// `avoidable / (hit + expected_cold + avoidable)`, or `None` when no
    /// classified runs exist (all `unknown`).
    pub avoidable_rate: Option<f64>,
    pub min_idle_secs: Option<i64>,
    pub median_idle_secs: Option<i64>,
    pub max_idle_secs: Option<i64>,
}

/// Aggregated cache-miss breakdown for a reporting period (used by `atr usage`
/// and dashboard `savings.cache_misses`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct CacheMissSummary {
    pub hit: i64,
    pub expected_cold: i64,
    pub avoidable: i64,
    pub unknown: i64,
    pub avoidable_idle: i64,
    pub avoidable_prefix: i64,
    pub avoidable_other: i64,
    pub idle_gaps: Vec<IdleGapBucket>,
    pub by_provider: Vec<ProviderCacheMiss>,
}

impl CacheMissSummary {
    pub fn total_runs(&self) -> i64 {
        self.hit + self.expected_cold + self.avoidable + self.unknown
    }

    pub fn classified_runs(&self) -> i64 {
        self.hit + self.expected_cold + self.avoidable
    }

    pub fn to_json(&self) -> Value {
        json!({
            "hit": self.hit,
            "expected_cold": self.expected_cold,
            "avoidable": self.avoidable,
            "unknown": self.unknown,
            "avoidable_idle": self.avoidable_idle,
            "avoidable_prefix": self.avoidable_prefix,
            "avoidable_other": self.avoidable_other,
            "idle_gaps": self.idle_gaps,
            "by_provider": self.by_provider,
        })
    }
}

fn is_idle_reason(reason: &str) -> bool {
    reason.starts_with("idle ") || reason.contains("; idle ")
}

fn is_prefix_reason(reason: &str) -> bool {
    reason.starts_with("prefix changed")
}

fn idle_bucket_label(secs: i64) -> &'static str {
    let mins = secs / 60;
    if mins < 5 {
        "<5m"
    } else if mins < 15 {
        "5m-15m"
    } else if mins < 30 {
        "15m-30m"
    } else if mins < 60 {
        "30m-60m"
    } else if mins < 120 {
        "1h-2h"
    } else {
        "2h+"
    }
}

const BUCKET_ORDER: &[&str] = &["<5m", "5m-15m", "15m-30m", "30m-60m", "1h-2h", "2h+"];

/// Summarize per-run cache classifications and avoidable idle gaps.
pub fn summarize_runs(rows: &[CacheRunRow]) -> CacheMissSummary {
    #[derive(Default)]
    struct ProvAcc {
        hit: i64,
        expected_cold: i64,
        avoidable: i64,
        unknown: i64,
        avoidable_idle: i64,
        avoidable_prefix: i64,
        avoidable_other: i64,
        idle_gaps: Vec<i64>,
    }

    let mut summary = CacheMissSummary::default();
    let mut by_prov: BTreeMap<String, ProvAcc> = BTreeMap::new();
    let mut bucket_counts: BTreeMap<&'static str, i64> = BTreeMap::new();

    for r in rows {
        let p = by_prov.entry(r.provider.clone()).or_default();
        let class = r
            .cache_class
            .as_deref()
            .and_then(CacheClass::parse)
            .unwrap_or(CacheClass::Unknown);
        match class {
            CacheClass::Hit => {
                summary.hit += 1;
                p.hit += 1;
            }
            CacheClass::ExpectedCold => {
                summary.expected_cold += 1;
                p.expected_cold += 1;
            }
            CacheClass::Unknown => {
                summary.unknown += 1;
                p.unknown += 1;
            }
            CacheClass::Avoidable => {
                summary.avoidable += 1;
                p.avoidable += 1;
                let reason = r.cache_reason.as_deref().unwrap_or("");
                let prefix = is_prefix_reason(reason);
                let idle = is_idle_reason(reason);
                if prefix {
                    summary.avoidable_prefix += 1;
                    p.avoidable_prefix += 1;
                } else if idle {
                    summary.avoidable_idle += 1;
                    p.avoidable_idle += 1;
                } else {
                    summary.avoidable_other += 1;
                    p.avoidable_other += 1;
                }
                if idle {
                    if let Some(secs) = r.cache_idle_secs.filter(|s| *s >= 0) {
                        p.idle_gaps.push(secs);
                        *bucket_counts.entry(idle_bucket_label(secs)).or_default() += 1;
                    }
                }
            }
        }
    }

    for &label in BUCKET_ORDER {
        if let Some(&count) = bucket_counts.get(label) {
            if count > 0 {
                summary.idle_gaps.push(IdleGapBucket {
                    label: label.to_string(),
                    count,
                });
            }
        }
    }

    for (provider, mut a) in by_prov {
        let classified = a.hit + a.expected_cold + a.avoidable;
        let avoidable_rate = (classified > 0).then_some(a.avoidable as f64 / classified as f64);
        a.idle_gaps.sort_unstable();
        let (min_idle, med_idle, max_idle) = if a.idle_gaps.is_empty() {
            (None, None, None)
        } else {
            let n = a.idle_gaps.len();
            let med = if n % 2 == 1 {
                a.idle_gaps[n / 2]
            } else {
                (a.idle_gaps[n / 2 - 1] + a.idle_gaps[n / 2]) / 2
            };
            (Some(a.idle_gaps[0]), Some(med), Some(a.idle_gaps[n - 1]))
        };
        summary.by_provider.push(ProviderCacheMiss {
            provider,
            hit: a.hit,
            expected_cold: a.expected_cold,
            avoidable: a.avoidable,
            unknown: a.unknown,
            avoidable_idle: a.avoidable_idle,
            avoidable_prefix: a.avoidable_prefix,
            avoidable_other: a.avoidable_other,
            avoidable_rate,
            min_idle_secs: min_idle,
            median_idle_secs: med_idle,
            max_idle_secs: max_idle,
        });
    }

    summary
}

/// Format concise human-readable lines for `atr usage` when any runs exist.
pub fn format_usage_lines(s: &CacheMissSummary) -> String {
    if s.total_runs() == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut avoid_parts = Vec::new();
    if s.avoidable_idle > 0 {
        avoid_parts.push(format!("idle {}", s.avoidable_idle));
    }
    if s.avoidable_prefix > 0 {
        avoid_parts.push(format!("prefix {}", s.avoidable_prefix));
    }
    if s.avoidable_other > 0 {
        avoid_parts.push(format!("other {}", s.avoidable_other));
    }
    let avoid_detail = if avoid_parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", avoid_parts.join(", "))
    };
    out.push_str(&format!(
        "cache classes: hit {}  expected_cold {}  avoidable {}{}  unknown {}\n",
        s.hit, s.expected_cold, s.avoidable, avoid_detail, s.unknown
    ));

    let idle_provs: Vec<String> = s
        .by_provider
        .iter()
        .filter(|p| p.avoidable_idle > 0)
        .map(
            |p| match (p.min_idle_secs, p.median_idle_secs, p.max_idle_secs) {
                (Some(lo), Some(med), Some(hi)) if lo != hi => format!(
                    "{} {}x ({}..{}, median {})",
                    p.provider,
                    p.avoidable_idle,
                    format_duration_short(Duration::from_secs(lo as u64)),
                    format_duration_short(Duration::from_secs(hi as u64)),
                    format_duration_short(Duration::from_secs(med as u64)),
                ),
                (Some(lo), _, _) => format!(
                    "{} {}x ({})",
                    p.provider,
                    p.avoidable_idle,
                    format_duration_short(Duration::from_secs(lo as u64)),
                ),
                _ => format!("{} {}x", p.provider, p.avoidable_idle),
            },
        )
        .collect();
    if !idle_provs.is_empty() {
        let buckets: Vec<String> = s
            .idle_gaps
            .iter()
            .map(|b| format!("{}:{}", b.label, b.count))
            .collect();
        let bucket_str = if buckets.is_empty() {
            String::new()
        } else {
            format!("  buckets: {}", buckets.join(", "))
        };
        out.push_str(&format!(
            "avoidable idle gaps (keep-warm signal): {}{}\n",
            idle_provs.join("; "),
            bucket_str
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(prompt: &str, mcp: &str, model: &str, args: &str) -> RequestSignature {
        RequestSignature {
            provider: "claude".into(),
            model: model.into(),
            system_prompt_hash: prompt.into(),
            mcp_config_hash: mcp.into(),
            extra_args_hash: args.into(),
        }
    }

    /// #524: the recorded agy runs. The first is cold, the resume a hit; the
    /// old normalisation clamped both to 0 input and 100%.
    #[test]
    fn agy_fixtures_classify_cold_then_hit() {
        let run = |text: &str, is_resume: bool| {
            let usage = crate::providers::sum_blob_usage("agy", text);
            let raw: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
            classify(&ClassifyInput {
                kind: "agy".into(),
                reports_cache: usage_has_cache_numbers(&usage, Some(&raw)),
                usage,
                is_resume,
                had_prior_runs: is_resume,
                current: sig("p1", "m1", "gemini-pro", "a1"),
                previous: is_resume.then(|| sig("p1", "m1", "gemini-pro", "a1")),
                idle: Some(Duration::from_secs(60)),
                cache_lifetime: Duration::from_secs(3600),
                hit_threshold: DEFAULT_HIT_THRESHOLD,
            })
        };
        let first = run(
            include_str!("../tests/fixtures/usage/agy-first.json"),
            false,
        );
        assert_eq!(first.class, CacheClass::ExpectedCold, "{first:?}");
        assert_eq!(first.reason, "first run");
        let resume = run(
            include_str!("../tests/fixtures/usage/agy-resume.jsonl"),
            true,
        );
        assert_eq!(resume.class, CacheClass::Hit, "{resume:?}");
        assert_eq!(resume.reason, "hit 90%");
    }

    #[test]
    fn first_run_is_expected_cold() {
        let c = classify(&ClassifyInput {
            kind: "claude".into(),
            usage: UsageNumbers {
                input: 100,
                output: 50,
                cache_read: 0,
                cache_write: 50_000,
                cost_usd: None,
            },
            reports_cache: true,
            is_resume: false,
            had_prior_runs: false,
            current: sig("p1", "m1", "claude-opus-5-5", "a1"),
            previous: None,
            idle: None,
            cache_lifetime: Duration::from_secs(3600),
            hit_threshold: DEFAULT_HIT_THRESHOLD,
        });
        assert_eq!(c.class, CacheClass::ExpectedCold);
        assert_eq!(c.reason, "first run");
        assert_eq!(c.idle_secs, None);
    }

    #[test]
    fn fresh_session_after_prior_run_is_expected_cold() {
        let c = classify(&ClassifyInput {
            kind: "claude".into(),
            usage: UsageNumbers {
                input: 100,
                output: 50,
                cache_read: 0,
                cache_write: 50_000,
                cost_usd: None,
            },
            reports_cache: true,
            is_resume: false,
            had_prior_runs: true,
            current: sig("p1", "m1", "claude-opus-5-5", "a1"),
            previous: None,
            idle: None,
            cache_lifetime: Duration::from_secs(3600),
            hit_threshold: DEFAULT_HIT_THRESHOLD,
        });
        assert_eq!(c.class, CacheClass::ExpectedCold);
        assert_eq!(c.reason, "session fresh");
    }

    #[test]
    fn resume_inside_cache_lifetime_with_high_cache_read_is_hit() {
        let s = sig("p1", "m1", "claude-opus-5-5", "a1");
        let c = classify(&ClassifyInput {
            kind: "claude".into(),
            usage: UsageNumbers {
                input: 100,
                output: 40,
                cache_read: 71_413,
                cache_write: 8_883,
                cost_usd: None,
            },
            reports_cache: true,
            is_resume: true,
            had_prior_runs: true,
            current: s.clone(),
            previous: Some(s),
            idle: Some(Duration::from_secs(15 * 60)),
            cache_lifetime: Duration::from_secs(60 * 60),
            hit_threshold: DEFAULT_HIT_THRESHOLD,
        });
        assert_eq!(c.class, CacheClass::Hit);
        assert!(c.reason.contains("hit"), "{}", c.reason);
        assert_eq!(c.idle_secs, Some(900));
    }

    #[test]
    fn resume_after_lifetime_with_high_cache_write_is_avoidable_idle() {
        let s = sig("p1", "m1", "claude-opus-5-5", "a1");
        let c = classify(&ClassifyInput {
            kind: "claude".into(),
            usage: UsageNumbers {
                input: 50,
                output: 40,
                cache_read: 10_238,
                cache_write: 70_053,
                cost_usd: None,
            },
            reports_cache: true,
            is_resume: true,
            had_prior_runs: true,
            current: s.clone(),
            previous: Some(s),
            idle: Some(Duration::from_secs(65 * 60)),
            cache_lifetime: Duration::from_secs(60 * 60),
            hit_threshold: DEFAULT_HIT_THRESHOLD,
        });
        assert_eq!(c.class, CacheClass::Avoidable);
        assert!(c.reason.contains("idle"), "{}", c.reason);
        assert!(c.reason.contains("1h5m"), "{}", c.reason);
        assert_eq!(c.idle_secs, Some(65 * 60));
    }

    #[test]
    fn same_session_with_changed_system_prompt_mcp_model_or_args_is_avoidable_prefix_changed() {
        let prev = sig("prompt-v1", "mcp-v1", "claude-opus-5-5", "args-v1");
        let miss = UsageNumbers {
            input: 100,
            output: 30,
            cache_read: 2_000,
            cache_write: 70_000,
            cost_usd: None,
        };
        let cases = [
            (
                sig("prompt-v2", "mcp-v1", "claude-opus-5-5", "args-v1"),
                "system prompt",
            ),
            (
                sig("prompt-v1", "mcp-v2", "claude-opus-5-5", "args-v1"),
                "mcp config",
            ),
            (
                sig("prompt-v1", "mcp-v1", "claude-sonnet-5-5", "args-v1"),
                "model",
            ),
            (
                sig("prompt-v1", "mcp-v1", "claude-opus-5-5", "args-v2"),
                "extra args",
            ),
        ];
        for (current, expected_part) in cases {
            let c = classify(&ClassifyInput {
                kind: "claude".into(),
                usage: miss.clone(),
                reports_cache: true,
                is_resume: true,
                had_prior_runs: true,
                current,
                previous: Some(prev.clone()),
                idle: Some(Duration::from_secs(120)),
                cache_lifetime: Duration::from_secs(3600),
                hit_threshold: DEFAULT_HIT_THRESHOLD,
            });
            assert_eq!(c.class, CacheClass::Avoidable, "case {expected_part}");
            assert!(
                c.reason.contains("prefix changed") && c.reason.contains(expected_part),
                "case {expected_part}: got {}",
                c.reason
            );
        }
    }

    #[test]
    fn provider_without_cache_numbers_is_unknown_not_miss() {
        let s = sig("p1", "m1", "cursor-model", "a1");
        let u = UsageNumbers {
            input: 15_000,
            output: 500,
            cache_read: 0,
            cache_write: 0,
            cost_usd: None,
        };
        let raw = json!({"usage": {"input_tokens": 15000, "output_tokens": 500}});
        assert!(!usage_has_cache_numbers(&u, Some(&raw)));
        let c = classify(&ClassifyInput {
            kind: "cursor".into(),
            usage: u,
            reports_cache: false,
            is_resume: true,
            had_prior_runs: true,
            current: s.clone(),
            previous: Some(s),
            idle: Some(Duration::from_secs(7200)),
            cache_lifetime: Duration::from_secs(3600),
            hit_threshold: DEFAULT_HIT_THRESHOLD,
        });
        assert_eq!(c.class, CacheClass::Unknown);
        assert!(c.reason.contains("no cache numbers"), "{}", c.reason);
    }

    #[test]
    fn explicit_zero_cache_field_still_counts_as_reporting_cache() {
        let u = UsageNumbers {
            input: 50_000,
            output: 200,
            cache_read: 0,
            cache_write: 0,
            cost_usd: None,
        };
        let raw = json!({"usage": {"input_tokens": 50000, "cached_input_tokens": 0, "output_tokens": 200}});
        assert!(usage_has_cache_numbers(&u, Some(&raw)));
    }

    #[test]
    fn mcp_config_hash_tracks_file_content_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mcp = dir.path().join("mcp.json");
        std::fs::write(&mcp, r#"{"mcpServers":{"a":{}}}"#).unwrap();
        let arg = format!("--mcp-config={}", mcp.display());
        let h1 = hash_mcp_config(&[], std::slice::from_ref(&arg));
        std::fs::write(&mcp, r#"{"mcpServers":{"a":{},"b":{}}}"#).unwrap();
        let h2 = hash_mcp_config(&[], std::slice::from_ref(&arg));
        assert_ne!(h1, h2);
        // Split flag form (`--mcp-config <path>`) also hashes the file.
        let h3 = hash_mcp_config(&[], &["--mcp-config".into(), mcp.display().to_string()]);
        assert_eq!(h2, h3);
    }

    #[test]
    fn summarize_runs_computes_rates_and_idle_gap_buckets() {
        let rows = vec![
            CacheRunRow {
                provider: "claude".into(),
                cache_class: Some("hit".into()),
                cache_reason: Some("hit 92%".into()),
                cache_idle_secs: Some(300),
            },
            CacheRunRow {
                provider: "claude".into(),
                cache_class: Some("expected_cold".into()),
                cache_reason: Some("first run".into()),
                cache_idle_secs: None,
            },
            CacheRunRow {
                provider: "claude".into(),
                cache_class: Some("avoidable".into()),
                cache_reason: Some("idle 1h5m > 1h".into()),
                cache_idle_secs: Some(65 * 60),
            },
            CacheRunRow {
                provider: "claude".into(),
                cache_class: Some("avoidable".into()),
                cache_reason: Some("idle 2h10m > 1h".into()),
                cache_idle_secs: Some(130 * 60),
            },
            CacheRunRow {
                provider: "claude".into(),
                cache_class: Some("avoidable".into()),
                cache_reason: Some("prefix changed (model)".into()),
                cache_idle_secs: Some(60),
            },
            CacheRunRow {
                provider: "cursor".into(),
                cache_class: Some("unknown".into()),
                cache_reason: Some("no cache numbers reported".into()),
                cache_idle_secs: None,
            },
        ];
        let s = summarize_runs(&rows);
        assert_eq!(
            (s.hit, s.expected_cold, s.avoidable, s.unknown),
            (1, 1, 3, 1)
        );
        assert_eq!(
            (s.avoidable_idle, s.avoidable_prefix, s.avoidable_other),
            (2, 1, 0)
        );
        assert_eq!(
            s.idle_gaps,
            vec![
                IdleGapBucket {
                    label: "1h-2h".into(),
                    count: 1
                },
                IdleGapBucket {
                    label: "2h+".into(),
                    count: 1
                },
            ]
        );
        let claude = s
            .by_provider
            .iter()
            .find(|p| p.provider == "claude")
            .unwrap();
        assert!((claude.avoidable_rate.unwrap() - 0.6).abs() < 1e-9);
        assert_eq!(claude.min_idle_secs, Some(65 * 60));
        assert_eq!(claude.max_idle_secs, Some(130 * 60));
        let cursor = s
            .by_provider
            .iter()
            .find(|p| p.provider == "cursor")
            .unwrap();
        assert_eq!(cursor.avoidable_rate, None);
        assert_eq!(cursor.unknown, 1);

        let lines = format_usage_lines(&s);
        assert!(lines.contains("avoidable 3 (idle 2, prefix 1)"), "{lines}");
        assert!(lines.contains("avoidable idle gaps"), "{lines}");
        assert!(lines.contains("1h-2h:1"), "{lines}");
    }
}

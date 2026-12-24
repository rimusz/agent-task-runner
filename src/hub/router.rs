//! Smart router inside the hub (#197).
//!
//! Picks provider and model per task from three inputs using measurements atr
//! already collects (no new vendor calls beyond read-only `plan_usage` meters):
//!
//! 1. **Task difficulty tier** (`easy` / `normal` / `hard`, escalating one tier
//!    on retry): `easy` / monitoring work picks the free Spark DeepSeek tier
//!    first; `hard` keeps the class provider list. The router ONLY reorders
//!    within what the class list allows.
//! 2. **Quota left in every window** (`5h`, `7d` / `weekly`, agy Gemini vs
//!    Claude): a provider over its threshold in any active window is skipped
//!    with the reason visible; `unknown` usage is never skipped.
//! 3. **Host load**: reuses #185 compute-aware admission (`load_per_core`, free
//!    memory, heavy-run cap) so loaded hosts are avoided and every decision
//!    records a one-line reason (tier, windows checked, host load).
//!
//! Constraints:
//! - Strict pins (`provider:` / `model:` labels, `--provider`, `--model`)
//!   always bypass the router.
//! - `agy` model handling stays as-is: primary id
//!   `gemini-pro-orchestrator-neon` (Gemini) -> Claude fallback models
//!   (`src/model_fallback.rs`) -> next provider; never an OpenAI model id.

use super::placement::Compute;
use crate::clock::Clock;
use crate::config::{Config, Provider};
use crate::db::Db;
use crate::hub_config::{HubRouterConfig, IntakeKind, TierTable};
use crate::plan_usage::PlanRow;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

/// Canonical Antigravity (`agy`) Gemini model id (not the display label
/// `"Orchestrator (Neon)"`).
pub const AGY_GEMINI_MODEL: &str = "gemini-pro-orchestrator-neon";

/// Built-in label hints treated as `easy` (monitoring, digests, mechanical work)
/// unless an explicit `difficulty:` / `tier:` label or `[hub.router]` list says
/// otherwise.
const BUILTIN_EASY_LABELS: &[&str] = &[
    "easy",
    "monitoring",
    "digest",
    "status",
    "chore",
    "trivial",
    "mechanical",
    "docs",
];

const BUILTIN_HARD_LABELS: &[&str] = &["hard", "complex"];

/// Metrics from `plan_usage` that represent extra paid billing / on-demand
/// spend rather than a subscription quota window (never used to skip).
const NON_QUOTA_METRICS: &[&str] = &["extra_usage", "on_demand_usd", "plan"];

/// Task difficulty tier. Escalates one step per retry (`Easy -> Normal -> Hard`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DifficultyTier {
    Easy,
    Normal,
    Hard,
}

impl DifficultyTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Normal => "normal",
            Self::Hard => "hard",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "easy" | "low" | "light" => Some(Self::Easy),
            "normal" | "medium" | "med" | "default" => Some(Self::Normal),
            "hard" | "high" | "heavy" => Some(Self::Hard),
            _ => None,
        }
    }

    /// Escalate one tier on retry (`Easy -> Normal -> Hard -> Hard`).
    pub fn escalate(self) -> Self {
        match self {
            Self::Easy => Self::Normal,
            Self::Normal | Self::Hard => Self::Hard,
        }
    }

    pub fn escalate_by(self, retries: u32) -> Self {
        let mut t = self;
        for _ in 0..retries {
            t = t.escalate();
        }
        t
    }
}

/// Base and retry-escalated difficulty tier for one task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierResult {
    pub base: DifficultyTier,
    pub effective: DifficultyTier,
    pub retries: u32,
}

impl TierResult {
    pub fn label(&self) -> String {
        if self.retries > 0 && self.effective != self.base {
            format!(
                "tier={} (escalated from {}, retry {})",
                self.effective.as_str(),
                self.base.as_str(),
                self.retries
            )
        } else if self.retries > 0 {
            format!("tier={} (retry {})", self.effective.as_str(), self.retries)
        } else {
            format!("tier={}", self.effective.as_str())
        }
    }
}

/// Extract an explicit `difficulty:<tier>` or `tier:<tier>` label override.
pub fn difficulty_from_labels<S: AsRef<str>>(labels: &[S]) -> Option<DifficultyTier> {
    for raw in labels {
        let l = raw.as_ref().trim();
        for prefix in ["difficulty:", "tier:"] {
            if let Some(head) = l.get(..prefix.len()) {
                if head.eq_ignore_ascii_case(prefix) {
                    if let Some(t) = DifficultyTier::parse(&l[prefix.len()..]) {
                        return Some(t);
                    }
                }
            }
        }
    }
    None
}

/// Classify a task's difficulty tier from explicit labels, configured label
/// lists, built-in monitoring/easy hints, intake kind, and retry count.
pub fn classify_tier<S: AsRef<str>>(
    labels: &[S],
    kind: Option<&IntakeKind>,
    cfg: &HubRouterConfig,
    retries: u32,
) -> TierResult {
    let base = if let Some(explicit) = difficulty_from_labels(labels) {
        explicit
    } else if any_label_in(labels, &cfg.hard_labels) {
        DifficultyTier::Hard
    } else if any_label_in(labels, &cfg.normal_labels) {
        DifficultyTier::Normal
    } else if any_label_in(labels, &cfg.easy_labels) {
        DifficultyTier::Easy
    } else if any_label_in_static(labels, BUILTIN_HARD_LABELS) {
        DifficultyTier::Hard
    } else if any_label_in_static(labels, BUILTIN_EASY_LABELS) {
        DifficultyTier::Easy
    } else {
        match kind {
            Some(IntakeKind::Research | IntakeKind::Review) => DifficultyTier::Easy,
            Some(IntakeKind::Proof) => DifficultyTier::Normal,
            Some(IntakeKind::Coding) => DifficultyTier::Hard,
            None => DifficultyTier::Normal,
        }
    };
    TierResult {
        base,
        effective: base.escalate_by(retries),
        retries,
    }
}

fn any_label_in<S: AsRef<str>>(labels: &[S], targets: &[String]) -> bool {
    labels.iter().any(|l| {
        let l = l.as_ref().trim();
        !l.is_empty() && targets.iter().any(|t| t.eq_ignore_ascii_case(l))
    })
}

fn any_label_in_static<S: AsRef<str>>(labels: &[S], targets: &[&str]) -> bool {
    labels.iter().any(|l| {
        let l = l.as_ref().trim();
        !l.is_empty() && targets.iter().any(|t| t.eq_ignore_ascii_case(l))
    })
}

/// Reorder `class_list` according to `tier` and `[hub.router.tiers]`.
///
/// Strict invariant: the returned vector is ALWAYS a permutation of
/// `class_list`. The router never adds a provider outside what the class list
/// allows and never drops one from it.
pub fn tier_provider_order(
    tier: DifficultyTier,
    class_list: &[String],
    table: &TierTable,
    spark_provider: &str,
) -> Vec<String> {
    let default_easy: Vec<String> = if spark_provider.trim().is_empty() {
        Vec::new()
    } else {
        vec![spark_provider.trim().to_string()]
    };
    let prefs: &[String] = match tier {
        DifficultyTier::Easy => {
            if table.easy.is_empty() {
                &default_easy
            } else {
                &table.easy
            }
        }
        DifficultyTier::Normal => &table.normal,
        DifficultyTier::Hard => &table.hard,
    };

    let mut out: Vec<String> = Vec::with_capacity(class_list.len());
    for pref in prefs {
        if let Some(canon) = class_list.iter().find(|c| c.eq_ignore_ascii_case(pref)) {
            if !out.iter().any(|o| o == canon) {
                out.push(canon.clone());
            }
        }
    }
    for c in class_list {
        if !out.iter().any(|o| o == c) {
            out.push(c.clone());
        }
    }
    out
}

/// One quota window observation for a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSnapshot {
    /// Short canonical window name (`"5h"`, `"7d"`, `"weekly"`, `"gemini_5h"`,
    /// `"gemini_7d"`, `"claude_gpt_5h"`, `"claude_gpt_7d"`, etc.).
    pub name: String,
    /// Fraction used in `0.0..=1.0`, or `None` when unknown.
    pub used_ratio: Option<f64>,
    /// Skip threshold in `0.0..=1.0`.
    pub threshold: f64,
    /// Explicit vendor disallow/rejection flag.
    pub rejected: bool,
    /// Window reset time, if known. `<= now` means already reset (not over).
    pub resets_at: Option<Timestamp>,
    /// `true` for `unknown` / unreported meters (never skips a provider).
    pub unknown: bool,
}

impl WindowSnapshot {
    pub fn known(name: impl Into<String>, used_ratio: f64, threshold: f64) -> Self {
        Self {
            name: name.into(),
            used_ratio: Some(used_ratio.clamp(0.0, 10.0)),
            threshold,
            rejected: false,
            resets_at: None,
            unknown: false,
        }
    }

    pub fn unknown_meter(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            used_ratio: None,
            threshold: 0.90,
            rejected: false,
            resets_at: None,
            unknown: true,
        }
    }

    pub fn with_reset(mut self, resets_at: Option<Timestamp>) -> Self {
        self.resets_at = resets_at;
        self
    }
}

/// Result of checking every quota window of a provider (or agy model family).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaVerdict {
    /// Under threshold in every active known window (or usage is `unknown`).
    Ok { checked: Vec<String> },
    /// Over threshold in at least one active window.
    Skip {
        reason: String,
        checked: Vec<String>,
    },
}

/// Check every window in `windows`. Over threshold in ANY active window skips;
/// `unknown` windows (or an empty window list) NEVER skip.
pub fn check_windows(windows: &[WindowSnapshot], now: Timestamp) -> QuotaVerdict {
    if windows.is_empty() {
        return QuotaVerdict::Ok {
            checked: vec!["unknown".into()],
        };
    }
    let mut checked = Vec::new();
    let mut over = Vec::new();
    for w in windows {
        if w.unknown || (w.used_ratio.is_none() && !w.rejected) {
            if checked.is_empty() || !checked.iter().any(|c| c == "unknown") {
                checked.push(format!("{}=unknown", w.name));
            }
            continue;
        }
        if w.resets_at.is_some_and(|t| t <= now) {
            checked.push(format!("{}=reset", w.name));
            continue;
        }
        if w.rejected {
            checked.push(format!("{}=rejected", w.name));
            over.push(format!("{} rejected", w.name));
            continue;
        }
        if let Some(ratio) = w.used_ratio {
            let pct = (ratio * 100.0).round() as u32;
            let thr = (w.threshold * 100.0).round() as u32;
            checked.push(format!("{}={pct}%", w.name));
            if w.threshold > 0.0 && ratio >= w.threshold {
                over.push(format!("{} {pct}%>={thr}%", w.name));
            }
        }
    }
    if checked.is_empty() {
        checked.push("unknown".into());
    }
    if over.is_empty() {
        QuotaVerdict::Ok { checked }
    } else {
        QuotaVerdict::Skip {
            reason: over.join(", "),
            checked,
        }
    }
}

/// Build the ordered `agy` model chain: Gemini id first
/// ([`AGY_GEMINI_MODEL`] when `primary_model` is empty), then Claude fallback
/// models ([`crate::model_fallback::AGY_DEFAULT_FALLBACK`] when
/// `fallback_models` is empty). OpenAI models are always excluded (`agy` has
/// no OpenAI models).
pub fn agy_model_chain(primary_model: &str, fallback_models: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let primary = primary_model.trim();
    let first = if primary.is_empty() {
        AGY_GEMINI_MODEL
    } else {
        primary
    };
    if crate::model_fallback::family(first) != "openai" {
        out.push(first.to_string());
    }
    let fallbacks: Vec<&str> = if fallback_models.is_empty() {
        crate::model_fallback::AGY_DEFAULT_FALLBACK.to_vec()
    } else {
        fallback_models.iter().map(String::as_str).collect()
    };
    for m in fallbacks {
        let m = m.trim();
        if m.is_empty() || crate::model_fallback::family(m) == "openai" {
            continue;
        }
        if !out.iter().any(|e| e == m) {
            out.push(m.to_string());
        }
    }
    out
}

/// Selected `agy` model and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyPick {
    pub model: String,
    pub is_fallback: bool,
    pub fallback_reason: Option<String>,
    pub checked: Vec<String>,
}

/// Walk `agy`'s Gemini -> Claude model chain against cooled models and family
/// quota windows (`gemini_5h`/`gemini_7d` vs `claude_gpt_5h`/`claude_gpt_7d`).
/// Returns `Err(reason)` when every model in the chain is exhausted so the
/// router falls over to the next provider.
pub fn pick_agy_model(
    chain: &[String],
    cooled_models: &[String],
    windows: &[WindowSnapshot],
    now: Timestamp,
) -> Result<AgyPick, String> {
    let mut gemini_windows = Vec::new();
    let mut claude_windows = Vec::new();
    let mut generic_windows = Vec::new();
    for w in windows {
        let n = w.name.to_ascii_lowercase();
        if n.starts_with("gemini_") || n.starts_with("gemini ") {
            gemini_windows.push(w.clone());
        } else if n.starts_with("claude_") || n.starts_with("claude ") {
            claude_windows.push(w.clone());
        } else {
            generic_windows.push(w.clone());
        }
    }
    if !generic_windows.is_empty() {
        if let QuotaVerdict::Skip { reason, .. } = check_windows(&generic_windows, now) {
            return Err(reason);
        }
    }

    let mut skips: Vec<String> = Vec::new();
    for (idx, model) in chain.iter().enumerate() {
        let fam = crate::model_fallback::family(model);
        if fam == "openai" {
            continue;
        }
        let is_cooled = cooled_models
            .iter()
            .any(|c| c == model || (fam == "gemini" && (c.is_empty() || c == AGY_GEMINI_MODEL)));
        if is_cooled {
            skips.push(format!("{model} cooling"));
            continue;
        }
        let fam_windows = match fam {
            "gemini" => &gemini_windows,
            "claude" => &claude_windows,
            _ => &generic_windows,
        };
        match check_windows(fam_windows, now) {
            QuotaVerdict::Ok { checked } => {
                return Ok(AgyPick {
                    model: model.clone(),
                    is_fallback: idx > 0,
                    fallback_reason: (!skips.is_empty()).then(|| skips.join(", ")),
                    checked,
                });
            }
            QuotaVerdict::Skip { reason, .. } => {
                let tag = format!("{fam} {reason}");
                if !skips.contains(&tag) {
                    skips.push(tag);
                }
            }
        }
    }

    if skips.is_empty() {
        Err("agy chain empty".into())
    } else {
        Err(skips.join("; "))
    }
}

/// Strict pin (`provider:`/`model:` labels, `--provider`, `--model`, or compare arm).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrictPin {
    pub provider: String,
    pub model: Option<String>,
}

/// Runtime state of one provider fed to the pure router.
#[derive(Debug, Clone)]
pub struct ProviderState {
    pub name: String,
    pub kind: String,
    pub model: String,
    pub fallback_models: Vec<String>,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub cooled_models: Vec<String>,
    pub windows: Vec<WindowSnapshot>,
}

impl ProviderState {
    #[cfg(test)]
    pub fn ready(name: impl Into<String>, kind: impl Into<String>) -> Self {
        let name = name.into();
        let kind = kind.into();
        let fallback_models = if kind == "agy" {
            crate::model_fallback::AGY_DEFAULT_FALLBACK
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            Vec::new()
        };
        Self {
            name,
            kind,
            model: String::new(),
            fallback_models,
            available: true,
            unavailable_reason: None,
            cooled_models: Vec::new(),
            windows: Vec::new(),
        }
    }
}

/// Host load summary attached to every routing reason.
#[derive(Debug, Clone, Default)]
pub struct HostSummary {
    pub name: Option<String>,
    pub load_per_core: Option<f64>,
    pub max_load: Option<f64>,
    pub available_mb: Option<u64>,
    pub heavy_used: Option<u32>,
    pub max_heavy: Option<u32>,
}

impl HostSummary {
    pub fn from_compute(name: Option<&str>, c: Option<Compute>, fallback_max_load: f64) -> Self {
        let Some(c) = c else {
            return Self {
                name: name.map(str::to_string),
                ..Self::default()
            };
        };
        let cores = c.cores.max(1) as f64;
        let max_load = c
            .max_load_milli
            .map(|m| m as f64 / 1000.0)
            .unwrap_or(fallback_max_load);
        Self {
            name: name.map(str::to_string),
            load_per_core: Some(c.load_milli as f64 / 1000.0 / cores),
            max_load: (max_load > 0.0).then_some(max_load),
            available_mb: c.available_mb,
            heavy_used: (c.max_heavy > 0).then_some(c.heavy_used),
            max_heavy: (c.max_heavy > 0).then_some(c.max_heavy),
        }
    }

    pub fn from_local(cfg: &Config) -> Self {
        let snap = crate::host::sample();
        let cores = snap.cores.max(1) as f64;
        let load_per_core =
            (snap.load.is_finite() && snap.load >= 0.0).then_some(snap.load / cores);
        let max_load = if cfg.host.enabled && cfg.host.max_load > 0.0 {
            Some(cfg.host.max_load)
        } else if cfg.hub.placement_max_load > 0.0 {
            Some(cfg.hub.placement_max_load)
        } else {
            None
        };
        let available_mb =
            (snap.available_memory_mb != u64::MAX).then_some(snap.available_memory_mb);
        Self {
            name: None,
            load_per_core,
            max_load,
            available_mb,
            heavy_used: None,
            max_heavy: (cfg.host.max_heavy > 0).then_some(cfg.host.max_heavy),
        }
    }

    pub fn format_inline(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(lpc) = self.load_per_core {
            if let Some(max) = self.max_load {
                parts.push(format!("load {lpc:.2}/{max:.2}"));
            } else {
                parts.push(format!("load {lpc:.2}/core"));
            }
        }
        if let Some(mb) = self.available_mb {
            parts.push(format!("mem {mb} MiB"));
        }
        if let (Some(used), Some(max)) = (self.heavy_used, self.max_heavy) {
            parts.push(format!("heavy {used}/{max}"));
        }
        let metrics = if parts.is_empty() {
            "load n/a".to_string()
        } else {
            parts.join(", ")
        };
        match &self.name {
            Some(n) if !n.is_empty() => format!("host: {n} ({metrics})"),
            _ => format!("host: {metrics}"),
        }
    }
}

/// Complete smart-router output, including the one-line human reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDecision {
    pub provider: Option<String>,
    /// Selected model id (for `agy`, always a real model id such as
    /// `gemini-pro-orchestrator-neon` or a Claude fallback id).
    pub model: Option<String>,
    /// True when `agy` fell back from Gemini to one of its Claude models.
    pub agy_fallback: bool,
    pub tier: DifficultyTier,
    pub base_tier: DifficultyTier,
    pub retries: u32,
    pub bypassed: bool,
    pub skipped: Vec<String>,
    pub windows_checked: Vec<String>,
    /// Single-line reason: tier, windows checked, host load.
    pub reason: String,
}

/// Pure smart-router decision over one candidate pool.
#[allow(clippy::too_many_arguments)]
pub fn route(
    tier: TierResult,
    class_list: &[String],
    states: &[ProviderState],
    router_cfg: &HubRouterConfig,
    pin: Option<&StrictPin>,
    host: &HostSummary,
    now: Timestamp,
) -> RouteDecision {
    let host_s = host.format_inline();
    if let Some(pin) = pin {
        let target = match &pin.model {
            Some(m) if !m.is_empty() => format!("provider={} model={m}", pin.provider),
            _ => format!("provider={}", pin.provider),
        };
        let reason =
            sanitize_one_line(&format!("strict pin: {target} (router bypassed; {host_s})"));
        return RouteDecision {
            provider: Some(pin.provider.clone()),
            model: pin.model.clone(),
            agy_fallback: false,
            tier: tier.effective,
            base_tier: tier.base,
            retries: tier.retries,
            bypassed: true,
            skipped: Vec::new(),
            windows_checked: vec!["bypassed".into()],
            reason,
        };
    }

    let ordered = tier_provider_order(
        tier.effective,
        class_list,
        &router_cfg.tiers,
        &router_cfg.spark_provider,
    );
    let mut skipped: Vec<String> = Vec::new();
    for name in &ordered {
        let Some(st) = states.iter().find(|s| s.name == *name) else {
            skipped.push(format!("{name}: unconfigured"));
            continue;
        };
        if !st.available {
            let why = st.unavailable_reason.as_deref().unwrap_or("unavailable");
            skipped.push(format!("{name}: {why}"));
            continue;
        }
        if st.kind == "agy" || st.name.eq_ignore_ascii_case("agy") {
            let chain = agy_model_chain(&st.model, &st.fallback_models);
            match pick_agy_model(&chain, &st.cooled_models, &st.windows, now) {
                Ok(pick) => {
                    let mut details = Vec::new();
                    if !skipped.is_empty() {
                        details.push(format!("skipped: {}", skipped.join("; ")));
                    }
                    if let Some(fb) = &pick.fallback_reason {
                        details.push(format!("agy fallback: {fb}"));
                    }
                    details.push(format!("windows: {name} {}", pick.checked.join(" ")));
                    details.push(host_s);
                    let reason = sanitize_one_line(&format!(
                        "{} -> {name}/{} ({})",
                        tier.label(),
                        pick.model,
                        details.join("; ")
                    ));
                    return RouteDecision {
                        provider: Some(name.clone()),
                        model: Some(pick.model),
                        agy_fallback: pick.is_fallback,
                        tier: tier.effective,
                        base_tier: tier.base,
                        retries: tier.retries,
                        bypassed: false,
                        skipped,
                        windows_checked: pick.checked,
                        reason,
                    };
                }
                Err(why) => {
                    skipped.push(format!("{name}: {why}"));
                    continue;
                }
            }
        }
        match check_windows(&st.windows, now) {
            QuotaVerdict::Ok { checked } => {
                let mut details = Vec::new();
                if !skipped.is_empty() {
                    details.push(format!("skipped: {}", skipped.join("; ")));
                }
                details.push(format!("windows: {name} {}", checked.join(" ")));
                details.push(host_s);
                let model = (!st.model.is_empty()).then(|| st.model.clone());
                let target = match &model {
                    Some(m) => format!("{name}/{m}"),
                    None => name.clone(),
                };
                let reason = sanitize_one_line(&format!(
                    "{} -> {target} ({})",
                    tier.label(),
                    details.join("; ")
                ));
                return RouteDecision {
                    provider: Some(name.clone()),
                    model,
                    agy_fallback: false,
                    tier: tier.effective,
                    base_tier: tier.base,
                    retries: tier.retries,
                    bypassed: false,
                    skipped,
                    windows_checked: checked,
                    reason,
                };
            }
            QuotaVerdict::Skip { reason, .. } => {
                skipped.push(format!("{name}: {reason}"));
            }
        }
    }

    let why = if skipped.is_empty() {
        "no providers in class list".to_string()
    } else {
        skipped.join("; ")
    };
    let reason = sanitize_one_line(&format!(
        "wait: {} no provider under quota ({why}; {host_s})",
        tier.label()
    ));
    RouteDecision {
        provider: None,
        model: None,
        agy_fallback: false,
        tier: tier.effective,
        base_tier: tier.base,
        retries: tier.retries,
        bypassed: false,
        skipped,
        windows_checked: Vec::new(),
        reason,
    }
}

/// Normalize any routing reason into a single line (no newlines or control chars).
pub fn sanitize_one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Canonical short window name (`five_hour` -> `5h`, `seven_day` -> `7d`, etc.).
pub fn short_window_name(raw: &str) -> String {
    match crate::db::canonical_usage_window(raw).as_str() {
        "five_hour" | "fivehour" | "5h" => "5h".into(),
        "seven_day" | "sevenday" | "7d" => "7d".into(),
        "weekly" => "weekly".into(),
        other => other.to_string(),
    }
}

fn is_quota_metric(metric: &str) -> bool {
    let m = metric.trim().to_ascii_lowercase();
    !m.is_empty() && !NON_QUOTA_METRICS.contains(&m.as_str())
}

/// Convert `plan_usage::PlanRow`s for one provider into [`WindowSnapshot`]s.
pub fn windows_from_plan_rows(
    rows: &[PlanRow],
    provider: &str,
    threshold: f64,
) -> Vec<WindowSnapshot> {
    let mut out = Vec::new();
    for r in rows {
        if !r.provider.eq_ignore_ascii_case(provider) {
            continue;
        }
        if r.status == "unknown" || r.status == "error" {
            out.push(WindowSnapshot::unknown_meter(short_window_name(&r.metric)));
            continue;
        }
        if r.status != "ok" || !is_quota_metric(&r.metric) {
            continue;
        }
        let Some(pct) = r.pct else {
            continue;
        };
        let resets_at = r.resets_at.as_deref().and_then(crate::rfc3339::parse);
        out.push(
            WindowSnapshot::known(
                short_window_name(&r.metric),
                (pct / 100.0).max(0.0),
                threshold,
            )
            .with_reset(resets_at),
        );
    }
    out
}

/// Merge a new window into `out` (deduping by name, keeping the higher ratio
/// when both `plan_usage` and stored `reported` report the same window).
fn merge_window(out: &mut Vec<WindowSnapshot>, w: WindowSnapshot) {
    if let Some(existing) = out
        .iter_mut()
        .find(|e| e.name.eq_ignore_ascii_case(&w.name))
    {
        if existing.unknown && !w.unknown {
            *existing = w;
            return;
        }
        if w.unknown {
            return;
        }
        if w.rejected {
            existing.rejected = true;
        }
        match (existing.used_ratio, w.used_ratio) {
            (Some(a), Some(b)) if b > a => {
                existing.used_ratio = Some(b);
                existing.threshold = existing.threshold.min(w.threshold);
                if w.resets_at.is_some() {
                    existing.resets_at = w.resets_at;
                }
            }
            (None, Some(_)) => *existing = w,
            _ => {}
        }
    } else {
        out.push(w);
    }
}

/// Build [`WindowSnapshot`]s for one local provider from `plan_usage`,
/// `provider_usage` (`src/reported.rs`), and configured `[[provider.quota]]`
/// (`src/quota.rs`).
pub fn windows_from_local(
    db: &Db,
    provider: &Provider,
    plan_rows: &[PlanRow],
    default_threshold: f64,
    clock: &Clock,
) -> Vec<WindowSnapshot> {
    let thr = if provider.skip_at > 0.0 {
        provider.skip_at
    } else {
        default_threshold
    };
    let mut out = Vec::new();
    for w in windows_from_plan_rows(plan_rows, &provider.name, thr) {
        merge_window(&mut out, w);
    }
    if let Ok(rows) = db.list_provider_usage(&provider.name) {
        for r in rows {
            let rejected = r.status.as_deref().is_some_and(|st| {
                !st.is_empty()
                    && !st.eq_ignore_ascii_case("allowed")
                    && provider.reported_usage == "claude_stream"
            });
            let resets_at = r.resets_at.as_deref().and_then(crate::rfc3339::parse);
            let w = WindowSnapshot {
                name: short_window_name(&r.window),
                used_ratio: r.utilization,
                threshold: thr,
                rejected,
                resets_at,
                unknown: r.utilization.is_none() && !rejected,
            };
            merge_window(&mut out, w);
        }
    }
    if let Ok(snaps) = crate::quota::snapshots(db, provider, clock) {
        for s in snaps {
            let w = WindowSnapshot {
                name: short_window_name(&s.window_raw),
                used_ratio: Some(s.ratio),
                threshold: s.threshold,
                rejected: false,
                resets_at: s.reset,
                unknown: false,
            };
            merge_window(&mut out, w);
        }
    }
    out
}

/// Build [`ProviderState`]s for local scheduler routing.
pub fn states_from_local(
    cfg: &Config,
    db: &Db,
    plan_rows: &[PlanRow],
    clock: &Clock,
) -> Vec<ProviderState> {
    cfg.providers
        .iter()
        .map(|p| {
            let enabled = db
                .enabled_override(&p.name)
                .ok()
                .flatten()
                .unwrap_or(p.enabled);
            let (cooling, degraded) = db.provider_blocked(&p.name).unwrap_or((false, false));
            let limit_active =
                crate::quota::limit_reset_active(db, &p.name, clock).unwrap_or(false);
            let unavailable_reason = if !enabled {
                Some("disabled".into())
            } else if !p.cli.exists() {
                Some("missing-cli".into())
            } else if cooling || limit_active {
                Some("limit".into())
            } else if degraded {
                Some("degraded".into())
            } else {
                None
            };
            let cooled_models = if p.kind == "agy" {
                db.cooled_models(&p.name).unwrap_or_default()
            } else {
                Vec::new()
            };
            let windows =
                windows_from_local(db, p, plan_rows, cfg.hub.router.quota_threshold, clock);
            ProviderState {
                name: p.name.clone(),
                kind: p.kind.clone(),
                model: p.model.clone(),
                fallback_models: p.fallback_models.clone(),
                available: unavailable_reason.is_none(),
                unavailable_reason,
                cooled_models,
                windows,
            }
        })
        .collect()
}

/// Build [`ProviderState`]s from a worker's `/status` JSON, combined with
/// configured provider metadata and optional fallback `plan_rows`.
pub fn states_from_status(
    cfg: &Config,
    st: &Value,
    fallback_plan_rows: &[PlanRow],
) -> Vec<ProviderState> {
    let default_thr = cfg.hub.router.quota_threshold;
    let status_plan_rows: Vec<PlanRow> = st
        .get("plan_usage")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    Some(PlanRow {
                        provider: v.get("provider")?.as_str()?.to_string(),
                        metric: v.get("metric")?.as_str()?.to_string(),
                        used: v.get("used").and_then(|x| x.as_f64()),
                        limit: v.get("limit").and_then(|x| x.as_f64()),
                        pct: v.get("pct").and_then(|x| x.as_f64()),
                        resets_at: v
                            .get("resets_at")
                            .and_then(|x| x.as_str())
                            .map(str::to_string),
                        source: v
                            .get("source")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        read_at: v
                            .get("read_at")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        error: v.get("error").and_then(|x| x.as_str()).map(str::to_string),
                        status: v
                            .get("status")
                            .and_then(|x| x.as_str())
                            .unwrap_or("unknown")
                            .to_string(),
                        reason: v.get("reason").and_then(|x| x.as_str()).map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let plan_rows = if !status_plan_rows.is_empty() {
        &status_plan_rows
    } else {
        fallback_plan_rows
    };

    let status_providers = st.get("providers").and_then(|v| v.as_array());
    // Collect every provider name known from config or the worker's `/status`.
    let mut names: Vec<String> = cfg.providers.iter().map(|p| p.name.clone()).collect();
    if let Some(arr) = status_providers {
        for p in arr {
            if let Some(n) = p.get("name").and_then(|v| v.as_str()) {
                if !names.iter().any(|x| x == n) {
                    names.push(n.to_string());
                }
            }
        }
    }

    names
        .into_iter()
        .map(|name| {
            let cfg_p = cfg.provider(&name);
            let st_p = status_providers.and_then(|arr| {
                arr.iter()
                    .find(|v| v.get("name").and_then(|n| n.as_str()) == Some(name.as_str()))
            });
            let kind = cfg_p
                .map(|p| p.kind.clone())
                .or_else(|| {
                    st_p.and_then(|v| v.get("kind"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| name.clone());
            let thr = cfg_p
                .map(|p| p.skip_at)
                .filter(|t| *t > 0.0)
                .unwrap_or(default_thr);
            let model = cfg_p.map(|p| p.model.clone()).unwrap_or_default();
            let fallback_models = cfg_p.map(|p| p.fallback_models.clone()).unwrap_or_else(|| {
                if kind == "agy" {
                    crate::model_fallback::AGY_DEFAULT_FALLBACK
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect()
                } else {
                    Vec::new()
                }
            });
            let mut unavailable_reason = None;
            let mut windows = Vec::new();
            for w in windows_from_plan_rows(plan_rows, &name, thr) {
                merge_window(&mut windows, w);
            }
            if let Some(sp) = st_p {
                if sp.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
                    unavailable_reason = Some("disabled".into());
                } else if sp.get("cooling").and_then(|v| v.as_bool()) == Some(true) {
                    unavailable_reason = Some("cooling".into());
                } else if sp.get("degraded").and_then(|v| v.as_bool()) == Some(true) {
                    unavailable_reason = Some("degraded".into());
                }
                if let Some(qarr) = sp.get("quota").and_then(|v| v.as_array()) {
                    for q in qarr {
                        let Some(wname) = q.get("window").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let ratio = q.get("ratio").and_then(|v| v.as_f64());
                        let wthr = q.get("threshold").and_then(|v| v.as_f64()).unwrap_or(thr);
                        let resets_at = q
                            .get("reset")
                            .and_then(|v| v.as_str())
                            .and_then(crate::rfc3339::parse);
                        let rejected = q.get("over").and_then(|v| v.as_bool()) == Some(true)
                            && ratio.is_none();
                        merge_window(
                            &mut windows,
                            WindowSnapshot {
                                name: short_window_name(wname),
                                used_ratio: ratio,
                                threshold: wthr,
                                rejected,
                                resets_at,
                                unknown: ratio.is_none() && !rejected,
                            },
                        );
                    }
                }
                if let Some(warr) = sp.pointer("/reported/windows").and_then(|v| v.as_array()) {
                    for rw in warr {
                        let Some(wname) = rw.get("name").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let ratio = rw
                            .get("percent_used")
                            .and_then(|v| v.as_f64())
                            .map(|p| (p / 100.0).max(0.0));
                        let resets_at = rw
                            .get("resets_at")
                            .and_then(|v| v.as_str())
                            .and_then(crate::rfc3339::parse);
                        merge_window(
                            &mut windows,
                            WindowSnapshot {
                                name: short_window_name(wname),
                                used_ratio: ratio,
                                threshold: thr,
                                rejected: false,
                                resets_at,
                                unknown: ratio.is_none(),
                            },
                        );
                    }
                }
                // Respect worker's `skip_new` if no specific window already captured it.
                if unavailable_reason.is_none()
                    && sp.get("skip_new").and_then(|v| v.as_bool()) == Some(true)
                    && windows.is_empty()
                {
                    unavailable_reason = Some("quota/skip_new".into());
                }
            }
            ProviderState {
                name,
                kind,
                model,
                fallback_models,
                available: unavailable_reason.is_none(),
                unavailable_reason,
                cooled_models: Vec::new(),
                windows,
            }
        })
        .collect()
}

// ------------------------------------------------------------ hub routing memo

#[derive(Default)]
struct RouterMemoState {
    /// `owner/repo#N` -> latest routing decision JSON.
    decisions: BTreeMap<String, Value>,
}

/// Process-local (or per-test) memo of the hub's latest routing decisions, read
/// by `/status` and `dashboard.json` (`hub_routing`).
pub struct Memo {
    inner: Mutex<RouterMemoState>,
}

impl Default for Memo {
    fn default() -> Self {
        Self::new()
    }
}

impl Memo {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(RouterMemoState {
                decisions: BTreeMap::new(),
            }),
        }
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut RouterMemoState) -> R) -> R {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    pub fn note_decision(&self, repo: &str, issue: i64, worker: Option<&str>, d: &RouteDecision) {
        let key = format!("{repo}#{issue}");
        let val = json!({
            "issue": key,
            "worker": worker,
            "provider": d.provider,
            "model": d.model,
            "tier": d.tier.as_str(),
            "base_tier": d.base_tier.as_str(),
            "retries": d.retries,
            "bypassed": d.bypassed,
            "reason": d.reason,
        });
        self.with_state(|m| {
            m.decisions.insert(key, val);
        });
    }

    pub fn note_wait(&self, repo: &str, issue: i64, tier: TierResult, reason: &str) {
        let key = format!("{repo}#{issue}");
        let val = json!({
            "issue": key,
            "worker": Value::Null,
            "provider": Value::Null,
            "model": Value::Null,
            "tier": tier.effective.as_str(),
            "base_tier": tier.base.as_str(),
            "retries": tier.retries,
            "bypassed": false,
            "reason": sanitize_one_line(reason),
        });
        self.with_state(|m| {
            m.decisions.insert(key, val);
        });
    }

    pub fn retain_watched(&self, watched: &HashSet<String>, keep: &HashSet<(String, i64)>) {
        self.with_state(|m| {
            m.decisions.retain(|k, _| {
                let Some((repo, n)) = k.rsplit_once('#') else {
                    return false;
                };
                if !watched.contains(repo) {
                    return true;
                }
                n.parse::<i64>()
                    .is_ok_and(|n| keep.contains(&(repo.to_string(), n)))
            });
        });
    }

    pub fn status_json(&self) -> Value {
        self.with_state(|m| {
            json!({
                "decisions": m.decisions.values().cloned().collect::<Vec<_>>(),
            })
        })
    }
}

static GLOBAL_MEMO: Memo = Memo::new();

pub fn global() -> &'static Memo {
    &GLOBAL_MEMO
}

pub fn status_json() -> Value {
    global().status_json()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Timestamp {
        crate::clock::utc(2026, 12, 3, 12, 0, 0)
    }

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn tier_provider_order_easy_picks_spark_hard_keeps_class_and_retry_escalates() {
        let class_list = svec(&["claude", "agy", "grok", "spark"]);
        let table = TierTable::default();

        // Easy tier picks spark first within the class list.
        assert_eq!(
            tier_provider_order(DifficultyTier::Easy, &class_list, &table, "spark"),
            svec(&["spark", "claude", "agy", "grok"])
        );
        // Hard tier keeps the class list verbatim.
        assert_eq!(
            tier_provider_order(DifficultyTier::Hard, &class_list, &table, "spark"),
            svec(&["claude", "agy", "grok", "spark"])
        );
        // Normal default keeps the class list.
        assert_eq!(
            tier_provider_order(DifficultyTier::Normal, &class_list, &table, "spark"),
            svec(&["claude", "agy", "grok", "spark"])
        );

        // Router NEVER adds providers outside what the class list allows.
        let strict_no_spark = svec(&["claude", "agy"]);
        assert_eq!(
            tier_provider_order(DifficultyTier::Easy, &strict_no_spark, &table, "spark"),
            svec(&["claude", "agy"])
        );

        // Custom tier table reorders only within the class list.
        let custom = TierTable {
            easy: svec(&["spark", "codex", "grok"]),
            normal: svec(&["grok", "claude"]),
            hard: svec(&["claude", "agy"]),
        };
        assert_eq!(
            tier_provider_order(DifficultyTier::Easy, &class_list, &custom, "spark"),
            svec(&["spark", "grok", "claude", "agy"]),
            "unlisted codex must not be introduced"
        );
        assert_eq!(
            tier_provider_order(DifficultyTier::Normal, &class_list, &custom, "spark"),
            svec(&["grok", "claude", "agy", "spark"])
        );

        // Retry escalates one tier at a time.
        let cfg = HubRouterConfig::default();
        let t_easy = classify_tier(
            &["atr:code", "difficulty:easy"],
            Some(&IntakeKind::Coding),
            &cfg,
            0,
        );
        assert_eq!(t_easy.base, DifficultyTier::Easy);
        assert_eq!(t_easy.effective, DifficultyTier::Easy);

        let t_retry1 = classify_tier(
            &["atr:code", "difficulty:easy"],
            Some(&IntakeKind::Coding),
            &cfg,
            1,
        );
        assert_eq!(t_retry1.base, DifficultyTier::Easy);
        assert_eq!(t_retry1.effective, DifficultyTier::Normal);
        assert!(t_retry1.label().contains("escalated from easy"));

        let t_retry2 = classify_tier(
            &["atr:code", "difficulty:easy"],
            Some(&IntakeKind::Coding),
            &cfg,
            2,
        );
        assert_eq!(t_retry2.effective, DifficultyTier::Hard);

        let t_retry3 = classify_tier(
            &["atr:code", "difficulty:easy"],
            Some(&IntakeKind::Coding),
            &cfg,
            3,
        );
        assert_eq!(t_retry3.effective, DifficultyTier::Hard);

        // Monitoring / research defaults to easy, coding defaults to hard.
        let mon = classify_tier(&["monitoring"], None, &cfg, 0);
        assert_eq!(mon.effective, DifficultyTier::Easy);
        let res = classify_tier(&["atr:research"], Some(&IntakeKind::Research), &cfg, 0);
        assert_eq!(res.effective, DifficultyTier::Easy);
        let code = classify_tier(&["atr:code"], Some(&IntakeKind::Coding), &cfg, 0);
        assert_eq!(code.effective, DifficultyTier::Hard);
    }

    #[test]
    fn quota_window_skips_when_5h_over_or_weekly_over_and_allows_unknown() {
        let now = t0();
        let future = Some(crate::clock::utc(2026, 12, 3, 17, 0, 0));
        let past = Some(crate::clock::utc(2026, 12, 3, 11, 0, 0));

        // 5h over threshold (95% >= 90%), weekly under (20% < 90%) -> skipped.
        let over_5h = vec![
            WindowSnapshot::known("5h", 0.95, 0.90).with_reset(future),
            WindowSnapshot::known("7d", 0.20, 0.90).with_reset(future),
        ];
        match check_windows(&over_5h, now) {
            QuotaVerdict::Skip { reason, .. } => {
                assert!(reason.contains("5h 95%>=90%"), "{reason}")
            }
            other => panic!("expected skip on 5h over, got {other:?}"),
        }

        // Weekly over threshold (92% >= 90%), 5h under (15% < 90%) -> skipped.
        let over_7d = vec![
            WindowSnapshot::known("5h", 0.15, 0.90).with_reset(future),
            WindowSnapshot::known("7d", 0.92, 0.90).with_reset(future),
        ];
        match check_windows(&over_7d, now) {
            QuotaVerdict::Skip { reason, .. } => {
                assert!(reason.contains("7d 92%>=90%"), "{reason}")
            }
            other => panic!("expected skip on 7d over, got {other:?}"),
        }

        // Grok weekly over -> skipped.
        let grok_over = vec![WindowSnapshot::known("weekly", 0.91, 0.90).with_reset(future)];
        assert!(matches!(
            check_windows(&grok_over, now),
            QuotaVerdict::Skip { .. }
        ));

        // Already-reset window is NOT skipped.
        let reset_5h = vec![
            WindowSnapshot::known("5h", 0.99, 0.90).with_reset(past),
            WindowSnapshot::known("7d", 0.20, 0.90).with_reset(future),
        ];
        assert!(matches!(
            check_windows(&reset_5h, now),
            QuotaVerdict::Ok { .. }
        ));

        // `unknown` usage (no rows or unknown meter) is NEVER skipped.
        assert!(matches!(check_windows(&[], now), QuotaVerdict::Ok { .. }));
        let unk = vec![WindowSnapshot::unknown_meter("plan")];
        assert!(matches!(check_windows(&unk, now), QuotaVerdict::Ok { .. }));
    }

    #[test]
    fn route_skips_provider_over_5h_or_weekly_and_picks_next() {
        let now = t0();
        let future = Some(crate::clock::utc(2026, 12, 3, 17, 0, 0));
        let cfg = HubRouterConfig::default();
        let class_list = svec(&["claude", "grok", "spark"]);
        let host = HostSummary::default();
        let tier = TierResult {
            base: DifficultyTier::Hard,
            effective: DifficultyTier::Hard,
            retries: 0,
        };

        // Case 1: claude 5h over, 7d under -> skips claude, picks grok.
        let mut claude = ProviderState::ready("claude", "claude");
        claude.windows = vec![
            WindowSnapshot::known("5h", 0.95, 0.90).with_reset(future),
            WindowSnapshot::known("7d", 0.10, 0.90).with_reset(future),
        ];
        let mut grok = ProviderState::ready("grok", "grok");
        grok.windows = vec![WindowSnapshot::known("weekly", 0.30, 0.90).with_reset(future)];
        let spark = ProviderState::ready("spark", "opencode"); // unknown usage

        let d = route(
            tier,
            &class_list,
            &[claude.clone(), grok.clone(), spark.clone()],
            &cfg,
            None,
            &host,
            now,
        );
        assert_eq!(d.provider.as_deref(), Some("grok"));
        assert!(d.reason.contains("5h 95%>=90%"), "{}", d.reason);
        assert!(!d.reason.contains('\n'));

        // Case 2: claude weekly over (5h under), grok weekly over -> picks spark (unknown usage).
        claude.windows = vec![
            WindowSnapshot::known("5h", 0.10, 0.90).with_reset(future),
            WindowSnapshot::known("7d", 0.93, 0.90).with_reset(future),
        ];
        grok.windows = vec![WindowSnapshot::known("weekly", 0.95, 0.90).with_reset(future)];
        let d2 = route(
            tier,
            &class_list,
            &[claude, grok, spark],
            &cfg,
            None,
            &host,
            now,
        );
        assert_eq!(d2.provider.as_deref(), Some("spark"));
        assert!(d2.reason.contains("7d 93%>=90%"), "{}", d2.reason);
        assert!(d2.reason.contains("unknown"), "{}", d2.reason);
    }

    #[test]
    fn agy_chain_stays_gemini_id_to_claude_to_next_provider_with_no_openai() {
        let now = t0();
        let future = Some(crate::clock::utc(2026, 12, 3, 17, 0, 0));
        let cfg = HubRouterConfig::default();
        let class_list = svec(&["agy", "grok", "spark"]);
        let host = HostSummary::default();
        let tier = TierResult {
            base: DifficultyTier::Hard,
            effective: DifficultyTier::Hard,
            retries: 0,
        };

        // Chain strips OpenAI ids and uses `gemini-pro-orchestrator-neon` (not "Orchestrator (Neon)").
        let chain = agy_model_chain(
            "",
            &svec(&[
                "gpt-5.6-sol",
                "claude-sonnet-5-5-medium",
                "openai/o3",
                "claude-opus-5-5-medium",
            ]),
        );
        assert_eq!(
            chain,
            svec(&[
                "gemini-pro-orchestrator-neon",
                "claude-sonnet-5-5-medium",
                "claude-opus-5-5-medium",
            ])
        );
        assert!(chain
            .iter()
            .all(|m| crate::model_fallback::family(m) != "openai"));
        assert!(chain.iter().all(|m| !m.contains("Orchestrator")));

        // 1) Gemini healthy -> picks agy / gemini-pro-orchestrator-neon.
        let mut agy = ProviderState::ready("agy", "agy");
        agy.windows = vec![
            WindowSnapshot::known("gemini_5h", 0.10, 0.90).with_reset(future),
            WindowSnapshot::known("gemini_7d", 0.15, 0.90).with_reset(future),
            WindowSnapshot::known("claude_gpt_5h", 0.05, 0.90).with_reset(future),
            WindowSnapshot::known("claude_gpt_7d", 0.10, 0.90).with_reset(future),
        ];
        let grok = ProviderState::ready("grok", "grok");
        let d1 = route(
            tier,
            &class_list,
            &[agy.clone(), grok.clone()],
            &cfg,
            None,
            &host,
            now,
        );
        assert_eq!(d1.provider.as_deref(), Some("agy"));
        assert_eq!(d1.model.as_deref(), Some(AGY_GEMINI_MODEL));
        assert!(!d1.agy_fallback);

        // 2) Gemini 5h exhausted -> falls back to agy Claude Sonnet.
        agy.windows[0] = WindowSnapshot::known("gemini_5h", 0.95, 0.90).with_reset(future);
        let d2 = route(
            tier,
            &class_list,
            &[agy.clone(), grok.clone()],
            &cfg,
            None,
            &host,
            now,
        );
        assert_eq!(d2.provider.as_deref(), Some("agy"));
        assert_eq!(d2.model.as_deref(), Some("claude-sonnet-5-5-medium"));
        assert!(d2.agy_fallback);
        assert!(d2.reason.contains("agy fallback"), "{}", d2.reason);

        // 3) Claude Sonnet also cooled -> falls back to agy Claude Opus.
        agy.cooled_models = svec(&["claude-sonnet-5-5-medium"]);
        let d3 = route(
            tier,
            &class_list,
            &[agy.clone(), grok.clone()],
            &cfg,
            None,
            &host,
            now,
        );
        assert_eq!(d3.provider.as_deref(), Some("agy"));
        assert_eq!(d3.model.as_deref(), Some("claude-opus-5-5-medium"));
        assert!(d3.agy_fallback);

        // 4) Gemini AND Claude exhausted -> falls over to next provider (`grok`).
        agy.windows[3] = WindowSnapshot::known("claude_gpt_7d", 0.94, 0.90).with_reset(future);
        let d4 = route(tier, &class_list, &[agy, grok], &cfg, None, &host, now);
        assert_eq!(d4.provider.as_deref(), Some("grok"));
        assert!(d4.reason.contains("agy:"), "{}", d4.reason);
    }

    #[test]
    fn strict_pin_bypasses_router_even_on_easy_tier_or_over_quota() {
        let now = t0();
        let future = Some(crate::clock::utc(2026, 12, 3, 17, 0, 0));
        let cfg = HubRouterConfig::default();
        let class_list = svec(&["claude", "spark"]);
        let mut claude = ProviderState::ready("claude", "claude");
        claude.windows = vec![WindowSnapshot::known("5h", 0.99, 0.90).with_reset(future)];
        let spark = ProviderState::ready("spark", "opencode");
        let host = HostSummary {
            name: Some("mhost".into()),
            load_per_core: Some(0.25),
            max_load: Some(0.85),
            available_mb: Some(16384),
            heavy_used: Some(0),
            max_heavy: Some(2),
        };
        let tier = TierResult {
            base: DifficultyTier::Easy,
            effective: DifficultyTier::Easy,
            retries: 0,
        };
        let pin = StrictPin {
            provider: "claude".into(),
            model: Some("claude-opus-5-5".into()),
        };
        let d = route(
            tier,
            &class_list,
            &[claude, spark],
            &cfg,
            Some(&pin),
            &host,
            now,
        );
        assert!(d.bypassed);
        assert_eq!(d.provider.as_deref(), Some("claude"));
        assert_eq!(d.model.as_deref(), Some("claude-opus-5-5"));
        assert!(d.reason.contains("strict pin"), "{}", d.reason);
        assert!(d.reason.contains("router bypassed"), "{}", d.reason);
        assert!(d.reason.contains("mhost"), "{}", d.reason);
    }
}

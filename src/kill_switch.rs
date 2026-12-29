//! Hard per-task spend and loop kill-switch (#665).
//!
//! Every limit is optional and off when unset, so a config without these keys
//! behaves as before. The limits resolve task > `[labels.<name>]` >
//! `[[provider]]`, key by key, like `Config::cap_policy`.
//!
//! - `max_tokens`, `max_cost_usd` and `max_turns_total` are summed over every
//!   run of the task since its wall clock last started (`tasks.clock_started`:
//!   a retry or a new turn restarts it), resumes and provider failovers
//!   included. A run whose CLI streams usage is stopped the moment the total
//!   reaches a limit (`runner`, like the run cap); usage reported only at the
//!   end of a run is checked before the next start.
//! - `max_repeated_failures` stops the task when the same failure signature
//!   ends that many runs in a row, or when a resume of the same session ends
//!   with the same failure and no change to the work tree.
//!
//! A stop ends the task `failed` with the run outcome `budget_exceeded` or
//! `loop_detected`: no resume, retry or provider overflow follows it.

use crate::providers::UsageNumbers;
use serde::{Deserialize, Serialize};

/// Run outcome (and status reason) when a spend limit stops a task.
pub const BUDGET_OUTCOME: &str = "budget_exceeded";
/// Run outcome (and status reason) when the loop cutoff stops a task.
pub const LOOP_OUTCOME: &str = "loop_detected";

/// The kill-switch limits of one scope (a task, a label, a provider), or the
/// resolved ones. `None` = not set here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_repeated_failures: Option<u32>,
}

// `max_cost_usd` is always finite: `normalized` drops anything else.
impl Eq for Limits {}

impl Limits {
    /// Zero, negative or non-finite values mean "not set".
    pub fn normalized(self) -> Self {
        Limits {
            max_tokens: self.max_tokens.filter(|n| *n > 0),
            max_cost_usd: self.max_cost_usd.filter(|c| c.is_finite() && *c > 0.0),
            max_turns_total: self.max_turns_total.filter(|n| *n > 0),
            max_repeated_failures: self.max_repeated_failures.filter(|n| *n > 0),
        }
    }

    /// Each key from `self`, else from `fallback`.
    pub fn or(self, fallback: Limits) -> Limits {
        Limits {
            max_tokens: self.max_tokens.or(fallback.max_tokens),
            max_cost_usd: self.max_cost_usd.or(fallback.max_cost_usd),
            max_turns_total: self.max_turns_total.or(fallback.max_turns_total),
            max_repeated_failures: self
                .max_repeated_failures
                .or(fallback.max_repeated_failures),
        }
    }

    pub fn is_off(&self) -> bool {
        *self == Limits::default()
    }

    /// A tokens, cost or turns limit is set.
    pub fn has_budget(&self) -> bool {
        self.max_tokens.is_some() || self.max_cost_usd.is_some() || self.max_turns_total.is_some()
    }

    /// The `tasks.kill_switch` column: empty when nothing is set.
    pub fn to_column(&self) -> String {
        if self.is_off() {
            String::new()
        } else {
            serde_json::to_string(self).unwrap_or_default()
        }
    }

    pub fn from_column(raw: &str) -> Self {
        if raw.trim().is_empty() {
            return Limits::default();
        }
        serde_json::from_str::<Limits>(raw)
            .map(Limits::normalized)
            .unwrap_or_default()
    }

    /// Turns still allowed before `max_turns_total`, when it is set.
    pub fn turns_left(&self, spent: &Totals) -> Option<u64> {
        self.max_turns_total
            .map(|max| max.saturating_sub(spent.turns))
    }
}

/// What a task has spent so far.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Totals {
    pub tokens: u64,
    pub cost_usd: f64,
    pub turns: u64,
}

impl Totals {
    /// These totals plus one run's usage so far.
    pub fn plus(self, usage: &UsageNumbers, turns: u64) -> Totals {
        Totals {
            tokens: self.tokens + budget_tokens(usage),
            cost_usd: self.cost_usd + usage.cost_usd.unwrap_or(0.0),
            turns: self.turns + turns,
        }
    }
}

/// Tokens that count against `max_tokens`: input plus output, the same as a
/// `[[provider.quota]]` window with `unit = "tokens"`. Prompt-cache reads
/// and writes are left out.
pub fn budget_tokens(u: &UsageNumbers) -> u64 {
    u.input + u.output
}

/// Why the kill-switch stopped a task.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    Budget {
        /// The config key: `max_tokens`, `max_cost_usd` or `max_turns_total`.
        limit: &'static str,
        max: String,
        reached: String,
    },
    Loop {
        /// Runs in a row that ended with `signature`.
        count: u32,
        max: u32,
        signature: String,
        /// A resume of the same session changed nothing and failed the same way.
        no_progress: bool,
    },
}

impl Stop {
    pub fn outcome(&self) -> &'static str {
        match self {
            Stop::Budget { .. } => BUDGET_OUTCOME,
            Stop::Loop { .. } => LOOP_OUTCOME,
        }
    }

    /// One line for the task result, the PR comment and the notification:
    /// the limit, the value reached and the provider.
    pub fn describe(&self, provider: &str) -> String {
        match self {
            Stop::Budget {
                limit,
                max,
                reached,
            } => format!(
                "{BUDGET_OUTCOME}: {limit} = {max} reached ({reached}) on provider {provider}; stopped with no resume, retry or failover"
            ),
            Stop::Loop {
                count,
                max,
                signature,
                no_progress,
            } => {
                let what = if *no_progress {
                    format!("a resume made no progress and failed the same way again ({count} in a row)")
                } else {
                    format!("the same failure ended {count} runs in a row")
                };
                format!(
                    "{LOOP_OUTCOME}: {what} (max_repeated_failures = {max}) on provider {provider}: {signature}; stopped with no resume, retry or failover"
                )
            }
        }
    }
}

fn fmt_cost(c: f64) -> String {
    format!("${c:.4}")
}

/// The first spend limit `spent` has reached, if any.
pub fn over_budget(limits: &Limits, spent: &Totals) -> Option<Stop> {
    if let Some(max) = limits.max_tokens {
        if spent.tokens >= max {
            return Some(Stop::Budget {
                limit: "max_tokens",
                max: max.to_string(),
                reached: format!("{} tokens", spent.tokens),
            });
        }
    }
    if let Some(max) = limits.max_cost_usd {
        if spent.cost_usd >= max {
            return Some(Stop::Budget {
                limit: "max_cost_usd",
                max: fmt_cost(max),
                reached: fmt_cost(spent.cost_usd),
            });
        }
    }
    if let Some(max) = limits.max_turns_total {
        if spent.turns >= max {
            return Some(Stop::Budget {
                limit: "max_turns_total",
                max: max.to_string(),
                reached: format!("{} turns", spent.turns),
            });
        }
    }
    None
}

/// A run's usage so far, counted the way atr stores it
/// (`scheduler::record_run_usage`): agy's finished steps added up (`summed`),
/// every other kind by [`crate::providers::events_run_usage`] (opencode's
/// per-step events added up, the rest their last event, a running total).
pub fn run_usage(kind: &str, summed: &UsageNumbers, raw: &[serde_json::Value]) -> UsageNumbers {
    if kind == "agy" {
        return summed.clone();
    }
    crate::providers::events_run_usage(kind, summed, raw).unwrap_or_else(|| summed.clone())
}

/// Agent turns a run has taken so far, never fewer than it reported:
/// - agy: its finished steps, one per model call (its terminal `result`
///   holds the whole conversation's `num_turns`, so that is used only for
///   a run with no finished step, a plain JSON result);
/// - the highest `num_turns` any usage event reported (claude, cursor);
/// - else one per turn event: a codex `turn.completed`, an opencode
///   `step_finish`;
/// - else one once the run has reported any usage (a grok `usage` record).
pub fn run_turns(kind: &str, raw: &[serde_json::Value]) -> u64 {
    if kind == "agy" {
        let done = raw
            .iter()
            .filter(|r| {
                r.get("state")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("DONE"))
            })
            .count() as u64;
        // A plain `--output-format json` run has no steps: its `num_turns`.
        if done > 0 {
            return done;
        }
    }
    if let Some(n) = raw
        .iter()
        .filter_map(|r| r.get("num_turns").and_then(|v| v.as_u64()))
        .max()
    {
        return n;
    }
    let turn_events = raw
        .iter()
        .filter(|r| {
            matches!(
                r.get("type").and_then(|t| t.as_str()),
                Some("turn.completed" | "step_finish")
            )
        })
        .count() as u64;
    if turn_events > 0 {
        return turn_events;
    }
    u64::from(!raw.is_empty())
}

/// The event that ends a run: a `type: result` (claude, cursor, gemini) or
/// agy's terminal `result`. A limit it crosses never kills the CLI: the run
/// ends by itself, a delivered result is settled as usual, and the next
/// start is refused.
pub fn is_terminal_event(kind: &str, raw: &serde_json::Value) -> bool {
    if raw.get("type").and_then(|t| t.as_str()) == Some("result") {
        return true;
    }
    kind == "agy" && raw.get("status").is_some() && raw.get("state").is_none()
}

/// The mid-run check the runner makes on every streamed usage event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunGuard {
    pub limits: Limits,
    /// What the task spent in its earlier runs.
    pub prior: Totals,
}

impl RunGuard {
    pub fn check(&self, usage: &UsageNumbers, turns: u64) -> Option<Stop> {
        over_budget(&self.limits, &self.prior.plus(usage, turns))
    }
}

/// Chat and TUI sessions are long-lived conversations, not worker tasks: the
/// kill-switch never applies to them.
pub fn exempt(key: &str) -> bool {
    crate::telegram::is_assistant_key(key) || crate::tui::is_tui_key(key)
}

/// A run outcome that counts towards the loop cutoff. Delivered work, quota
/// and login ends, cancels and kill-switch stops do not, nor does a proof lane
/// whose agent answered without a PASS (#685).
pub fn is_failure_outcome(outcome: &str) -> bool {
    !matches!(
        outcome,
        "success"
            | "checked"
            | "check_only_modified"
            | "no_op"
            | "limit"
            | "auth"
            | "cancelled"
            | "interrupted"
            | "restarted"
            | BUDGET_OUTCOME
            | LOOP_OUTCOME
    ) && crate::lane_verdict::Verdict::from_outcome(outcome).is_none()
        && !outcome.trim().is_empty()
}

/// A failure, made comparable across runs: the outcome plus the first line
/// of the run's message (else the last line of stderr) with numbers and long
/// hex ids blanked, so "port 41237" and "port 41301" are the same failure.
pub fn failure_signature(outcome: &str, snippet: &str, stderr: &str) -> String {
    let line = snippet
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .or_else(|| stderr.lines().map(str::trim).rev().find(|l| !l.is_empty()))
        .unwrap_or("");
    let norm = normalize(line);
    if norm.is_empty() {
        outcome.to_string()
    } else {
        format!("{outcome}: {norm}")
    }
}

fn normalize(line: &str) -> String {
    let mut words = Vec::new();
    for w in line.split_whitespace() {
        let lower = w.to_ascii_lowercase();
        let hexish = lower.len() >= 8
            && lower.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
            && lower.chars().any(|c| c.is_ascii_digit());
        if hexish {
            words.push("#".to_string());
            continue;
        }
        let mut out = String::with_capacity(lower.len());
        let mut in_digits = false;
        for c in lower.chars() {
            if c.is_ascii_digit() {
                if !in_digits {
                    out.push('#');
                }
                in_digits = true;
            } else {
                in_digits = false;
                out.push(c);
            }
        }
        words.push(out);
    }
    words.join(" ").chars().take(160).collect()
}

/// One earlier run as the loop cutoff sees it (newest first).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PastRun {
    /// Empty = the run did not fail.
    pub signature: String,
    /// Work-tree fingerprint at the end of the run; `None` = not taken.
    pub progress: Option<String>,
    /// `provider/session` the run used; `None` = no session known.
    pub session: Option<String>,
}

/// The identity [`loop_stop`] compares sessions by.
pub fn session_identity(provider: &str, session: Option<&str>) -> Option<String> {
    session
        .filter(|s| !s.is_empty())
        .map(|s| format!("{provider}/{s}"))
}

/// The loop decision for a run that just ended with `signature`.
/// `earlier` is the task's classified runs before it, newest first.
/// `resumed` is the session the run resumed (`provider/session`), if any:
/// the no-progress cutoff applies only when the run before it failed the
/// same way in that same session.
pub fn loop_stop(
    max: u32,
    signature: &str,
    progress: Option<&str>,
    resumed: Option<&str>,
    earlier: &[PastRun],
) -> Option<Stop> {
    if signature.is_empty() || max == 0 {
        return None;
    }
    let before = earlier
        .iter()
        .take_while(|r| r.signature == signature)
        .count() as u32;
    let count = before + 1;
    if count >= max {
        return Some(Stop::Loop {
            count,
            max,
            signature: signature.to_string(),
            no_progress: false,
        });
    }
    let stuck = resumed.is_some()
        && progress.is_some()
        && earlier.first().is_some_and(|prev| {
            prev.signature == signature
                && prev.progress.as_deref() == progress
                && prev.session.as_deref() == resumed
        });
    stuck.then(|| Stop::Loop {
        count,
        max,
        signature: signature.to_string(),
        no_progress: true,
    })
}

/// The same check before a start: the newest classified runs already hold
/// `max` identical failures (a restart of atr, a manual requeue).
pub fn loop_before_start(max: u32, runs: &[PastRun]) -> Option<Stop> {
    let first = runs.first()?;
    if first.signature.is_empty() || max == 0 {
        return None;
    }
    let count = runs
        .iter()
        .take_while(|r| r.signature == first.signature)
        .count() as u32;
    (count >= max).then(|| Stop::Loop {
        count,
        max,
        signature: first.signature.clone(),
        no_progress: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, cost: Option<f64>) -> UsageNumbers {
        UsageNumbers {
            input,
            output,
            cache_read: 1_000_000,
            cache_write: 0,
            cost_usd: cost,
        }
    }

    #[test]
    fn unset_and_zero_limits_are_off() {
        assert!(Limits::default().is_off());
        let zero = Limits {
            max_tokens: Some(0),
            max_cost_usd: Some(-1.0),
            max_turns_total: Some(0),
            max_repeated_failures: Some(0),
        }
        .normalized();
        assert!(zero.is_off());
        assert!(Limits {
            max_cost_usd: Some(f64::NAN),
            ..Limits::default()
        }
        .normalized()
        .is_off());
        assert_eq!(
            over_budget(
                &Limits::default(),
                &Totals {
                    tokens: u64::MAX,
                    cost_usd: 1e9,
                    turns: u64::MAX
                }
            ),
            None
        );
    }

    #[test]
    fn or_takes_each_key_from_the_first_scope_that_sets_it() {
        let task = Limits {
            max_tokens: Some(10),
            ..Limits::default()
        };
        let label = Limits {
            max_tokens: Some(20),
            max_cost_usd: Some(2.0),
            ..Limits::default()
        };
        let provider = Limits {
            max_tokens: Some(30),
            max_cost_usd: Some(3.0),
            max_turns_total: Some(40),
            max_repeated_failures: Some(3),
        };
        let got = task.or(label).or(provider);
        assert_eq!(got.max_tokens, Some(10));
        assert_eq!(got.max_cost_usd, Some(2.0));
        assert_eq!(got.max_turns_total, Some(40));
        assert_eq!(got.max_repeated_failures, Some(3));
    }

    #[test]
    fn column_round_trips_and_empty_is_off() {
        let l = Limits {
            max_tokens: Some(5000),
            max_cost_usd: Some(1.5),
            max_turns_total: None,
            max_repeated_failures: Some(2),
        };
        let col = l.to_column();
        assert!(!col.contains("max_turns_total"));
        assert_eq!(Limits::from_column(&col), l);
        assert_eq!(Limits::default().to_column(), "");
        assert!(Limits::from_column("").is_off());
        assert!(Limits::from_column("not json").is_off());
    }

    #[test]
    fn totals_add_runs_across_providers_without_cache_reads() {
        let first = Totals::default().plus(&usage(100, 50, Some(0.25)), 3);
        let second = first.plus(&usage(10, 5, None), 1);
        assert_eq!(second.tokens, 165);
        assert!((second.cost_usd - 0.25).abs() < 1e-9);
        assert_eq!(second.turns, 4);
    }

    #[test]
    fn stream_usage_crossing_a_limit_stops_the_run() {
        let guard = RunGuard {
            limits: Limits {
                max_tokens: Some(1000),
                ..Limits::default()
            },
            prior: Totals {
                tokens: 900,
                ..Totals::default()
            },
        };
        assert_eq!(guard.check(&usage(50, 49, None), 1), None);
        let stop = guard.check(&usage(50, 50, None), 1).expect("at the limit");
        assert_eq!(stop.outcome(), BUDGET_OUTCOME);
        let line = stop.describe("claude");
        assert!(line.contains("max_tokens = 1000"), "{line}");
        assert!(line.contains("1000 tokens"), "{line}");
        assert!(line.contains("provider claude"), "{line}");
    }

    #[test]
    fn cost_and_turns_limits_name_themselves() {
        let limits = Limits {
            max_cost_usd: Some(2.0),
            max_turns_total: Some(10),
            ..Limits::default()
        };
        let cost = over_budget(
            &limits,
            &Totals {
                cost_usd: 2.5,
                ..Totals::default()
            },
        )
        .unwrap();
        assert!(cost
            .describe("p")
            .contains("max_cost_usd = $2.0000 reached ($2.5000)"));
        let turns = over_budget(
            &limits,
            &Totals {
                turns: 10,
                ..Totals::default()
            },
        )
        .unwrap();
        assert!(turns
            .describe("p")
            .contains("max_turns_total = 10 reached (10 turns)"));
        assert_eq!(
            limits.turns_left(&Totals {
                turns: 7,
                ..Totals::default()
            }),
            Some(3)
        );
        assert_eq!(
            limits.turns_left(&Totals {
                turns: 12,
                ..Totals::default()
            }),
            Some(0)
        );
    }

    #[test]
    fn turns_count_every_turn_and_never_go_down() {
        let claude = serde_json::json!({"type": "result", "num_turns": 7});
        assert_eq!(run_turns("claude", std::slice::from_ref(&claude)), 7);
        // Codex: one `turn.completed` per turn, no `num_turns`.
        let turn = serde_json::json!({"type": "turn.completed", "usage": {"input_tokens": 1}});
        let item = serde_json::json!({"type": "item.completed", "usage": {"input_tokens": 1}});
        assert_eq!(
            run_turns("codex", &[item, turn.clone(), turn.clone(), turn]),
            3
        );
        assert_eq!(run_turns("codex", &[]), 0);
        // Grok: the `grok usage` record added after the run (no num_turns)
        // does not replace a higher count the stream reported.
        let grok_stream = serde_json::json!({"text": "done", "num_turns": 9});
        let grok_usage = serde_json::json!({"source": "grok usage", "usage": {}});
        assert_eq!(run_turns("grok", &[grok_stream, grok_usage.clone()]), 9);
        // A grok run whose only usage is that record: one turn.
        assert_eq!(run_turns("grok", &[grok_usage]), 1);
        let step = serde_json::json!({"state": "DONE", "usage": {}});
        let agy_end = serde_json::json!({"status": "SUCCESS", "num_turns": 40});
        assert_eq!(run_turns("agy", &[step.clone(), step, agy_end.clone()]), 2);
        // A plain JSON agy run (no steps): its reported `num_turns`.
        assert_eq!(run_turns("agy", &[agy_end]), 40);
    }

    #[test]
    fn terminal_results_are_told_from_turn_events() {
        let result = serde_json::json!({"type": "result", "usage": {}});
        assert!(is_terminal_event("claude", &result));
        assert!(is_terminal_event(
            "agy",
            &serde_json::json!({"status": "SUCCESS"})
        ));
        assert!(!is_terminal_event(
            "agy",
            &serde_json::json!({"state": "DONE"})
        ));
        assert!(!is_terminal_event(
            "codex",
            &serde_json::json!({"type": "turn.completed"})
        ));
    }

    #[test]
    fn run_usage_is_what_atr_stores() {
        // Running totals (grok repeats them): the last event, not the sum.
        let raw = serde_json::json!({"usage": {"input_tokens": 10, "output_tokens": 12}});
        let summed = usage(20, 24, None);
        let live = run_usage("grok", &summed, &[raw.clone(), raw]);
        assert_eq!(budget_tokens(&live), 22);
        // agy: the finished steps added up.
        assert_eq!(budget_tokens(&run_usage("agy", &summed, &[])), 44);
        // opencode (#670): per-step events, added up, tokens and cost.
        let steps = [
            serde_json::json!({"type":"step_finish","part":{"cost":0.25,"tokens":{"input":100,"output":10}}}),
            serde_json::json!({"type":"step_finish","part":{"cost":0.5,"tokens":{"input":20,"output":5}}}),
        ];
        let mut summed = UsageNumbers::default();
        for s in &steps {
            summed.merge(&crate::providers::extract_usage("opencode", s));
        }
        let live = run_usage("opencode", &summed, &steps);
        assert_eq!(budget_tokens(&live), 135);
        assert!((live.cost_usd.unwrap() - 0.75).abs() < 1e-9);
        // Nothing raw yet: the sum (0).
        assert_eq!(
            budget_tokens(&run_usage("claude", &UsageNumbers::default(), &[])),
            0
        );
    }

    #[test]
    fn failure_signature_blanks_numbers_and_ids() {
        let a = failure_signature("failed", "Error: port 41237 in use (pid 900)", "");
        let b = failure_signature("failed", "error: port 41301 in use (pid 77)\nmore", "");
        assert_eq!(a, b);
        assert_eq!(a, "failed: error: port # in use (pid #)");
        let ids = failure_signature("failed", "", "noise\nrequest 9f8e7d6c5b4a3921 failed\n");
        assert_eq!(ids, "failed: request # failed");
        assert_eq!(failure_signature("stalled", "", ""), "stalled");
        assert_ne!(
            failure_signature("failed", "x", ""),
            failure_signature("run_timeout", "x", "")
        );
    }

    #[test]
    fn failure_outcomes_exclude_delivery_quota_and_stops() {
        for o in [
            "failed",
            "stalled",
            "run_timeout",
            "unavailable",
            "needs_attention",
        ] {
            assert!(is_failure_outcome(o), "{o}");
        }
        for o in [
            "success",
            "checked",
            "no_op",
            "limit",
            "auth",
            "cancelled",
            BUDGET_OUTCOME,
            LOOP_OUTCOME,
            "",
        ] {
            assert!(!is_failure_outcome(o), "{o}");
        }
    }

    fn past(sig: &str, progress: Option<&str>) -> PastRun {
        PastRun {
            signature: sig.into(),
            progress: progress.map(str::to_string),
            session: Some("grok/s1".into()),
        }
    }

    #[test]
    fn repeated_failure_signature_counting() {
        let sig = "failed: boom";
        // Third identical failure in a row with max 3.
        let earlier = [
            past(sig, None),
            past(sig, None),
            past("failed: other", None),
        ];
        let stop = loop_stop(3, sig, None, None, &earlier).expect("3 in a row");
        assert_eq!(
            stop,
            Stop::Loop {
                count: 3,
                max: 3,
                signature: sig.into(),
                no_progress: false
            }
        );
        // A success in between breaks the streak.
        let broken = [past(sig, None), past("", None), past(sig, None)];
        assert_eq!(loop_stop(3, sig, None, None, &broken), None);
        // A different failure does not count.
        assert_eq!(loop_stop(2, "failed: new", None, None, &earlier), None);
        // A run that did not fail never trips it.
        assert_eq!(loop_stop(1, "", None, None, &earlier), None);
    }

    #[test]
    fn resume_with_no_progress_and_the_same_error_is_a_loop() {
        let sig = "stalled";
        let earlier = [past(sig, Some("tree-a"))];
        let stop =
            loop_stop(5, sig, Some("tree-a"), Some("grok/s1"), &earlier).expect("no progress");
        assert!(matches!(
            stop,
            Stop::Loop {
                no_progress: true,
                count: 2,
                ..
            }
        ));
        assert!(stop.describe("grok").contains("made no progress"));
        // The tree changed: progress.
        assert_eq!(
            loop_stop(5, sig, Some("tree-b"), Some("grok/s1"), &earlier),
            None
        );
        // Not a resume (fresh session).
        assert_eq!(loop_stop(5, sig, Some("tree-a"), None, &earlier), None);
        // A resume of another session than the failed run's (a failover
        // back to an older session on another provider).
        assert_eq!(
            loop_stop(5, sig, Some("tree-a"), Some("claude/s0"), &earlier),
            None
        );
        assert_eq!(
            session_identity("grok", Some("s1")).as_deref(),
            Some("grok/s1")
        );
        assert_eq!(session_identity("grok", Some("")), None);
    }

    #[test]
    fn loop_before_start_counts_the_newest_streak() {
        let runs = [past("x", None), past("x", None), past("y", None)];
        assert!(loop_before_start(2, &runs).is_some());
        assert_eq!(loop_before_start(3, &runs), None);
        assert_eq!(loop_before_start(1, &[past("", None)]), None);
        assert_eq!(loop_before_start(1, &[]), None);
    }
}

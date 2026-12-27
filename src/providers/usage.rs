use super::*;

/// Gemini CLI `--output-format json` / `stream-json` `result` stats.
/// JSON: `stats.models[name].tokens.{prompt,candidates,cached}`.
/// stream-json: `stats.{input_tokens,output_tokens,cached}` plus optional models.
/// `prompt` includes cached tokens; store uncached input like Codex.
/// https://google-gemini.github.io/gemini-cli/docs/cli/headless.html
pub(super) fn extract_gemini_stats(value: &Value) -> Option<UsageNumbers> {
    let stats = value.get("stats")?;
    if let Some(models) = stats.get("models").and_then(|m| m.as_object()) {
        if !models.is_empty() {
            let mut input = 0u64;
            let mut output = 0u64;
            let mut cache_read = 0u64;
            for m in models.values() {
                let tokens = m.get("tokens").unwrap_or(m);
                input += grab_u64(tokens, &["prompt", "input_tokens", "input"]);
                output += grab_u64(tokens, &["candidates", "output_tokens", "output"]);
                cache_read += grab_u64(tokens, &["cached", "cache_read", "cached_tokens"]);
            }
            return Some(UsageNumbers {
                input: input.saturating_sub(cache_read),
                output,
                cache_read,
                cache_write: 0,
                cost_usd: None,
            });
        }
    }
    if stats.get("input_tokens").is_none()
        && stats.get("output_tokens").is_none()
        && stats.get("cached").is_none()
        && stats.get("total_tokens").is_none()
    {
        return None;
    }
    let input = grab_u64(stats, &["input_tokens", "input"]);
    let output = grab_u64(stats, &["output_tokens"]);
    let cache_read = grab_u64(stats, &["cached"]);
    Some(UsageNumbers {
        input: input.saturating_sub(cache_read),
        output,
        cache_read,
        cache_write: 0,
        cost_usd: None,
    })
}

/// xAI billing ticks per US dollar.
pub const GROK_TICKS_PER_USD: f64 = 10_000_000_000.0;

/// `grok usage <sid>` session object. `inputTokens` includes cache reads.
pub fn parse_grok_usage_cli(value: &Value) -> Option<UsageNumbers> {
    let session = value.get("session").unwrap_or(value);
    if session.get("inputTokens").is_none()
        && session.get("outputTokens").is_none()
        && session.get("cachedReadTokens").is_none()
    {
        return None;
    }
    let input_incl = grab_u64(session, &["inputTokens", "input_tokens"]);
    let cache_read = grab_u64(
        session,
        &[
            "cachedReadTokens",
            "cache_read_input_tokens",
            "cacheReadTokens",
        ],
    );
    let cache_write = grab_u64(
        session,
        &[
            "cacheCreationTokens",
            "cache_creation_input_tokens",
            "cacheWriteTokens",
        ],
    );
    let output = grab_u64(session, &["outputTokens", "output_tokens"]);
    // Grok Build reports cost in xAI "USD ticks": 1 USD = 10^10 ticks
    // (https://docs.x.ai/developers/cost-tracking). A plain dollar field is
    // taken as-is.
    let cost_usd = grab_f64(session, &["costUsdTicks", "cost_usd_ticks"])
        .map(|t| t / GROK_TICKS_PER_USD)
        .or_else(|| grab_f64(session, &["total_cost_usd", "cost_usd"]));
    Some(UsageNumbers {
        input: input_incl.saturating_sub(cache_read),
        output,
        cache_read,
        cache_write,
        cost_usd,
    })
}

/// The usage record atr writes after a grok run from `grok usage <sid>`.
pub fn is_grok_usage_record(value: &Value) -> bool {
    value.get("source").and_then(|v| v.as_str()) == Some("grok usage")
}

pub(super) fn grab_u64(obj: &Value, keys: &[&str]) -> u64 {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_u64() {
                return n;
            }
            if let Some(n) = v.as_i64() {
                return n.max(0) as u64;
            }
            if let Some(n) = v.as_f64() {
                return n.max(0.0) as u64;
            }
        }
    }
    0
}

pub(super) fn grab_f64(obj: &Value, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if let Some(n) = v.as_f64() {
                return Some(n);
            }
            if let Some(n) = v.as_u64() {
                return Some(n as f64);
            }
        }
    }
    None
}

pub fn extract_usage(kind: &str, value: &Value) -> UsageNumbers {
    // atr's own `grok usage` record (runner.rs) carries the CLI's camelCase
    // fields with `inputTokens` *including* cache reads. Parse it the same way
    // as the CLI output, or cache reads are dropped and input stays inclusive.
    if is_grok_usage_record(value) {
        if let Some(u) = value.get("usage").and_then(parse_grok_usage_cli) {
            return u;
        }
    }
    if let Some(u) = extract_gemini_stats(value) {
        return u;
    }
    let part_tokens = value.pointer("/part/tokens").cloned();
    let usage = value
        .get("usage")
        .cloned()
        .or(part_tokens)
        .unwrap_or_else(|| value.clone());
    let mut input = grab_u64(&usage, &["input_tokens", "inputTokens", "input"]);
    let output = grab_u64(&usage, &["output_tokens", "outputTokens", "output"]);
    let cache_obj = usage.get("cache");
    let cache_read = cache_obj
        .map(|c| grab_u64(c, &["read"]))
        .unwrap_or(0)
        .max(grab_u64(
            &usage,
            &[
                "cache_read_input_tokens",
                "cacheReadTokens",
                "cached_input_tokens",
                "cache_read_tokens",
                "cache_read",
            ],
        ));
    let cache_write = cache_obj
        .map(|c| grab_u64(c, &["write"]))
        .unwrap_or(0)
        .max(grab_u64(
            &usage,
            &[
                "cache_creation_input_tokens",
                "cacheWriteTokens",
                "cache_write_input_tokens",
                "cache_write",
            ],
        ));
    let cost = grab_f64(value, &["total_cost_usd", "cost_usd"])
        .or_else(|| {
            value
                .pointer("/part/cost")
                .and_then(|v| v.as_f64())
                .or_else(|| {
                    value
                        .pointer("/part/cost")
                        .and_then(|v| v.as_u64().map(|n| n as f64))
                })
        })
        .or_else(|| grab_f64(&usage, &["total_cost_usd", "cost_usd", "costUSD"]));
    // Codex (and spark via the Codex CLI) report OpenAI-style input that
    // already includes cached tokens (and cache_write). Store uncached so
    // totals match Claude/Grok/Cursor. Codex hit = cache_read / original
    // input (= input + cache_read after this subtract); do not add write.
    // Antigravity (`agy`) is not normalised here: its `input_tokens` already
    // leave the cache reads out (#524). Recorded runs (tests/fixtures/usage/
    // agy-*.json*): a resumed step reports `input_tokens` 2290 and
    // `cache_read_tokens` 19895 for a ~22k-token prompt, and `total_tokens`
    // is input + output. Subtracting clamped every agy run to 0 input.
    if kind == "codex" {
        input = input.saturating_sub(cache_read);
    }
    UsageNumbers {
        input,
        output,
        cache_read,
        cache_write,
        cost_usd: cost,
    }
}

/// Kinds whose usage events each carry one step's tokens and cost rather than
/// the run's running total (#670), so the run is their sum.
///
/// OpenCode `step_finish`: each step is its own model call and its event holds
/// that call's `tokens` and `cost`. Seen on a real three-step 2.x run (input
/// 7455, then 128 and 200 with the prompt read from cache) and in upstream:
/// 1.x builds the part from the AI SDK `finish-step` usage while adding its
/// cost to the message total, 2.x emits one per `session.step.ended`.
/// Every other kind (agy aside, see [`agy_run_usage`]) repeats running totals,
/// so its last usage event is the run.
pub fn usage_events_are_per_step(kind: &str) -> bool {
    kind == "opencode"
}

/// A run's usage counted the way atr stores it, from the runner's summed
/// usage events and the raw events: the sum for per-step kinds
/// ([`usage_events_are_per_step`]), else the last event. `None` when there is
/// no raw event. agy is decided by [`agy_run_usage`] instead.
pub fn events_run_usage(kind: &str, summed: &UsageNumbers, raw: &[Value]) -> Option<UsageNumbers> {
    let last = raw.last()?;
    Some(if usage_events_are_per_step(kind) {
        summed.clone()
    } else {
        extract_usage(kind, last)
    })
}

/// The raw record stored with [`events_run_usage`]'s numbers: the last event
/// for running-total kinds; for per-step kinds the summed numbers (so
/// re-reading it with `extract_usage` gives the same columns), the step count
/// and the last event.
pub fn events_usage_record(kind: &str, u: &UsageNumbers, raw: &[Value]) -> Value {
    let last = raw.last().cloned().unwrap_or(Value::Null);
    if !usage_events_are_per_step(kind) {
        return last;
    }
    let mut record = serde_json::json!({
        "source": format!("{kind} steps"),
        "steps": raw.len(),
        "usage": {
            "input_tokens": u.input,
            "output_tokens": u.output,
        },
        "last": last,
    });
    // Cache columns only when a step reported them: a present key counts as
    // "reported" for the cache classifier, so a run with none stays unknown.
    let none = UsageNumbers::default();
    if raw
        .iter()
        .any(|r| crate::cache_miss::usage_has_cache_numbers(&none, Some(r)))
    {
        record["usage"]["cache_read"] = u.cache_read.into();
        record["usage"]["cache_write"] = u.cache_write.into();
    }
    if let Some(cost) = u.cost_usd {
        record["total_cost_usd"] = cost.into();
    }
    record
}

/// A raw agy event that is one step (a model call), not the terminal result.
fn is_agy_step(v: &Value) -> bool {
    v.get("step_type").is_some() || v.get("step_index").is_some()
}

/// What to store for one agy run (#524), from the runner's summed usage and
/// the raw usage events, as (numbers, raw record). The record's `usage` is the
/// stored numbers, so re-reading it with `extract_usage("agy", ..)` gives the
/// same columns.
///
/// - Finished steps were seen: their sum is the run.
/// - No step, only the final result (an older CLI, a run that failed before
///   its first finished step, or `--output-format json`): its usage is the
///   conversation's running total, which is this run only when the
///   conversation has one turn: `num_turns` 1, or, when the field is
///   missing, a run that started a new conversation (`sent_session` false:
///   no `--conversation` id was passed).
/// - Otherwise `None`: the run's tokens are not known. It gets no usage row,
///   so it is `unknown` for the cache classifier and left out of hit rates
///   instead of counting as a measured run with zero tokens.
///
/// agy's `thinking_tokens` are part of `output_tokens` (every recorded step
/// and result has `total_tokens` = input + output), so the stored output
/// already counts them.
pub fn agy_run_usage(
    summed: &UsageNumbers,
    usage_raw: &[Value],
    sent_session: bool,
) -> Option<(UsageNumbers, Value)> {
    let steps = usage_raw.iter().any(is_agy_step);
    let terminal = usage_raw
        .iter()
        .rev()
        .find(|v| !is_agy_step(v) && v.get("usage").is_some_and(|u| u.is_object()));
    if steps || terminal.is_none() {
        if !steps && *summed == UsageNumbers::default() {
            return None;
        }
        let mut record = serde_json::json!({
            "source": "agy steps",
            "usage": {
                "input_tokens": summed.input,
                "output_tokens": summed.output,
                "cache_read_tokens": summed.cache_read,
            },
        });
        if let Some(t) = terminal {
            record["result"] = t.clone();
        }
        return Some((summed.clone(), record));
    }
    let terminal = terminal?;
    let one_turn = match terminal.get("num_turns").and_then(|v| v.as_u64()) {
        Some(turns) => turns <= 1,
        None => !sent_session,
    };
    if !one_turn {
        return None;
    }
    Some((extract_usage("agy", terminal), terminal.clone()))
}

/// Cache-hit ratio. `input` is uncached for every kind (Codex is normalized
/// at extract; agy reports it uncached, so agy hit = cache_read / (input +
/// cache_read) with no cache_write). Claude-style: cache_read / (input +
/// cache_read + cache_write).
/// Codex-kind: cache_write is already inside the original input, so
/// hit = cache_read / (input + cache_read).
pub fn cache_hit_ratio(kind: &str, u: &UsageNumbers) -> Option<f64> {
    let mut den = u.input.saturating_add(u.cache_read);
    if kind != "codex" {
        den = den.saturating_add(u.cache_write);
    }
    if den == 0 {
        return None;
    }
    Some(u.cache_read as f64 / den as f64)
}

pub fn hit_ratio_from_sums(
    kind: &str,
    input: i64,
    cache_read: i64,
    cache_write: i64,
) -> Option<f64> {
    cache_hit_ratio(
        kind,
        &UsageNumbers {
            input: input.max(0) as u64,
            output: 0,
            cache_read: cache_read.max(0) as u64,
            cache_write: cache_write.max(0) as u64,
            cost_usd: None,
        },
    )
}

mod cmd;
mod errors;
mod parse;
mod usage;
mod version;

#[cfg(test)]
pub(crate) mod tests;

use crate::config::Provider;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

#[cfg(test)]
use cmd::grok_rules_arg_limit;
pub use cmd::{
    apply_dir_confinement, build_command, build_command_opts, claude_supports_exclude_dynamic,
    has_system_prompt_slot, opencode_config_content, opencode_major, parse_opencode_major,
    CommandSpec, CLAUDE_EXCLUDE_DYNAMIC, CODEX_INSTRUCTIONS_KEY, OPENCODE_V2_DENY,
};
#[cfg(test)]
pub use cmd::{fake_claude_exclude_dynamic, FakeClaudeHelp};
pub use errors::{classify_error_value, looks_like_keychain_lock, stderr_quota_line};
#[cfg(test)]
pub use parse::sum_blob_usage;
pub use parse::{parse_blob, parse_line, parse_value, session_id, supports_resume};
use parse::{type_is, value_to_string};
pub use usage::{
    agy_run_usage, cache_hit_ratio, events_run_usage, events_usage_record, extract_usage,
    hit_ratio_from_sums, is_grok_usage_record, parse_grok_usage_cli, usage_events_are_per_step,
    GROK_TICKS_PER_USD,
};
pub use version::{
    check_version, recorded_version, versions_path, warn_versions, warn_versions_recorded,
    VersionCheck,
};

/// The provider name atr records on its own marker runs (a `task_timeout` or
/// `arm_unavailable` record for a task with no provider yet). No provider CLI
/// ran, so usage views leave these out (#527).
pub const INTERNAL_PROVIDER: &str = "atr";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageNumbers {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost_usd: Option<f64>,
}

/// Subscription CLIs with no dollar figure are `plan`; a reported estimate is `est`.
pub fn usage_cost_kind(cost_usd: Option<f64>) -> &'static str {
    if cost_usd.is_some() {
        "est"
    } else {
        "plan"
    }
}

impl UsageNumbers {
    pub fn merge(&mut self, other: &UsageNumbers) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.cost_usd = match (self.cost_usd, other.cost_usd) {
            (Some(a), Some(b)) => Some(a + b),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ParsedEvent {
    Heartbeat,
    Session(String),
    Usage {
        usage: UsageNumbers,
        raw: Value,
        result_text: Option<String>,
        is_error: bool,
    },
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    Limit,
    Auth,
    Server,
    Unavailable,
    Other,
}

/// UUID v4 for CLIs that accept `--session-id` on a brand-new session.
pub fn new_session_uuid() -> String {
    let mut b = [0u8; 16];
    fill_random(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14],
        b[15]
    )
}

pub(super) fn fill_random(buf: &mut [u8]) {
    use ring::rand::SecureRandom;
    if ring::rand::SystemRandom::new().fill(buf).is_ok() {
        return;
    }
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= ((t >> ((i % 8) * 8)) & 0xff) as u8 ^ (i as u8).wrapping_mul(31);
    }
}

/// Claude can exit 0 with subtype=success and still say the work is
/// unfinished, or stop because a tool was denied. Those must not be success.
///
/// A non-empty `permission_denials` list on an otherwise finished successful
/// turn is not enough. Claude keeps denials from earlier in the session on
/// later `result` events (and on the final result) after the agent has
/// recovered and completed the work. Failing the run on that list requeues
/// the task; if the per-task wall clock has already elapsed, the requeue is
/// recorded as `task_timeout` even though the CLI exited 0.
pub fn result_needs_attention(value: &Value) -> bool {
    let stop = value
        .get("stop_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if stop.eq_ignore_ascii_case("permission_denied")
        || stop.eq_ignore_ascii_case("tool_denied")
        || stop.eq_ignore_ascii_case("unfinished")
    {
        return true;
    }
    let result = value
        .get("result")
        .or_else(|| value.get("text"))
        .map(value_to_string)
        .unwrap_or_default();
    let r = result.to_ascii_lowercase();
    if r.contains("permission den")
        || r.contains("don't have permission")
        || r.contains("do not have permission")
        || r.contains("wasn't able to finish")
        || r.contains("was not able to finish")
        || r.contains("unable to finish")
        || r.contains("couldn't complete")
        || r.contains("could not complete")
        || r.contains("not able to complete")
        || r.contains("work is not finished")
        || r.contains("i was blocked")
        || r.contains("blocked from")
    {
        return true;
    }
    let denied = value
        .get("permission_denials")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| !arr.is_empty());
    if !denied {
        return false;
    }
    // Recovered denial: the turn finished and the text does not say it was blocked.
    let subtype = value.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
    let is_error = value
        .get("is_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let finished = !is_error
        && (subtype == "success" || subtype.is_empty())
        && (stop.is_empty() || stop.eq_ignore_ascii_case("end_turn"))
        && !result.trim().is_empty();
    !finished
}

pub fn is_error_event(value: &Value) -> bool {
    value
        .get("is_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || type_is(value, "turn.failed")
        || type_is(value, "error")
}

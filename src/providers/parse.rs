use super::*;

pub fn parse_line(kind: &str, line: &str) -> Option<ParsedEvent> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    parse_value(kind, &value)
}

pub fn parse_blob(kind: &str, text: &str) -> Vec<ParsedEvent> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(ev) = parse_line(kind, line) {
            out.push(ev);
        }
    }
    if out.iter().any(|e| matches!(e, ParsedEvent::Usage { .. })) {
        return out;
    }
    if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
        if let Some(ev) = parse_value(kind, &value) {
            out.push(ev);
        }
    }
    out
}

/// A run's tokens from its stdout, added up the way the runner does
/// (`runner::apply_event` merges every `Usage` event). Tests only.
#[cfg(test)]
pub fn sum_blob_usage(kind: &str, text: &str) -> UsageNumbers {
    let mut total = UsageNumbers::default();
    for ev in parse_blob(kind, text) {
        if let ParsedEvent::Usage { usage, .. } = ev {
            total.merge(&usage);
        }
    }
    total
}

pub fn parse_value(kind: &str, value: &Value) -> Option<ParsedEvent> {
    if kind == "agy" {
        if let Some(ev) = parse_agy_event(value) {
            return Some(ev);
        }
    }
    if let Some(id) = session_id(value) {
        if looks_like_usage(value) || is_error_event(value) || type_is(value, "error") {
            // fall through; session is also applied by the caller
        } else {
            return Some(ParsedEvent::Session(id));
        }
    }

    if type_is(value, "turn.failed") || type_is(value, "error") {
        let msg = value
            .pointer("/error/data/message")
            .or_else(|| value.pointer("/error/message"))
            .or_else(|| value.get("error"))
            .or_else(|| value.get("message"))
            .or_else(|| value.get("result"))
            .map(value_to_string)
            .unwrap_or_else(|| value.to_string());
        return Some(ParsedEvent::Failed(msg));
    }

    if let Some(err) = value.get("error") {
        if err.is_object() && !looks_like_usage(value) && !type_is(value, "result") {
            let msg = err
                .get("message")
                .map(value_to_string)
                .unwrap_or_else(|| value_to_string(err));
            return Some(ParsedEvent::Failed(msg));
        }
    }

    let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if matches!(
        ty,
        "text"
            | "thought"
            | "tool_call"
            | "tool_call_update"
            | "end"
            | "SubagentCompleted"
            | "subagent_completed"
            | "message"
            | "tool_use"
            | "tool_result"
            | "init"
    ) {
        if looks_like_usage(value) {
            // fall through
        } else if session_id(value).is_some() {
            return Some(ParsedEvent::Session(session_id(value).unwrap()));
        } else {
            return Some(ParsedEvent::Heartbeat);
        }
    }

    if looks_like_usage(value) {
        let usage = extract_usage(kind, value);
        let is_error = value
            .get("is_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || type_is(value, "result")
                && value.get("subtype").and_then(|v| v.as_str()) == Some("error")
            || value.get("status").and_then(|v| v.as_str()) == Some("error")
            || value.get("error").is_some_and(|e| e.is_object())
            || result_needs_attention(value);
        let result_text = value
            .get("result")
            .or_else(|| value.get("text"))
            .or_else(|| value.get("response"))
            .map(value_to_string);
        return Some(ParsedEvent::Usage {
            usage,
            raw: value.clone(),
            result_text,
            is_error,
        });
    }

    if session_id(value).is_some() && type_is(value, "thread.started") {
        return Some(ParsedEvent::Session(session_id(value).unwrap()));
    }

    if value.is_object() {
        return Some(ParsedEvent::Heartbeat);
    }
    None
}

/// Antigravity stream-json: `event` is `init`, `step_update`, or `result`.
/// https://antigravity.google/docs/cli/headless
///
/// Tokens come from the finished `step_update`s, one per model call; the
/// runner adds them up for the run. The terminal `result.usage` is not used
/// here: it is the running total of the whole conversation, so after a
/// resume (`--conversation`) it also holds every earlier run (#524,
/// `tests/fixtures/usage/agy-resume.jsonl`: step input 2290, result input
/// 24242 = the first run's 21952 + 2290). The plain `--output-format json`
/// object has no `event` key and goes through the generic path, which reads
/// its `usage` (right for a new conversation, the conversation total on a
/// resume; atr runs agy with stream-json unless `args` say otherwise).
pub(super) fn parse_agy_event(value: &Value) -> Option<ParsedEvent> {
    let event = value.get("event").and_then(|v| v.as_str())?;
    match event {
        "init" => Some(match session_id(value) {
            Some(id) => ParsedEvent::Session(id),
            None => ParsedEvent::Heartbeat,
        }),
        "step_update" => Some(
            value
                .get("step_update")
                .and_then(agy_step_usage)
                .unwrap_or(ParsedEvent::Heartbeat),
        ),
        "user" => Some(ParsedEvent::Heartbeat),
        "result" => {
            let inner = value.get("result").unwrap_or(value);
            Some(agy_terminal(inner))
        }
        _ => None,
    }
}

/// Usage of one finished agy step (a model call). Only an explicit `DONE`
/// counts: an `ACTIVE` step (or one with no `state`) may be followed by its
/// `DONE` update, so a step is added once.
pub(super) fn agy_step_usage(step: &Value) -> Option<ParsedEvent> {
    step.get("usage").filter(|u| u.is_object())?;
    let state = step.get("state").and_then(|v| v.as_str())?;
    if !state.eq_ignore_ascii_case("DONE") {
        return None;
    }
    Some(ParsedEvent::Usage {
        usage: extract_usage("agy", step),
        raw: step.clone(),
        result_text: None,
        is_error: false,
    })
}

/// The stream-json `result` event: status, response text and errors. Its
/// usage is the conversation total, so it adds no tokens (the finished steps
/// already carry this run's); the raw object keeps it for the record.
pub(super) fn agy_terminal(value: &Value) -> ParsedEvent {
    let status = value
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("SUCCESS");
    let failed = !status.eq_ignore_ascii_case("SUCCESS");
    if failed && value.get("usage").is_none() {
        let msg = value
            .get("error")
            .map(value_to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| status.to_string());
        return ParsedEvent::Failed(msg);
    }
    let result_text = value
        .get("response")
        .or_else(|| value.get("error"))
        .map(value_to_string);
    ParsedEvent::Usage {
        usage: UsageNumbers::default(),
        raw: value.clone(),
        result_text,
        is_error: failed || value.get("error").is_some_and(|e| !e.is_null()),
    }
}

pub(super) fn type_is(value: &Value, want: &str) -> bool {
    value.get("type").and_then(|v| v.as_str()) == Some(want)
}

pub(super) fn looks_like_usage(value: &Value) -> bool {
    value.get("usage").is_some()
        || value.get("total_cost_usd").is_some()
        || type_is(value, "turn.completed")
        || type_is(value, "result")
        || type_is(value, "step_finish")
        || type_is(value, "usage")
        || value.pointer("/part/tokens").is_some()
        || looks_like_gemini_stats(value)
}

pub(super) fn looks_like_gemini_stats(value: &Value) -> bool {
    let Some(stats) = value.get("stats") else {
        return false;
    };
    stats.get("models").is_some()
        || stats.get("input_tokens").is_some()
        || stats.get("tokens").is_some()
        || stats.get("total_tokens").is_some()
}

/// Whether atr can resume a stored session for this provider (resume flag,
/// or a CLI with a built-in resume subcommand).
pub fn supports_resume(p: &Provider) -> bool {
    matches!(p.kind.as_str(), "codex" | "opencode") || !p.resume_flag.is_empty()
}

pub fn session_id(value: &Value) -> Option<String> {
    for key in [
        "session_id",
        "sessionId",
        "sessionID",
        "thread_id",
        "threadId",
        "chatId",
        "chat_id",
        "conversation_id",
    ] {
        if let Some(s) = value.get(key).and_then(|v| v.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    if let Some(part) = value.get("part") {
        if let Some(id) = session_id(part) {
            return Some(id);
        }
    }
    None
}

pub(super) fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

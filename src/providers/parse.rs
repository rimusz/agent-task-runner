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
/// Per-step usage is not stored (the terminal `result.usage` is the turn total).
/// https://antigravity.google/docs/cli/headless
pub(super) fn parse_agy_event(value: &Value) -> Option<ParsedEvent> {
    let event = value.get("event").and_then(|v| v.as_str())?;
    match event {
        "init" => Some(match session_id(value) {
            Some(id) => ParsedEvent::Session(id),
            None => ParsedEvent::Heartbeat,
        }),
        "step_update" | "user" => Some(ParsedEvent::Heartbeat),
        "result" => {
            let inner = value.get("result").unwrap_or(value);
            Some(agy_terminal(inner))
        }
        _ => None,
    }
}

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
    let usage = extract_usage("agy", value);
    let result_text = value
        .get("response")
        .or_else(|| value.get("error"))
        .map(value_to_string);
    ParsedEvent::Usage {
        usage,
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

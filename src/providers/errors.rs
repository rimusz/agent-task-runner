use super::*;

/// Classify only from a structured error/result event. Never scan free-text
/// stdout of a successful run — a Grok transcript that mentions "429" or
/// "quota" must not trigger a cooldown.
pub fn classify_error_value(value: &Value) -> Option<ErrorClass> {
    let is_err = is_error_event(value)
        || type_is(value, "error")
        || value.get("subtype").and_then(|v| v.as_str()) == Some("error");
    let error = value.get("error");
    if !is_err && error.is_none() {
        return None;
    }
    let code = error
        .and_then(|e| {
            e.get("code")
                .or_else(|| e.get("status"))
                .or_else(|| e.get("statusCode"))
                .or_else(|| e.pointer("/data/statusCode"))
        })
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_u64().map(|n| n as i64))
                .or_else(|| v.as_str()?.parse().ok())
        });
    let kind = error
        .and_then(|e| e.get("type").or_else(|| e.get("code")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let msg = if is_err {
        value
            .pointer("/error/data/message")
            .or_else(|| value.pointer("/error/message"))
            .or_else(|| value.get("result"))
            .or_else(|| value.get("message"))
            .map(value_to_string)
            .unwrap_or_default()
    } else {
        error
            .and_then(|e| e.get("message"))
            .or_else(|| error.and_then(|e| e.pointer("/data/message")))
            .map(value_to_string)
            .unwrap_or_default()
    };
    classify_structured_fields(code, kind, &msg)
}

pub(super) fn classify_structured_fields(
    code: Option<i64>,
    kind: &str,
    message: &str,
) -> Option<ErrorClass> {
    let kind_l = kind.to_ascii_lowercase().replace(['_', '-'], "");
    let msg = message.to_ascii_lowercase();
    if kind_l.contains("globalratelimit") {
        return Some(ErrorClass::Unavailable);
    }
    if code == Some(429)
        || kind_l.contains("ratelimited")
        || kind_l.contains("usagelimitreached")
        || kind_l.contains("usagepoolexhausted")
        || (kind_l.contains("rate") && kind_l.contains("limit") && !kind_l.contains("global"))
        || kind_l.contains("quota")
        || msg.contains("rate limit")
        || msg.contains("too many requests")
        || msg.contains("usage limit")
        || msg.contains("hit your limit")
        || msg.contains("out of extra usage")
        || (msg.contains("quota") && (msg.contains("exceed") || msg.contains("limit")))
        || msg.contains("turn limit")
        || msg.contains("maximum session turns")
        || msg.contains("session turns exceeded")
    {
        return Some(ErrorClass::Limit);
    }
    if code == Some(401)
        || code == Some(403)
        || kind_l.contains("auth")
        || kind_l.contains("unauthorized")
        || msg.contains("unauthorized")
        || msg.contains("not logged in")
        || msg.contains("authentication")
        || msg.contains("auth failed")
        || msg.contains("forbidden")
        || msg.contains("invalid api key")
        || msg.contains("missing api key")
        || msg.contains("no api key")
        || msg.contains("not authenticated")
    {
        return Some(ErrorClass::Auth);
    }
    if kind_l.contains("serviceunavailable")
        || kind_l.contains("networkerror")
        || matches!(code, Some(504 | 529))
        || msg.contains("connection reset")
        || msg.contains("connection refused")
        || msg.contains("name or service not known")
        || msg.contains("no such host")
        || msg.contains("nodename nor servname")
        || msg.contains("dns")
        || msg.contains("network is unreachable")
        || msg.contains("overloaded")
        || msg.contains("networkerror")
        || msg.contains("serviceunavailable")
    {
        return Some(ErrorClass::Unavailable);
    }
    if msg.contains("timed out") || msg.contains("timeout") || kind_l.contains("timeout") {
        return Some(ErrorClass::Unavailable);
    }
    if matches!(code, Some(500 | 502 | 503))
        || kind_l.contains("server")
        || msg.contains("internal server error")
        || msg.contains("service unavailable")
    {
        return Some(ErrorClass::Server);
    }
    None
}

/// The quota line of a failed CLI's stderr, when it printed one as an error
/// (#361). agy has no structured error for it: it prints
/// `error: Individual quota reached. Please upgrade your subscription to
/// increase your limits. Resets in 1h27m34s.` and exits 3, with nothing on
/// stdout. Only a line that starts with `error` and says the quota was
/// reached, exceeded or exhausted (those words next to each other) counts;
/// the caller reads it only for a CLI that exited non-zero without a
/// structured error event.
pub fn stderr_quota_line(stderr: &str) -> Option<&str> {
    const PHRASES: &[&str] = &[
        "quota reached",
        "quota exceeded",
        "quota exhausted",
        "exceeded your quota",
        "exceeded quota",
    ];
    stderr.lines().map(str::trim).find(|line| {
        let l = line.to_ascii_lowercase();
        l.starts_with("error") && PHRASES.iter().any(|p| l.contains(p))
    })
}

pub fn looks_like_keychain_lock(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    if t.contains("user interaction is not allowed") {
        return true;
    }
    t.contains("keychain")
        && (t.contains("lock")
            || t.contains("denied")
            || t.contains("unable")
            || t.contains("could not")
            || t.contains("cannot")
            || t.contains("ssh")
            || t.contains("login"))
}

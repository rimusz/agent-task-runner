//! Which atr release each host runs, against the hub's (#418).
//!
//! One rule for every front end: the hub dashboard (`/hub.json` `versions`
//! and the page), the hub's `/status` `hub_versions` and the `hub versions:`
//! line of `atr status`, and Telegram/Slack `/hosts`. A host is "on" the
//! hub's release when the release numbers match (a build note such as
//! `0.1.82 (abc1234)` does not count); a host that never said its version is
//! "unknown", not "behind".

use crate::hub::dash::{version_skew, Skew};
use serde_json::{json, Value};

/// `0.1.82` from `0.1.82 (abc1234)`; empty for an empty version.
pub fn short(v: &str) -> &str {
    v.split_whitespace().next().unwrap_or("")
}

/// How one host stands to the hub, in words: `atr 0.1.82`,
/// `atr 0.1.81 (behind the hub)`, `atr 0.1.83 (ahead of the hub)`,
/// `atr dev (not the hub's 0.1.82)` or `atr version unknown`.
pub fn label(version: &str, hub: &str) -> String {
    let v = short(version);
    if v.is_empty() {
        return "atr version unknown".into();
    }
    match (on_hub(version, hub), version_skew(version, hub)) {
        (true, _) => format!("atr {v}"),
        (false, Some(k)) => format!("atr {v} ({})", k.of_hub()),
        (false, None) => format!("atr {v} (not the hub's {})", short(hub)),
    }
}

/// The host runs the hub's release: the same `major.minor.patch` by the
/// parser behind/ahead uses (so `0.1.82+git`, `V0.1.82` and a build note all
/// count); a release that does not parse must match the hub's word for word.
pub fn on_hub(version: &str, hub: &str) -> bool {
    match (
        crate::hub::dash::parse_semver(version),
        crate::hub::dash::parse_semver(hub),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => {
            let v = short(version);
            !v.is_empty() && v == short(hub)
        }
    }
}

/// The summary of every host against the hub's release: `all hosts on
/// 0.1.82`, or `1 host not on 0.1.82` / `3 hosts not on 0.1.82`, with
/// `· 1 unknown` when some host never said its version. `hosts` is
/// `(name, version)`; `off` and `unknown` list the hosts that need a look.
pub fn summary(hub: &str, hosts: &[(String, String)]) -> Value {
    let hub_s = short(hub);
    let mut list = Vec::new();
    let mut off = Vec::new();
    let mut unknown = Vec::new();
    for (name, version) in hosts {
        let known = !short(version).is_empty();
        let on = on_hub(version, hub);
        let skew = version_skew(version, hub).map(Skew::word);
        let row = json!({
            "name": name,
            "version": short(version),
            "on_hub": on,
            "skew": skew,
            "label": label(version, hub),
        });
        if !known {
            unknown.push(row.clone());
        } else if !on {
            off.push(row.clone());
        }
        list.push(row);
    }
    let mut text = match off.len() {
        0 => format!("all hosts on {hub_s}"),
        1 => format!("1 host not on {hub_s}"),
        n => format!("{n} hosts not on {hub_s}"),
    };
    if !unknown.is_empty() {
        text.push_str(&format!(" · {} unknown", unknown.len()));
    }
    json!({
        "hub": hub_s,
        "text": text,
        "all_on": off.is_empty() && unknown.is_empty(),
        "hosts": list,
        "off": off,
        "unknown": unknown,
    })
}

/// The hosts that need a look, as `name atr 0.1.81 (behind the hub)`.
pub fn off_list(v: &Value) -> Vec<String> {
    ["off", "unknown"]
        .iter()
        .flat_map(|k| {
            v.get(*k)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .map(|h| {
            format!(
                "{} {}",
                h.get("name").and_then(Value::as_str).unwrap_or("?"),
                h.get("label").and_then(Value::as_str).unwrap_or("")
            )
        })
        .collect()
}

/// `atr status`: `hub versions: all hosts on 0.1.82`, or
/// `hub versions: 1 host not on 0.1.82: host-a atr 0.1.81 (behind the hub)`,
/// or `hub versions: unknown (why)` when the running hub could not be read.
/// Nothing for a summary that is missing.
pub fn status_line(v: &Value) -> Option<String> {
    if let Some(why) = v.get("unread").and_then(Value::as_str) {
        return Some(format!("hub versions: unknown ({why})"));
    }
    let text = v.get("text").and_then(Value::as_str)?;
    let off = off_list(v);
    Some(if off.is_empty() {
        format!("hub versions: {text}")
    } else {
        format!("hub versions: {text}: {}", off.join(", "))
    })
}

/// Telegram/Slack `/hosts` lines (plain text, the caller escapes): on a hub
/// the summary and the hosts that need a look; elsewhere this host's
/// release and the hub's, when this host knows it (`hub_report.hub_version`).
pub fn hosts_lines(summary: Option<&Value>, own: &str, hub: &str) -> Vec<String> {
    if let Some(v) = summary {
        let text = v.get("text").and_then(Value::as_str).unwrap_or("");
        let mut out = vec![format!(
            "Versions: hub atr {} · {text}",
            v.get("hub").and_then(Value::as_str).unwrap_or("")
        )];
        out.extend(off_list(v).into_iter().map(|l| format!("   {l}")));
        return out;
    }
    if short(hub).is_empty() {
        return vec![format!("This host: atr {}", short(own))];
    }
    vec![format!(
        "This host: {} · hub atr {}",
        label(own, hub),
        short(hub)
    )]
}

#[cfg(test)]
mod tests;

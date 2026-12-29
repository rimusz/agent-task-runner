//! Driver review: approve a worker diff or send comments back.

use crate::config::Provider;
use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;

pub const REVIEW_SCHEMA: &str = r#"{"type":"object","properties":{"verdict":{"type":"string","enum":["approve","request_changes"]},"comments":{"type":"string"}},"required":["verdict"]}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Approve,
    RequestChanges(String),
}

#[derive(Debug, Clone, Deserialize)]
struct RawVerdict {
    verdict: String,
    #[serde(default)]
    comments: String,
}

/// Fixed instructions and schema first, then the task key and the diff, so
/// the leading bytes are the same for every review (prompt cache, #629).
pub const REVIEW_INSTRUCTIONS: &str = "/review\n\
Review the worker's changes for the task named below.\n\
Approve only if the change is complete and correct.\n\
If you request changes, comments must tell the worker what to fix.\n\
Return JSON matching this schema:\n";

pub fn review_prompt(key: &str, diff: &str) -> String {
    format!("{REVIEW_INSTRUCTIONS}{REVIEW_SCHEMA}\n\nTask: `{key}`\n\nDiff:\n```\n{diff}\n```")
}

pub fn apply_review_args(p: &mut Provider, max_turns: u32) {
    p.plugin = false;
    p.extra_args.extend([
        "--max-turns".into(),
        max_turns.max(15).to_string(),
        "--output-format".into(),
        "json".into(),
        "--json-schema".into(),
        REVIEW_SCHEMA.into(),
    ]);
}

pub fn parse_verdict(text: &str) -> Result<Verdict> {
    let v = crate::plan::first_json_value(text).or_else(|_| first_json(text))?;
    if let Some(verdict) = from_value(&v) {
        return Ok(verdict);
    }
    for key in ["structuredOutput", "structured_output", "result"] {
        if let Some(inner) = v.get(key) {
            // A string holding the review JSON first: `from_value` reads any
            // string as a bare verdict word, so `"{\"verdict\":\"approve\"}"`
            // would be a request for changes with no comments.
            if let Some(s) = inner.as_str() {
                if let Ok(inner) = first_json(s) {
                    if let Some(verdict) = from_value(&inner) {
                        return Ok(verdict);
                    }
                }
            }
            if let Some(verdict) = from_value(inner) {
                return Ok(verdict);
            }
        }
    }
    anyhow::bail!("review result was not approve/request_changes")
}

/// Whether `text` is a built-in review's answer: JSON with one of the
/// schema's two verdicts. Stricter than [`parse_verdict`], which reads any
/// answer of a run already known to be a review.
pub fn is_answer(text: &str) -> bool {
    let named = |v: &Value| {
        let word = v.get("verdict").and_then(Value::as_str);
        matches!(word, Some("approve" | "request_changes"))
    };
    crate::plan::first_json_value(text).is_ok_and(|v| {
        named(&v)
            || ["structuredOutput", "structured_output"]
                .iter()
                .any(|k| v.get(k).is_some_and(named))
    })
}

fn from_value(v: &Value) -> Option<Verdict> {
    if let Ok(raw) = serde_json::from_value::<RawVerdict>(v.clone()) {
        return Some(normalize(&raw.verdict, &raw.comments));
    }
    if let Some(s) = v.as_str() {
        return Some(normalize(s, ""));
    }
    None
}

fn normalize(verdict: &str, comments: &str) -> Verdict {
    let v = verdict.trim().to_ascii_lowercase().replace('-', "_");
    if matches!(v.as_str(), "approve" | "approved" | "lgtm" | "ok") {
        Verdict::Approve
    } else {
        Verdict::RequestChanges(comments.trim().to_string())
    }
}

fn first_json(text: &str) -> Result<Value> {
    let t = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Ok(v);
    }
    if let Some(block) = crate::plan::fenced_json(t) {
        if let Ok(v) = serde_json::from_str::<Value>(block) {
            return Ok(v);
        }
    }
    anyhow::bail!("no JSON object in review output")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_approve_and_changes() {
        assert_eq!(
            parse_verdict(r#"{"verdict":"approve"}"#).unwrap(),
            Verdict::Approve
        );
        match parse_verdict(
            "```json\n{\"verdict\":\"request_changes\",\"comments\":\"fix tests\"}\n```",
        )
        .unwrap()
        {
            Verdict::RequestChanges(c) => assert!(c.contains("fix tests")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn only_the_schema_s_verdicts_are_a_review_answer() {
        assert!(is_answer(r#"{"verdict":"approve"}"#));
        assert!(is_answer(
            "```json\n{\"verdict\":\"request_changes\",\"comments\":\"x\"}\n```"
        ));
        assert!(is_answer(r#"{"structuredOutput":{"verdict":"approve"}}"#));
        for text in [
            r#"{"result":"No simulator available"}"#,
            r#"{"verdict":"FLAKY"}"#,
            "VERDICT: approve",
            "",
        ] {
            assert!(!is_answer(text), "{text}");
        }
    }

    #[test]
    fn review_prompt_starts_with_the_same_bytes_for_every_task() {
        let a = review_prompt("repo-1", "diff a");
        let b = review_prompt("other-22", "diff b\nmore");
        let fixed = format!("{REVIEW_INSTRUCTIONS}{REVIEW_SCHEMA}\n");
        assert!(a.starts_with(&fixed) && b.starts_with(&fixed));
        assert!(a.starts_with("/review\n"));
        assert!(!fixed.contains("repo-1"));
        let ka = a.find("repo-1").unwrap();
        assert!(ka > a.find(REVIEW_SCHEMA).unwrap());
        assert!(ka < a.find("diff a").unwrap());
    }

    #[test]
    fn review_json_in_a_result_string() {
        let raw = r#"{"type":"result","result":"{\"verdict\":\"approve\"}"}"#;
        assert_eq!(parse_verdict(raw).unwrap(), Verdict::Approve);
        let raw = r#"{"type":"result","result":"```json\n{\"verdict\":\"request_changes\",\"comments\":\"add a test\"}\n```"}"#;
        assert_eq!(
            parse_verdict(raw).unwrap(),
            Verdict::RequestChanges("add a test".into())
        );
        // A bare word still counts.
        let raw = r#"{"type":"result","result":"LGTM"}"#;
        assert_eq!(parse_verdict(raw).unwrap(), Verdict::Approve);
    }

    #[test]
    fn grok_structured_output() {
        let raw = r#"{"structuredOutput":{"verdict":"approve","comments":""},"sessionId":"s"}"#;
        assert_eq!(parse_verdict(raw).unwrap(), Verdict::Approve);
    }
}

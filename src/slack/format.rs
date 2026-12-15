//! Slack formatting & Block Kit conversion from shared `telegram::Outgoing`.

use super::{sanitize_full, SlackOutgoing};
use serde_json::{json, Value};

const SLACK_SECTION_LIMIT: usize = 2900;
const SLACK_BUTTON_LABEL_LIMIT: usize = 75;

/// Decode Slack's 3 standard incoming message entities (`&amp;`, `&lt;`, `&gt;`).
pub fn unescape_slack_text(raw: &str) -> String {
    raw.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Split long text into chunks under `limit`, keeping Markdown code fences balanced.
pub fn split_slack_text(text: &str, limit: usize) -> Vec<String> {
    crate::telegram_health::split_markdown(text, limit)
}

/// Convert Telegram `HTML_MARK` text into clean Slack mrkdwn. Plain text passes through.
pub fn telegram_html_to_slack_mrkdwn(input: &str) -> String {
    let Some(html) = input.strip_prefix(crate::telegram::HTML_MARK) else {
        return input.to_string();
    };
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    let mut in_pre = false;
    // Where the open blockquote's text starts in `out` (#526).
    let mut quote_start: Option<usize> = None;
    while !rest.is_empty() {
        if let Some(pos) = rest.find('<') {
            if pos > 0 {
                out.push_str(&decode_html_entities(&rest[..pos]));
            }
            let after_lt = &rest[pos + 1..];
            let Some(end) = after_lt.find('>') else {
                out.push_str(&decode_html_entities(&rest[pos..]));
                break;
            };
            let tag = &after_lt[..end];
            rest = &after_lt[end + 1..];
            let lower = tag.trim().to_ascii_lowercase();
            if lower == "b" || lower == "/b" || lower == "strong" || lower == "/strong" {
                out.push('*');
            } else if lower == "i" || lower == "/i" || lower == "em" || lower == "/em" {
                out.push('_');
            } else if matches!(
                lower.as_str(),
                "s" | "/s" | "strike" | "/strike" | "del" | "/del"
            ) {
                out.push('~');
            } else if lower == "pre" {
                in_pre = true;
                out.push_str("```\n");
            } else if lower == "/pre" {
                in_pre = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```");
            } else if lower == "code" || lower.starts_with("code ") || lower == "/code" {
                if !in_pre {
                    out.push('`');
                }
            } else if lower.starts_with("a ") {
                let href = extract_href(tag);
                if let Some(close_pos) = rest.find("</a>") {
                    let label = decode_html_entities(&rest[..close_pos]);
                    rest = &rest[close_pos + 4..];
                    match href {
                        Some(url) if !url.is_empty() => {
                            out.push('<');
                            out.push_str(&url.replace('|', "%7C").replace('>', "%3E"));
                            out.push('|');
                            out.push_str(&link_label(&label));
                            out.push('>');
                        }
                        _ => out.push_str(&label),
                    }
                }
            } else if lower.starts_with("blockquote") {
                quote_start = Some(out.len());
            } else if lower == "/blockquote" {
                // A quote keeps its `>` markers; one that wraps a code block
                // (a diff or log card) stays as the code block alone.
                if let Some(start) = quote_start.take() {
                    let inner = out.split_off(start);
                    if inner.contains("```") {
                        out.push_str(&inner);
                    } else {
                        let quoted: Vec<String> =
                            inner.split('\n').map(|l| format!("> {l}")).collect();
                        out.push_str(&quoted.join("\n"));
                    }
                }
            }
        } else {
            out.push_str(&decode_html_entities(rest));
            break;
        }
    }
    out
}

/// An assistant answer (Markdown, already flattened for chat, #526) as Slack
/// mrkdwn: `**bold**` and headings become `*bold*`, links `<url|label>`,
/// fences stay fences. Same path Telegram uses, so both read alike.
pub fn assistant_markdown_to_mrkdwn(md: &str) -> String {
    let html = crate::telegram::markdown_to_telegram_html(md);
    telegram_html_to_slack_mrkdwn(&format!("{}{html}", crate::telegram::HTML_MARK))
}

/// A link label inside Slack's `<url|label>`: `|` would end the URL part
/// early and `<`/`>` would end the token, so they are swapped or escaped.
fn link_label(label: &str) -> String {
    label
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('|', "∣")
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn extract_href(tag: &str) -> Option<String> {
    let idx = tag.to_ascii_lowercase().find("href=")?;
    let after = tag[idx + 5..].trim_start();
    if let Some(q) = after.strip_prefix('"') {
        let end = q.find('"')?;
        Some(decode_html_entities(&q[..end]))
    } else if let Some(q) = after.strip_prefix('\'') {
        let end = q.find('\'')?;
        Some(decode_html_entities(&q[..end]))
    } else {
        let end = after.find(char::is_whitespace).unwrap_or(after.len());
        Some(decode_html_entities(&after[..end]))
    }
}

fn truncate_button_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= SLACK_BUTTON_LABEL_LIMIT {
        trimmed.to_string()
    } else {
        format!(
            "{}…",
            trimmed
                .chars()
                .take(SLACK_BUTTON_LABEL_LIMIT - 1)
                .collect::<String>()
        )
    }
}

/// Convert a shared `telegram::Outgoing` (text + optional `inline_keyboard`)
/// into a redacted `SlackOutgoing` (text + optional Block Kit blocks).
pub fn outgoing_to_slack(
    out: &crate::telegram::Outgoing,
    channel: &str,
    update_ts: Option<String>,
    secrets: &[&str],
) -> SlackOutgoing {
    let converted = telegram_html_to_slack_mrkdwn(&out.text);
    let text = sanitize_full(&converted, secrets);
    let blocks = out
        .markup
        .as_ref()
        .and_then(|m| m.get("inline_keyboard"))
        .and_then(|k| k.as_array())
        .map(|rows| build_blocks(&text, rows));
    SlackOutgoing {
        channel: channel.to_string(),
        text,
        blocks,
        update_ts: if out.edit_message_id.is_some() {
            update_ts
        } else {
            None
        },
        thread_ts: None,
        ephemeral_user: None,
    }
}

fn build_blocks(text: &str, rows: &[Value]) -> Value {
    if rows.is_empty() {
        return json!([]);
    }
    let mut blocks: Vec<Value> = Vec::new();
    for chunk in split_slack_text(text, SLACK_SECTION_LIMIT) {
        blocks.push(json!({
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": chunk,
            }
        }));
    }
    for (r_idx, row) in rows.iter().enumerate() {
        let Some(buttons) = row.as_array() else {
            continue;
        };
        let mut elements: Vec<Value> = Vec::new();
        for (c_idx, btn) in buttons.iter().take(5).enumerate() {
            let label = btn.get("text").and_then(|v| v.as_str()).unwrap_or("Action");
            let action_id = format!("atr_{r_idx}_{c_idx}");
            if let Some(url) = btn.get("url").and_then(|v| v.as_str()) {
                elements.push(json!({
                    "type": "button",
                    "action_id": action_id,
                    "text": {
                        "type": "plain_text",
                        "text": truncate_button_label(label),
                    },
                    "url": url,
                }));
            } else if let Some(data) = btn.get("callback_data").and_then(|v| v.as_str()) {
                let mut el = json!({
                    "type": "button",
                    "action_id": action_id,
                    "text": {
                        "type": "plain_text",
                        "text": truncate_button_label(label),
                    },
                    "value": data,
                });
                if data.starts_with("y:") {
                    el["style"] = json!("primary");
                } else if data.starts_with("n:") {
                    el["style"] = json!("danger");
                }
                elements.push(el);
            }
        }
        if !elements.is_empty() {
            blocks.push(json!({
                "type": "actions",
                "elements": elements,
            }));
        }
    }
    Value::Array(blocks)
}

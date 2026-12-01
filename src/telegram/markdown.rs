pub(super) fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Telegram collapsed quote. Inner text must already be HTML-escaped.
pub(super) fn expandable_blockquote(html: &str) -> String {
    format!("<blockquote expandable>{html}</blockquote>")
}

fn fence_lang(info: &str) -> String {
    info.split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '+' || *c == '_')
        .take(32)
        .collect()
}

/// Convert common assistant Markdown (fenced code, `code`, **bold**, *italic*,
/// ~~strike~~, headings, quotes, [text](url)) into Telegram HTML.
pub(crate) fn markdown_to_telegram_html(md: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    let mut fence_code = false;
    let mut quote: Vec<String> = Vec::new();
    let flush_quote = |quote: &mut Vec<String>, out: &mut String| {
        if quote.is_empty() {
            return;
        }
        let inner = quote.join("\n");
        out.push_str(&expandable_blockquote(&inner));
        out.push('\n');
        quote.clear();
    };
    for line in md.split('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            flush_quote(&mut quote, &mut out);
            if in_fence {
                out.push_str(if fence_code {
                    "</code></pre>"
                } else {
                    "</pre>"
                });
                in_fence = false;
                fence_code = false;
            } else {
                let lang = fence_lang(trimmed.trim_start_matches('`'));
                if lang.is_empty() {
                    out.push_str("<pre>");
                } else {
                    out.push_str(&format!(
                        "<pre><code class=\"language-{}\">",
                        html_escape(&lang)
                    ));
                    fence_code = true;
                }
                in_fence = true;
            }
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push_str(&html_escape(line));
            out.push('\n');
            continue;
        }
        if let Some(q) = trimmed.strip_prefix('>') {
            let body = q.strip_prefix(' ').unwrap_or(q);
            if !body.is_empty() {
                quote.push(inline_md(body));
            }
            continue;
        }
        flush_quote(&mut quote, &mut out);
        let t = trimmed;
        let hashes = t.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            out.push_str("<b>");
            out.push_str(&inline_md(t[hashes..].trim()));
            out.push_str("</b>");
        } else {
            out.push_str(&inline_md(line));
        }
        out.push('\n');
    }
    flush_quote(&mut quote, &mut out);
    if in_fence {
        out.push_str(if fence_code {
            "</code></pre>\n"
        } else {
            "</pre>\n"
        });
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

pub(super) fn inline_md(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('`') {
            if let Some(end) = r.find('`') {
                out.push_str("<code>");
                out.push_str(&html_escape(&r[..end]));
                out.push_str("</code>");
                rest = &r[end + 1..];
                continue;
            }
        }
        if let Some(r) = rest.strip_prefix("**") {
            if let Some(end) = r.find("**") {
                if end > 0 {
                    out.push_str("<b>");
                    out.push_str(&inline_md(&r[..end]));
                    out.push_str("</b>");
                    rest = &r[end + 2..];
                    continue;
                }
            }
        }
        if let Some(r) = rest.strip_prefix("~~") {
            if let Some(end) = r.find("~~") {
                if end > 0 {
                    out.push_str("<s>");
                    out.push_str(&inline_md(&r[..end]));
                    out.push_str("</s>");
                    rest = &r[end + 2..];
                    continue;
                }
            }
        }
        if rest.starts_with('*') && !rest.starts_with("**") {
            let r = &rest[1..];
            if let Some(end) = r.find('*') {
                let body = &r[..end];
                let closed = !body.trim().is_empty() && !r[end + 1..].starts_with('*');
                if closed {
                    out.push_str("<i>");
                    out.push_str(&inline_md(body));
                    out.push_str("</i>");
                    rest = &r[end + 1..];
                    continue;
                }
            }
        }
        if rest.starts_with('_') {
            let boundary = out.is_empty()
                || out
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '[' | '"' | '\''));
            if boundary {
                let r = &rest[1..];
                if let Some(end) = r.find('_') {
                    let body = &r[..end];
                    let after = r[end + 1..].chars().next();
                    let closed = !body.is_empty()
                        && !body.contains('\n')
                        && after.is_none_or(|c| !c.is_ascii_alphanumeric());
                    if closed {
                        out.push_str("<i>");
                        out.push_str(&inline_md(body));
                        out.push_str("</i>");
                        rest = &r[end + 1..];
                        continue;
                    }
                }
            }
        }
        if let Some(r) = rest.strip_prefix('[') {
            if let Some(close) = r.find("](") {
                if let Some(end) = r[close + 2..].find(')') {
                    let label = &r[..close];
                    let url = &r[close + 2..close + 2 + end];
                    if url.starts_with("http://") || url.starts_with("https://") {
                        out.push_str(&format!(
                            "<a href=\"{}\">{}</a>",
                            html_escape(url).replace('"', "&quot;"),
                            html_escape(label)
                        ));
                        rest = &r[close + 3 + end..];
                        continue;
                    }
                }
            }
        }
        let c = rest.chars().next().unwrap();
        out.push_str(&html_escape(&c.to_string()));
        rest = &rest[c.len_utf8()..];
    }
    out
}

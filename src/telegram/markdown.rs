pub(super) fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Convert common assistant Markdown (fenced code, `code`, **bold**, # headings,
/// [text](url)) into Telegram HTML. Everything else is escaped verbatim.
/// Telegram expandable quote. The inner HTML is already escaped or tagged.
pub(crate) fn expandable_blockquote(html: &str) -> String {
    format!("<blockquote expandable>{html}</blockquote>")
}

pub(crate) fn markdown_to_telegram_html(md: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    let mut fence_code = false;
    let mut quote: Vec<String> = Vec::new();
    let flush_quote = |quote: &mut Vec<String>, out: &mut String| {
        if quote.is_empty() {
            return;
        }
        let inner = quote.join("<br>");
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
                    "</code></pre>\n"
                } else {
                    "</pre>\n"
                });
                in_fence = false;
                fence_code = false;
            } else {
                let lang = trimmed.trim_start_matches('`').trim();
                if lang
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '+')
                    && !lang.is_empty()
                {
                    out.push_str(&format!(
                        "<pre><code class=\"language-{}\">",
                        html_escape(lang)
                    ));
                    fence_code = true;
                } else {
                    out.push_str("<pre>");
                    fence_code = false;
                }
                in_fence = true;
                out.push('\n');
            }
            continue;
        }
        if in_fence {
            out.push_str(&html_escape(line));
            out.push('\n');
            continue;
        }
        if let Some(q) = trimmed.strip_prefix('>') {
            let body = q.strip_prefix(' ').unwrap_or(q);
            quote.push(inline_md(body));
            continue;
        }
        flush_quote(&mut quote, &mut out);
        let t = line.trim_start();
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
        if let Some(wrapped) = wrap_mark(rest, '*', "<i>", "</i>") {
            out.push_str(&wrapped.0);
            rest = wrapped.1;
            continue;
        }
        if let Some(wrapped) = wrap_mark(rest, '_', "<i>", "</i>") {
            out.push_str(&wrapped.0);
            rest = wrapped.1;
            continue;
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

fn wrap_mark<'a>(rest: &'a str, mark: char, open: &str, close: &str) -> Option<(String, &'a str)> {
    let r = rest.strip_prefix(mark)?;
    if r.starts_with(mark) || r.starts_with(' ') || r.is_empty() {
        return None;
    }
    let end = r.find(mark)?;
    if end == 0 || r[..end].chars().any(char::is_whitespace) {
        return None;
    }
    let mut html = String::new();
    html.push_str(open);
    html.push_str(&inline_md(&r[..end]));
    html.push_str(close);
    Some((html, &r[end + mark.len_utf8()..]))
}

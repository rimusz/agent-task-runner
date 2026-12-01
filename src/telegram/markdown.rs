pub(super) fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Convert common assistant Markdown (fenced code, `code`, **bold**, # headings,
/// [text](url)) into Telegram HTML. Everything else is escaped verbatim.
pub(crate) fn markdown_to_telegram_html(md: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    for line in md.split('\n') {
        if line.trim_start().starts_with("```") {
            out.push_str(if in_fence { "</pre>" } else { "<pre>" });
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push_str(&html_escape(line));
            out.push('\n');
            continue;
        }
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
    if in_fence {
        out.push_str("</pre>\n");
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

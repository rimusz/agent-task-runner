//! Chat-safe Markdown (#526). Telegram and Slack have no tables, nested
//! lists or headings, so an assistant answer is flattened before it is
//! rendered: a Markdown table becomes one list line per row, headings become
//! bold lines, `-`/`*`/`+` items become simple bullets (numbered items keep
//! their numbers) and rules are dropped. Text inside ``` or ~~~ fences and
//! indented code blocks is left exactly as written.

/// A compact row longer than this (in chars) switches the whole table to the
/// wrapped form: the first cell as the bullet, each other cell on its own
/// `Label: value` line under it. Fits a phone screen without odd breaks.
const ROW_WIDTH: usize = 64;

/// Flatten assistant Markdown for a chat surface (Telegram, Slack).
pub(crate) fn flatten_for_chat(md: &str) -> String {
    let lines: Vec<&str> = md.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    // The open fence: its char (`` ` `` or `~`) and length.
    let mut fence: Option<(char, usize)> = None;
    // Inside an indented (4+ columns) code block.
    let mut in_indented = false;
    // The last non-blank line was a list item or belongs to one, so an
    // indented line right under it is a nested item, not code.
    let mut in_list = false;
    let mut prev_blank = true;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        let blank = trimmed.is_empty();
        if let Some((c, n)) = fence {
            if fence_marker(trimmed).is_some_and(|(c2, n2)| c2 == c && n2 >= n)
                && trimmed.trim_start_matches(c).trim().is_empty()
            {
                fence = None;
            }
            out.push(line.to_string());
            prev_blank = false;
            i += 1;
            continue;
        }
        let width = indent_width(line);
        if in_indented && (blank || width >= 4) {
            out.push(line.to_string());
            prev_blank = blank;
            i += 1;
            continue;
        }
        in_indented = false;
        if blank {
            out.push(line.to_string());
            prev_blank = true;
            i += 1;
            continue;
        }
        // After a blank line a 4+ column line is code, unless it follows a
        // list and is itself an item or a table (nested under that item).
        if width >= 4
            && prev_blank
            && (!in_list || (!list_item(trimmed) && table_end(&lines, i).is_none()))
        {
            in_indented = true;
            out.push(line.to_string());
            prev_blank = false;
            i += 1;
            continue;
        }
        if let Some(m) = fence_marker(trimmed) {
            fence = Some(m);
            in_list = false;
            out.push(line.to_string());
            prev_blank = false;
            i += 1;
            continue;
        }
        if let Some(end) = table_end(&lines, i) {
            out.extend(table_to_list(&lines[i..end]));
            in_list = false;
            prev_blank = false;
            i = end;
            continue;
        }
        let item = list_item(trimmed);
        in_list = item || (in_list && width >= 2);
        out.push(flatten_line(line));
        prev_blank = false;
        i += 1;
    }
    out.join("\n")
}

/// A code fence opener/closer: three or more `` ` `` or `~`.
fn fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let c = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = trimmed.chars().take_while(|x| *x == c).count();
    (n >= 3).then_some((c, n))
}

/// Leading whitespace in columns (a tab counts as 4).
fn indent_width(line: &str) -> usize {
    line.chars()
        .take_while(|c| c.is_whitespace())
        .map(|c| if c == '\t' { 4 } else { 1 })
        .sum()
}

fn list_item(trimmed: &str) -> bool {
    ["- ", "* ", "+ "].iter().any(|m| trimmed.starts_with(m)) || ordered_item(trimmed)
}

/// One non-table, non-fence line: headings, rules and list markers.
fn flatten_line(line: &str) -> String {
    let trimmed = line.trim_start();
    let indent = indent_width(line);
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        let text = trimmed[hashes..].trim().trim_end_matches('#').trim();
        let text = text.replace("**", "");
        return if text.is_empty() {
            String::new()
        } else {
            format!("**{text}**")
        };
    }
    if is_rule(trimmed) {
        return String::new();
    }
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            let rest = rest.trim_start();
            if rest.starts_with("[ ] ") || rest.starts_with("[x] ") || rest.starts_with("[X] ") {
                let done = !rest.starts_with("[ ]");
                let body = rest[4..].trim_start();
                let mark = if done { "☑" } else { "☐" };
                return bullet(indent, &format!("{mark} {body}"));
            }
            return bullet(indent, rest);
        }
    }
    if indent >= 2 && ordered_item(trimmed) {
        return format!("  {trimmed}");
    }
    line.to_string()
}

/// Top level gets `•`; every nested level gets one indented `◦` (no deeper
/// ladder: chat clients show leading spaces unevenly).
fn bullet(indent: usize, body: &str) -> String {
    if indent >= 2 {
        format!("  ◦ {body}")
    } else {
        format!("• {body}")
    }
}

fn ordered_item(s: &str) -> bool {
    let digits = s.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && (s[digits..].starts_with(". ") || s[digits..].starts_with(") "))
}

/// `---`, `***`, `___` (three or more, spaces allowed) on their own line.
fn is_rule(s: &str) -> bool {
    let t = s.trim();
    let Some(c) = t.chars().next() else {
        return false;
    };
    matches!(c, '-' | '*' | '_')
        && t.chars().filter(|x| *x == c).count() >= 3
        && t.chars().all(|x| x == c || x == ' ')
}

/// GFM delimiter row: `| --- | :---: |`, `---|---`. Needs at least one `|`.
/// One hyphen per cell is enough, as in GFM, so this is only asked of the
/// row right under a table's first line.
fn is_separator(line: &str) -> bool {
    delimiter_row(line, 1)
}

/// A delimiter row with three or more hyphens per cell. Inside a table only
/// this one starts a new table or is dropped, so a data row such as
/// `| - | - |` stays a row.
fn is_full_separator(line: &str) -> bool {
    delimiter_row(line, 3)
}

fn delimiter_row(line: &str, min_hyphens: usize) -> bool {
    let t = line.trim();
    if !t.contains('|') {
        return false;
    }
    let inner = t.strip_prefix('|').unwrap_or(t);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    !inner.is_empty()
        && inner.split('|').all(|cell| {
            let c = cell.trim();
            let c = c.strip_prefix(':').unwrap_or(c);
            let c = c.strip_suffix(':').unwrap_or(c);
            c.len() >= min_hyphens && c.chars().all(|x| x == '-')
        })
}

/// A pipe row written with outer pipes: `| a | b |`.
fn is_piped_row(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 2 && t.starts_with('|') && t.ends_with('|')
}

/// If a table starts at `i`, the index just past its last row.
fn table_end(lines: &[&str], i: usize) -> Option<usize> {
    let first = lines[i];
    if !first.contains('|') || is_separator(first) && !is_piped_row(first) {
        return None;
    }
    let row_continues = |l: &str| {
        let t = l.trim();
        !t.is_empty() && t.contains('|') && fence_marker(t).is_none()
    };
    // Header + delimiter row (GFM). A later line is a row when it starts
    // with `|`, or has at least two cell breaks and as many as the header,
    // so prose with one `|` right under a table stays prose. A row with a
    // full delimiter row under it is the header of the next table.
    let next_header = |end: usize| lines.get(end + 1).is_some_and(|l| is_full_separator(l));
    if lines.get(i + 1).is_some_and(|l| is_separator(l)) {
        let breaks = split_cells(first).len().saturating_sub(1).max(2);
        let mut end = i + 2;
        while end < lines.len()
            && row_continues(lines[end])
            && (lines[end].trim_start().starts_with('|') || split_cells(lines[end]).len() > breaks)
            && !next_header(end)
        {
            end += 1;
        }
        return Some(end);
    }
    // No delimiter row: two or more `| … |` lines are still a table, never
    // raw pipes in the chat.
    if !is_piped_row(first) {
        return None;
    }
    // A piped line with a delimiter row under it starts the next table.
    let mut end = i + 1;
    while end < lines.len() && is_piped_row(lines[end]) && !next_header(end) {
        end += 1;
    }
    (end - i >= 2).then_some(end)
}

/// Split one row into trimmed cells. `\|` is a literal pipe and a pipe inside
/// a `code` span does not split.
fn split_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = if t.ends_with('|') && !t.ends_with("\\|") {
        &t[..t.len() - 1]
    } else {
        t
    };
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                cur.push('|');
                chars.next();
            }
            '`' => {
                in_code = !in_code;
                cur.push(c);
            }
            '|' if !in_code => cells.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    cells.push(cur);
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

/// Header text for the legend line and labels: no bold markers.
fn plain_header(cell: &str) -> String {
    cell.replace("**", "").replace("__", "").trim().to_string()
}

fn table_to_list(rows: &[&str]) -> Vec<String> {
    let has_header = rows.len() >= 2 && is_separator(rows[1]);
    let header: Vec<String> = if has_header {
        split_cells(rows[0])
            .iter()
            .map(|c| plain_header(c))
            .collect()
    } else {
        Vec::new()
    };
    let body: Vec<Vec<String>> = rows
        .iter()
        .skip(if has_header { 2 } else { 0 })
        .filter(|r| !is_full_separator(r))
        .map(|r| split_cells(r))
        .filter(|cells| cells.iter().any(|c| !c.is_empty()))
        .collect();
    let compact: Vec<String> = body.iter().map(|cells| compact_row(cells)).collect();
    let wrap = compact.iter().any(|l| l.chars().count() > ROW_WIDTH);
    let mut out = Vec::new();
    if wrap {
        for cells in &body {
            out.extend(wrapped_row(cells, &header));
        }
    } else {
        let legend = compact_row(&header);
        if !legend.is_empty() {
            out.push(format!("**{legend}**"));
        }
        out.extend(compact.into_iter().map(|l| format!("• {l}")));
    }
    if body.is_empty() && out.is_empty() {
        // A header with no rows: keep its words, not its pipes.
        let legend = compact_row(&header);
        if !legend.is_empty() {
            out.push(legend);
        }
    }
    out
}

/// `first — second · third · …`; empty cells are skipped.
fn compact_row(cells: &[String]) -> String {
    let mut it = cells.iter().map(|c| c.as_str());
    let lead = it.next().unwrap_or("");
    let rest: Vec<&str> = it.filter(|c| !c.is_empty()).collect();
    match (lead.is_empty(), rest.is_empty()) {
        (_, true) => lead.to_string(),
        (true, false) => rest.join(" · "),
        (false, false) => format!("{lead} — {}", rest.join(" · ")),
    }
}

/// `• first`, then `  Label: value` per other non-empty cell.
fn wrapped_row(cells: &[String], header: &[String]) -> Vec<String> {
    let lead = cells.first().map(String::as_str).unwrap_or("");
    let mut out = vec![format!("• {lead}").trim_end().to_string()];
    for (j, cell) in cells.iter().enumerate().skip(1) {
        if cell.is_empty() {
            continue;
        }
        match header.get(j).filter(|h| !h.is_empty()) {
            Some(label) => out.push(format!("  {label}: {cell}")),
            None => out.push(format!("  {cell}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_becomes_list_lines() {
        let md = "Here:\n\n| Provider | Slots | Model |\n|---|---|---|\n| claude | 0/2 | opus |\n| grok | 1/1 | fast |\n\nDone.";
        let got = flatten_for_chat(md);
        assert_eq!(
            got,
            "Here:\n\n**Provider — Slots · Model**\n• claude — 0/2 · opus\n• grok — 1/1 · fast\n\nDone."
        );
        assert!(!got.contains('|'));
    }

    #[test]
    fn table_inside_code_fence_is_left_alone() {
        let md = "```\n| a | b |\n|---|---|\n| 1 | 2 |\n# not a heading\n- not a bullet\n```";
        assert_eq!(flatten_for_chat(md), md);
    }

    #[test]
    fn long_cells_wrap_under_the_first_cell() {
        let md = "| Repo | Status | Note |\n| :--- | :---: | ---: |\n| example/app-repo | failing | the build on host-a timed out twice while fetching dependencies |\n| example/lib | ok | |";
        let got = flatten_for_chat(md);
        assert_eq!(
            got,
            "• example/app-repo\n  Status: failing\n  Note: the build on host-a timed out twice while fetching dependencies\n• example/lib\n  Status: ok"
        );
        assert!(!got.contains('|'));
        assert!(got
            .lines()
            .all(|l| l.starts_with("• ") || l.starts_with("  ")));
    }

    #[test]
    fn pipe_rows_without_delimiter_still_convert() {
        let md = "| a | 1 |\n| b | 2 |";
        assert_eq!(flatten_for_chat(md), "• a — 1\n• b — 2");
    }

    #[test]
    fn escaped_and_code_pipes_stay_in_the_cell() {
        let md = "| Cmd | Use |\n|---|---|\n| `a | b` | pipe \\| here |";
        assert_eq!(
            flatten_for_chat(md),
            "**Cmd — Use**\n• `a | b` — pipe | here"
        );
    }

    #[test]
    fn prose_with_a_pipe_after_a_wide_table_stays_prose() {
        let md = "| a | b | c |\n|---|---|---|\n| 1 | 2 | 3 |\nlimits 5h | 7d";
        assert_eq!(
            flatten_for_chat(md),
            "**a — b · c**\n• 1 — 2 · 3\nlimits 5h | 7d"
        );
    }

    #[test]
    fn one_pipe_line_after_a_two_column_table_is_prose() {
        let md = "| a | b |\n|---|---|\n| 1 | 2 |\nlimits 5h | 7d\nx | y | z";
        assert_eq!(
            flatten_for_chat(md),
            "**a — b**\n• 1 — 2\nlimits 5h | 7d\nx | y | z"
        );
        // Two breaks still continue a two-column table (GFM rows without
        // outer pipes), and a row that starts with `|` always does.
        let md = "| a | b |\n|---|---|\n1 | 2 | 3\n| 4 | 5";
        assert_eq!(flatten_for_chat(md), "**a — b**\n• 1 — 2 · 3\n• 4 — 5");
    }

    #[test]
    fn piped_rows_do_not_swallow_a_later_table() {
        let md = "| x | 1 |\n| y | 2 |\n| Name | Value |\n|---|---|\n| z | 3 |";
        assert_eq!(
            flatten_for_chat(md),
            "• x — 1\n• y — 2\n**Name — Value**\n• z — 3"
        );
    }

    #[test]
    fn tab_indented_sub_items_nest() {
        let md = "- top\n\t- sub\n\t\t- deeper\n\t1. step";
        assert_eq!(
            flatten_for_chat(md),
            "• top\n  ◦ sub\n  ◦ deeper\n  1. step"
        );
    }

    #[test]
    fn indented_code_and_tilde_fences_are_left_alone() {
        let md = "Run this:\n\n    - not a bullet\n    | a | b |\n    |---|---|\n\n# After\n~~~\n## kept\n| a | b |\n|---|---|\n```\n- kept\n~~~\n- now a bullet";
        assert_eq!(
            flatten_for_chat(md),
            "Run this:\n\n    - not a bullet\n    | a | b |\n    |---|---|\n\n**After**\n~~~\n## kept\n| a | b |\n|---|---|\n```\n- kept\n~~~\n• now a bullet"
        );
    }

    #[test]
    fn a_list_continuation_after_a_blank_line_is_not_code() {
        let md = "- item\n\n    - nested after a blank";
        assert_eq!(flatten_for_chat(md), "• item\n\n  ◦ nested after a blank");
    }

    #[test]
    fn a_row_of_dashes_is_data_not_a_dropped_delimiter() {
        // #534: a body row of `-` cells is a row; only a full `---`
        // delimiter row inside a table is dropped.
        let md = "| a | b |\n|---|---|\n| 1 | 2 |\n| - | - |\n| 3 | 4 |";
        assert_eq!(flatten_for_chat(md), "**a — b**\n• 1 — 2\n• - — -\n• 3 — 4");
        // Headerless piped rows keep a dash row too.
        let md = "| x | 1 |\n| y | 2 |\n| - | - |";
        assert_eq!(flatten_for_chat(md), "• x — 1\n• y — 2\n• - — -");
        // Right under the first line a one-hyphen row is the delimiter, as
        // GFM renders it.
        let md = "| a | b |\n|-|-|\n| 1 | 2 |";
        assert_eq!(flatten_for_chat(md), "**a — b**\n• 1 — 2");
    }

    #[test]
    fn back_to_back_tables_stay_two_tables() {
        // #534: the second header is not a data row of the first table.
        let md = "| a | b |\n|---|---|\n| 1 | 2 |\n| c | d |\n| :--- | ---: |\n| 3 | 4 |";
        assert_eq!(
            flatten_for_chat(md),
            "**a — b**\n• 1 — 2\n**c — d**\n• 3 — 4"
        );
        // A header without outer pipes (its one-pipe body row needs a
        // leading `|`, see `one_pipe_line_after_a_two_column_table_is_prose`).
        let md = "| a | b |\n|---|---|\n| 1 | 2 |\nc | d\n---|---\n| 3 | 4";
        assert_eq!(
            flatten_for_chat(md),
            "**a — b**\n• 1 — 2\n**c — d**\n• 3 — 4"
        );
    }

    #[test]
    fn indented_code_after_a_list_and_a_blank_line_is_kept() {
        // #534: a blank line ends the item's hold on a 4-column line that is
        // neither an item nor a table, so a code block there stays as is.
        let md = "- install it:\n\n    # fetch\n    make\n    ---\n\n- next";
        assert_eq!(
            flatten_for_chat(md),
            "• install it:\n\n    # fetch\n    make\n    ---\n\n• next"
        );
        // A table nested under an item after a blank line still converts.
        let md = "1. Results:\n\n    | a | b |\n    |---|---|\n    | 1 | 2 |";
        assert_eq!(flatten_for_chat(md), "1. Results:\n\n**a — b**\n• 1 — 2");
    }

    #[test]
    fn one_column_table_keeps_its_header() {
        let md = "| Repo |\n|---|\n| example/app-repo |";
        assert_eq!(flatten_for_chat(md), "**Repo**\n• example/app-repo");
    }

    #[test]
    fn single_pipe_prose_is_not_a_table() {
        let md = "Use a | b in the shell.\nNext line.";
        assert_eq!(flatten_for_chat(md), md);
    }

    #[test]
    fn headings_nested_lists_and_rules_degrade() {
        let md = "## **Status**\n\n- top\n  - nested\n    - deeper\n* star\n+ plus\n   1. step\n- [x] done\n- [ ] open\n\n---\n\nend";
        assert_eq!(
            flatten_for_chat(md),
            "**Status**\n\n• top\n  ◦ nested\n  ◦ deeper\n• star\n• plus\n  1. step\n• ☑ done\n• ☐ open\n\n\n\nend"
        );
    }

    #[test]
    fn telegram_html_has_no_pipes() {
        let md = "### Slots\n| Provider | Slots |\n|---|---|\n| claude | 0/2 |";
        let html = crate::telegram::markdown_to_telegram_html(&flatten_for_chat(md));
        assert_eq!(
            html,
            "<b>Slots</b>\n<b>Provider — Slots</b>\n• claude — 0/2"
        );
    }

    #[test]
    fn slack_output_follows_the_same_rule() {
        let md =
            "## Providers\n| Provider | Slots |\n|---|---|\n| claude | 0/2 |\n- top\n  - nested";
        let slack = crate::slack::format::assistant_markdown_to_mrkdwn(&flatten_for_chat(md));
        assert_eq!(
            slack,
            "*Providers*\n*Provider — Slots*\n• claude — 0/2\n• top\n  ◦ nested"
        );
    }

    /// Snapshot of a provider-list style reply (#526).
    #[test]
    fn snapshot_provider_list_reply() {
        let md = "\
Here is the provider picture right now:

| Provider | Slots | Model | Usage |
|---|---|---|---|
| claude | 0/2 | opus | 5h 1% · 7d 9% |
| codex | 1/2 | gpt | 5h 12% |
| grok | 0/1 | fast | — |
| opencode | 0/1 | | |

All idle except **codex**.";
        let want = "\
Here is the provider picture right now:

**Provider — Slots · Model · Usage**
• claude — 0/2 · opus · 5h 1% · 7d 9%
• codex — 1/2 · gpt · 5h 12%
• grok — 0/1 · fast · —
• opencode — 0/1

All idle except **codex**.";
        assert_eq!(flatten_for_chat(md), want);
    }
}

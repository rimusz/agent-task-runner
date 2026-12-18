//! Function size ratchet enforced in CI (#557):
//! Fails if any production function in `src/` exceeds `MAX_FN_LINES` (300),
//! or if any allowlisted legacy offender grows past its recorded ceiling.

use std::fs;
use std::path::{Path, PathBuf};

const MAX_FN_LINES: usize = 300;

/// Legacy functions currently over `MAX_FN_LINES` with their hard ceilings.
/// Shrink or split these over time — never raise a ceiling without a reason.
const ALLOWLIST: &[(&str, &str, usize)] = &[
    ("src/main.rs", "run", 1264),
    ("src/config/mod.rs", "from_raw", 885),
    // #561 writes the prompt on the child's stdin inside this function.
    ("src/runner.rs", "run_cli_with_options", 832),
    ("src/app.rs", "status_json_opts", 524),
    ("src/db/migrate.rs", "migrate_v1", 469),
    ("src/dashboard.rs", "snapshot_period", 393),
    ("src/doctor.rs", "run_with_listen", 372),
    ("src/hub/pr_watch.rs", "handle_watched_pr", 372),
    ("src/hub/dash.rs", "worker_card", 332),
    ("src/telegram/commands.rs", "handle_command", 324),
    ("src/scheduler/dispatch.rs", "dispatch_matching", 318),
    ("src/hub/mod.rs", "claim_with_intake", 315),
    // #560 squash added the since_s sort key inside worker_rows (10 lines).
    ("src/hub/dash.rs", "worker_rows", 323),
];

fn repo_src_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    collect_rs(&root, &mut out);
    out.sort();
    out
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).expect("read src dir");
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn is_test_only_file(rel: &str) -> bool {
    rel.ends_with("_tests.rs") || rel.ends_with("/tests.rs") || rel.contains("/tests/")
}

fn rel_path(path: &Path) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Replace comments, string/char literals, and `#[cfg(test)]` items with spaces
/// while keeping every `\n` so line numbers match the original source.
fn mask_prod_rust(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut code = bytes.to_vec();
    let mut i = 0;

    while i < n {
        let b = bytes[i];
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                code[i] = b' ';
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            code[i] = b' ';
            code[i + 1] = b' ';
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    code[i] = b' ';
                    code[i + 1] = b' ';
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    code[i] = b' ';
                    code[i + 1] = b' ';
                    i += 2;
                } else {
                    if bytes[i] != b'\n' {
                        code[i] = b' ';
                    }
                    i += 1;
                }
            }
            continue;
        }
        let is_ident_before =
            i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if !is_ident_before && (b == b'r' || (b == b'b' && i + 1 < n && bytes[i + 1] == b'r')) {
            let mut j = i + if b == b'b' { 2 } else { 1 };
            let mut hashes = 0usize;
            while j < n && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < n && bytes[j] == b'"' {
                let mut k = j + 1;
                let mut found = None;
                while k < n {
                    if bytes[k] == b'"'
                        && k + 1 + hashes <= n
                        && bytes[k + 1..k + 1 + hashes].iter().all(|&c| c == b'#')
                    {
                        found = Some(k + 1 + hashes);
                        break;
                    }
                    k += 1;
                }
                if let Some(end) = found {
                    for slot in &mut code[i..end] {
                        if *slot != b'\n' {
                            *slot = b' ';
                        }
                    }
                    i = end;
                    continue;
                }
            }
        }
        if b == b'"' || (!is_ident_before && b == b'b' && i + 1 < n && bytes[i + 1] == b'"') {
            if b == b'b' {
                code[i] = b' ';
                i += 1;
            }
            code[i] = b' ';
            i += 1;
            while i < n {
                if bytes[i] == b'\\' {
                    if code[i] != b'\n' {
                        code[i] = b' ';
                    }
                    i += 1;
                    if i < n {
                        if code[i] != b'\n' {
                            code[i] = b' ';
                        }
                        i += 1;
                    }
                } else if bytes[i] == b'"' {
                    code[i] = b' ';
                    i += 1;
                    break;
                } else {
                    if code[i] != b'\n' {
                        code[i] = b' ';
                    }
                    i += 1;
                }
            }
            continue;
        }
        if b == b'\'' {
            if i + 2 < n && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < n && j < i + 10 && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < n && bytes[j] == b'\'' {
                    for slot in &mut code[i..=j] {
                        *slot = b' ';
                    }
                    i = j + 1;
                    continue;
                }
            } else if i + 2 < n && bytes[i + 2] == b'\'' && bytes[i + 1] != b'\n' {
                code[i] = b' ';
                code[i + 1] = b' ';
                code[i + 2] = b' ';
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    let mut out = code.clone();
    let mut idx = 0;
    while idx < n {
        if code[idx] == b'#' {
            if let Some(after_attr) = match_cfg_test(&code, idx) {
                let mut j = after_attr;
                loop {
                    while j < n && code[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < n && code[j] == b'#' {
                        let mut k = j + 1;
                        while k < n && code[k].is_ascii_whitespace() {
                            k += 1;
                        }
                        if k < n && code[k] == b'[' {
                            let mut bd = 1usize;
                            k += 1;
                            while k < n && bd > 0 {
                                if code[k] == b'[' {
                                    bd += 1;
                                } else if code[k] == b']' {
                                    bd -= 1;
                                }
                                k += 1;
                            }
                            j = k;
                            continue;
                        }
                    }
                    break;
                }
                let mut brace = 0usize;
                let mut paren = 0usize;
                let mut bracket = 0usize;
                let mut started_brace = false;
                while j < n {
                    match code[j] {
                        b'{' => {
                            brace += 1;
                            started_brace = true;
                        }
                        b'}' => {
                            brace = brace.saturating_sub(1);
                            if started_brace && brace == 0 {
                                j += 1;
                                break;
                            }
                        }
                        b'(' => paren += 1,
                        b')' => paren = paren.saturating_sub(1),
                        b'[' => bracket += 1,
                        b']' => bracket = bracket.saturating_sub(1),
                        b';' if !started_brace && paren == 0 && bracket == 0 => {
                            j += 1;
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                for slot in &mut out[idx..j] {
                    if *slot != b'\n' {
                        *slot = b' ';
                    }
                }
                idx = j;
                continue;
            }
        }
        idx += 1;
    }

    String::from_utf8_lossy(&out).into_owned()
}

fn match_cfg_test(code: &[u8], start: usize) -> Option<usize> {
    let n = code.len();
    let mut i = start;
    if i >= n || code[i] != b'#' {
        return None;
    }
    i = skip_ws(code, i + 1);
    if i >= n || code[i] != b'[' {
        return None;
    }
    i = skip_ws(code, i + 1);
    i = eat_ident(code, i, b"cfg")?;
    i = skip_ws(code, i);
    if i >= n || code[i] != b'(' {
        return None;
    }
    i = skip_ws(code, i + 1);
    i = eat_ident(code, i, b"test")?;
    i = skip_ws(code, i);
    if i >= n || code[i] != b')' {
        return None;
    }
    i = skip_ws(code, i + 1);
    if i >= n || code[i] != b']' {
        return None;
    }
    Some(i + 1)
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_horiz_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    i
}

fn eat_ident(b: &[u8], i: usize, word: &[u8]) -> Option<usize> {
    let end = i + word.len();
    if end > b.len() || &b[i..end] != word {
        return None;
    }
    if end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'_') {
        return None;
    }
    Some(end)
}

fn line_at(s: &str, byte_offset: usize) -> usize {
    s[..byte_offset].bytes().filter(|&b| b == b'\n').count() + 1
}

/// Find `(name, start_line, line_count)` of every function definition with a
/// body in masked production Rust code.
fn measure_functions(prod: &str) -> Vec<(String, usize, usize)> {
    let b = prod.as_bytes();
    let n = b.len();
    let mut out = Vec::new();
    let mut pos = 0;

    while pos < n {
        let line_start = pos;
        let line_end = prod[pos..].find('\n').map_or(n, |d| pos + d);
        let mut i = skip_horiz_ws(b, line_start);

        // Optional visibility: `pub` or `pub(...)`.
        if let Some(p) = eat_ident(b, i, b"pub") {
            let mut q = skip_horiz_ws(b, p);
            if q < line_end && b[q] == b'(' {
                let mut pd = 1usize;
                q += 1;
                while q < line_end && pd > 0 {
                    if b[q] == b'(' {
                        pd += 1;
                    } else if b[q] == b')' {
                        pd -= 1;
                    }
                    q += 1;
                }
            }
            i = skip_horiz_ws(b, q);
        }
        // Optional qualifiers before `fn`.
        loop {
            if let Some(p) = eat_ident(b, i, b"default")
                .or_else(|| eat_ident(b, i, b"const"))
                .or_else(|| eat_ident(b, i, b"async"))
                .or_else(|| eat_ident(b, i, b"unsafe"))
            {
                i = skip_horiz_ws(b, p);
                continue;
            }
            if let Some(p) = eat_ident(b, i, b"extern") {
                i = skip_horiz_ws(b, p);
                continue;
            }
            break;
        }
        if let Some(after_fn) = eat_ident(b, i, b"fn") {
            let name_start = skip_horiz_ws(b, after_fn);
            let mut name_end = name_start;
            while name_end < n && (b[name_end].is_ascii_alphanumeric() || b[name_end] == b'_') {
                name_end += 1;
            }
            if name_end > name_start {
                let name = prod[name_start..name_end].to_string();
                let start_line = line_at(prod, line_start);
                // Scan forward to opening `{` of function body (skipping trait/extern `;`).
                let mut j = name_end;
                let mut paren = 0usize;
                let mut bracket = 0usize;
                let mut angle = 0usize;
                let mut body_start = None;
                while j < n {
                    match b[j] {
                        b'(' => paren += 1,
                        b')' => paren = paren.saturating_sub(1),
                        b'[' => bracket += 1,
                        b']' => bracket = bracket.saturating_sub(1),
                        b'<' => angle += 1,
                        b'>' if angle > 0 => angle -= 1,
                        b';' if paren == 0 && bracket == 0 && angle == 0 => break,
                        b'{' if paren == 0 && bracket == 0 => {
                            body_start = Some(j);
                            break;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if let Some(open) = body_start {
                    let mut brace = 1usize;
                    let mut k = open + 1;
                    while k < n && brace > 0 {
                        if b[k] == b'{' {
                            brace += 1;
                        } else if b[k] == b'}' {
                            brace -= 1;
                        }
                        k += 1;
                    }
                    let end_line = line_at(prod, k.saturating_sub(1));
                    out.push((name, start_line, end_line - start_line + 1));
                }
            }
        }

        pos = if line_end < n { line_end + 1 } else { n };
    }
    out
}

fn allowed_limit(rel: &str, name: &str) -> usize {
    ALLOWLIST
        .iter()
        .find(|&&(f, n, _)| f == rel && n == name)
        .map_or(MAX_FN_LINES, |&(_, _, limit)| limit)
}

#[test]
fn no_production_function_exceeds_size_ratchet() {
    let mut violations = Vec::new();
    for path in repo_src_files() {
        let rel = rel_path(&path);
        if is_test_only_file(&rel) {
            continue;
        }
        let src = fs::read_to_string(&path).expect("read source");
        let prod = mask_prod_rust(&src);
        for (name, start_line, lines) in measure_functions(&prod) {
            let cap = allowed_limit(&rel, &name);
            if lines > cap {
                violations.push(format!(
                    "{rel}:{start_line} `{name}` is {lines} lines (limit {cap})"
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "function size ratchet violated:\n{}",
        violations.join("\n")
    );
}

#[test]
fn size_ratchet_measures_and_ignores_tests() {
    let sample = r##"
fn small() {
    let _s = "{ not a brace";
    let _r = r#"} also not a brace"#;
}

pub(super) async fn medium(x: i32) -> i32 {
    let a = x + 1;
    let b = a + 2;
    b
}

#[cfg(test)]
mod tests {
    fn huge_test() {
        let _ = 1;
        let _ = 2;
        let _ = 3;
        let _ = 4;
        let _ = 5;
    }
}
"##;
    let prod = mask_prod_rust(sample);
    let fns = measure_functions(&prod);
    assert_eq!(
        fns,
        vec![("small".to_string(), 2, 4), ("medium".to_string(), 7, 5),]
    );
}

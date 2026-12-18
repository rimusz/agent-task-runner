//! Static code hygiene guards enforced in CI (#557):
//! - No raw `.lock().unwrap()` / `.read().unwrap()` / `.write().unwrap()` (or `.expect(...)`)
//!   in production `src/` code — use `util::lock_or_recover` / `read_or_recover` / `write_or_recover`.
//! - No silent `let _ =` drops of database calls (`db.<method>(...)`) in production `src/` code —
//!   propagate with `?` or log via `util::ResultLogExt::or_log`.

use std::fs;
use std::path::{Path, PathBuf};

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
        // Line comment.
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            while i < n && bytes[i] != b'\n' {
                code[i] = b' ';
                i += 1;
            }
            continue;
        }
        // Nested block comment.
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
        // Raw string literal: r#"..."# or br#"..."# (not preceded by ident char).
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
        // Regular or byte string literal.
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
        // Char literal (distinguished from lifetime `'a`).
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

    // Pass 2: mask every `#[cfg(test)]` annotated item.
    let mut out = code.clone();
    let mut idx = 0;
    while idx < n {
        if code[idx] == b'#' {
            if let Some(after_attr) = match_cfg_test(&code, idx) {
                let mut j = after_attr;
                // Skip any stacked attributes `#[...]` on the same item.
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
                // Consume the annotated item until matching `}` or top-level `;`.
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
    i += 1;
    i = skip_ws(code, i);
    if i >= n || code[i] != b'[' {
        return None;
    }
    i += 1;
    i = skip_ws(code, i);
    i = eat_ident(code, i, b"cfg")?;
    i = skip_ws(code, i);
    if i >= n || code[i] != b'(' {
        return None;
    }
    i += 1;
    i = skip_ws(code, i);
    i = eat_ident(code, i, b"test")?;
    i = skip_ws(code, i);
    if i >= n || code[i] != b')' {
        return None;
    }
    i += 1;
    i = skip_ws(code, i);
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

/// Find `(line, kind)` of any raw `.lock().unwrap()`, `.read().unwrap()`,
/// `.write().unwrap()` (or `.expect(...)`) in masked production Rust code.
fn find_raw_lock_unwraps(prod: &str) -> Vec<(usize, &'static str)> {
    let b = prod.as_bytes();
    let n = b.len();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < n {
        if b[i] == b'.' {
            let after_dot = skip_ws(b, i + 1);
            let method = eat_ident(b, after_dot, b"lock")
                .map(|p| ("lock", p))
                .or_else(|| eat_ident(b, after_dot, b"read").map(|p| ("read", p)))
                .or_else(|| eat_ident(b, after_dot, b"write").map(|p| ("write", p)));
            if let Some((kind, p)) = method {
                let p = skip_ws(b, p);
                if p < n && b[p] == b'(' {
                    let p = skip_ws(b, p + 1);
                    if p < n && b[p] == b')' {
                        let p = skip_ws(b, p + 1);
                        if p < n && b[p] == b'.' {
                            let p = skip_ws(b, p + 1);
                            if let Some(q) =
                                eat_ident(b, p, b"unwrap").or_else(|| eat_ident(b, p, b"expect"))
                            {
                                let q = skip_ws(b, q);
                                if q < n && b[q] == b'(' {
                                    hits.push((line_at(prod, i), kind));
                                    i = q + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    hits
}

/// Find `(line, method)` of any `let _ = <expr>.db.<method>(...)` in masked
/// production Rust code.
fn find_silent_db_drops(prod: &str) -> Vec<(usize, String)> {
    let b = prod.as_bytes();
    let n = b.len();
    let mut hits = Vec::new();
    let mut i = 0;
    while i < n {
        let prev_ident = i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
        if !prev_ident {
            if let Some(p) = eat_ident(b, i, b"let") {
                let p = skip_ws(b, p);
                if p < n
                    && b[p] == b'_'
                    && (p + 1 == n || !(b[p + 1].is_ascii_alphanumeric() || b[p + 1] == b'_'))
                {
                    let p = skip_ws(b, p + 1);
                    if p < n && b[p] == b'=' && (p + 1 == n || b[p + 1] != b'=') {
                        let rhs_start = skip_ws(b, p + 1);
                        if let Some(method) = match_db_method_call(b, rhs_start) {
                            hits.push((line_at(prod, i), method));
                        }
                        i = rhs_start;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    hits
}

/// Match `<ident> ( . <ident> )* . db . <method> (` or `db . <method> (`.
fn match_db_method_call(b: &[u8], mut i: usize) -> Option<String> {
    let n = b.len();
    let mut saw_db = false;
    loop {
        i = skip_ws(b, i);
        let start = i;
        while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
            i += 1;
        }
        if i == start {
            return None;
        }
        let seg = &b[start..i];
        i = skip_ws(b, i);
        if saw_db {
            if i < n && b[i] == b'(' {
                return Some(String::from_utf8_lossy(seg).into_owned());
            }
            return None;
        }
        if seg == b"db" {
            saw_db = true;
        }
        if i < n && b[i] == b'.' {
            i += 1;
            continue;
        }
        return None;
    }
}

#[test]
fn no_raw_lock_unwraps_in_prod() {
    let mut violations = Vec::new();
    for path in repo_src_files() {
        let rel = rel_path(&path);
        if is_test_only_file(&rel) {
            continue;
        }
        let src = fs::read_to_string(&path).expect("read source");
        let prod = mask_prod_rust(&src);
        for (line, kind) in find_raw_lock_unwraps(&prod) {
            let helper = match kind {
                "lock" => "util::lock_or_recover",
                "read" => "util::read_or_recover",
                _ => "util::write_or_recover",
            };
            violations.push(format!(
                "{rel}:{line}: raw .{kind}().unwrap()/expect() (use {helper})"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "raw lock unwraps in production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn no_silent_db_drops_in_prod() {
    let mut violations = Vec::new();
    for path in repo_src_files() {
        let rel = rel_path(&path);
        if is_test_only_file(&rel) || rel == "src/db/migrate.rs" {
            continue;
        }
        let src = fs::read_to_string(&path).expect("read source");
        let prod = mask_prod_rust(&src);
        for (line, method) in find_silent_db_drops(&prod) {
            violations.push(format!(
                "{rel}:{line}: silent `let _ = ...db.{method}(...)` (propagate with `?` or log with `.or_log(...)`)"
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "silent drops of db calls in production code:\n{}",
        violations.join("\n")
    );
}

#[test]
fn guards_catch_violations_and_ignore_tests_and_comments() {
    let sample = r##"
fn prod_bad(shared: &Shared, db: &Db) {
    let _g = shared.inflight.lock().unwrap();
    let cfg = shared
        .config
        .read()
        .expect("cfg");
    let _ = shared.db.meta_set("k", "v");
    let _ = db
        .set_status("t", "done");
    // shared.inflight.lock().unwrap()
    /* let _ = db.meta_set("a", "b"); */
    let _s = "shared.inflight.lock().unwrap() let _ = db.meta_set()";
    let _r = r#"shared.inflight.lock().unwrap() { "#;
    let _ = tx.send(());
    shared.db.meta_set("k", "v").or_log("db.meta_set");
}

#[cfg(test)]
mod tests {
    #[test]
    fn ok_in_tests() {
        let _ = shared.inflight.lock().unwrap();
        let _ = db.set_status("t", "done");
    }
}
"##;
    let prod = mask_prod_rust(sample);
    let locks = find_raw_lock_unwraps(&prod);
    assert_eq!(locks, vec![(3, "lock"), (6, "read")]);
    let drops = find_silent_db_drops(&prod);
    assert_eq!(
        drops,
        vec![(8, "meta_set".to_string()), (9, "set_status".to_string()),]
    );
}

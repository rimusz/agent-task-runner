//! #557: `src/config/schema.rs` is the one table of documented config keys.
//! `docs/CONFIG.md` (the key index) is generated from it and
//! `config/example.toml` must agree with it, so the three cannot drift.
//! After editing the table, `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test
//! config_schema` rewrites the generated part of the docs.
use atr::config::schema::{render_key_index, with_key_index, Key, Place, KEYS};
use std::collections::BTreeSet;

fn repo_file(p: &str) -> String {
    std::fs::read_to_string(format!("{}/{p}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn config_md_key_index_is_generated_from_the_schema_table() {
    let path = format!("{}/docs/CONFIG.md", env!("CARGO_MANIFEST_DIR"));
    let text = repo_file("docs/CONFIG.md");
    let want = with_key_index(&text).expect("docs/CONFIG.md has the schema:key-index markers");
    if std::env::var_os("ATR_UPDATE_SCHEMA_DOCS").is_some() {
        std::fs::write(&path, &want).unwrap();
        return;
    }
    assert!(
        text == want,
        "the key index in docs/CONFIG.md is out of date with src/config/schema.rs; \
         run `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test config_schema`"
    );
    assert!(render_key_index().contains("**Also documented here**"));
}

/// What the example shows for one `(table, key)`: whether it is commented,
/// the value text and the comment lines directly above it.
struct Seen {
    commented: bool,
    value: toml::Value,
    doc: String,
}

/// The table a `[t]`, `[[t]]` or commented `# [t]` line opens.
fn table_name(line: &str) -> Option<String> {
    let head = line
        .trim()
        .trim_start_matches('#')
        .trim_start()
        .split('#')
        .next()
        .unwrap_or("")
        .trim();
    if head.starts_with('[') && head.ends_with(']') && !head.contains(' ') {
        let name = head.trim_matches(|c| c == '[' || c == ']');
        return (!name.is_empty()).then(|| name.to_string());
    }
    None
}

/// A (possibly commented) `key = value` line of any key shape, quoted
/// placeholder keys included; prose that holds an `=` is not.
fn is_toml_line(line: &str) -> bool {
    let body = line.trim().trim_start_matches('#').trim_start();
    body.contains('=') && toml::from_str::<toml::Table>(body).is_ok()
}

fn assignment(line: &str) -> Option<(bool, String, String)> {
    let t = line.trim();
    let (commented, body) = match t.strip_prefix('#') {
        Some(b) => (true, b.trim_start()),
        None => (false, t),
    };
    let (k, v) = body.split_once('=')?;
    let k = k.trim();
    let plain = !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !plain || v.starts_with('=') || v.trim().is_empty() {
        return None;
    }
    toml::from_str::<toml::Table>(body).ok()?;
    Some((commented, k.to_string(), body.to_string()))
}

/// Every plain assignment of the example, by the table it sits under: a
/// commented key whose table does not take it but the top level does is a
/// top-level example (the same rule `tests/readme.rs` uses).
fn example_assignments(text: &str) -> Vec<(String, String, Seen)> {
    let norm = |t: &str| {
        if t.starts_with("labels.") {
            "labels.<name>".to_string()
        } else if t.starts_with("proof.repo.") {
            "proof.repo.<name>".to_string()
        } else {
            t.to_string()
        }
    };
    let (mut live, mut any) = (String::new(), String::new());
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        if let Some(name) = table_name(line) {
            if !line.trim_start().starts_with('#') {
                live = name.clone();
            }
            any = name;
            continue;
        }
        let Some((commented, key, body)) = assignment(line) else {
            continue;
        };
        let mut table = norm(if commented { &any } else { &live });
        if commented && is_unknown(&table, &key) && !is_unknown("", &key) {
            table = String::new();
        }
        let mut doc = Vec::new();
        let mut j = i;
        while j > 0 {
            let above = lines[j - 1].trim();
            if !above.starts_with('#') || is_toml_line(above) || table_name(above).is_some() {
                break;
            }
            let t = above.trim_start_matches('#');
            doc.push(t.strip_prefix(' ').unwrap_or(t));
            j -= 1;
        }
        doc.reverse();
        let (_, v) = body.split_once('=').unwrap();
        // A trailing `# comment` is not part of the value.
        let value = v
            .match_indices(" #")
            .map(|(p, _)| &v[..p])
            .chain(std::iter::once(v))
            .find_map(|c| toml::from_str::<toml::Table>(&format!("x = {c}")).ok())
            .map(|mut t| t.remove("x").unwrap())
            .unwrap();
        out.push((
            table,
            key,
            Seen {
                commented,
                value,
                doc: doc.join("\n"),
            },
        ));
    }
    out
}

fn is_unknown(table: &str, key: &str) -> bool {
    let table = table.replace("<name>", "x");
    let docs = if table.is_empty() {
        vec![format!("{key} = 1\n")]
    } else {
        vec![
            format!("[{table}]\n{key} = 1\n"),
            format!("[[{table}]]\n{key} = 1\n"),
        ]
    };
    docs.iter()
        .any(|d| !atr::config::unknown_keys(d).is_empty())
}

fn type_name(v: &toml::Value) -> &'static str {
    match v {
        toml::Value::String(_) => "string",
        toml::Value::Boolean(_) => "bool",
        toml::Value::Integer(_) => "integer",
        toml::Value::Float(_) => "float",
        toml::Value::Array(_) => "array",
        toml::Value::Table(_) => "table",
        toml::Value::Datetime(_) => "datetime",
    }
}

fn parse_value(text: &str) -> toml::Value {
    toml::from_str::<toml::Table>(&format!("x = {text}"))
        .unwrap_or_else(|e| panic!("schema example `{text}` is not TOML: {e}"))
        .remove("x")
        .unwrap()
}

#[test]
fn the_example_config_agrees_with_the_schema_table() {
    let seen = example_assignments(&repo_file("config/example.toml"));
    let mut problems = Vec::new();
    let mut rows: BTreeSet<(&str, &str)> = BTreeSet::new();
    for k in KEYS.iter().filter(|k| k.place != Place::DocsOnly) {
        if !rows.insert((k.table, k.key)) {
            problems.push(format!("schema lists [{}] {} twice", k.table, k.key));
        }
    }
    let found: BTreeSet<(&str, &str)> = seen
        .iter()
        .map(|(t, k, _)| (t.as_str(), k.as_str()))
        .collect();
    for (t, k) in &found {
        if !rows.contains(&(*t, *k)) {
            problems.push(format!(
                "example has [{t}] {k}, the schema table has no row"
            ));
        }
    }
    for k in KEYS {
        let hit = seen.iter().find(|(t, key, _)| t == k.table && key == k.key);
        match (k.place, hit) {
            (Place::Live | Place::Commented, None) => problems.push(format!(
                "schema row [{}] {} is not in the example",
                k.table, k.key
            )),
            (Place::Live | Place::Commented, Some((_, _, s))) => {
                let live = k.place == Place::Live;
                if live == s.commented {
                    problems.push(format!(
                        "[{}] {}: schema says {:?}, the example has it {}",
                        k.table,
                        k.key,
                        k.place,
                        if s.commented { "commented" } else { "live" }
                    ));
                }
                let want = parse_value(k.example.expect("a row in the example has a value"));
                if want != s.value {
                    problems.push(format!(
                        "[{}] {}: example value differs from the schema",
                        k.table, k.key
                    ));
                }
                if k.ty != type_name(&s.value) {
                    problems.push(format!(
                        "[{}] {}: type is {}, the schema says {}",
                        k.table,
                        k.key,
                        type_name(&s.value),
                        k.ty
                    ));
                }
                if k.doc != s.doc {
                    problems.push(format!(
                        "[{}] {}: the comment above it differs from the schema doc",
                        k.table, k.key
                    ));
                }
            }
            (Place::DocsOnly, Some(_)) => problems.push(format!(
                "[{}] {} is in the example but marked DocsOnly",
                k.table, k.key
            )),
            _ => {}
        }
    }
    assert!(
        problems.is_empty(),
        "config/example.toml vs src/config/schema.rs:\n{}",
        problems.join("\n")
    );
}

/// Validation: every key of the table is a field its config table accepts
/// (the unknown-key check `atr doctor` runs), and the table is not empty of
/// the tables the check can see into.
#[test]
fn every_schema_key_is_a_field_of_its_table() {
    let probe = |t: &str| is_unknown(t, "zz_not_a_key");
    let wrong: Vec<String> = KEYS
        .iter()
        .filter(|k: &&Key| !k.key.starts_with('"') && probe(k.table) && is_unknown(k.table, k.key))
        .map(|k| format!("[{}] {}", k.table, k.key))
        .collect();
    assert!(
        wrong.is_empty(),
        "schema keys that are not config fields: {wrong:?}"
    );
    assert!(KEYS.len() > 250);
}

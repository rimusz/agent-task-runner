//! #557: `src/config/schema.rs` is the one table of config keys. The key
//! index of `docs/CONFIG.md` and `config/example.toml` are generated from it
//! (with `src/config/schema_example.rs`), the "did you mean" vocabulary of the
//! unknown-key check is read from it, and it is checked against what serde
//! accepts and the defaults serde gives. After editing the table,
//! `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test config_schema` rewrites the
//! generated files.
use atr::config::schema::{render_key_index, with_key_index, Dflt, Place, KEYS};
use atr::config::schema_example;
use std::collections::BTreeSet;

fn path(p: &str) -> String {
    format!("{}/{p}", env!("CARGO_MANIFEST_DIR"))
}

fn repo_file(p: &str) -> String {
    std::fs::read_to_string(path(p)).unwrap()
}

fn updating() -> bool {
    std::env::var_os("ATR_UPDATE_SCHEMA_DOCS").is_some()
}

#[test]
fn config_md_key_index_is_generated_from_the_schema_table() {
    let text = repo_file("docs/CONFIG.md");
    let want = with_key_index(&text).expect("docs/CONFIG.md has the schema:key-index markers");
    if updating() {
        std::fs::write(path("docs/CONFIG.md"), &want).unwrap();
        return;
    }
    assert!(
        text == want,
        "the key index in docs/CONFIG.md is out of date with src/config/schema.rs; \
         run `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test config_schema`"
    );
    assert!(render_key_index().contains("**Also documented here**"));
}

#[test]
fn the_example_config_is_generated_from_the_schema_table() {
    let want = schema_example::render();
    if updating() {
        std::fs::write(path("config/example.toml"), &want).unwrap();
        return;
    }
    assert!(
        repo_file("config/example.toml") == want,
        "config/example.toml is out of date with src/config/schema.rs and \
         src/config/schema_example.rs; run `ATR_UPDATE_SCHEMA_DOCS=1 cargo test --test config_schema`"
    );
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
        .unwrap_or_else(|e| panic!("`{text}` is not TOML: {e}"))
        .remove("x")
        .unwrap()
}

/// Every row has its place in the example, and every example line a row.
#[test]
fn rows_and_example_lines_match() {
    let mut problems = Vec::new();
    let mut seen = BTreeSet::new();
    for p in schema_example::LAYOUT {
        let schema_example::Part::Line {
            table,
            key,
            commented,
            value,
            ..
        } = p
        else {
            continue;
        };
        let Some(row) = KEYS.iter().find(|k| k.table == *table && k.key == *key) else {
            problems.push(format!("example line [{table}] {key} has no row"));
            continue;
        };
        // A key that repeats (each `[[provider]]`) is placed on its first line only.
        let first = seen.insert((*table, *key));
        let want = if *commented {
            Place::Commented
        } else {
            Place::Live
        };
        if first && row.place != want {
            problems.push(format!(
                "[{table}] {key}: row says {:?}, example has {want:?}",
                row.place
            ));
        }
        let ty = type_name(&parse_value(value));
        let ok = ty == row.ty || (row.ty == "float" && ty == "integer");
        if !ok {
            problems.push(format!(
                "[{table}] {key}: example value is {ty}, row type is {}",
                row.ty
            ));
        }
    }
    let mut rows = BTreeSet::new();
    for k in KEYS {
        if !rows.insert((k.table, k.key)) {
            problems.push(format!("schema lists [{}] {} twice", k.table, k.key));
        }
        if matches!(k.place, Place::Live | Place::Commented) && !seen.contains(&(k.table, k.key)) {
            problems.push(format!(
                "row [{}] {} has no line in the example",
                k.table, k.key
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Validation: serde and the table accept the same keys. A field with no row,
/// or a row that is not a field (`Placeholder` and `DocsOnly` rows excepted:
/// they name a user-chosen key or a key documented only in prose), fails.
#[test]
fn the_table_has_a_row_for_every_serde_field_and_no_other() {
    let tables = atr::config::serde_tables();
    let is_sub = |table: &str, f: &str| {
        let full = if table.is_empty() {
            f.to_string()
        } else {
            format!("{table}.{f}")
        };
        tables
            .iter()
            .any(|t| t.table == full || t.table.starts_with(&format!("{full}.")))
    };
    let mut problems = Vec::new();
    let mut fields = BTreeSet::new();
    for t in &tables {
        for f in t.fields {
            // A container field (`planner`) may have a row, but needs none.
            fields.insert((t.table, *f));
            if is_sub(t.table, f) {
                continue;
            }
            if !KEYS.iter().any(|k| k.table == t.table && k.key == *f) {
                problems.push(format!(
                    "serde field [{}] {f} has no row in the schema table",
                    t.table
                ));
            }
        }
    }
    for k in KEYS {
        if matches!(k.place, Place::Placeholder) || k.key.starts_with('"') {
            continue;
        }
        // `coding = [...]` under `[hub.allowed_workers]` is a class name.
        if k.table == "hub.allowed_workers" {
            continue;
        }
        if !fields.contains(&(k.table, k.key)) {
            problems.push(format!(
                "schema row [{}] {} is not a serde field",
                k.table, k.key
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A row's default is what serde gives when the key is absent: reading the
/// table with the key set to the default is the same as reading it without.
#[test]
fn every_row_default_is_what_serde_gives() {
    let tables = atr::config::serde_tables();
    let mut problems = Vec::new();
    let mut checked = 0;
    for k in KEYS {
        let Some(t) = tables.iter().find(|t| t.table == k.table) else {
            continue;
        };
        if k.default == Dflt::Required {
            // Without it the table cannot be read, with the rest it can.
            let rest: String = t
                .seed
                .lines()
                .filter(|l| !l.starts_with(&format!("{} =", k.key)))
                .map(|l| format!("{l}\n"))
                .collect();
            if !t.seed.contains(&format!("{} =", k.key)) || (t.parse)(&rest).is_some() {
                problems.push(format!(
                    "[{}] {} is marked required but is not",
                    k.table, k.key
                ));
            }
            continue;
        }
        if k.default == Dflt::Unset && !matches!(k.place, Place::Placeholder) {
            // Not set is an `Option` that is `None`: any value changes it.
            let some = match k.ty {
                "string" => "\"\"",
                "array" => "[]",
                "bool" => "false",
                "integer" => "0",
                "float" => "0.0",
                _ => continue,
            };
            let base = (t.parse)(t.seed).unwrap();
            if (t.parse)(&format!("{}{} = {some}\n", t.seed, k.key)).as_deref()
                == Some(base.as_str())
            {
                problems.push(format!(
                    "[{}] {} is marked unset but has a default",
                    k.table, k.key
                ));
            }
            continue;
        }
        let Dflt::Value(v) = k.default else { continue };
        let base = (t.parse)(t.seed).unwrap_or_else(|| panic!("[{}] does not read", k.table));
        let with = (t.parse)(&format!("{}{} = {v}\n", t.seed, k.key));
        checked += 1;
        if with.as_deref() != Some(base.as_str()) {
            problems.push(format!("[{}] {} = {v} is not the default", k.table, k.key));
        }
        if !k.ty.is_empty() {
            let ty = type_name(&parse_value(v));
            if ty != k.ty && !(k.ty == "float" && ty == "integer") {
                problems.push(format!(
                    "[{}] {}: default is {ty}, row type is {}",
                    k.table, k.key, k.ty
                ));
            }
        }
    }
    assert!(checked > 300, "only {checked} defaults checked");
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The vocabulary of the "did you mean" hint is the table's.
#[test]
fn the_unknown_key_hint_reads_the_table() {
    let u = atr::config::unknown_keys("listn = \"x\"\n");
    assert_eq!(u.len(), 1);
    assert_eq!(u[0].nearest.as_deref(), Some("listen"));
    // A table name is in the vocabulary too.
    let u = atr::config::unknown_keys("plannr = \"off\"\n");
    assert_eq!(u[0].nearest.as_deref(), Some("planner"));
    assert!(atr::config::schema::known_names()
        .iter()
        .any(|n| n == "listen"));
}

//! README commands must exist on the CLI and match `--help`.
use std::collections::BTreeSet;
use std::process::Command;

fn atr() -> Command {
    Command::new(env!("CARGO_BIN_EXE_atr"))
}

fn help(args: &[&str]) -> String {
    let mut cmd = atr();
    cmd.args(args).arg("--help");
    let out = cmd.output().expect("atr --help");
    assert!(
        out.status.success(),
        "atr {} --help failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn section_commands(help: &str, heading: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut in_section = false;
    for line in help.lines() {
        let t = line.trim_end();
        if t.starts_with("Commands:") || t.starts_with("Arguments:") || t.starts_with("Options:") {
            in_section = t.starts_with(heading);
            continue;
        }
        if !in_section || t.is_empty() {
            continue;
        }
        if heading == "Commands:" {
            if let Some(name) = t.split_whitespace().next() {
                if name.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                    names.insert(name.to_string());
                }
            }
        }
        if heading == "Options:" {
            for tok in t.split_whitespace() {
                let tok = tok.trim_end_matches(',');
                if let Some(rest) = tok.strip_prefix("--") {
                    if !rest.is_empty()
                        && rest.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    {
                        names.insert(format!("--{rest}"));
                    }
                } else if tok.starts_with('-') && tok.len() == 2 {
                    names.insert(tok.to_string());
                }
            }
        }
    }
    names
}

fn is_placeholder(tok: &str) -> bool {
    tok.starts_with('<') && tok.ends_with('>')
        || tok.starts_with('[') && tok.ends_with(']')
        || tok == "…"
        || tok == "..."
}

fn tokenize(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote = None::<char>;
    for c in line.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            cur.push(c);
            continue;
        }
        if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn invocations_from_line(line: &str) -> Vec<Vec<String>> {
    let mut found = Vec::new();
    let mut rest = line;
    if let Some((code, comment)) = line.split_once('#') {
        rest = code;
        if let Some(idx) = comment.find("atr ") {
            found.extend(invocations_from_line(&comment[idx..]));
        }
    }
    let rest = rest.trim();
    if rest.is_empty() || rest.starts_with("curl") || rest.contains("releases/download") {
        return found;
    }
    let Some(idx) = rest.find("atr") else {
        return found;
    };
    if idx > 0 {
        let before = rest.as_bytes()[idx - 1];
        if before.is_ascii_alphanumeric() || before == b'-' || before == b'_' || before == b'/' {
            return found;
        }
    }
    let slice = &rest[idx..];
    let stop = slice
        .find('|')
        .or_else(|| slice.find("&&"))
        .unwrap_or(slice.len());
    let tokens = tokenize(slice[..stop].trim());
    if tokens.first().is_some_and(|t| t == "atr") {
        found.push(tokens);
    }
    found
}

fn extract_atr_invocations(text: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.extend(invocations_from_line(line));
            continue;
        }
        let mut buf = line;
        while let Some(start) = buf.find('`') {
            let rest = &buf[start + 1..];
            if let Some(end) = rest.find('`') {
                let inner = &rest[..end];
                if inner.starts_with("atr") {
                    out.extend(invocations_from_line(inner));
                }
                buf = &rest[end + 1..];
            } else {
                break;
            }
        }
    }
    out
}

fn extract_slash_commands(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut buf = text;
    while let Some(start) = buf.find('`') {
        let rest = &buf[start + 1..];
        if let Some(end) = rest.find('`') {
            let inner = rest[..end].trim();
            if let Some(cmd) = inner.strip_prefix('/') {
                let name = cmd
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase()) {
                    out.insert(format!("/{name}"));
                }
            }
            buf = &rest[end + 1..];
        } else {
            break;
        }
    }
    out
}

const TELEGRAM: &[&str] = &[
    "/help",
    "/start",
    "/status",
    "/doctor",
    "/tokens",
    "/tasks",
    "/task",
    "/add",
    "/assistant",
    "/cancel",
    "/retry",
    "/usage",
    "/shadow",
    "/pause",
    "/resume",
    "/providers",
    "/enable",
    "/disable",
    "/config",
    "/repos",
    "/ui",
];

fn validate_invocation(tokens: &[String], top: &BTreeSet<String>, global_flags: &BTreeSet<String>) {
    let shown = tokens.join(" ");
    let mut i = 0;
    while i < tokens.len() && tokens[i].contains('=') && !tokens[i].starts_with('-') {
        i += 1;
    }
    assert_eq!(tokens.get(i).map(String::as_str), Some("atr"), "{shown}");
    i += 1;
    let mut help_args: Vec<&str> = Vec::new();
    let mut flags = global_flags.clone();
    let mut commands = top.clone();
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.starts_with('-') {
            let flag = tok.split('=').next().unwrap();
            assert!(
                flags.contains(flag),
                "README `{shown}`: flag {flag} is not in `atr {} --help` ({flags:?})",
                help_args.join(" ")
            );
            i += 1;
            continue;
        }
        if is_placeholder(tok) {
            i += 1;
            continue;
        }
        if commands.contains(tok.as_str()) {
            help_args.push(tok.as_str());
            let text = help(&help_args);
            commands = section_commands(&text, "Commands:");
            flags = section_commands(&text, "Options:");
            flags.extend(global_flags.iter().cloned());
            i += 1;
            continue;
        }
        // positional (task key, provider name, version, …)
        i += 1;
    }
}

#[test]
fn readme_headings_and_commands_match_help() {
    let readme = std::fs::read_to_string(format!("{}/README.md", env!("CARGO_MANIFEST_DIR")))
        .expect("README.md");
    // The short README links out; the long-form usage lives in docs/.
    let doc = |name: &str| {
        std::fs::read_to_string(format!("{}/docs/{name}", env!("CARGO_MANIFEST_DIR")))
            .unwrap_or_else(|_| panic!("docs/{name}"))
    };
    for heading in [
        "## Install",
        "## Setup",
        "## Your first task",
        "## What you can use it for",
        "## Providers",
        "## More docs",
        "## Trademarks and license",
    ] {
        assert!(
            readme.contains(heading),
            "README must contain heading {heading}"
        );
    }
    for link in ["docs/INSTALL.md", "docs/USE-CASES.md", "docs/USAGE.md"] {
        assert!(readme.contains(link), "README must link {link}");
    }
    let usage = doc("USAGE.md");
    for heading in [
        "### Giving it work",
        "### Hand work to atr",
        "### Watching repos",
        "### Watching and steering",
        "### Using atr from other agents",
        "### Maintenance",
        "## Writing a good task issue",
        "## Telegram",
        "## Dashboard",
        "## Troubleshooting",
    ] {
        assert!(
            usage.contains(heading),
            "docs/USAGE.md must contain heading {heading}"
        );
    }
    assert!(
        doc("INSTALL.md").contains("## Full agent deploy prompt"),
        "docs/INSTALL.md must keep the full deploy prompt"
    );
    let readme = format!(
        "{readme}\n{usage}\n{}\n{}",
        doc("INSTALL.md"),
        doc("USE-CASES.md")
    );
    assert!(
        readme.contains("docs/DESIGN.md"),
        "internals must point at DESIGN.md"
    );
    assert!(
        readme.contains("docs/HOW-IT-WORKS.md"),
        "README must link HOW-IT-WORKS.md"
    );
    assert!(
        readme.contains("docs/CONFIG.md"),
        "README must link CONFIG.md"
    );
    assert!(
        readme.contains("docs/GITHUB.md"),
        "README must link GITHUB.md"
    );
    assert!(
        readme.contains("for:atr"),
        "GitHub watch label must be for:atr"
    );
    for needle in [
        "Using atr from other agents",
        "Claude Code",
        "Codex",
        "Grok Build",
        "atr mcp",
        "GitHub-label method",
    ] {
        assert!(
            readme.contains(needle),
            "README MCP section must mention {needle}"
        );
    }
    let how = std::fs::read_to_string(format!(
        "{}/docs/HOW-IT-WORKS.md",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("docs/HOW-IT-WORKS.md");
    for heading in [
        "## Providers",
        "## Token caching",
        "## Driver, planner, and review",
        "## MCP tool reference",
        "## CI usage",
    ] {
        assert!(
            how.contains(heading),
            "HOW-IT-WORKS must contain heading {heading}"
        );
    }
    for needle in ["ATR_MCP_TOKEN", "POST /mcp", "Authorization", "keepAlive"] {
        assert!(how.contains(needle), "HOW-IT-WORKS must mention {needle}");
    }
    let config = std::fs::read_to_string(format!("{}/docs/CONFIG.md", env!("CARGO_MANIFEST_DIR")))
        .expect("docs/CONFIG.md");
    assert!(config.contains("config.toml"), "{config}");
    assert!(config.contains("[cache]"), "{config}");
    assert!(
        config.contains("--legacy-label"),
        "CONFIG.md must document --legacy-label instead of a hardcoded old LaunchAgent name"
    );
    assert!(
        !config.to_ascii_lowercase().contains("com.rimas"),
        "CONFIG.md must not name a personal legacy LaunchAgent label"
    );
    let github = std::fs::read_to_string(format!("{}/docs/GITHUB.md", env!("CARGO_MANIFEST_DIR")))
        .expect("docs/GITHUB.md");
    let release = std::fs::read_to_string(format!(
        "{}/.github/workflows/release.yml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("release.yml");
    let ci = std::fs::read_to_string(format!(
        "{}/.github/workflows/ci.yml",
        env!("CARGO_MANIFEST_DIR")
    ))
    .expect("ci.yml");
    assert!(
        ci.contains("gitleaks detect") && ci.contains(".gitleaks.toml"),
        "CI must run gitleaks against .gitleaks.toml"
    );
    assert!(
        !release.contains("x86_64-apple-darwin"),
        "macOS releases stay Apple Silicon only"
    );
    assert!(
        release.contains("aarch64-apple-darwin"),
        "macOS Apple Silicon target must stay in release.yml"
    );
    for needle in [
        "gh auth login",
        "GH_TOKEN",
        "Contents",
        "Issues",
        "Pull requests",
        "Metadata",
        "ssh-keygen",
        "ssh -T git@github.com",
        "ATR_SHADOW_GH_TOKEN",
        "never printed",
    ] {
        assert!(
            github.contains(needle),
            "docs/GITHUB.md must mention {needle}"
        );
    }
    assert!(
        how.contains("does **not** run in GitHub Actions"),
        "CI detail belongs in HOW-IT-WORKS"
    );

    let install_help = help(&["service", "install"]);
    assert!(
        install_help.contains("--legacy-label"),
        "atr service install must accept any old LaunchAgent label"
    );

    let top_help = help(&[]);
    let top = section_commands(&top_help, "Commands:");
    let global = section_commands(&top_help, "Options:");
    assert!(top.contains("init"), "{top:?}");
    assert!(top.contains("submit"), "{top:?}");
    assert!(top.contains("add"), "{top:?}");
    assert!(top.contains("providers"), "{top:?}");

    let inv = extract_atr_invocations(&readme);
    assert!(inv.len() >= 12, "expected many atr examples, got {inv:?}");
    for tokens in &inv {
        validate_invocation(tokens, &top, &global);
    }

    const IGNORE_SLASH: &[&str] = &[
        "/command",
        "/sh",
        "/newbot",
        "/connect",
        "/review",
        "/mcp",
        "/provider",
        "/model",
        "/effort",
        "/context",
        "/repo",
        "/new",
        "/quit",
        "/cli",
        "/status",
        "/help",
        "/atr",
        "/compact",
        "/plan",
    ];
    for cmd in extract_slash_commands(&readme) {
        if IGNORE_SLASH.contains(&cmd.as_str()) {
            continue;
        }
        assert!(
            TELEGRAM.contains(&cmd.as_str()),
            "README documents unknown Telegram command {cmd}"
        );
    }
}

#[test]
fn extract_covers_subcommand_and_flags() {
    let sample = r#"
```bash
atr init --yes
atr providers move claude --to 1
atr usage --period month --by provider
```
Use `atr cancel my-task --force` or `atr --config ~/.config/atr/config.toml status`.
"#;
    let inv = extract_atr_invocations(sample);
    let joined: Vec<String> = inv.iter().map(|t| t.join(" ")).collect();
    assert!(joined.iter().any(|s| s == "atr init --yes"), "{joined:?}");
    assert!(
        joined
            .iter()
            .any(|s| s.contains("providers move") && s.contains("--to")),
        "{joined:?}"
    );
    assert!(
        joined
            .iter()
            .any(|s| s.contains("cancel") && s.contains("--force")),
        "{joined:?}"
    );
}

// ---------------------------------------------------------------------------
// #259: the hub keys in docs/CONFIG.md, in config/example.toml and in the
// config structs are the same list.

/// `(table, key)` for every assignment in a TOML text, commented-out example
/// lines (`# key = value`, `# [table]`) included. A header alone is recorded
/// as `(table, "")`. Prose comments are skipped: a key is lowercase letters,
/// digits and `_`, or a quoted string, at the start of the line.
fn toml_keys(text: &str) -> BTreeSet<(String, String)> {
    let mut table = String::new();
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let Some(item) = toml_item(line) else {
            continue;
        };
        match item {
            TomlItem::Table(t) => {
                out.insert((t.clone(), String::new()));
                table = t;
            }
            TomlItem::Key(k) => {
                out.insert((table.clone(), k));
            }
        }
    }
    out
}

enum TomlItem {
    Table(String),
    Key(String),
}

fn toml_item(line: &str) -> Option<TomlItem> {
    let l = line.trim();
    let l = l.strip_prefix('#').map(str::trim_start).unwrap_or(l);
    let head = l.split('#').next().unwrap_or("").trim();
    if head.starts_with('[') && head.ends_with(']') && !head.contains(' ') {
        let name = head.trim_matches(|c| c == '[' || c == ']');
        return (!name.is_empty()).then(|| TomlItem::Table(name.to_string()));
    }
    let (k, v) = l.split_once('=')?;
    let k = k.trim();
    if v.starts_with('=') || v.trim().is_empty() {
        return None;
    }
    let plain = !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    let quoted = k.len() > 2 && k.starts_with('"') && k.ends_with('"') && !k[1..].contains(' ');
    (plain || quoted).then(|| TomlItem::Key(k.trim_matches('"').to_string()))
}

/// The ```toml blocks of a Markdown text, each read on its own.
fn doc_toml_keys(md: &str) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    let mut block: Option<String> = None;
    for line in md.lines() {
        let t = line.trim();
        match &mut block {
            None if t == "```toml" => block = Some(String::new()),
            None => {}
            Some(b) if t == "```" => {
                out.extend(toml_keys(b));
                block = None;
            }
            Some(b) => {
                b.push_str(line);
                b.push('\n');
            }
        }
    }
    out
}

/// Tables an operator writes for a hub and its workers.
fn is_hub_table(table: &str) -> bool {
    table == "hub"
        || table.starts_with("hub.")
        || ["worker", "hub_report", "shared_config", "dashboard"].contains(&table)
}

/// Tables whose keys are the operator's own names (repos, classes), not
/// settings: only the table itself is compared.
fn is_free_form(table: &str) -> bool {
    table == "hub.allowed_workers" || table == "hub.author_agents"
}

fn hub_keys(all: BTreeSet<(String, String)>) -> BTreeSet<(String, String)> {
    all.into_iter()
        .filter(|(t, k)| is_hub_table(t) && (k.is_empty() || !is_free_form(t)))
        .collect()
}

fn repo_file(rel: &str) -> String {
    std::fs::read_to_string(format!("{}/{rel}", env!("CARGO_MANIFEST_DIR")))
        .unwrap_or_else(|e| panic!("{rel}: {e}"))
}

fn show(keys: &[&(String, String)]) -> String {
    keys.iter()
        .map(|(t, k)| {
            if k.is_empty() {
                format!("[{t}]")
            } else {
                format!("[{t}] {k}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn toml_keys_reads_live_and_commented_lines_and_skips_prose() {
    let got = toml_keys(
        r#"
listen = "127.0.0.1:7420"
[dashboard]
enabled = true
# Empty = atr looks for a Serve address. `bind = "x"` is not a key here.
# worker_page = false   # default
# [hub]
# enabled = true
# [[worker]]
# name = "mini"
# [hub.allowed_workers]
# "owner/my-repo" = ["mini"]
# See [hub] above. a == b
"#,
    );
    let want: BTreeSet<(String, String)> = [
        ("", "listen"),
        ("dashboard", ""),
        ("dashboard", "enabled"),
        ("dashboard", "worker_page"),
        ("hub", ""),
        ("hub", "enabled"),
        ("worker", ""),
        ("worker", "name"),
        ("hub.allowed_workers", ""),
        ("hub.allowed_workers", "owner/my-repo"),
    ]
    .iter()
    .map(|(t, k)| (t.to_string(), k.to_string()))
    .collect();
    assert_eq!(got, want);
}

/// #259: a hub key documented in docs/CONFIG.md is in config/example.toml,
/// and the other way round.
#[test]
fn hub_keys_in_config_md_and_the_example_config_are_the_same() {
    let docs = hub_keys(doc_toml_keys(&repo_file("docs/CONFIG.md")));
    let example = hub_keys(toml_keys(&repo_file("config/example.toml")));
    for table in ["hub", "worker", "hub_report", "shared_config", "dashboard"] {
        assert!(
            docs.contains(&(table.to_string(), String::new())),
            "docs/CONFIG.md has no ```toml block with [{table}]"
        );
    }
    let missing: Vec<_> = docs.difference(&example).collect();
    assert!(
        missing.is_empty(),
        "documented in docs/CONFIG.md, missing in config/example.toml (add a commented example line): {}",
        show(&missing)
    );
    let undocumented: Vec<_> = example.difference(&docs).collect();
    assert!(
        undocumented.is_empty(),
        "in config/example.toml, missing in a ```toml block of docs/CONFIG.md: {}",
        show(&undocumented)
    );
}

/// #259: every hub key the config structs accept has an example line, so a
/// new key cannot be added without one.
#[test]
fn every_hub_key_the_config_accepts_is_in_the_example_config() {
    let example = toml_keys(&repo_file("config/example.toml"));
    let has_table = |t: &str| example.contains(&(t.to_string(), String::new()));
    let mut missing = Vec::new();
    for (table, fields) in atr::config::hub_table_fields() {
        // `[hub.cost]` has one table per class, each with the same keys.
        let tables: Vec<String> = if table == "hub.cost" {
            example
                .iter()
                .filter(|(t, k)| k.is_empty() && t.starts_with("hub.cost."))
                .map(|(t, _)| t.clone())
                .collect()
        } else {
            vec![table.to_string()]
        };
        assert!(
            !tables.is_empty() && tables.iter().all(|t| has_table(t)),
            "config/example.toml has no [{table}] example"
        );
        for t in &tables {
            for f in fields {
                // A key, or a table of its own (`[hub.router]`, `[hub.cost.coding]`).
                let sub = format!("{t}.{f}");
                let found = example.iter().any(|(et, ek)| {
                    (et == t && ek == f) || *et == sub || et.starts_with(&format!("{sub}."))
                });
                if !found {
                    missing.push(format!("[{t}] {f}"));
                }
            }
        }
    }
    assert!(
        missing.is_empty(),
        "config keys with no line in config/example.toml: {}",
        missing.join(", ")
    );
}

/// The lines of the example between two marker lines, with every commented
/// table header and key turned into a live one. Prose stays a comment.
fn uncomment_between(text: &str, from: &str, to: &str) -> String {
    let mut on = false;
    let mut out = String::new();
    for line in text.lines() {
        if line.contains(from) {
            on = true;
        } else if on && line.contains(to) {
            on = false;
        } else if on && line.starts_with("# ") && toml_item(line).is_some() {
            out.push_str(&line[2..]);
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    assert!(!on, "no line with {to:?} after {from:?}");
    assert_ne!(out.trim_end(), text.trim_end(), "no line with {from:?}");
    out
}

/// #259: the example ships with the hub off, and its commented hub blocks
/// load as written once the `# ` is removed.
#[test]
fn hub_examples_in_the_example_config_load_when_uncommented() {
    let text = repo_file("config/example.toml");
    let plain = atr::config::parse_config_toml(&text).unwrap();
    assert!(!plain.hub.enabled && plain.workers.is_empty());
    assert!(plain.hub_report.hub_url.is_empty());
    assert!(!plain.shared_config.serve && plain.shared_config.hub_url.is_empty());
    assert!(plain.dashboard.public_url.is_empty() && !plain.dashboard.worker_page);

    const HUB: &str = "---- In hub.toml";
    const WORKER: &str = "---- In this file";
    const END: &str = "# -----------------";
    let hub = atr::config::parse_config_toml(&uncomment_between(&text, HUB, WORKER))
        .expect("the hub.toml example");
    assert!(hub.hub.enabled);
    let names: Vec<_> = hub.workers.iter().map(|w| w.name.as_str()).collect();
    assert_eq!(names, ["mini", "m1"]);
    assert_eq!(hub.workers[0].status_url, "http://127.0.0.1:7420/status");
    assert!(hub.shared_config.serve);
    assert!(hub.hub_report.hub_url.is_empty(), "a hub does not report");
    assert!(
        atr::config::unknown_keys(&uncomment_between(&text, HUB, WORKER)).is_empty(),
        "the hub.toml example has a key atr does not know"
    );

    let worker_text = uncomment_between(&text, WORKER, END);
    let worker = atr::config::parse_config_toml(&worker_text).expect("the worker example");
    assert!(!worker.hub.enabled);
    assert_eq!(worker.hub_report.hub_url, "http://127.0.0.1:7421");
    assert_eq!(worker.hub_report.worker, "mini");
    assert_eq!(worker.shared_config.hub_url, "http://127.0.0.1:7421");
    assert!(atr::config::unknown_keys(&worker_text).is_empty());
}

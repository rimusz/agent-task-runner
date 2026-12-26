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

/// Chat commands, from the one command table (#400): names and aliases.
fn telegram_commands() -> Vec<String> {
    atr::telegram::command_table::TABLE
        .iter()
        .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
        .map(|n| format!("/{n}"))
        .collect()
}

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
            telegram_commands().contains(&cmd),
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
# name = "mhost"
# [hub.allowed_workers]
# "owner/my-repo" = ["mhost"]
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
    assert_eq!(names, ["mhost", "m1"]);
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
    assert_eq!(worker.hub_report.worker, "mhost");
    assert_eq!(worker.shared_config.hub_url, "http://127.0.0.1:7421");
    assert!(atr::config::unknown_keys(&worker_text).is_empty());
}

// ---------------------------------------------------------------------------
// #507: every backticked or shell-fenced `atr <word>` across README.md,
// docs/ and skills/ names a real subcommand in `atr --help`.

/// Backticked phrases that start with `atr <word>` but are prose, output text,
/// or an explicit "this command does not exist" note rather than a CLI call.
fn is_non_command_atr_span(span: &str) -> bool {
    matches!(
        span,
        "atr on PATH"
            | "atr behind the hub"
            | "atr newer than the hub"
            | "atr assistant"
            | "atr unlock"
    ) || span.starts_with("atr is not running")
        || span.starts_with("atr review (")
        || span.starts_with("atr code (")
}

fn is_subcommand_word(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_lowercase())
        && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
}

fn is_env_assignment(tok: &str) -> bool {
    tok.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && k.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    })
}

fn subcommand_from_segment(seg: &str) -> Option<&str> {
    let mut it = seg.split_whitespace().peekable();
    while it.peek().is_some_and(|t| is_env_assignment(t)) {
        it.next();
    }
    if it.next()? != "atr" {
        return None;
    }
    while let Some(&tok) = it.peek() {
        if tok == "--allow-newer-db" || tok.starts_with("--config=") {
            it.next();
        } else if tok == "--config" {
            it.next();
            it.next()?;
        } else {
            break;
        }
    }
    let word = it.next()?;
    is_subcommand_word(word).then_some(word)
}

fn split_shell_segments(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let sep_len = if bytes[i..].starts_with(b"&&") || bytes[i..].starts_with(b"||") {
            2
        } else if bytes[i] == b';' {
            1
        } else if bytes[i..].starts_with(b" | ") {
            3
        } else {
            0
        };
        if sep_len > 0 {
            out.push(&s[start..i]);
            i += sep_len;
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(&s[start..]);
    out
}

fn is_shell_fence_lang(lang: &str) -> bool {
    matches!(lang, "" | "sh" | "bash" | "zsh" | "shell" | "console")
}

/// Extract `(1-based line, subcommand, raw snippet)` for every `atr <word>`
/// command in inline backticks or shell code fences.
fn doc_atr_subcommands(text: &str) -> Vec<(usize, String, String)> {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut shell_fence = false;
    for (idx, line) in text.lines().enumerate() {
        let lineno = idx + 1;
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                let lang = rest.split_whitespace().next().unwrap_or("");
                shell_fence = is_shell_fence_lang(lang);
            } else {
                in_fence = false;
                shell_fence = false;
            }
            continue;
        }
        if in_fence {
            if !shell_fence || trimmed.starts_with('#') {
                continue;
            }
            let code = trimmed
                .split_once(" #")
                .map_or(trimmed, |(before, _)| before)
                .trim();
            for seg in split_shell_segments(code) {
                if let Some(word) = subcommand_from_segment(seg) {
                    out.push((lineno, word.to_string(), seg.trim().to_string()));
                }
            }
            continue;
        }
        let mut buf = line;
        while let Some(start) = buf.find('`') {
            let rest = &buf[start + 1..];
            let Some(end) = rest.find('`') else {
                break;
            };
            let inner = rest[..end].trim();
            if !is_non_command_atr_span(inner) {
                for seg in split_shell_segments(inner) {
                    if let Some(word) = subcommand_from_segment(seg) {
                        out.push((lineno, word.to_string(), inner.to_string()));
                    }
                }
            }
            buf = &rest[end + 1..];
        }
    }
    out
}

fn collect_md_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.expect("read_dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_md_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            out.push(path);
        }
    }
}

#[test]
fn doc_atr_subcommands_catches_unknown_and_skips_non_commands() {
    let sample = r#"
Use `atr tasks <key>`, `atr show <key>`, `atr run`, `ATR_CONFIG=hub.toml atr bogus`,
`atr --allow-newer-db bogus`, `atr --config /tmp/c.toml bogus`, `atr review <key>`,
`echo hi | atr piped`.
Ignore `atr --version`, `atr --repo .`, `atr <command>`, `atr 0.1.81`,
`atr hub: more than one class label`, `atr on PATH`, `atr behind the hub`,
`atr newer than the hub`, `atr assistant`, `atr is not running at …`,
`atr review (cli) <sha>: PASS|CHANGES`, `atr code (`, and `atr unlock`.
```sh
# atr commented
atr service restart && atr fake-shell
```
```toml
atr = ["rhost"]
```
"#;
    let words: Vec<String> = doc_atr_subcommands(sample)
        .into_iter()
        .map(|(_, w, _)| w)
        .collect();
    assert_eq!(
        words,
        vec![
            "tasks",
            "show",
            "run",
            "bogus",
            "bogus",
            "bogus",
            "review",
            "piped",
            "service",
            "fake-shell",
        ]
    );
}

#[test]
fn all_docs_and_skills_atr_commands_exist_in_help() {
    let top_help = help(&[]);
    let top = section_commands(&top_help, "Commands:");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("README.md")];
    collect_md_files(&root.join("docs"), &mut files);
    collect_md_files(&root.join("skills"), &mut files);
    collect_md_files(&root.join("plugins"), &mut files);
    assert!(
        files.len() >= 15,
        "expected docs and skills files, got {}",
        files.len()
    );

    let mut checked = 0usize;
    let mut unknown = Vec::new();
    for path in &files {
        let rel = path.strip_prefix(root).unwrap_or(path);
        let text =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", rel.display()));
        for (lineno, word, snippet) in doc_atr_subcommands(&text) {
            checked += 1;
            if !top.contains(&word) {
                unknown.push(format!(
                    "{}:{lineno}: `{word}` in `{snippet}`",
                    rel.display()
                ));
            }
        }
    }
    assert!(checked >= 100, "expected many atr commands, got {checked}");
    assert!(
        unknown.is_empty(),
        "unknown `atr` subcommand(s) in docs/skills (not in `atr --help`):\n{}",
        unknown.join("\n")
    );
}

/// The CONFIG.md key index lists every assignment in config/example.toml
/// (read by `toml_keys`) once, and nothing else above "Also documented here".
/// Every entry, including those under "Also documented here", must be a real
/// field of its table (the same unknown-key check `atr doctor` runs).
/// Placeholder tables (`labels.<name>`, `proof.repo.<name>`) and quoted
/// `true` when the unknown-key check `atr doctor` runs reports `key` in
/// `table` (`""` = top level). `[t]` and `[[t]]` are both tried because the
/// caller does not say which a table is; `<name>` stands for any name.
fn unknown_in(table: &str, key: &str) -> bool {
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

/// `true` when a (possibly commented) line is a TOML `key = value`, not prose
/// that happens to hold an `=`.
fn is_toml_assignment(line: &str) -> bool {
    let l = line.trim_start();
    let l = l.strip_prefix('#').unwrap_or(l);
    toml::from_str::<toml::Table>(l).is_ok()
}

/// example keys (`"owner/<repo>"`) are matched by their table or skipped.
/// A commented line whose value is not TOML (`# record = store results ...`)
/// is prose, not an example key. A commented example key that its table does
/// not accept but the top level does is a top-level example.
#[test]
fn config_md_key_index_matches_the_example_config() {
    let plain = |k: &str| {
        !k.is_empty()
            && k.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let norm = |t: &str| {
        if t.starts_with("labels.") {
            "labels.<name>".to_string()
        } else if t.starts_with("proof.repo.") {
            "proof.repo.<name>".to_string()
        } else {
            t.to_string()
        }
    };
    // An uncommented key belongs to the last uncommented table header (a
    // commented `# [table]` does not open a table for a real parse); a
    // commented example key belongs to the last header of either kind.
    let example: BTreeSet<(String, String)> = {
        let (mut live, mut any) = (String::new(), String::new());
        let mut out = BTreeSet::new();
        for line in repo_file("config/example.toml").lines() {
            let commented = line.trim_start().starts_with('#');
            match toml_item(line) {
                Some(TomlItem::Table(t)) => {
                    if !commented {
                        live = t.clone();
                    }
                    any = t;
                }
                Some(TomlItem::Key(k)) if plain(&k) => {
                    if commented && !is_toml_assignment(line) {
                        continue;
                    }
                    let mut t = norm(if commented { &any } else { &live });
                    if commented && unknown_in(&t, &k) && !unknown_in("", &k) {
                        t = String::new();
                    }
                    out.insert((t, k));
                }
                _ => {}
            }
        }
        out
    };

    let md = repo_file("docs/CONFIG.md");
    let section: Vec<&str> = md
        .lines()
        .skip_while(|l| *l != "### Key index")
        .skip(1)
        .take_while(|l| !l.starts_with("### "))
        .collect();
    assert!(!section.is_empty(), "docs/CONFIG.md has no ### Key index");
    let also_at = section
        .iter()
        .position(|l| l.starts_with("**Also documented here"))
        .unwrap_or(section.len());
    // `- `[table] key` — ...` lines as (table, key); plain keys only.
    let entries = |lines: &[&str]| {
        let mut out = BTreeSet::new();
        for line in lines {
            let Some(rest) = line.strip_prefix("- `") else {
                continue;
            };
            let Some((entry, _)) = rest.split_once('`') else {
                continue;
            };
            let (table, key) = match entry.strip_prefix('[') {
                Some(_) => {
                    let (t, k) = entry.split_once("] ").expect("`[table] key` entry");
                    let t = t.trim_start_matches('[');
                    let t = t.strip_suffix(']').unwrap_or(t);
                    (t.to_string(), k.to_string())
                }
                None => (String::new(), entry.to_string()),
            };
            if plain(&key) {
                assert!(
                    out.insert((table.clone(), key.clone())),
                    "key index lists [{table}] {key} twice"
                );
            }
        }
        out
    };
    let index = entries(&section[..also_at]);
    let also = entries(&section[also_at..]);
    assert!(
        !also.is_empty(),
        "the key index has no \"Also documented here\" entries"
    );
    let both: Vec<_> = index.intersection(&also).collect();
    assert!(
        both.is_empty(),
        "key index lists these both above and under \"Also documented here\": {both:?}"
    );
    let missing: Vec<_> = example.difference(&index).collect();
    let extra: Vec<_> = index.difference(&example).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "CONFIG.md key index vs config/example.toml: missing {missing:?}, not in the example {extra:?}"
    );

    // Every indexed (table, key), including the "Also documented here"
    // entries, is a real field: a one-line document for
    // that table has no unknown key. A key that is not a field is reported
    // whatever its value; a real one is not (a wrong value type is a parse
    // error, which reports nothing). `[t]` and `[[t]]` are both tried
    // because the index does not say which a table is.
    // A table where a made-up key is not reported (a map of user-chosen
    // names, or a table the doctor check cannot see into) cannot be checked.
    let all: BTreeSet<&(String, String)> = index.iter().chain(also.iter()).collect();
    let tables: BTreeSet<&String> = all.iter().map(|(t, _)| t).collect();
    let checked: BTreeSet<&String> = tables
        .iter()
        .copied()
        .filter(|t| unknown_in(t, "zz_not_a_key"))
        .collect();
    for t in ["", "ui", "selfheal", "update", "telegram.agent", "lessons"] {
        assert!(
            checked.iter().any(|c| c.as_str() == t),
            "the schema check cannot tell a bad key in [{t}]; fix the check"
        );
    }
    let wrong: Vec<_> = all
        .iter()
        .filter(|(t, k)| checked.contains(t) && unknown_in(t, k))
        .map(|(t, k)| format!("[{t}] {k}"))
        .collect();
    assert!(
        wrong.is_empty(),
        "CONFIG.md key index names keys that are not fields of that table: {wrong:?}"
    );
}

/// The version in `docs/INSTALL.md`'s manual install example must be the top
/// release in `CHANGELOG.md`, so the changelog cut (docs/RELEASING.md) bumps
/// it in the same commit (#661).
#[test]
fn install_example_pins_the_latest_changelog_release() {
    let changelog = repo_file("CHANGELOG.md");
    let latest = changelog
        .lines()
        .find_map(|l| l.strip_prefix("## v"))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("CHANGELOG.md has a `## vX.Y.Z (date)` release heading");
    let install = repo_file("docs/INSTALL.md");
    let pins: Vec<&str> = install
        .lines()
        .filter_map(|l| l.trim().strip_prefix("ver="))
        .collect();
    assert!(
        !pins.is_empty(),
        "docs/INSTALL.md lost its `ver=` manual install line"
    );
    for pin in pins {
        assert_eq!(
            pin, latest,
            "docs/INSTALL.md pins ver={pin}, but the latest CHANGELOG.md release is v{latest}: \
             bump the manual install example in the changelog cut (docs/RELEASING.md)"
        );
    }
}

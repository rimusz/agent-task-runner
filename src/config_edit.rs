use crate::util::sighup_daemon_for;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub key: String,
    pub old: String,
    pub new: String,
}

pub fn is_secret_key(key: &str) -> bool {
    key.split('.').any(is_secret_segment)
}

fn is_secret_segment(seg: &str) -> bool {
    let s = seg.trim().to_ascii_lowercase();
    s.contains("token")
        || s.contains("secret")
        || s.contains("password")
        || s.contains("api_key")
        || s.contains("apikey")
}

fn refuse_secret(key: &str) -> Result<()> {
    if is_secret_key(key) {
        bail!("refused: secret keys are not readable or settable via Telegram");
    }
    Ok(())
}

pub fn backup_config(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        bail!("no config at {}", path.display());
    }
    let dest = {
        let mut name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_else(|| "config.toml".into());
        name.push(".bak");
        path.with_file_name(name)
    };
    crate::util::copy_file(path, &dest)?;
    Ok(dest)
}

pub fn get_value(path: &Path, key: &str) -> Result<String> {
    refuse_secret(key)?;
    let key = normalize_key(key)?;
    let doc = read_doc(path)?;
    if let Some(v) = lookup(&doc, &key) {
        return Ok(v);
    }
    if key_is_known(path, &key)? {
        return Ok("(unset)".into());
    }
    bail!("unknown config key `{key}`")
}

pub fn preview_set(path: &Path, key: &str, value: &str) -> Result<Change> {
    refuse_secret(key)?;
    let key = normalize_key(key)?;
    let mut doc = read_doc(path)?;
    let old = lookup(&doc, &key).unwrap_or_else(|| "(unset)".into());
    let before = doc.to_string();
    set_in_doc(&mut doc, &key, &parse_value(value)?)?;
    check_edit(&before, &doc.to_string())?;
    let new = lookup(&doc, &key).unwrap_or_else(|| value.to_string());
    Ok(Change { key, old, new })
}

pub fn apply_set(path: &Path, key: &str, value: &str) -> Result<Change> {
    locked(path, || apply_set_unlocked(path, key, value))
}

fn apply_set_unlocked(path: &Path, key: &str, value: &str) -> Result<Change> {
    let change = preview_set(path, key, value)?;
    backup_config(path)?;
    let mut doc = read_doc(path)?;
    let before = doc.to_string();
    set_in_doc(&mut doc, &change.key, &parse_value(value)?)?;
    let text = doc.to_string();
    check_edit(&before, &text)?;
    write_atomic(path, &text)?;
    sighup_ok(path);
    Ok(change)
}

/// Run one read-modify-write of the config file at `path` with an exclusive
/// lock on `.<file name>.lock` beside it (#555): two edits at once (a chat
/// `/drain` on the hub, `atr config set` in a shell, a second chat command)
/// each read the file the other wrote, and none is lost. Another process
/// waits too. Re-entrant on one thread: an edit that calls another edit of
/// the same file does not wait for itself.
pub fn locked<R>(path: &Path, f: impl FnOnce() -> Result<R>) -> Result<R> {
    let lock_path = lock_path(path);
    if HELD.with(|h| h.borrow().contains(&lock_path)) {
        return f();
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    HELD.with(|h| h.borrow_mut().insert(lock_path.clone()));
    // Given back on drop, so a panic in `f` (caught by `spawn_blocking`,
    // which reuses the thread) does not leave the path marked held.
    let _held = Held {
        path: lock_path,
        file,
    };
    f()
}

thread_local! {
    /// The lock files this thread holds now ([`locked`]).
    static HELD: std::cell::RefCell<std::collections::HashSet<PathBuf>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// One lock taken by [`locked`]: unmarked and unlocked on drop.
struct Held {
    path: PathBuf,
    file: std::fs::File,
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = HELD.try_with(|h| h.borrow_mut().remove(&self.path));
        let _ = self.file.unlock();
    }
}

/// Result of [`replace_if_one_of`]: whether the file still matched an
/// expected snapshot and was replaced, or had changed in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaceOutcome {
    Written,
    Changed,
}

/// Check under [`locked`] that the config file at `path` still holds `was`,
/// the text a plan was made from (#594). Callers guarding a subsequent
/// mutation should hold [`locked`] across both this check and the mutation
/// (it is re-entrant on one thread) so an edit cannot slip in between.
pub fn check_unchanged(path: &Path, was: &str) -> Result<()> {
    locked(path, || {
        let now =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if now != was {
            bail!(
                "{} changed since this plan was made; nothing was changed, run the command again",
                path.display()
            );
        }
        Ok(())
    })
}

/// Write `text` over the config file at `path` under [`locked`], but only
/// while it still holds one of `expected` (#594): an edit in between (a
/// chat `/drain`, `atr config set`) is never overwritten. Returns
/// [`ReplaceOutcome::Changed`] without touching `path` when the file no
/// longer matches any entry in `expected`.
pub fn replace_if_one_of(path: &Path, expected: &[&str], text: &str) -> Result<ReplaceOutcome> {
    locked(path, || {
        let now =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if !expected.iter().any(|e| *e == now) {
            return Ok(ReplaceOutcome::Changed);
        }
        write_atomic(path, text)?;
        Ok(ReplaceOutcome::Written)
    })
}

/// Write `text` over the config file at `path` under [`locked`], but only
/// while it still holds `was`, the text a plan was made from (#594): an
/// edit in between (a chat `/drain`, `atr config set`) is never overwritten
/// by a plan that did not see it.
pub fn replace_if_unchanged(path: &Path, was: &str, text: &str) -> Result<()> {
    match replace_if_one_of(path, &[was], text)? {
        ReplaceOutcome::Written => Ok(()),
        ReplaceOutcome::Changed => bail!(
            "{} changed since this plan was made; nothing was written to it, run the command again",
            path.display()
        ),
    }
}

/// `.<file name>.lock` beside the config file.
fn lock_path(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    dir.join(format!(".{name}.lock"))
}

pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    // Per process and call (#555): two threads never share a temp file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = dir.join(format!(
        ".{}.{}.{seq}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml"),
        std::process::id()
    ));
    let prev_perms = std::fs::metadata(path).ok().map(|m| m.permissions());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(ref perms) = prev_perms {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(perms.mode() & 0o777);
    }
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("write {}", tmp.display()))?;
    let res = (|| -> Result<()> {
        std::io::Write::write_all(&mut f, text.as_bytes())
            .with_context(|| format!("write {}", tmp.display()))?;
        drop(f);
        if let Some(perms) = prev_perms {
            std::fs::set_permissions(&tmp, perms)
                .with_context(|| format!("chmod {}", tmp.display()))?;
        }
        std::fs::rename(&tmp, path)
            .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn normalize_key(key: &str) -> Result<String> {
    let key = key.trim();
    if key.is_empty() {
        bail!("empty key");
    }
    if key.contains("..") || key.starts_with('.') || key.ends_with('.') {
        bail!("invalid key `{key}`");
    }
    Ok(key.to_string())
}

fn parse_value(raw: &str) -> Result<Value> {
    let t = raw.trim();
    if t == "true" {
        return Ok(Value::from(true));
    }
    if t == "false" {
        return Ok(Value::from(false));
    }
    if let Ok(n) = t.parse::<i64>() {
        return Ok(Value::from(n));
    }
    if let Ok(f) = t.parse::<f64>() {
        if f.is_finite() {
            return Ok(Value::from(f));
        }
    }
    if t.starts_with('[') && t.ends_with(']') {
        let parsed = format!("v = {t}")
            .parse::<DocumentMut>()
            .with_context(|| format!("parse value {t}"))?;
        if let Some(v) = parsed.get("v").and_then(|i| i.as_value()) {
            return Ok(v.clone());
        }
    }
    let s = if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    };
    Ok(Value::from(s))
}

pub(crate) fn read_doc(path: &Path) -> Result<DocumentMut> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    text.parse()
        .with_context(|| format!("parse {}", path.display()))
}

fn key_is_known(path: &Path, key: &str) -> Result<bool> {
    let mut doc = read_doc(path)?;
    if set_in_doc(&mut doc, key, &Value::from("x")).is_err() {
        return Ok(false);
    }
    let before = read_doc(path)?.to_string();
    match check_edit(&before, &doc.to_string()) {
        Ok(()) => Ok(true),
        Err(e) => Ok(!e.to_string().contains("unknown config key")),
    }
}

/// The edited text must parse, and the edit must not add a key this binary
/// does not know (unknown keys already in the file, e.g. from a newer atr,
/// are left alone).
fn check_edit(before: &str, after: &str) -> Result<()> {
    let cfg = crate::config::parse_config_toml(after)?;
    let old = crate::config::unknown_keys(before);
    if let Some(k) = cfg.unknown_keys.iter().find(|k| !old.contains(k)) {
        match &k.nearest {
            Some(n) => bail!(
                "unknown config key `{}`; nearest valid key is `{n}`",
                k.path
            ),
            None => bail!("unknown config key `{}`", k.path),
        }
    }
    Ok(())
}

fn lookup(doc: &DocumentMut, key: &str) -> Option<String> {
    let parts: Vec<&str> = key.split('.').collect();
    let item = if parts.first().copied() == Some("provider") && parts.len() >= 3 {
        let table = find_named_table(doc, "provider", parts[1])?;
        walk_table(table, &parts[2..])?
    } else if parts.first().copied() == Some("repo") && parts.len() >= 3 {
        let table = find_named_table(doc, "repo", parts[1])?;
        walk_table(table, &parts[2..])?
    } else if parts.first().copied() == Some("worker") && parts.len() >= 3 {
        let table = find_named_table(doc, "worker", parts[1])?;
        walk_table(table, &parts[2..])?
    } else {
        walk_table(doc.as_table(), &parts)?
    };
    Some(fmt_item(item))
}

fn find_named_table<'a>(doc: &'a DocumentMut, kind: &str, name: &str) -> Option<&'a Table> {
    let arr = doc.get(kind)?.as_array_of_tables()?;
    arr.iter()
        .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
}

fn walk_table<'a>(table: &'a Table, path: &[&str]) -> Option<&'a Item> {
    if path.is_empty() {
        return None;
    }
    let mut cur = table.get(path[0])?;
    for p in &path[1..] {
        cur = cur.get(p)?;
    }
    Some(cur)
}

fn fmt_item(item: &Item) -> String {
    match item {
        Item::Value(v) => redact_value(v).to_string().trim().to_string(),
        Item::None => "(unset)".into(),
        Item::Table(t) => {
            let mut clean = t.clone();
            scrub_secret_table(&mut clean);
            clean.to_string().trim().to_string()
        }
        Item::ArrayOfTables(arr) => {
            let mut clean = arr.clone();
            for t in clean.iter_mut() {
                scrub_secret_table(t);
            }
            clean.to_string().trim().to_string()
        }
    }
}

fn redact_value(v: &Value) -> Value {
    match v {
        Value::InlineTable(it) => {
            let mut clean = it.clone();
            let secret_keys: Vec<String> = clean
                .iter()
                .filter(|&(k, _)| is_secret_segment(k))
                .map(|(k, _)| k.to_string())
                .collect();
            for k in secret_keys {
                clean.remove(&k);
            }
            Value::InlineTable(clean)
        }
        other => other.clone(),
    }
}

fn scrub_secret_table(table: &mut Table) {
    let keys: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    for k in keys {
        if is_secret_segment(&k) {
            table.remove(&k);
            continue;
        }
        if let Some(item) = table.get_mut(&k) {
            match item {
                Item::Table(sub) => scrub_secret_table(sub),
                Item::ArrayOfTables(arr) => {
                    for sub in arr.iter_mut() {
                        scrub_secret_table(sub);
                    }
                }
                Item::Value(v) => *v = redact_value(v),
                Item::None => {}
            }
        }
    }
}

fn set_in_doc(doc: &mut DocumentMut, key: &str, val: &Value) -> Result<()> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.first().copied() == Some("provider") {
        set_named_array(doc, "provider", "provider", &parts, val)
    } else if parts.first().copied() == Some("repo") {
        set_named_array(doc, "repo", "repo", &parts, val)
    } else if parts.first().copied() == Some("worker") {
        set_named_array(doc, "worker", "worker", &parts, val)
    } else {
        set_nested(doc.as_table_mut(), &parts, val)
    }
}

fn set_named_array(
    doc: &mut DocumentMut,
    kind: &str,
    label: &str,
    parts: &[&str],
    val: &Value,
) -> Result<()> {
    if parts.len() < 3 {
        bail!("usage: {label}.<name>.<field>");
    }
    let name = parts[1];
    let arr = doc
        .get_mut(kind)
        .and_then(|i| i.as_array_of_tables_mut())
        .ok_or_else(|| anyhow::anyhow!("no [[{label}]] table"))?;
    let idx = arr
        .iter()
        .position(|t| t.get("name").and_then(|v| v.as_str()) == Some(name))
        .ok_or_else(|| anyhow::anyhow!("unknown {label} {name}"))?;
    let table = arr
        .get_mut(idx)
        .ok_or_else(|| anyhow::anyhow!("unknown {label} {name}"))?;
    set_nested(table, &parts[2..], val)
}

fn set_nested(table: &mut Table, path: &[&str], val: &Value) -> Result<()> {
    if path.is_empty() {
        bail!("empty key");
    }
    if path.len() == 1 {
        table[path[0]] = Item::Value(val.clone());
        return Ok(());
    }
    if table.get(path[0]).and_then(|i| i.as_table()).is_none() {
        table[path[0]] = toml_edit::table();
    }
    let child = table[path[0]]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("{} is not a table", path[0]))?;
    set_nested(child, &path[1..], val)
}

pub(crate) fn sighup_ok(path: &Path) {
    if let Ok(cfg) = crate::config::load_config(path) {
        match sighup_daemon_for(&cfg, path) {
            Ok(()) => eprintln!("sent SIGHUP to atr serve"),
            Err(e) => eprintln!("config saved; SIGHUP skipped ({e})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn seed() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut f = std::fs::File::create(&path).unwrap();
        write!(
            f,
            r#"
# keep this comment
listen = "127.0.0.1:0"
repo_path = "{repo}"
worktree_root = "{root}"
system_prompt_file = "{root}/p.md"
[telegram]
enabled = false
bot_token_env = "ATR_TELEGRAM_TOKEN"
allowed_chat_ids = [42]
[shadow]
enabled = false
gh_token_env = "ATR_SHADOW_GH_TOKEN"
[[provider]]
name = "claude"
kind = "claude"
enabled = true
model = "opus"
"#,
            repo = dir.path().display(),
            root = dir.path().display()
        )
        .unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        (dir, path)
    }

    /// #555: edits from many threads at once each read what the others
    /// wrote: none is lost. A nested edit of the same file does not wait
    /// for itself.
    #[test]
    fn concurrent_edits_are_serialized_and_none_is_lost() {
        let (_dir, path) = seed();
        let edits = [
            ("github.label", "for:atr"),
            ("provider.claude.model", "sonnet"),
            ("telegram.allowed_chat_ids", "[42, 99]"),
            ("listen", "127.0.0.1:1"),
        ];
        let threads: Vec<_> = edits
            .iter()
            .map(|(k, v)| {
                let (p, k, v) = (path.clone(), k.to_string(), v.to_string());
                std::thread::spawn(move || apply_set(&p, &k, &v))
            })
            .collect();
        for t in threads {
            t.join().unwrap().unwrap();
        }
        for (k, v) in edits {
            assert_eq!(get_value(&path, k).unwrap().trim_matches('"'), v, "{k}");
        }
        let nested = locked(&path, || apply_set(&path, "github.label", "for:other"));
        assert!(nested.is_ok());
        assert_eq!(get_value(&path, "github.label").unwrap(), "\"for:other\"");
    }

    /// #594: `replace_if_unchanged`, `replace_if_one_of`, and `check_unchanged`
    /// write only when the file still matches an expected snapshot and never
    /// overwrite an edit made in between.
    #[test]
    fn replace_if_unchanged_refuses_a_changed_file() {
        let (_dir, path) = seed();
        let orig = std::fs::read_to_string(&path).unwrap();
        let next = format!("{orig}\n# plan v1\n");
        let alt = format!("{orig}\n# plan v2\n");

        check_unchanged(&path, &orig).unwrap();
        replace_if_unchanged(&path, &orig, &next).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), next);

        // Concurrent edit lands after the plan read `orig`.
        let edited = format!("{next}\n# concurrent edit\n");
        std::fs::write(&path, &edited).unwrap();

        let err = check_unchanged(&path, &next).unwrap_err().to_string();
        assert!(err.contains("changed since this plan was made"), "{err}");

        let err = replace_if_unchanged(&path, &next, &alt)
            .unwrap_err()
            .to_string();
        assert!(err.contains("changed since this plan was made"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            edited,
            "concurrent edit must survive refusal"
        );

        // `replace_if_one_of` refuses when neither expected text matches,
        // and writes when one of them does.
        assert_eq!(
            replace_if_one_of(&path, &[&orig, &next], &alt).unwrap(),
            ReplaceOutcome::Changed
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        assert_eq!(
            replace_if_one_of(&path, &[&orig, &edited], &alt).unwrap(),
            ReplaceOutcome::Written
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), alt);
    }

    /// #594: `write_atomic` preserves the existing file's mode when replacing it
    /// and leaves no temp file behind.
    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_previous_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "listen = \"127.0.0.1:0\"\n").unwrap();

        for mode in [0o600, 0o640] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            let next = format!("listen = \"127.0.0.1:0\"\n# mode {mode:o}\n");
            write_atomic(&path, &next).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), next);
            let got = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(got, mode, "expected mode {mode:o}, got {got:o}");
        }

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
    }

    #[test]
    fn get_set_preserves_comment_and_backs_up() {
        let (_dir, path) = seed();
        assert_eq!(get_value(&path, "listen").unwrap(), "\"127.0.0.1:0\"");
        let change = apply_set(&path, "listen", "127.0.0.1:1").unwrap();
        assert_eq!(change.old, "\"127.0.0.1:0\"");
        assert_eq!(change.new, "\"127.0.0.1:1\"");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(text.contains("127.0.0.1:1"), "{text}");
        let bak = path.with_file_name("config.toml.bak");
        assert!(bak.exists(), "backup missing");
        let bak_text = std::fs::read_to_string(&bak).unwrap();
        assert!(bak_text.contains("127.0.0.1:0"), "{bak_text}");
        assert!(!bak_text.contains("127.0.0.1:1"), "{bak_text}");
    }

    #[test]
    fn set_works_when_file_has_keys_from_a_newer_atr() {
        let (_dir, path) = seed();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("\n[compare]\nenabled = true\n");
        std::fs::write(&path, &text).unwrap();
        apply_set(&path, "listen", "127.0.0.1:1").unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.contains("127.0.0.1:1"), "{after}");
        assert!(after.contains("[compare]"), "{after}");
        // a typo is still refused even though the file already has an unknown key
        let err = preview_set(&path, "repoo_path", "/x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown config key"), "{err}");
    }

    #[test]
    fn unknown_key_is_rejected() {
        let (_dir, path) = seed();
        let err = preview_set(&path, "repoo_path", "/x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown config key"), "{err}");
        assert!(
            err.contains("repo_path") || err.contains("repoo_path"),
            "{err}"
        );
    }

    #[test]
    fn secret_keys_are_refused() {
        let (_dir, path) = seed();
        for key in [
            "telegram.bot_token_env",
            "telegram.token_file",
            "shadow.gh_token_env",
            "bot_token_env",
            "mcp.token_env",
            "mcp.token_file",
        ] {
            let g = get_value(&path, key).unwrap_err().to_string();
            assert!(g.contains("refused"), "{key}: {g}");
            assert!(!g.contains("ATR_"), "{key} must not leak env name: {g}");
            let s = preview_set(&path, key, "leak").unwrap_err().to_string();
            assert!(s.contains("refused"), "{key}: {s}");
        }
        assert_eq!(
            get_value(&path, "telegram.allowed_chat_ids").unwrap(),
            "[42]"
        );
    }

    #[test]
    fn set_provider_field_and_array() {
        let (_dir, path) = seed();
        apply_set(&path, "provider.claude.model", "sonnet").unwrap();
        assert_eq!(
            get_value(&path, "provider.claude.model").unwrap(),
            "\"sonnet\""
        );
        apply_set(&path, "telegram.allowed_chat_ids", "[42, 99]").unwrap();
        assert_eq!(
            get_value(&path, "telegram.allowed_chat_ids").unwrap(),
            "[42, 99]"
        );
        let cfg = crate::config::load_config(&path).unwrap();
        assert_eq!(cfg.provider("claude").unwrap().model, "sonnet");
        assert_eq!(cfg.telegram.allowed_chat_ids, vec![42, 99]);
        apply_set(&path, "github.label", "for:atr").unwrap();
        assert_eq!(get_value(&path, "github.label").unwrap(), "\"for:atr\"");
        let cfg = crate::config::load_config(&path).unwrap();
        assert_eq!(cfg.github.label, "for:atr");
    }

    #[test]
    fn set_and_get_assistant_providers() {
        let (_dir, path) = seed();
        assert_eq!(
            get_value(&path, "telegram.assistant.providers").unwrap(),
            "(unset)"
        );
        apply_set(&path, "telegram.assistant.providers", r#"["claude"]"#).unwrap();
        assert_eq!(
            get_value(&path, "telegram.assistant.providers").unwrap(),
            r#"["claude"]"#
        );
        let cfg = crate::config::load_config(&path).unwrap();
        assert_eq!(cfg.telegram.assistant.providers, vec!["claude"]);
        // Names are validated against [[provider]] before writing.
        let before = std::fs::read_to_string(&path).unwrap();
        let err = apply_set(
            &path,
            "telegram.assistant.providers",
            r#"["claude", "nope"]"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("not a [[provider]]"), "{err}");
        assert_eq!(before, std::fs::read_to_string(&path).unwrap());
    }

    #[test]
    fn set_and_get_label_class_list() {
        let (_dir, path) = seed();
        assert_eq!(
            get_value(&path, "labels.atr:test.providers").unwrap(),
            "(unset)"
        );
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(
            "\n[[provider]]\nname = \"grok\"\nkind = \"grok\"\nenabled = true\nmodel = \"m\"\n",
        );
        std::fs::write(&path, &text).unwrap();
        apply_set(
            &path,
            "labels.atr:test.providers",
            r#"["claude", "grok", "claude"]"#,
        )
        .unwrap();
        apply_set(&path, "labels.atr:test.strict", "true").unwrap();
        apply_set(&path, "labels.atr:test.priority", "10").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep this comment"), "{text}");
        assert!(
            text.contains("[labels.\"atr:test\"]") || text.contains("[\"atr:test\"]"),
            "colon key must be quoted: {text}"
        );
        assert!(!text.contains("\natr:test "), "{text}");
        let cfg = crate::config::load_config(&path).unwrap();
        let policy = cfg.labels.get("atr:test").unwrap();
        assert_eq!(
            policy.providers.clone().unwrap(),
            ["claude", "grok"].map(str::to_string).to_vec()
        );
        assert_eq!(policy.strict, Some(true));
        assert_eq!(policy.priority, Some(10));
        let before = std::fs::read_to_string(&path).unwrap();
        let err = apply_set(&path, "labels.atr:test.providers", r#"["nope"]"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a [[provider]]"), "{err}");
        assert_eq!(before, std::fs::read_to_string(&path).unwrap());
        // strict with an empty list is refused and the file stays.
        let err = apply_set(&path, "labels.atr:code.strict", "true")
            .unwrap_err()
            .to_string();
        assert!(err.contains("non-empty providers"), "{err}");
        assert_eq!(before, std::fs::read_to_string(&path).unwrap());
    }

    #[test]
    fn set_and_get_tui_providers() {
        let (_dir, path) = seed();
        assert_eq!(get_value(&path, "tui.providers").unwrap(), "(unset)");
        apply_set(&path, "tui.providers", r#"["claude"]"#).unwrap();
        assert_eq!(get_value(&path, "tui.providers").unwrap(), r#"["claude"]"#);
        let cfg = crate::config::load_config(&path).unwrap();
        assert_eq!(cfg.tui.providers, vec!["claude"]);
        let err = apply_set(&path, "tui.providers", r#"["nope"]"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a [[provider]]"), "{err}");
    }

    #[test]
    fn set_and_get_ui_timezone() {
        let (_dir, path) = seed();
        assert_eq!(get_value(&path, "ui.timezone").unwrap(), "(unset)");
        apply_set(&path, "ui.timezone", "Asia/Dubai").unwrap();
        assert_eq!(get_value(&path, "ui.timezone").unwrap(), "\"Asia/Dubai\"");
        let cfg = crate::config::load_config(&path).unwrap();
        assert_eq!(cfg.display_timezone.label, "Asia/Dubai");
        assert!(cfg.timezone_error.is_none());
    }

    #[test]
    fn invalid_value_fails_before_write() {
        let (_dir, path) = seed();
        let before = std::fs::read_to_string(&path).unwrap();
        let err = apply_set(&path, "provider.claude.skip_at", "2")
            .unwrap_err()
            .to_string();
        assert!(err.contains("skip_at"), "{err}");
        let after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn table_lookup_scrubs_secret_fields() {
        let (_dir, path) = seed();
        let val = get_value(&path, "telegram").unwrap();
        assert!(val.contains("enabled = false"), "{val}");
        assert!(
            !val.contains("bot_token_env") && !val.contains("ATR_TELEGRAM_TOKEN"),
            "table get_value must scrub secret keys: {val}"
        );
        let sh = get_value(&path, "shadow").unwrap();
        assert!(sh.contains("enabled = false"), "{sh}");
        assert!(
            !sh.contains("gh_token_env") && !sh.contains("ATR_SHADOW_GH_TOKEN"),
            "table get_value must scrub secret keys: {sh}"
        );
    }

    /// The Slack go-live keys are settable on a config with no `[slack]`
    /// table, and a token value is still refused (#213).
    #[test]
    fn set_slack_go_live_keys_on_a_config_without_a_slack_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Own state_db: the SIGHUP after a set looks for the pid file there.
        std::fs::write(
            &path,
            format!(
                "# keep me\nrepo_path = \"{root}\"\nstate_db = \"{root}/state.db\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
                root = dir.path().display()
            ),
        )
        .unwrap();
        apply_set(&path, "slack.allowed_user_ids", r#"["U01234567"]"#).unwrap();
        apply_set(&path, "slack.alerts.channel", "C01234567").unwrap();
        apply_set(&path, "slack.alerts.mode", "failures").unwrap();
        apply_set(&path, "slack.enabled", "true").unwrap();
        let cfg = crate::config::load_config(&path).unwrap();
        assert!(cfg.slack.enabled);
        assert_eq!(cfg.slack.allowed_user_ids, vec!["U01234567"]);
        assert_eq!(cfg.slack.alerts.channel, "C01234567");
        assert_eq!(
            cfg.slack.alerts.mode,
            crate::config::TelegramAlerts::Failures
        );
        assert_eq!(cfg.slack.bot_token_env, "ATR_SLACK_BOT_TOKEN");
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("# keep me"));
        // A token never goes into config.toml, by this path either.
        let fake = format!("{}b-1-2-notarealtoken", "xox");
        assert!(apply_set(&path, "slack.bot_token", &fake).is_err());
        assert!(!std::fs::read_to_string(&path).unwrap().contains(&fake));
    }

    #[test]
    fn set_and_get_float_config_values() {
        let (_dir, path) = seed();
        apply_set(&path, "host.max_load", "2.5").unwrap();
        assert_eq!(get_value(&path, "host.max_load").unwrap(), "2.5");
        let cfg = crate::config::load_config(&path).unwrap();
        assert!((cfg.host.max_load - 2.5).abs() < f64::EPSILON);

        apply_set(&path, "provider.claude.skip_at", "0.85").unwrap();
        assert_eq!(get_value(&path, "provider.claude.skip_at").unwrap(), "0.85");
    }

    /// The five `[host]` task caps are settable one key at a time, on a
    /// config that has no `[host]` table yet (#214).
    #[test]
    fn set_host_slot_caps_on_a_config_without_a_host_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Own state_db: the SIGHUP after a set looks for the pid file there.
        std::fs::write(
            &path,
            format!(
                "# keep me\nrepo_path = \"{root}\"\nstate_db = \"{root}/state.db\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
                root = dir.path().display()
            ),
        )
        .unwrap();
        for (key, value) in [
            ("host.max_testing", "1"),
            ("host.max_coding", "3"),
            ("host.max_total", "3"),
            ("host.max_research", "3"),
            ("host.max_heavy", "2"),
        ] {
            assert_eq!(get_value(&path, key).unwrap(), "(unset)");
            apply_set(&path, key, value).unwrap();
            assert_eq!(get_value(&path, key).unwrap(), value);
        }
        let cfg = crate::config::load_config(&path).unwrap();
        let caps = crate::slots::Caps::of(&cfg.host);
        assert_eq!(
            caps.summary(),
            "testing 1, coding 3, research 3, total 3, heavy 2"
        );
        // The gate defaults are untouched and the comment survives.
        assert!(cfg.host.enabled);
        assert!((cfg.host.max_load - 0.85).abs() < f64::EPSILON);
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("# keep me"));
        // A negative cap is refused and leaves the file as it was.
        assert!(apply_set(&path, "host.max_coding", "-1").is_err());
        assert_eq!(get_value(&path, "host.max_coding").unwrap(), "3");
    }
}

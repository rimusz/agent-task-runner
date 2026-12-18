//! Host-local memory for the Telegram agent. A git repo with no remote.
//! Nothing here runs unless `[telegram.agent.memory] enabled = true`.

use crate::config::Config;
use crate::github_auth::{looks_like_secret, redact_secrets};
use anyhow::{bail, Result};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

/// Characters of topic notes in the memory block.
const TOPICS_INJECT_CHARS: usize = 1500;

pub fn dir_of(cfg: &Config) -> PathBuf {
    cfg.telegram.agent.memory.dir.clone()
}

/// Redact, then refuse anything that still looks like a secret (or did, before
/// redaction). The refused text is not written.
pub fn accept_text(text: &str) -> Result<String, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("nothing to remember");
    }
    let redacted = redact_secrets(trimmed);
    if redacted != trimmed || looks_like_secret(trimmed) || looks_like_secret(&redacted) {
        return Err("not saved: that looks like a secret");
    }
    Ok(redacted)
}

pub fn mode_of(path: &Path) -> Option<u32> {
    fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

fn set_mode(path: &Path, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

/// Test helper: production paths call `ensure_locked` under their own lock.
#[cfg(test)]
pub(crate) fn ensure(cfg: &Config) -> Result<PathBuf> {
    let _g = LOCK.lock().unwrap();
    ensure_locked(cfg)
}

/// The memory dir is usable: no symlink from `worktree_root` down to it.
fn dir_trusted(cfg: &Config) -> bool {
    crate::util::trusted_dir(&cfg.worktree_root, &dir_of(cfg)).is_ok()
}

fn ensure_locked(cfg: &Config) -> Result<PathBuf> {
    let dir = dir_of(cfg);
    // Before any mkdir, chmod or git (#400 review).
    crate::util::trusted_dir(&cfg.worktree_root, &dir)?;
    fs::create_dir_all(&dir)?;
    set_mode(&dir, 0o700);
    let log = dir.join("log");
    fs::create_dir_all(&log)?;
    set_mode(&log, 0o700);
    let mem = dir.join("MEMORY.md");
    if !mem.exists() {
        write_file(&mem, "# Memory\n")?;
    } else {
        set_mode(&mem, 0o600);
    }
    let queued = dir.join("queued.json");
    if !queued.exists() {
        write_file(&queued, "[]\n")?;
    } else {
        set_mode(&queued, 0o600);
    }
    if !dir.join(".git").exists() {
        git(&dir, &["init"])?;
        git(&dir, &["config", "user.email", "atr@local"])?;
        git(&dir, &["config", "user.name", "atr"])?;
        git(&dir, &["config", "commit.gpgsign", "false"])?;
    }
    commit(&dir)?;
    Ok(dir)
}

fn write_file(path: &Path, text: &str) -> Result<()> {
    // #400 review: never through a planted link (the file, `log/`, the dir).
    crate::util::refuse_symlinks_near(path, 2)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        if parent.ends_with("log") || parent.file_name().and_then(|n| n.to_str()) == Some("memory")
        {
            set_mode(parent, 0o700);
        }
    }
    fs::write(path, text)?;
    set_mode(path, 0o600);
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(30))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn commit(dir: &Path) -> Result<()> {
    git(dir, &["add", "-A"])?;
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["diff", "--cached", "--quiet"])
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    let quiet = crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(30))?;
    if quiet.status.success() {
        return Ok(());
    }
    git(
        dir,
        &[
            "-c",
            "user.email=atr@local",
            "-c",
            "user.name=atr",
            "commit",
            "-m",
            "atr memory",
        ],
    )
}

/// `SOUL.md` in the memory dir: the assistant's persona (name, role, tone,
/// how it works), owner-editable (#400).
pub fn soul_path(cfg: &Config) -> PathBuf {
    dir_of(cfg).join("SOUL.md")
}

/// The persona from `SOUL.md`, when memory is on and the file has text that
/// is not a secret.
pub fn read_soul(cfg: &Config) -> Option<String> {
    if !cfg.telegram.agent.memory.enabled {
        return None;
    }
    let path = soul_path(cfg);
    if !dir_trusted(cfg) || crate::util::is_symlink(&path) {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let body = raw.trim();
    (!body.is_empty() && redact_secrets(body) == body && !looks_like_secret(body))
        .then(|| body.to_string())
}

/// Create `SOUL.md` from `seed` when memory is on and the file is missing.
pub fn ensure_soul(cfg: &Config, seed: &str) -> Result<()> {
    if !cfg.telegram.agent.memory.enabled || soul_path(cfg).exists() {
        return Ok(());
    }
    let _g = crate::util::lock_or_recover(&LOCK);
    ensure_locked(cfg)?;
    let path = soul_path(cfg);
    if !path.exists() {
        write_file(&path, &format!("# Soul\n\n{}\n", seed.trim()))?;
        commit(&dir_of(cfg))?;
    }
    Ok(())
}

/// Replace `SOUL.md` (`replace`) or append one line to it.
pub fn edit_soul(cfg: &Config, text: &str, replace: bool) -> Result<String, String> {
    if !cfg.telegram.agent.memory.enabled {
        return Err("memory is off: SOUL.md lives in the memory dir".into());
    }
    let text = accept_text(text).map_err(str::to_string)?;
    let _g = crate::util::lock_or_recover(&LOCK);
    ensure_locked(cfg).map_err(|e| e.to_string())?;
    let path = soul_path(cfg);
    let body = if replace {
        format!("# Soul\n\n{text}\n")
    } else {
        let mut body = fs::read_to_string(&path).unwrap_or_else(|_| "# Soul\n\n".into());
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!("{text}\n"));
        body
    };
    write_file(&path, &body).map_err(|e| e.to_string())?;
    commit(&dir_of(cfg)).map_err(|e| e.to_string())?;
    Ok(if replace {
        "SOUL.md replaced. The next turn starts a fresh session with it.".into()
    } else {
        format!("added to SOUL.md: {text}")
    })
}

/// A topic note name: lower-case letters, digits and `-`, not a reserved file.
pub fn topic_ok(topic: &str) -> bool {
    (1..=40).contains(&topic.len())
        && topic
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !matches!(topic, "memory" | "soul" | "log" | "queued")
}

/// Append a dated line to `<memory dir>/<topic>.md` (details beside the
/// one-line facts in `MEMORY.md`, #400).
pub fn note(cfg: &Config, topic: &str, text: &str) -> Result<String, String> {
    if !cfg.telegram.agent.memory.enabled {
        return Err("memory is off".into());
    }
    if !topic_ok(topic) {
        return Err("usage: /note <topic> <text> (topic: a-z, 0-9, -)".into());
    }
    let text = accept_text(text).map_err(str::to_string)?;
    let _g = crate::util::lock_or_recover(&LOCK);
    ensure_locked(cfg).map_err(|e| e.to_string())?;
    let path = dir_of(cfg).join(format!("{topic}.md"));
    let mut body = fs::read_to_string(&path).unwrap_or_else(|_| format!("# {topic}\n"));
    if !body.ends_with('\n') {
        body.push('\n');
    }
    let stamp = Timestamp::now().strftime("%Y-%m-%d").to_string();
    body.push_str(&format!("- {stamp} {text}\n"));
    write_file(&path, &body).map_err(|e| e.to_string())?;
    commit(&dir_of(cfg)).map_err(|e| e.to_string())?;
    Ok(format!("noted in {topic}.md: {text}"))
}

/// Topic notes: (topic, lines), by topic name.
fn topic_notes(cfg: &Config) -> Vec<(String, Vec<String>)> {
    if !dir_trusted(cfg) {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(dir_of(cfg)) else {
        return Vec::new();
    };
    let mut out: Vec<(String, Vec<String>)> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let topic = name.strip_suffix(".md")?.to_string();
            // A link is never read into the prompt (#400 review).
            let link = e.file_type().is_ok_and(|t| t.is_symlink());
            (topic_ok(&topic) && !link).then_some((topic, e.path()))
        })
        .map(|(t, p)| (t, bullets(&fs::read_to_string(p).unwrap_or_default())))
        .filter(|(_, b)| !b.is_empty())
        .collect();
    out.sort();
    out
}

/// `### Topics`: each topic's newest lines, at most `cap` characters.
fn topics_block(cfg: &Config, cap: usize) -> String {
    let mut out = String::new();
    for (topic, lines) in topic_notes(cfg) {
        out.push_str(&format!("{topic} ({topic}.md):\n"));
        for l in lines.iter().rev().take(3) {
            out.push_str(&format!("  {l}\n"));
        }
    }
    truncate_end(&redact_secrets(&out), cap)
}

fn read_memory(cfg: &Config) -> String {
    let path = dir_of(cfg).join("MEMORY.md");
    // A planted link is never read into the prompt (#400 review).
    if !dir_trusted(cfg) || crate::util::is_symlink(&path) {
        return String::new();
    }
    fs::read_to_string(path).unwrap_or_default()
}

pub fn bullets(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| l.trim_start().starts_with("- "))
        .map(|l| l.trim().to_string())
        .collect()
}

pub fn fact_count(cfg: &Config) -> usize {
    if !cfg.telegram.agent.memory.enabled {
        return 0;
    }
    bullets(&read_memory(cfg)).len()
}

pub fn remember(cfg: &Config, text: &str) -> Result<String, String> {
    let text = accept_text(text).map_err(str::to_string)?;
    let _g = crate::util::lock_or_recover(&LOCK);
    ensure_locked(cfg).map_err(|e| e.to_string())?;
    let path = dir_of(cfg).join("MEMORY.md");
    let mut body = fs::read_to_string(&path).unwrap_or_else(|_| "# Memory\n".into());
    if !body.ends_with('\n') {
        body.push('\n');
    }
    let stamp = Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    body.push_str(&format!("- {stamp} {text}\n"));
    write_file(&path, &body).map_err(|e| e.to_string())?;
    commit(&dir_of(cfg)).map_err(|e| e.to_string())?;
    Ok(format!("remembered: {text}"))
}

pub fn preview_fact(cfg: &Config, n: usize) -> Result<String, String> {
    let bs = bullets(&read_memory(cfg));
    bs.get(n.wrapping_sub(1))
        .cloned()
        .ok_or_else(|| format!("no fact {n} ({} stored)", bs.len()))
}

pub fn forget(cfg: &Config, n: usize) -> Result<String, String> {
    let _g = crate::util::lock_or_recover(&LOCK);
    ensure_locked(cfg).map_err(|e| e.to_string())?;
    let path = dir_of(cfg).join("MEMORY.md");
    let body = fs::read_to_string(&path).unwrap_or_default();
    let mut seen = 0usize;
    let mut kept = Vec::new();
    let mut removed = None;
    for line in body.lines() {
        if line.trim_start().starts_with("- ") {
            seen += 1;
            if seen == n {
                removed = Some(line.trim().to_string());
                continue;
            }
        }
        kept.push(line.to_string());
    }
    let Some(removed) = removed else {
        return Err(format!("no fact {n} ({seen} stored)"));
    };
    let mut out = kept.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    write_file(&path, &out).map_err(|e| e.to_string())?;
    commit(&dir_of(cfg)).map_err(|e| e.to_string())?;
    Ok(format!("forgot {n}: {removed}"))
}

fn fact_date_and_text(bullet: &str, cfg: &Config) -> (String, String) {
    let body = bullet.trim().trim_start_matches("- ").trim();
    let (stamp, rest) = body.split_once(' ').unwrap_or((body, ""));
    if let Ok(ts) = stamp.parse::<Timestamp>() {
        let date = cfg.display_timezone.format_day_label(ts);
        let text = if rest.is_empty() { body } else { rest };
        return (date, text.to_string());
    }
    ("—".into(), body.to_string())
}

pub fn show(cfg: &Config) -> String {
    let items = bullets(&read_memory(cfg));
    if items.is_empty() {
        return "memory is empty".into();
    }
    let mut out = format!("Memory · {} facts\n\n", items.len());
    for (i, bullet) in items.iter().enumerate() {
        let (date, text) = fact_date_and_text(bullet, cfg);
        out.push_str(&format!("{}. {date} — {text}\n", i + 1));
    }
    out.push_str("\nAdd with /remember <fact>\n");
    redact_secrets(&out)
}

/// Confirm-gated forget buttons. `callback_data` stays well under 64 bytes.
pub fn forget_keyboard(n: usize) -> Option<serde_json::Value> {
    if n == 0 {
        return None;
    }
    let mut row = Vec::new();
    for i in 1..=n.min(8) {
        let data = format!("mf:{i}");
        if data.len() > 64 {
            break;
        }
        row.push(serde_json::json!({"text": format!("Forget #{i}"), "callback_data": data}));
    }
    if row.is_empty() {
        return None;
    }
    Some(serde_json::json!({"inline_keyboard": [row]}))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Queued {
    key: String,
    logged: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    logged_at: String,
}

fn read_queued(cfg: &Config) -> Vec<Queued> {
    let raw = fs::read_to_string(dir_of(cfg).join("queued.json")).unwrap_or_else(|_| "[]".into());
    serde_json::from_str(&raw).unwrap_or_default()
}

fn write_queued(cfg: &Config, rows: &[Queued]) -> Result<()> {
    let text = serde_json::to_string_pretty(rows).unwrap_or_else(|_| "[]".into());
    write_file(&dir_of(cfg).join("queued.json"), &format!("{text}\n"))?;
    commit(&dir_of(cfg))
}

pub fn note_queued(cfg: &Config, key: &str) -> Result<()> {
    if !cfg.telegram.agent.enabled || !cfg.telegram.agent.memory.enabled {
        return Ok(());
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    ensure_locked(cfg)?;
    let mut rows = read_queued(cfg);
    if rows.iter().any(|r| r.key == key && !r.logged) {
        return Ok(());
    }
    rows.push(Queued {
        key: key.to_string(),
        logged: false,
        logged_at: String::new(),
    });
    write_queued(cfg, &rows)?;
    append_log_locked(cfg, &format!("queued {key}"))?;
    Ok(())
}

fn append_log_locked(cfg: &Config, line: &str) -> Result<()> {
    let line = redact_secrets(line);
    let now = Timestamp::now();
    let day = now.strftime("%Y-%m-%d").to_string();
    let hm = now.strftime("%H:%M:%SZ").to_string();
    let path = dir_of(cfg).join("log").join(format!("{day}.md"));
    let mut body = fs::read_to_string(&path).unwrap_or_default();
    if body.is_empty() {
        body = format!("# {day}\n");
    }
    if !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&format!("- {hm} {line}\n"));
    write_file(&path, &body)?;
    commit(&dir_of(cfg))
}

pub fn append_log(cfg: &Config, line: &str) -> Result<()> {
    if !cfg.telegram.agent.memory.enabled {
        return Ok(());
    }
    let _g = crate::util::lock_or_recover(&LOCK);
    ensure_locked(cfg)?;
    append_log_locked(cfg, line)
}

pub fn log_turn(
    cfg: &Config,
    provider: &str,
    user: &str,
    reply: &str,
    proposed: &str,
    queued: &str,
) -> Result<()> {
    let user = clip(&redact_secrets(user), 200);
    let reply = clip(&redact_secrets(reply), 300);
    let proposed = clip(&redact_secrets(proposed), 200);
    let queued = clip(&redact_secrets(queued), 200);
    let line = format!(
        "provider={provider} | user: {user} | reply: {reply} | proposed: {proposed} | queued: {queued}"
    );
    append_log(cfg, &line)
}

fn clip(s: &str, n: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        return flat;
    }
    flat.chars().take(n).collect()
}

/// `## Memory (atr)` block with separate budgets for facts, logs, context
/// files, and optional compact context digest. Newest facts and log lines go
/// first; context always goes last and never steals the facts budget. Empty
/// when memory is off or all budgets are zero.
/// Whole memory block (facts, topics, logs, context). Kept for callers and
/// tests that want everything; a chat turn uses [`stable_block`] in the
/// cached prefix and [`log_block`] after the marker (#400 prompt caching).
#[cfg(test)]
pub fn inject_block(cfg: &Config) -> String {
    build_block(cfg, true)
}

/// The memory that changes only on a real edit (facts, topic notes,
/// context files, digest): byte-stable between turns, so it can sit in the
/// stable prompt prefix. No turn log, no clock.
pub fn stable_block(cfg: &Config) -> String {
    build_block(cfg, false)
}

/// The turn log only (changes every turn): goes after the variable marker.
pub fn log_block(cfg: &Config) -> String {
    let mem = &cfg.telegram.agent.memory;
    if !mem.enabled || !dir_trusted(cfg) || mem.log_inject_chars == Some(0) {
        return String::new();
    }
    let cap = mem
        .log_inject_chars
        .unwrap_or(mem.max_inject_chars / 2)
        .max(1);
    let lines = newest_log_lines(cfg);
    if lines.is_empty() {
        return String::new();
    }
    let body = truncate_end(&redact_secrets(&lines.join("\n")), cap);
    format!("## Recent turns (atr log)\n{body}\n")
}

fn build_block(cfg: &Config, with_logs: bool) -> String {
    let mem = &cfg.telegram.agent.memory;
    // A memory dir swapped for a link is not read at all (#400 review).
    if !mem.enabled || !dir_trusted(cfg) {
        return String::new();
    }
    let any_explicit = mem.facts_inject_chars.is_some()
        || mem.log_inject_chars.is_some()
        || mem.context_inject_chars.is_some()
        || mem.context_digest_chars.is_some();
    if !any_explicit && mem.max_inject_chars == 0 {
        return String::new();
    }

    let facts_lines: Vec<String> = bullets(&read_memory(cfg)).into_iter().rev().collect();
    let facts_raw = if facts_lines.is_empty() {
        "(no facts)".to_string()
    } else {
        redact_secrets(&facts_lines.join("\n"))
    };

    let log_lines = if with_logs {
        newest_log_lines(cfg)
    } else {
        Vec::new()
    };
    let logs_raw = if log_lines.is_empty() {
        "(none)".to_string()
    } else {
        redact_secrets(&log_lines.join("\n"))
    };

    let ctx_raw = read_context_files(&mem.context_files);
    let digest_docs = read_digest_docs(&mem.context_digest_files);

    let has_facts = mem.facts_inject_chars != Some(0);
    let has_logs = with_logs && mem.log_inject_chars != Some(0);
    let has_context = !ctx_raw.is_empty() && mem.context_inject_chars != Some(0);
    let has_digest = !digest_docs.is_empty() && mem.context_digest_chars != Some(0);

    let digest_full = if has_digest {
        format_digest_tier(&digest_docs, DigestTier::Standard)
    } else {
        String::new()
    };

    // #400 review: topic notes get their own reserve from the pool and sit
    // right after the facts, so a full log can never cut them off.
    let topics = topics_block(cfg, TOPICS_INJECT_CHARS);
    let topics_section =
        (!topics.trim().is_empty()).then(|| format!("### Topics\n{}", topics.trim_end()));
    let topics_reserve = topics_section.as_ref().map_or(0, |t| t.chars().count() + 2);
    let framing =
        section_framing_chars(has_facts, has_logs, has_context, has_digest) + topics_reserve;
    let budgets = resolve_budgets(
        mem,
        [has_facts, has_logs, has_context, has_digest],
        [
            facts_raw.chars().count(),
            logs_raw.chars().count(),
            ctx_raw.chars().count(),
            digest_full.chars().count(),
        ],
        framing,
    );

    let mut sections: Vec<String> = Vec::new();
    if has_facts && budgets.facts > 0 {
        sections.push(truncate_end(&facts_raw, budgets.facts));
    }
    if let Some(t) = topics_section {
        sections.push(t);
    }
    if has_logs && budgets.logs > 0 {
        sections.push(format!(
            "### Log\n{}",
            truncate_end(&logs_raw, budgets.logs)
        ));
    }
    if has_context && budgets.context > 0 {
        sections.push(format!(
            "### Context\n{}",
            truncate_end(&ctx_raw, budgets.context)
        ));
    }
    if has_digest && budgets.digest > 0 {
        let digest = compact_digest_from_docs(&digest_docs, budgets.digest);
        if !digest.is_empty() {
            sections.push(format!("### Context digest\n{digest}"));
        }
    }

    if sections.is_empty() {
        return String::new();
    }

    let mut body = String::from("## Memory (atr)\n");
    body.push_str(&sections.join("\n\n"));
    body.push('\n');

    let body = redact_secrets(&body);
    if budgets.bounded_total {
        truncate_end(&body, mem.max_inject_chars)
    } else {
        body
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SectionBudgets {
    facts: usize,
    logs: usize,
    context: usize,
    digest: usize,
    bounded_total: bool,
}

fn section_framing_chars(
    has_facts: bool,
    has_logs: bool,
    has_context: bool,
    has_digest: bool,
) -> usize {
    let mut count = 0usize;
    let mut chars = "## Memory (atr)\n".chars().count() + 1; // outer header + trailing '\n'
    if has_facts {
        count += 1;
    }
    if has_logs {
        count += 1;
        chars += "### Log\n".chars().count();
    }
    if has_context {
        count += 1;
        chars += "### Context\n".chars().count();
    }
    if has_digest {
        count += 1;
        chars += "### Context digest\n".chars().count();
    }
    if count == 0 {
        return 0;
    }
    chars + count.saturating_sub(1) * 2 // "\n\n" between sections
}

fn section_weights(has_context: bool, has_digest: bool) -> [usize; 4] {
    match (has_context, has_digest) {
        (false, false) => [50, 50, 0, 0],
        (true, false) => [30, 20, 50, 0],
        (false, true) => [30, 20, 0, 50],
        (true, true) => [25, 15, 40, 20],
    }
}

/// Resolve per-section char budgets for `[facts, logs, context, digest]`.
///
/// When no explicit per-section budget is configured, `max_inject_chars` is
/// split into reserved shares so neither logs nor context can starve facts.
/// Unused reserve flows to sections with unmet demand in priority order:
/// facts -> context -> digest -> logs.
///
/// When one or more per-section budgets are configured explicitly, each
/// explicit section gets its exact budget and any remaining unset sections
/// draw from their reserved shares of `max_inject_chars`.
fn resolve_budgets(
    mem: &crate::config::TelegramAgentMemory,
    active: [bool; 4],
    needs: [usize; 4],
    framing: usize,
) -> SectionBudgets {
    let explicit = [
        mem.facts_inject_chars,
        mem.log_inject_chars,
        mem.context_inject_chars,
        mem.context_digest_chars,
    ];
    let bounded_total = explicit.iter().all(Option::is_none);
    let weights = section_weights(active[2], active[3]);

    let pool = if bounded_total {
        mem.max_inject_chars.saturating_sub(framing)
    } else {
        mem.max_inject_chars
    };

    let mut active_unset = [false; 4];
    for i in 0..4 {
        active_unset[i] = active[i] && explicit[i].is_none();
    }

    let mut reserved = [0usize; 4];
    for i in 0..4 {
        if active_unset[i] {
            reserved[i] = pool * weights[i] / 100;
        }
    }
    // Give any integer-division remainder to the first active unset section
    // when all active sections share the total pool.
    if bounded_total {
        let sum_reserved: usize = reserved.iter().sum();
        let rem = pool.saturating_sub(sum_reserved);
        if rem > 0 {
            if let Some(first) = active_unset.iter().position(|&u| u) {
                reserved[first] += rem;
            }
        }
    }

    let mut granted = [0usize; 4];
    let mut unset_pool = 0usize;
    let mut unset_used = 0usize;
    for i in 0..4 {
        if !active[i] {
            continue;
        }
        if let Some(cap) = explicit[i] {
            granted[i] = cap;
        } else {
            unset_pool += reserved[i];
            let base = needs[i].min(reserved[i]);
            granted[i] = base;
            unset_used += base;
        }
    }

    let mut surplus = unset_pool.saturating_sub(unset_used);
    // Priority for spare budget: facts first, then context, digest, logs.
    for idx in [0usize, 2, 3, 1] {
        if !active_unset[idx] || surplus == 0 {
            continue;
        }
        let want = needs[idx].saturating_sub(granted[idx]);
        let add = want.min(surplus);
        granted[idx] += add;
        surplus -= add;
    }

    SectionBudgets {
        facts: granted[0],
        logs: granted[1],
        context: granted[2],
        digest: granted[3],
        bounded_total,
    }
}

/// Resolve read-only context entries: plain files, directories (sorted `*.md`),
/// or filename wildcards (`*` / `?`, e.g. `rulings/*.md`). Never writes.
pub fn resolve_context_paths(entries: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in entries {
        let pattern_opt = entry
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| n.contains('*') || n.contains('?'));
        if let Some(pattern) = pattern_opt {
            let parent = entry
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let Ok(rd) = fs::read_dir(parent) else {
                continue;
            };
            let include_hidden = pattern.starts_with('.');
            let mut matched: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .filter(|p| {
                    p.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
                        (include_hidden || !name.starts_with('.')) && wildcard_match(pattern, name)
                    })
                })
                .collect();
            matched.sort();
            for p in matched {
                if seen.insert(p.clone()) {
                    out.push(p);
                }
            }
            continue;
        }
        if entry.is_dir() {
            let Ok(rd) = fs::read_dir(entry) else {
                continue;
            };
            let mut files: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .filter(|p| {
                    let hidden = p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with('.'));
                    let is_md = p
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
                    !hidden && is_md
                })
                .collect();
            files.sort();
            for p in files {
                if seen.insert(p.clone()) {
                    out.push(p);
                }
            }
            continue;
        }
        if entry.is_file() && seen.insert(entry.clone()) {
            out.push(entry.clone());
        }
    }
    out
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn read_context_files(entries: &[PathBuf]) -> String {
    let mut ctx = String::new();
    for p in resolve_context_paths(entries) {
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        let text = redact_secrets(&text);
        ctx.push_str(&format!("\n### {}\n{text}\n", p.display()));
    }
    ctx.trim().to_string()
}

struct DigestDoc {
    label: String,
    text: String,
}

fn short_label(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("context");
    if let Some(parent) = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    {
        if !parent.is_empty() {
            return format!("{parent}/{name}");
        }
    }
    name.to_string()
}

fn read_digest_docs(entries: &[PathBuf]) -> Vec<DigestDoc> {
    let mut docs = Vec::new();
    for p in resolve_context_paths(entries) {
        let Ok(text) = fs::read_to_string(&p) else {
            continue;
        };
        let text = redact_secrets(&text);
        if text.trim().is_empty() {
            continue;
        }
        docs.push(DigestDoc {
            label: short_label(&p),
            text,
        });
    }
    docs
}

#[derive(Clone, Copy)]
enum DigestTier {
    Standard,
    Tight,
    Headings,
    Index,
}

/// Produce a compact digest of read-only markdown files (plain files,
/// directories, or `*.md` globs) that strictly fits inside `budget` chars.
#[cfg(test)]
fn compact_digest(entries: &[PathBuf], budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    let docs = read_digest_docs(entries);
    compact_digest_from_docs(&docs, budget)
}

fn compact_digest_from_docs(docs: &[DigestDoc], budget: usize) -> String {
    if docs.is_empty() || budget == 0 {
        return String::new();
    }
    let tiers: &[DigestTier] = if docs.len() > 1 {
        &[
            DigestTier::Standard,
            DigestTier::Tight,
            DigestTier::Headings,
            DigestTier::Index,
        ]
    } else {
        &[
            DigestTier::Standard,
            DigestTier::Tight,
            DigestTier::Headings,
        ]
    };
    let mut last = String::new();
    for &tier in tiers {
        let candidate = format_digest_tier(docs, tier);
        if candidate.chars().count() <= budget {
            return candidate;
        }
        last = candidate;
    }
    truncate_end(&last, budget)
}

fn format_digest_tier(docs: &[DigestDoc], tier: DigestTier) -> String {
    match tier {
        DigestTier::Index => docs
            .iter()
            .map(|doc| {
                let title = first_summary_line(&doc.text, 100);
                if title.is_empty() {
                    format!("- {}", doc.label)
                } else {
                    format!("- {}: {title}", doc.label)
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        DigestTier::Standard | DigestTier::Tight | DigestTier::Headings => {
            let mut parts = Vec::new();
            for doc in docs {
                let body = match tier {
                    DigestTier::Standard => compact_markdown(&doc.text),
                    DigestTier::Tight => compact_markdown_tight(&doc.text),
                    DigestTier::Headings => compact_markdown_headings(&doc.text),
                    DigestTier::Index => unreachable!(),
                };
                if body.is_empty() {
                    continue;
                }
                parts.push(format!("#### {}\n{body}", doc.label));
            }
            parts.join("\n\n")
        }
    }
}

fn is_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && line.as_bytes().get(hashes) == Some(&b' ')
}

fn is_bullet(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("+ ") {
        return true;
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && line.as_bytes().get(digits) == Some(&b'.')
        && line.as_bytes().get(digits + 1) == Some(&b' ')
}

fn is_ruling_key_line(line: &str) -> bool {
    let lower = line.trim_start_matches('*').to_ascii_lowercase();
    [
        "rule:",
        "ruling:",
        "decision:",
        "status:",
        "summary:",
        "tl;dr:",
        "rule**:",
        "ruling**:",
        "decision**:",
        "status**:",
        "summary**:",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn is_horizontal_rule(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && (compact.chars().all(|c| c == '-')
            || compact.chars().all(|c| c == '*')
            || compact.chars().all(|c| c == '_'))
}

fn is_table_separator(line: &str) -> bool {
    line.starts_with('|')
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn first_summary_line(text: &str, max_chars: usize) -> String {
    let mut in_fence = false;
    for raw in text.lines() {
        let t = raw.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || t.is_empty() || t.starts_with("<!--") || is_horizontal_rule(t) {
            continue;
        }
        let cleaned = t.trim_start_matches('#').trim();
        if !cleaned.is_empty() {
            return clip(cleaned, max_chars);
        }
    }
    String::new()
}

/// Compact a markdown document into headings, ruling/decision lines, key
/// bullets, and one summary line per section (skipping fenced code blocks).
pub fn compact_markdown(text: &str) -> String {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut in_comment = false;
    let mut saw_prose = false;
    let mut bullets_seen = 0usize;
    let mut table_rows = 0usize;

    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if trimmed.is_empty() || is_horizontal_rule(trimmed) {
            continue;
        }
        if is_heading(trimmed) {
            out.push(clip(trimmed, 120));
            saw_prose = false;
            bullets_seen = 0;
            table_rows = 0;
            continue;
        }
        if is_ruling_key_line(trimmed) {
            out.push(clip(trimmed, 180));
            continue;
        }
        if trimmed.starts_with('|') {
            if is_table_separator(trimmed) {
                continue;
            }
            if table_rows < 4 {
                out.push(clip(trimmed, 160));
                table_rows += 1;
            }
            continue;
        }
        if is_bullet(trimmed) {
            if bullets_seen < 8 {
                out.push(clip(trimmed, 160));
                bullets_seen += 1;
            }
            continue;
        }
        if !saw_prose {
            out.push(clip(trimmed, 180));
            saw_prose = true;
        }
    }
    out.join("\n")
}

fn compact_markdown_tight(text: &str) -> String {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut in_comment = false;
    let mut saw_body = false;

    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if trimmed.is_empty() || is_horizontal_rule(trimmed) || is_table_separator(trimmed) {
            continue;
        }
        if is_heading(trimmed) {
            out.push(clip(trimmed, 100));
            saw_body = false;
            continue;
        }
        if is_ruling_key_line(trimmed) {
            out.push(clip(trimmed, 120));
            continue;
        }
        if !saw_body {
            out.push(clip(trimmed, 120));
            saw_body = true;
        }
    }
    out.join("\n")
}

fn compact_markdown_headings(text: &str) -> String {
    let mut out = Vec::new();
    let mut in_fence = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if is_heading(trimmed) {
            out.push(clip(trimmed, 100));
        }
    }
    if out.is_empty() {
        let first = first_summary_line(text, 120);
        if !first.is_empty() {
            out.push(first);
        }
    }
    out.join("\n")
}

fn newest_log_lines(cfg: &Config) -> Vec<String> {
    let days = cfg.telegram.agent.memory.log_days.max(1);
    let now = Timestamp::now();
    let mut lines = Vec::new();
    for i in 0..days {
        let day = now
            .checked_sub(SignedDuration::from_hours(24 * i64::from(i)))
            .unwrap_or(now);
        let name = day.strftime("%Y-%m-%d").to_string();
        let path = dir_of(cfg).join("log").join(format!("{name}.md"));
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let mut day_lines: Vec<String> = text
            .lines()
            .filter(|l| l.trim_start().starts_with("- "))
            .map(|l| l.trim().to_string())
            .collect();
        day_lines.reverse();
        lines.extend(day_lines);
    }
    lines
}

pub fn truncate_end(s: &str, cap: usize) -> String {
    if s.chars().count() <= cap {
        return s.to_string();
    }
    if cap < 12 {
        return s.chars().take(cap).collect();
    }
    let keep = cap - 12;
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("…[truncated]");
    out
}

/// When a queued key is terminal, append one log line. No schema change:
/// the list lives in `queued.json` in the memory dir.
pub fn settle(cfg: &Config, db: &crate::db::Db) -> Result<()> {
    if !cfg.telegram.agent.enabled || !cfg.telegram.agent.memory.enabled {
        return Ok(());
    }
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !dir_of(cfg).join("queued.json").exists() {
        return Ok(());
    }
    let mut rows = read_queued(cfg);
    let mut changed = false;
    let now = Timestamp::now();
    let now_s = crate::rfc3339::secs(now);
    let cutoff = now - jiff::SignedDuration::from_hours(7 * 24);
    for row in &mut rows {
        if row.logged {
            if row.logged_at.is_empty() {
                row.logged_at = now_s.clone();
                changed = true;
            }
            continue;
        }
        let Some(task) = db.get_task(&row.key).ok().flatten() else {
            continue;
        };
        if !crate::compare::is_terminal(&task.status) {
            continue;
        }
        let summary = clip(&redact_secrets(&task.result_text), 200);
        let summary = if summary.is_empty() {
            "-".to_string()
        } else {
            summary
        };
        append_log_locked(cfg, &format!("task {} {}: {summary}", row.key, task.status))?;
        row.logged = true;
        row.logged_at = now_s.clone();
        changed = true;
    }
    let before = rows.len();
    rows.retain(|row| {
        if !row.logged {
            return true;
        }
        crate::rfc3339::parse(&row.logged_at).is_none_or(|ts| ts >= cutoff)
    });
    if rows.len() != before {
        changed = true;
    }
    if changed {
        write_queued(cfg, &rows)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse_config_toml;

    fn test_cfg(root: &Path, extra_mem: &str) -> Config {
        let toml = format!(
            r#"
repo_path = "{r}"
worktree_root = "{r}"
display_timezone = "UTC"
[telegram]
enabled = true
bot_token_env = "ATR_TEST_TG_TOKEN"
allowed_chat_ids = [42]
[telegram.agent]
enabled = true
name = "the operator"
[telegram.agent.memory]
enabled = true
dir = "{r}/mem"
{extra_mem}
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#,
            r = root.display(),
        );
        let cfg = parse_config_toml(&toml).unwrap();
        assert!(
            cfg.unknown_keys.is_empty(),
            "unexpected unknown keys: {:?}",
            cfg.unknown_keys
        );
        cfg
    }

    fn section_body<'a>(block: &'a str, heading: &str) -> Option<&'a str> {
        let start = block.find(heading)? + heading.len();
        let rest = &block[start..];
        let end = rest.find("\n\n### ").unwrap_or(rest.len());
        Some(rest[..end].trim_end_matches('\n'))
    }

    fn seed_today_log(cfg: &Config, lines: &[String]) {
        let dir = ensure(cfg).unwrap();
        let day = Timestamp::now().strftime("%Y-%m-%d").to_string();
        let mut body = format!("# {day}\n");
        for line in lines {
            body.push_str(&format!("- 00:00:00Z {line}\n"));
        }
        fs::write(dir.join("log").join(format!("{day}.md")), body).unwrap();
    }

    #[test]
    fn large_context_file_cannot_drop_a_new_fact() {
        let dir = tempfile::tempdir().unwrap();
        let huge = dir.path().join("huge.md");
        fs::write(&huge, format!("# Huge\n{}\n", "C".repeat(50_000))).unwrap();

        let cfg = test_cfg(
            dir.path(),
            &format!(
                "max_inject_chars = 1200\ncontext_files = [\"{}\"]\n",
                huge.display()
            ),
        );
        remember(&cfg, "OLD-FACT-ONE").unwrap();
        remember(&cfg, "NEWFACT-SURVIVES-CONTEXT").unwrap();
        let log_lines: Vec<String> = (0..20)
            .map(|i| format!("log entry {i} {}", "L".repeat(80)))
            .collect();
        seed_today_log(&cfg, &log_lines);

        let block = inject_block(&cfg);
        assert!(
            block.chars().count() <= 1200,
            "total {} > 1200:\n{block}",
            block.chars().count()
        );
        assert!(block.contains("NEWFACT-SURVIVES-CONTEXT"), "{block}");
        let fact_pos = block.find("NEWFACT-SURVIVES-CONTEXT").unwrap();
        let log_pos = block.find("### Log").unwrap();
        let ctx_pos = block.find("### Context").unwrap();
        assert!(fact_pos < log_pos && log_pos < ctx_pos, "{block}");
    }

    #[test]
    fn explicit_budgets_keep_rulings_untruncated_and_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let rulings = dir.path().join("rulings.md");
        let rulings_text = format!(
            "# Rulings\n{}\n## Final Ruling\nTAIL-RULING-UNTRUNCATED\n",
            "R".repeat(21_500)
        );
        fs::write(&rulings, &rulings_text).unwrap();
        fs::set_permissions(&rulings, fs::Permissions::from_mode(0o444)).unwrap();

        let cfg = test_cfg(
            dir.path(),
            &format!(
                "max_inject_chars = 12000\n\
                 facts_inject_chars = 1000\n\
                 log_inject_chars = 1000\n\
                 context_inject_chars = 24000\n\
                 context_files = [\"{}\"]\n",
                rulings.display()
            ),
        );
        let mem_dir = ensure(&cfg).unwrap();
        let mut mem_body = String::from("# Memory\n");
        for i in 0..30 {
            mem_body.push_str(&format!(
                "- 2026-12-01T00:00:00Z fact-{i:02} {}\n",
                "F".repeat(80)
            ));
        }
        fs::write(mem_dir.join("MEMORY.md"), mem_body).unwrap();
        remember(&cfg, "NEWEST-FACT-MARKER").unwrap();

        let mut log_lines: Vec<String> = (0..30)
            .map(|i| format!("turn-{i:02} {}", "L".repeat(120)))
            .collect();
        log_lines.push("NEWEST-LOG-MARKER".to_string());
        seed_today_log(&cfg, &log_lines);

        let block = inject_block(&cfg);
        assert!(block.contains("NEWEST-FACT-MARKER"), "{block}");
        assert!(block.contains("NEWEST-LOG-MARKER"), "{block}");
        assert!(
            block.contains("TAIL-RULING-UNTRUNCATED"),
            "rulings tail was cut"
        );
        let ctx = section_body(&block, "### Context\n").unwrap();
        assert!(
            ctx.chars().count() <= 24_000,
            "context {} > 24000",
            ctx.chars().count()
        );
        let log = section_body(&block, "### Log\n").unwrap();
        assert!(
            log.chars().count() <= 1000,
            "log {} > 1000",
            log.chars().count()
        );
        assert_eq!(fs::read_to_string(&rulings).unwrap(), rulings_text);
        // Restore write permission so tempdir cleanup succeeds on all platforms.
        let _ = fs::set_permissions(&rulings, fs::Permissions::from_mode(0o644));
    }

    #[test]
    fn unused_facts_budget_helps_context_before_noisy_logs() {
        let dir = tempfile::tempdir().unwrap();
        let rulings = dir.path().join("rulings.md");
        fs::write(
            &rulings,
            format!("# Rulings\n{}\nEND-OF-RULINGS\n", "A".repeat(21_000)),
        )
        .unwrap();

        // hub-host default shape: 24k total, 0 facts, small logs, 21k rulings.md.
        let cfg = test_cfg(
            dir.path(),
            &format!(
                "max_inject_chars = 24000\ncontext_files = [\"{}\"]\n",
                rulings.display()
            ),
        );
        append_log(&cfg, "recent turn ok").unwrap();
        let block = inject_block(&cfg);
        assert!(block.chars().count() <= 24_000);
        assert!(
            block.contains("END-OF-RULINGS"),
            "unused facts/log budget should let 21k rulings fit in 24k"
        );

        // Even with 15k of noisy logs, logs stay within their reserved slice so
        // context gets its 50% reserve plus unused facts space (~18k+ chars).
        let noisy: Vec<String> = (0..100)
            .map(|i| format!("noisy-{i:03} {}", "N".repeat(150)))
            .collect();
        seed_today_log(&cfg, &noisy);
        let busy = inject_block(&cfg);
        assert!(busy.chars().count() <= 24_000);
        let ctx = section_body(&busy, "### Context\n").unwrap();
        assert!(
            ctx.chars().count() >= 17_000,
            "noisy logs starved context down to {} chars",
            ctx.chars().count()
        );
    }

    #[test]
    fn compact_rulings_digest_stays_inside_budget_and_covers_all_files() {
        let dir = tempfile::tempdir().unwrap();
        let rulings_dir = dir.path().join("rulings");
        fs::create_dir_all(&rulings_dir).unwrap();

        // Create 20 ruling files totaling ~60k chars (like rulings/*.md on hub host).
        let fake_secret = format!("{}{}", "ghp_", "abcdefghijklmnopqrstuvwxyz");
        for i in 1..=20 {
            let content = format!(
                "# Ruling {i:02}: Topic {i:02}\n\n\
                 Status: Active\n\n\
                 ## Decision\n\
                 Ruling: Always enforce policy {i:02} before deploy.\n\
                 {}\n\n\
                 ```sh\n\
                 echo verbose code block {i:02} {}\n\
                 ```\n\n\
                 ## Details\n\
                 - Rule item A for topic {i:02}\n\
                 - Secret leak check {fake_secret}\n\
                 {}\n",
                "Verbose rationale paragraph. ".repeat(40),
                "X".repeat(800),
                "Extra historical discussion. ".repeat(40),
            );
            fs::write(rulings_dir.join(format!("{i:02}-topic.md")), content).unwrap();
        }

        let glob = format!("{}/*.md", rulings_dir.display());
        let cfg = test_cfg(
            dir.path(),
            &format!(
                "max_inject_chars = 12000\n\
                 context_digest_chars = 3000\n\
                 context_digest_files = [\"{glob}\"]\n"
            ),
        );
        remember(&cfg, "FACT-STAYS-SAFE").unwrap();

        let block = inject_block(&cfg);
        assert!(block.contains("FACT-STAYS-SAFE"), "{block}");
        assert!(!block.contains("ghp_"), "secret leaked into digest");
        assert!(
            !block.contains("echo verbose code block"),
            "fenced code block should be stripped from digest"
        );

        let digest = section_body(&block, "### Context digest\n").unwrap();
        assert!(
            digest.chars().count() <= 3000,
            "digest {} > 3000:\n{digest}",
            digest.chars().count()
        );
        assert!(
            digest.contains("Ruling 01"),
            "missing first ruling:\n{digest}"
        );
        assert!(
            digest.contains("Ruling 20"),
            "missing last ruling:\n{digest}"
        );

        // Tighter budget degrades to per-file index while still staying inside cap.
        let tight = compact_digest(std::slice::from_ref(&rulings_dir), 1200);
        assert!(
            tight.chars().count() <= 1200,
            "tight digest {} > 1200:\n{tight}",
            tight.chars().count()
        );
        assert!(tight.contains("01-topic.md"), "{tight}");
        assert!(tight.contains("20-topic.md"), "{tight}");
    }

    #[test]
    fn compact_single_rulings_file_fits_budget_and_keeps_tail_headings() {
        let dir = tempfile::tempdir().unwrap();
        let rulings = dir.path().join("rulings.md");
        let mut text = String::from("# Shared Rulings\n\n");
        for i in 1..=25 {
            text.push_str(&format!(
                "## Ruling {i:02}: Policy {i:02}\n\
                 Summary: Keep invariant {i:02} intact.\n\
                 {}\n\n\
                 ```toml\nkey = \"{}\"\n```\n\n",
                "Long explanation text. ".repeat(35),
                "V".repeat(200),
            ));
        }
        assert!(text.chars().count() > 20_000);
        fs::write(&rulings, &text).unwrap();

        let digest = compact_digest(&[rulings], 1500);
        assert!(
            digest.chars().count() <= 1500,
            "single-file digest {} > 1500:\n{digest}",
            digest.chars().count()
        );
        assert!(digest.contains("Ruling 01"), "{digest}");
        assert!(digest.contains("Ruling 25"), "{digest}");
    }

    #[test]
    fn zero_explicit_section_budget_omits_section() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = dir.path().join("ctx.md");
        fs::write(&ctx, "context text\n").unwrap();
        let cfg = test_cfg(
            dir.path(),
            &format!(
                "facts_inject_chars = 500\n\
                 log_inject_chars = 0\n\
                 context_inject_chars = 0\n\
                 context_files = [\"{}\"]\n",
                ctx.display()
            ),
        );
        remember(&cfg, "ONLY-FACTS").unwrap();
        append_log(&cfg, "hidden log").unwrap();
        let block = inject_block(&cfg);
        assert!(block.contains("ONLY-FACTS"), "{block}");
        assert!(!block.contains("### Log"), "{block}");
        assert!(!block.contains("### Context"), "{block}");
    }

    #[test]
    fn resolve_context_paths_and_small_truncate_caps() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("rulings");
        fs::create_dir_all(&sub).unwrap();
        let a = sub.join("01-a.md");
        let b = sub.join("02-b.md");
        let hidden = sub.join(".secret.md");
        let txt = sub.join("notes.txt");
        fs::write(&a, "# A\n").unwrap();
        fs::write(&b, "# B\n").unwrap();
        fs::write(&hidden, "# Hidden\n").unwrap();
        fs::write(&txt, "plain\n").unwrap();

        let from_dir = resolve_context_paths(std::slice::from_ref(&sub));
        assert_eq!(from_dir, vec![a.clone(), b.clone()]);

        let glob = sub.join("0?-*.md");
        let from_glob = resolve_context_paths(&[glob, a.clone()]);
        assert_eq!(from_glob, vec![a, b]);

        assert_eq!(truncate_end("abcdefghijklmno", 0), "");
        assert_eq!(truncate_end("abcdefghijklmno", 5), "abcde");
        assert_eq!(truncate_end("abcdefghijklmno", 11), "abcdefghijk");
        assert_eq!(truncate_end("abcdefghijklmno", 12), "…[truncated]");
        assert_eq!(truncate_end("abcdefghijklmno", 14), "ab…[truncated]");
    }
}

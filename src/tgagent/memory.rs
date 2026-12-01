//! Host-local memory for the Telegram agent. A git repo with no remote.
//! Nothing here runs unless `[telegram.agent.memory] enabled = true`.

use crate::config::Config;
use crate::github_auth::{looks_like_secret, redact_secrets};
use anyhow::{bail, Result};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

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

#[cfg_attr(not(test), allow(dead_code))]
pub fn ensure(cfg: &Config) -> Result<PathBuf> {
    let _g = LOCK.lock().unwrap();
    ensure_locked(cfg)
}

fn ensure_locked(cfg: &Config) -> Result<PathBuf> {
    let dir = dir_of(cfg);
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

fn read_memory(cfg: &Config) -> String {
    fs::read_to_string(dir_of(cfg).join("MEMORY.md")).unwrap_or_default()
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
    let _g = LOCK.lock().unwrap();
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
    let _g = LOCK.lock().unwrap();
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

pub fn show(cfg: &Config) -> String {
    show_card(cfg).0
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `1. Dec 1 — fact` plus forget-button labels. Dates come from the ISO stamp.
pub fn show_card(cfg: &Config) -> (String, Vec<(usize, String)>) {
    let facts = bullets(&read_memory(cfg));
    if facts.is_empty() {
        return ("memory is empty".into(), Vec::new());
    }
    let mut lines = vec![format!("🧠 Memory · {} facts", facts.len())];
    let mut buttons = Vec::new();
    for (i, fact) in facts.iter().enumerate() {
        let n = i + 1;
        lines.push(numbered_fact(n, fact));
        buttons.push((n, format!("🗑 Forget #{n}")));
    }
    lines.push(String::new());
    lines.push("Add with /remember <fact>".into());
    (redact_secrets(&lines.join("\n")), buttons)
}

fn numbered_fact(n: usize, bullet: &str) -> String {
    let rest = bullet.trim().trim_start_matches("- ").trim();
    let (date, text) = match rest.split_once(' ') {
        Some((stamp, text)) if stamp.len() >= 10 && stamp.as_bytes().get(4) == Some(&b'-') => (
            short_date(&stamp[..10]).unwrap_or_else(|| stamp.to_string()),
            text,
        ),
        _ => ("—".into(), rest),
    };
    format!("{n}. {date} — {text}")
}

fn short_date(ymd: &str) -> Option<String> {
    let mut p = ymd.split('-');
    let _year = p.next()?;
    let month: usize = p.next()?.parse().ok()?;
    let day: u32 = p.next()?.parse().ok()?;
    let name = MONTHS.get(month.checked_sub(1)?)?;
    Some(format!("{name} {day}"))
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
    let _g = LOCK.lock().unwrap();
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

/// `## Memory (atr)` block. Newest facts and log lines first. Truncated from
/// the end so a short cap keeps the newest text. Empty when memory is off.
pub fn inject_block(cfg: &Config) -> String {
    if !cfg.telegram.agent.memory.enabled {
        return String::new();
    }
    let cap = cfg.telegram.agent.memory.max_inject_chars;
    if cap == 0 {
        return String::new();
    }
    let facts: Vec<String> = bullets(&read_memory(cfg)).into_iter().rev().collect();
    let logs = newest_log_lines(cfg);
    let mut ctx = String::new();
    for p in &cfg.telegram.agent.memory.context_files {
        let Ok(text) = fs::read_to_string(p) else {
            continue;
        };
        let text = redact_secrets(&text);
        ctx.push_str(&format!("\n### {}\n{text}\n", p.display()));
    }
    let mut body = String::from("## Memory (atr)\n");
    if facts.is_empty() {
        body.push_str("(no facts)\n");
    } else {
        for line in &facts {
            body.push_str(line);
            body.push('\n');
        }
    }
    body.push_str("\n### Log\n");
    if logs.is_empty() {
        body.push_str("(none)\n");
    } else {
        for line in &logs {
            body.push_str(line);
            body.push('\n');
        }
    }
    if !ctx.is_empty() {
        body.push_str("\n### Context\n");
        body.push_str(ctx.trim());
        body.push('\n');
    }
    truncate_end(&redact_secrets(&body), cap)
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
    let keep = cap.saturating_sub(12);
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

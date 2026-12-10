//! Shared brain (#381): rulings and notes from a git repo (or a local
//! folder) that every chat turn reads as context.
//!
//! `[telegram.agent.shared_brain] source` is cloned read-only into
//! `<worktree_root>/_src/assistant-brain` and pulled every `interval` (the
//! notify tick) and when a chat session starts, always on a background
//! thread: a pull that fails (offline, auth) is logged and the turn uses the
//! copy it has. Nothing is written back unless the owner confirms a
//! `/brain note` (then one commit is pushed to `branch`).

use crate::config::{Config, SharedBrain};
use crate::github_auth::{looks_like_secret, redact_secrets};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// A session start pulls at most this often.
const MIN_GAP: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Clone)]
struct State {
    last_attempt: Option<Instant>,
    /// UTC time of the last good pull.
    last_ok: Option<String>,
    last_error: Option<String>,
}

static STATE: Mutex<State> = Mutex::new(State {
    last_attempt: None,
    last_ok: None,
    last_error: None,
});
static RUNNING: AtomicBool = AtomicBool::new(false);
/// One git operation on the clone at a time (pull vs. write-back).
static GIT_LOCK: Mutex<()> = Mutex::new(());

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A source that is a plain local folder (not a git repo) is read in place.
fn plain_dir(b: &SharedBrain) -> Option<PathBuf> {
    let p = crate::config::expand_path(&b.source);
    (p.is_dir() && !p.join(".git").exists() && !looks_bare(&p)).then_some(p)
}

fn looks_bare(p: &Path) -> bool {
    p.join("HEAD").is_file() && p.join("objects").is_dir()
}

/// Folder whose `*.md` files are the brain.
pub fn root(b: &SharedBrain) -> PathBuf {
    let base = plain_dir(b).unwrap_or_else(|| b.dir.clone());
    if b.subdir.is_empty() {
        base
    } else {
        base.join(&b.subdir)
    }
}

/// The source without credentials (`https://user:token@host/…` → `https://host/…`).
pub fn display_source(source: &str) -> String {
    if let Some((scheme, rest)) = source.split_once("://") {
        if let Some((_, host)) = rest.split_once('@') {
            return format!("{scheme}://{host}");
        }
    }
    source.to_string()
}

fn git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(d) = dir {
        cmd.arg("-C").arg(d);
    }
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=15",
        );
    }
    let out = crate::util::output_with_timeout(&mut cmd, GIT_TIMEOUT)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            redact_secrets(&crate::util::strip_url_userinfo(
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The clone dir and every directory from `_src` down to it are real
/// directories (no symlink anywhere from the worktree root), and an
/// existing `.git` is a real directory inside it, not a link or a
/// `gitdir:` file pointing at another repo (#381 review).
fn clone_path_ok(dir: &Path) -> Result<()> {
    // `<worktree_root>/_src/assistant-brain`: check from the worktree root.
    let root = dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("/"));
    crate::util::trusted_dir(root, dir)?;
    let git_dir = dir.join(".git");
    if let Ok(meta) = std::fs::symlink_metadata(&git_dir) {
        if !meta.file_type().is_dir() {
            bail!("the shared brain clone's .git is not a plain directory");
        }
    }
    Ok(())
}

/// Clone or pull now (blocking). Returns the short commit.
pub fn sync(b: &SharedBrain) -> Result<String> {
    if !b.enabled() {
        bail!("shared brain is off");
    }
    if plain_dir(b).is_some() {
        return Ok("local folder".into());
    }
    let _g = GIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = &b.dir;
    // Never run git in (or reset, clean) a checkout the clone dir was
    // swapped for (#381 review).
    clone_path_ok(dir)?;
    let source = crate::config::expand_path(&b.source)
        .to_string_lossy()
        .to_string();
    let source = if Path::new(&source).exists() {
        source
    } else {
        b.source.clone()
    };
    let current = dir
        .join(".git")
        .exists()
        .then(|| git(Some(dir), &["remote", "get-url", "origin"]).ok())
        .flatten();
    if current.as_deref() != Some(source.as_str()) {
        // First pull, or the source changed: a fresh clone.
        if dir.exists() {
            std::fs::remove_dir_all(dir).with_context(|| format!("remove {}", dir.display()))?;
        }
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let d = dir.to_string_lossy().to_string();
        git(
            None,
            &[
                "clone",
                "--quiet",
                "--single-branch",
                "--branch",
                &b.branch,
                &source,
                &d,
            ],
        )?;
    } else {
        git(Some(dir), &["fetch", "--quiet", "origin", &b.branch])?;
        git(Some(dir), &["reset", "--quiet", "--hard", "FETCH_HEAD"])?;
        git(Some(dir), &["clean", "-fdq"])?;
    }
    git(Some(dir), &["rev-parse", "--short", "HEAD"])
}

/// An error line without the source's credentials (`user:token@`).
fn clean_error(source: &str, text: &str) -> String {
    let shown = display_source(source);
    let text = if source != shown && !source.is_empty() {
        text.replace(source, &shown)
    } else {
        text.to_string()
    };
    redact_secrets(&crate::util::strip_url_userinfo(&text))
}

fn record(source: &str, result: &Result<String>) {
    let mut s = state();
    match result {
        Ok(_) => {
            s.last_ok = Some(crate::db::now_rfc3339());
            s.last_error = None;
        }
        Err(e) => s.last_error = Some(clean_error(source, &format!("{e:#}"))),
    }
}

/// Pull on a background thread when `interval` has passed (or `session_start`
/// and the last try is older than a minute). Never blocks; one at a time.
pub fn maybe_sync(cfg: &Config, session_start: bool) {
    start_sync(
        cfg,
        if session_start {
            Due::SessionStart
        } else {
            Due::Interval
        },
    );
}

/// `/brain pull`: start a pull now whatever the last one was. `false` when a
/// pull is already running (or the brain is off).
pub fn pull_now(cfg: &Config) -> bool {
    start_sync(cfg, Due::Now)
}

enum Due {
    Interval,
    SessionStart,
    Now,
}

fn start_sync(cfg: &Config, due: Due) -> bool {
    let b = cfg.telegram.agent.shared_brain.clone();
    if !cfg.telegram.agent.enabled || !b.enabled() {
        return false;
    }
    let due = {
        let s = state();
        match (s.last_attempt, due) {
            (_, Due::Now) | (None, _) => true,
            (Some(t), Due::SessionStart) => t.elapsed() >= MIN_GAP,
            (Some(t), Due::Interval) => t.elapsed() >= b.interval,
        }
    };
    if !due || RUNNING.swap(true, Ordering::SeqCst) {
        return false;
    }
    state().last_attempt = Some(Instant::now());
    let spawned = std::thread::Builder::new()
        .name("atr-shared-brain".into())
        .spawn(move || {
            let r = sync(&b);
            match &r {
                Ok(sha) => tracing::info!(source = %display_source(&b.source), sha = %sha, "shared brain pulled"),
                Err(e) => tracing::warn!(source = %display_source(&b.source), "shared brain pull failed (the chat keeps its last copy): {}", clean_error(&b.source, &format!("{e:#}"))),
            }
            record(&b.source, &r);
            RUNNING.store(false, Ordering::SeqCst);
        });
    if spawned.is_err() {
        RUNNING.store(false, Ordering::SeqCst);
        return false;
    }
    true
}

/// `*.md` under the brain root. Nothing when the root (or any part of
/// `subdir`) is a link out of the clone (#381 review); linked dirs and files
/// inside are skipped.
fn brain_files(b: &SharedBrain) -> Vec<PathBuf> {
    let base = plain_dir(b).unwrap_or_else(|| b.dir.clone());
    let root = root(b);
    if (plain_dir(b).is_none() && clone_path_ok(&b.dir).is_err())
        || crate::util::refuse_symlinks_below(&base, &root).is_err()
    {
        tracing::warn!("shared brain subdir is a symlink; not read");
        return Vec::new();
    }
    md_files(&root)
}

fn md_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if std::fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            // A link in the brain is never followed (#381 review).
            if name.starts_with('.') || e.file_type().is_ok_and(|t| t.is_symlink()) {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if name.ends_with(".md") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// `## Shared brain` block for a turn: every `*.md` under the brain root,
/// redacted (a file that looks like a secret is left out), at most
/// `inject_chars`. Empty when off or nothing is there yet.
pub fn context_block(cfg: &Config) -> String {
    let b = &cfg.telegram.agent.shared_brain;
    if !cfg.telegram.agent.enabled || !b.enabled() {
        return String::new();
    }
    let root = root(b);
    let mut body = String::new();
    for p in brain_files(b) {
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() || looks_like_secret(text) {
            continue;
        }
        let rel = p.strip_prefix(&root).unwrap_or(&p).display().to_string();
        body.push_str(&format!("### {rel}\n{}\n\n", redact_secrets(text)));
    }
    if body.is_empty() {
        return String::new();
    }
    let head = format!(
        "## Shared brain (read-only rulings and notes from {}; they apply to you)\n",
        display_source(&b.source)
    );
    super::memory::truncate_end(&format!("{head}{}", body.trim_end()), b.inject_chars)
}

/// `/brain`: source, commit, last pull, last error.
pub fn status_text(cfg: &Config) -> String {
    let b = &cfg.telegram.agent.shared_brain;
    if !b.enabled() {
        return "shared brain: off ([telegram.agent.shared_brain] source is empty)".into();
    }
    let s = state().clone();
    let sha = if plain_dir(b).is_some() {
        "local folder".to_string()
    } else {
        match clone_path_ok(&b.dir) {
            Ok(()) => git(Some(&b.dir), &["rev-parse", "--short", "HEAD"])
                .unwrap_or_else(|_| "not cloned yet".into()),
            Err(e) => format!("not used: {e:#}"),
        }
    };
    let files = brain_files(b).len();
    let mut out = format!(
        "shared brain: {} ({} {}), {files} note file(s)\nsubdir: {}\nlast pull: {}",
        display_source(&b.source),
        b.branch,
        sha,
        if b.subdir.is_empty() { "/" } else { &b.subdir },
        s.last_ok.as_deref().unwrap_or("never"),
    );
    if let Some(e) = &s.last_error {
        out.push_str(&format!("\nlast error: {e}"));
    }
    out
}

/// Note file name under the brain root: `a-z0-9-_/` segments ending `.md`.
pub fn note_file_ok(file: &str) -> bool {
    file.ends_with(".md")
        && file.len() <= 100
        && !file.starts_with('/')
        && file
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && file
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_/.".contains(c))
}

/// Write back after the owner confirmed: append a dated line to `file`,
/// commit, push to `branch`. On any failure the clone is reset to the
/// remote and nothing is left behind.
pub fn note(cfg: &Config, file: &str, text: &str) -> Result<String, String> {
    let b = &cfg.telegram.agent.shared_brain;
    if !b.enabled() {
        return Err("shared brain is off".into());
    }
    if plain_dir(b).is_some() {
        return Err("the shared brain is a local folder, not a git repo: nothing to push".into());
    }
    if !note_file_ok(file) {
        return Err("usage: /brain note <file.md> <text> (file: a-z, 0-9, -, _, /)".into());
    }
    let text = super::memory::accept_text(text).map_err(str::to_string)?;
    sync(b).map_err(|e| {
        format!(
            "pull before writing failed: {}",
            clean_error(&b.source, &format!("{e:#}"))
        )
    })?;
    let _g = GIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rel = if b.subdir.is_empty() {
        file.to_string()
    } else {
        format!("{}/{file}", b.subdir)
    };
    let path = b.dir.join(&rel);
    let write = || -> Result<()> {
        crate::util::refuse_symlinks_below(&b.dir, &path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        crate::util::refuse_symlinks_below(&b.dir, &path)?;
        let mut body = std::fs::read_to_string(&path).unwrap_or_default();
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        let day = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
        body.push_str(&format!("- {day} {text}\n"));
        std::fs::write(&path, body)?;
        git(Some(&b.dir), &["add", "--", &rel])?;
        git(
            Some(&b.dir),
            &[
                "-c",
                "user.email=atr@local",
                "-c",
                "user.name=atr assistant",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                &format!("atr assistant: note in {rel}"),
            ],
        )?;
        git(
            Some(&b.dir),
            &["push", "--quiet", "origin", &format!("HEAD:{}", b.branch)],
        )?;
        Ok(())
    };
    match write() {
        Ok(()) => Ok(format!(
            "noted in the shared brain ({rel}) and pushed: {text}"
        )),
        Err(e) => {
            if clone_path_ok(&b.dir).is_ok() {
                let _ = git(Some(&b.dir), &["fetch", "--quiet", "origin", &b.branch]);
                let _ = git(Some(&b.dir), &["reset", "--quiet", "--hard", "FETCH_HEAD"]);
                let _ = git(Some(&b.dir), &["clean", "-fdq"]);
            }
            Err(format!(
                "not saved to the shared brain: {}",
                clean_error(&b.source, &format!("{e:#}"))
            ))
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_state_for_test() {
    *state() = State::default();
    RUNNING.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_shown_without_credentials() {
        assert_eq!(
            display_source("https://x-access-token:ghp_secret@github.com/o/brain.git"),
            "https://github.com/o/brain.git"
        );
        assert_eq!(
            display_source("git@github.com:o/brain.git"),
            "git@github.com:o/brain.git"
        );
    }

    #[test]
    fn errors_never_show_the_source_credentials() {
        let src = "https://x-access-token:ghp_secretvalue@github.com/o/brain.git";
        let e = clean_error(
            src,
            &format!("git clone failed: fatal: could not read {src}"),
        );
        assert!(!e.contains("secretvalue"), "{e}");
        assert!(e.contains("https://github.com/o/brain.git"), "{e}");
    }

    #[test]
    fn note_files_stay_inside_the_brain() {
        assert!(note_file_ok("rulings.md"));
        assert!(note_file_ok("hub/lanes-2026.md"));
        for bad in [
            "../x.md",
            "/etc/x.md",
            "a/../b.md",
            "x.txt",
            "Rulings.md",
            "a//b.md",
            "./a.md",
        ] {
            assert!(!note_file_ok(bad), "{bad}");
        }
    }
}

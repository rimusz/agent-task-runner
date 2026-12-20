use crate::config::Config;
use crate::db::{now_rfc3339, Db, Task, VerifyCheck};
use crate::util::GitRun;
use anyhow::Result;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::time::timeout;

#[derive(Debug, Clone)]
pub struct VerifyRun {
    pub skipped: bool,
    pub passed: bool,
    pub checks: Vec<VerifyCheck>,
    pub tests_modified: Vec<String>,
    pub reason: Option<String>,
}

impl Default for VerifyRun {
    fn default() -> Self {
        Self {
            skipped: true,
            passed: true,
            checks: Vec::new(),
            tests_modified: Vec::new(),
            reason: None,
        }
    }
}

impl VerifyRun {
    pub fn summary(&self) -> String {
        if self.skipped && self.reason.is_none() {
            return String::new();
        }
        let mut out = format_checks(&self.checks);
        if self.reason.as_deref() == Some("tests_modified") && !self.tests_modified.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str("tests_modified: ");
            out.push_str(&self.tests_modified.join(", "));
        }
        out
    }

    pub fn failure_followup(&self, max_bytes: usize) -> String {
        let mut out = String::from(
            "The configured verify checks failed. Fix the failures in this worktree. \
Do not claim the task is done until these pass.\n",
        );
        for c in &self.checks {
            if c.passed {
                continue;
            }
            out.push_str(&format!("\n### `{}`\nexit {}\n", c.command, c.exit_code));
            let trimmed = trim_output(&c.output, max_bytes);
            if !trimmed.is_empty() {
                out.push_str("```\n");
                out.push_str(&trimmed);
                if !trimmed.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n");
            }
        }
        out
    }
}

pub fn commands_for(cfg: &Config, repo: &Path, worktree: &Path) -> Vec<String> {
    for r in &cfg.verify.repos {
        if path_matches(&r.path, repo) || path_matches(&r.path, worktree) {
            if !r.enabled {
                return Vec::new();
            }
            if !r.commands.is_empty() {
                return r.commands.clone();
            }
            return detect_commands(worktree);
        }
    }
    if !cfg.verify.commands.is_empty() {
        return cfg.verify.commands.clone();
    }
    if cfg.verify.only_listed_repos {
        return Vec::new();
    }
    detect_commands(worktree)
}

/// Optional detection only: scripts that exist in package.json, or Cargo.toml.
/// Nothing is run unless those files actually declare it.
pub fn detect_commands(worktree: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let pkg = worktree.join("package.json");
    if let Ok(text) = std::fs::read_to_string(&pkg) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(scripts) = v.get("scripts").and_then(|s| s.as_object()) {
                for name in ["test", "lint", "typecheck"] {
                    if scripts.contains_key(name) {
                        if name == "test" {
                            out.push("npm test".into());
                        } else {
                            out.push(format!("npm run {name}"));
                        }
                    }
                }
            }
        }
    }
    if worktree.join("Cargo.toml").is_file() {
        out.push("cargo test".into());
    }
    out
}

fn path_matches(configured: &Path, actual: &Path) -> bool {
    if configured.as_os_str().is_empty() {
        return false;
    }
    let c = configured
        .canonicalize()
        .unwrap_or_else(|_| configured.to_path_buf());
    let a = actual
        .canonicalize()
        .unwrap_or_else(|_| actual.to_path_buf());
    if c == a {
        return true;
    }
    let cs = configured.to_string_lossy();
    let as_ = actual.to_string_lossy();
    if as_ == cs {
        return true;
    }
    as_.ends_with(cs.as_ref()) || cs.ends_with(as_.as_ref())
}

/// The path `[[verify.repo]]` entries are matched against for this task.
pub fn workspace_repo<'a>(task: &Task, repo: &'a Path, worktree: &'a Path) -> &'a Path {
    if task.workspace_kind == "dir" {
        worktree
    } else {
        repo
    }
}

/// Snapshot of protected test files before a resumed run so `protect_tests`
/// only blames edits made during that run (not pre-existing branch/base
/// divergence on a same-session retry after a wall-clock cap).
#[derive(Debug, Clone)]
pub struct PreRunTestSnapshot {
    head: Option<String>,
    dirty_files: HashMap<String, Option<Vec<u8>>>,
}

impl PreRunTestSnapshot {
    pub fn capture(worktree: &Path, globs: &[String]) -> Self {
        let head = crate::worktree::resolve_commit(worktree, "HEAD");
        let mut dirty_files = HashMap::new();
        if head.is_some() {
            if let Ok(out) = crate::util::git_capture()
                .current_dir(worktree)
                .args(["diff", "--name-status", "--no-renames", "HEAD", "--"])
                .git_output()
            {
                if out.status.success() {
                    for line in String::from_utf8_lossy(&out.stdout).lines() {
                        let Some((_, raw_path)) = line.split_once('\t') else {
                            continue;
                        };
                        let path = raw_path.trim().replace('\\', "/");
                        if globs.iter().any(|g| glob_match(g, &path)) {
                            let bytes = std::fs::read(worktree.join(&path)).ok();
                            dirty_files.insert(path, bytes);
                        }
                    }
                }
            }
        }
        if let Ok(out) = crate::util::git_capture()
            .current_dir(worktree)
            .args(["ls-files", "--others", "--exclude-standard"])
            .git_output()
        {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    let path = line.trim().replace('\\', "/");
                    if !path.is_empty() && globs.iter().any(|g| glob_match(g, &path)) {
                        let bytes = std::fs::read(worktree.join(&path)).ok();
                        dirty_files.entry(path).or_insert(bytes);
                    }
                }
            }
        }
        Self { head, dirty_files }
    }

    fn filter_edited_in_run(
        &self,
        worktree: &Path,
        changed: Vec<String>,
    ) -> (Vec<String>, HashMap<String, Option<Vec<u8>>>) {
        let mut edited = Vec::new();
        let mut restore_overrides = HashMap::new();
        for rel in changed {
            let current = std::fs::read(worktree.join(&rel)).ok();
            let pre = if let Some(b) = self.dirty_files.get(&rel) {
                Some(b.clone())
            } else {
                self.head
                    .as_deref()
                    .map(|head| git_blob_at(worktree, head, &rel))
            };
            if pre.as_ref() == Some(&current) {
                continue;
            }
            if let Some(pre_bytes) = pre {
                restore_overrides.insert(rel.clone(), pre_bytes);
            }
            edited.push(rel);
        }
        (edited, restore_overrides)
    }
}

fn git_blob_at(worktree: &Path, rev: &str, rel: &str) -> Option<Vec<u8>> {
    let spec = format!("{rev}:{rel}");
    let out = crate::util::git_capture()
        .current_dir(worktree)
        .args(["cat-file", "blob", &spec])
        .git_output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

pub async fn run(
    cfg: &Config,
    db: &Db,
    key: &str,
    repo: &Path,
    worktree: &Path,
    run_id: i64,
    task: &Task,
) -> Result<VerifyRun> {
    run_with_pre_run(cfg, db, key, repo, worktree, run_id, task, None).await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_with_pre_run(
    cfg: &Config,
    db: &Db,
    key: &str,
    repo: &Path,
    worktree: &Path,
    run_id: i64,
    task: &Task,
    pre_run: Option<&PreRunTestSnapshot>,
) -> Result<VerifyRun> {
    if !cfg.verify.enabled || cfg.dry_run {
        return Ok(VerifyRun::default());
    }
    // A task with no workspace has nothing to verify: its scratch folder is
    // not the configured repo, so repo checks (e.g. `./verify.sh`) would fail.
    if task.workspace_kind == "none" {
        return Ok(VerifyRun::default());
    }
    // Triage is suggest-only: its deliverable is a label suggestion, never
    // the worktree, so repo checks would only push the model into editing.
    if task.output_kind == "triage" {
        return Ok(VerifyRun::default());
    }
    // A plain-folder task only matches `[[verify.repo]]` by its own folder,
    // never by the fallback repo it was filed under.
    let repo = workspace_repo(task, repo, worktree);
    let cmds = commands_for(cfg, repo, worktree);
    if cmds.is_empty() {
        return Ok(VerifyRun::default());
    }
    let globs = test_globs_for(cfg, repo, worktree);
    let skip = skip_protect(&cfg.verify, task);
    // A proof lane's PR head is often behind the base branch. Diff and restore
    // against that commit (named in the task key), not the base tip, or every
    // test file the branch has not caught up with is a false tests_modified.
    // A lane on a pull request with no sha in its key uses the head recorded
    // when its tree was reset.
    let base_branch = crate::output::base_branch(cfg, task);
    let base = crate::util::blocking_here(|| {
        crate::worktree::baseline_rev(worktree, &task.key, &base_branch)
    });
    let raw_changed = if skip {
        Vec::new()
    } else {
        // Test files the base branch itself changed (a fast-forward or merge
        // of the base during the run) are not the agent's edits (#235).
        crate::util::blocking_here(|| -> Result<Vec<String>> {
            let changed = changed_protected_tests(worktree, &base, globs)?;
            let upstream = base_branch_moves(worktree, &base, &base_branch, &changed);
            Ok(changed
                .into_iter()
                .filter(|f| !upstream.contains(f))
                .collect())
        })?
    };
    let (changed, restore_overrides) = match pre_run {
        Some(snap) if !raw_changed.is_empty() => {
            crate::util::blocking_here(|| snap.filter_edited_in_run(worktree, raw_changed))
        }
        _ => (raw_changed, HashMap::new()),
    };
    let scrub = scrubbed_env(
        cfg,
        std::env::vars_os().filter_map(|(k, _)| k.into_string().ok()),
    );
    let child = admit_verify(cfg, db, key).await;
    let (passed, checks, tests_modified, reason) = if changed.is_empty() {
        let (p, c) = run_cmds(
            &cmds,
            worktree,
            cfg.verify.timeout,
            cfg.verify.max_output_bytes,
            &scrub,
            &child,
        )
        .await;
        (p, c, Vec::new(), None)
    } else {
        let guard = crate::util::blocking_here(|| {
            TestRestore::apply_with(worktree, &base, &changed, &restore_overrides)
        });
        let (base_ok, base_checks) = run_cmds(
            &cmds,
            worktree,
            cfg.verify.timeout,
            cfg.verify.max_output_bytes,
            &scrub,
            &child,
        )
        .await;
        crate::util::blocking_here(|| drop(guard));
        if base_ok {
            (true, base_checks, Vec::new(), None)
        } else {
            let (agent_ok, mut c) = run_cmds(
                &cmds,
                worktree,
                cfg.verify.timeout,
                cfg.verify.max_output_bytes,
                &scrub,
                &child,
            )
            .await;
            if agent_ok {
                let stats =
                    crate::util::blocking_here(|| diff_numstat_for(worktree, &base, &changed));
                c.insert(
                    0,
                    VerifyCheck {
                        command: "(protect_tests)".into(),
                        passed: false,
                        exit_code: 2,
                        duration_ms: 0,
                        output: format!(
                            "reason=tests_modified\nfiles:\n{}\nChecks passed only with the agent's test edits.",
                            stats
                                .iter()
                                .map(|(p, a, d)| format!("- {p} (+{a}/-{d})"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        ),
                        recorded: now_rfc3339(),
                    },
                );
                (false, c, changed, Some("tests_modified".into()))
            } else {
                (false, c, Vec::new(), None)
            }
        }
    };
    for check in &checks {
        db.insert_verify_check(run_id, key, check)?;
    }
    Ok(VerifyRun {
        skipped: false,
        passed,
        checks,
        tests_modified,
        reason,
    })
}

/// Extra env and priority for verify children on a busy host.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildOpts {
    pub env: Vec<(String, String)>,
    pub nice: i32,
}

/// Wait (bounded by `[host] verify_wait`) while the host gate would hold a
/// new start, so heavy verify commands do not pile onto an overloaded host.
/// Then cap build/test parallelism if the host is still busy.
async fn admit_verify(cfg: &Config, db: &Db, key: &str) -> ChildOpts {
    let host = &cfg.host;
    let started = Instant::now();
    let mut snap = crate::host::sample();
    if host.enabled && !host.verify_wait.is_zero() {
        let mut logged = false;
        while let Some(wait) = crate::host::decide(host, &snap) {
            let spent = started.elapsed();
            if spent >= host.verify_wait {
                tracing::warn!(task = %key, reason = %wait.reason, "verify: host still busy after verify_wait; running with capped parallelism");
                break;
            }
            if !logged {
                tracing::info!(task = %key, reason = %wait.reason, "verify: waiting for host headroom");
                logged = true;
            }
            tokio::time::sleep(Duration::from_secs(10).min(host.verify_wait - spent)).await;
            snap = crate::host::sample();
        }
    }
    let heavy = crate::slots::live_heavy(cfg, db);
    ChildOpts {
        env: crate::compute::build_env(host, &snap, heavy, &[]),
        nice: host.nice,
    }
}

async fn run_cmds(
    cmds: &[String],
    cwd: &Path,
    limit: Duration,
    max_output: usize,
    scrub: &[String],
    child: &ChildOpts,
) -> (bool, Vec<VerifyCheck>) {
    let mut checks = Vec::with_capacity(cmds.len());
    let mut passed = true;
    for cmd in cmds {
        let check = run_one(cmd, cwd, limit, max_output, scrub, child).await;
        if !check.passed {
            passed = false;
        }
        checks.push(check);
    }
    (passed, checks)
}

pub fn skip_protect(cfg: &crate::config::VerifyConfig, task: &Task) -> bool {
    if !cfg.protect_tests {
        return true;
    }
    if task.protect_tests_skip {
        return true;
    }
    let want = cfg.protect_tests_skip_label.trim();
    if want.is_empty() {
        return false;
    }
    task.labels
        .split([',', '\n'])
        .any(|l| l.trim().eq_ignore_ascii_case(want))
}

pub fn test_globs_for<'a>(cfg: &'a Config, repo: &Path, worktree: &Path) -> &'a [String] {
    for r in &cfg.verify.repos {
        if path_matches(&r.path, repo) || path_matches(&r.path, worktree) {
            if !r.test_globs.is_empty() {
                return &r.test_globs;
            }
            break;
        }
    }
    &cfg.verify.test_globs
}

pub fn glob_match(pat: &str, path: &str) -> bool {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("./").unwrap_or(&path);
    let pat = pat.replace('\\', "/");
    glob_rec(&pat, path)
}

fn glob_rec(pat: &str, path: &str) -> bool {
    if pat == "**" {
        return true;
    }
    if let Some(rest) = pat.strip_prefix("**/") {
        if glob_rec(rest, path) {
            return true;
        }
        return match path.split_once('/') {
            Some((_, tail)) => glob_rec(pat, tail),
            None => false,
        };
    }
    if pat.is_empty() {
        return path.is_empty();
    }
    let (pseg, prest) = match pat.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (pat, None),
    };
    if path.is_empty() {
        return pseg == "**" && prest.map(|p| glob_rec(p, "")).unwrap_or(true);
    }
    let (seg, rest) = match path.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (path, None),
    };
    if pseg == "**" {
        if let Some(p) = prest {
            return glob_rec(&format!("**/{p}"), path) || glob_rec(p, path);
        }
        return true;
    }
    if !seg_match(pseg, seg) {
        return false;
    }
    match (prest, rest) {
        (Some(p), Some(r)) => glob_rec(p, r),
        (Some(p), None) => glob_rec(p, ""),
        (None, None) => true,
        (None, Some(_)) => false,
    }
}

fn seg_match(pat: &str, seg: &str) -> bool {
    wildcard(pat.as_bytes(), seg.as_bytes())
}

fn wildcard(pat: &[u8], text: &[u8]) -> bool {
    match (pat.first(), text.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            wildcard(&pat[1..], text) || (!text.is_empty() && wildcard(pat, &text[1..]))
        }
        (Some(p), Some(t)) if p == t => wildcard(&pat[1..], &text[1..]),
        _ => false,
    }
}

/// Protected test files changed against `base`. An error when git did not
/// answer (timeout, spawn failure or a non-zero exit): that is never read as "no test was touched" (#556).
pub fn changed_protected_tests(
    worktree: &Path,
    base: &str,
    globs: &[String],
) -> Result<Vec<String>> {
    let out = match crate::util::git_capture()
        .current_dir(worktree)
        .args(["diff", "--name-status", "--no-renames", base, "--"])
        .git_output()
    {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            anyhow::bail!(
                "git diff (changed test files) failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Err(e) => {
            return Err(anyhow::Error::new(e).context("git diff (changed test files)"));
        }
    };
    let mut files = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let Some((status, path)) = line.split_once('\t') else {
            continue;
        };
        let status = status.trim();
        if status != "M" && status != "D" {
            continue;
        }
        let path = path.trim().replace('\\', "/");
        if globs.iter().any(|g| glob_match(g, &path)) {
            files.push(path);
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Tips of the base branch: the local branch and every remote's copy of it.
fn base_branch_tips(worktree: &Path, base_branch: &str) -> Vec<String> {
    let mut tips: Vec<String> = Vec::new();
    if let Some(sha) = crate::worktree::resolve_commit(worktree, base_branch) {
        tips.push(sha);
    }
    let pattern = format!("refs/remotes/*/{base_branch}");
    if let Ok(out) = crate::util::git_capture()
        .current_dir(worktree)
        .args(["for-each-ref", "--format=%(objectname)", &pattern])
        .git_output()
    {
        if out.status.success() {
            for sha in String::from_utf8_lossy(&out.stdout).lines() {
                let sha = sha.trim().to_string();
                if !sha.is_empty() && !tips.contains(&sha) {
                    tips.push(sha);
                }
            }
        }
    }
    tips
}

fn merge_base(worktree: &Path, a: &str, b: &str) -> Option<String> {
    let out = crate::util::git_capture()
        .current_dir(worktree)
        .args(["merge-base", a, b])
        .git_output()
        .ok()?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !sha.is_empty()).then_some(sha)
}

/// `git diff --name-only <revs> -- <files>` as a set, `None` when git fails.
fn diff_names(worktree: &Path, revs: &[&str], files: &[String]) -> Option<HashSet<String>> {
    let mut cmd = crate::util::git_capture();
    cmd.current_dir(worktree)
        .args(["diff", "--name-only", "--no-renames"])
        .args(revs)
        .arg("--");
    for f in files {
        cmd.arg(f);
    }
    let out = cmd.git_output().ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().replace('\\', "/"))
            .filter(|l| !l.is_empty())
            .collect()
    })
}

/// The files in `changed` (protected tests that differ from `start`) whose
/// difference is the base branch's own change, not an edit by the agent.
///
/// A run may bring the base branch into its tree: a fast-forward when the
/// local base was behind its remote, a merge, a rebase. Every test file the
/// base branch changed in between then differs from `start`, and running the
/// old tests against the new code fails, so each one looked like a weakened
/// test (#235: 28 files on `app-repo-363-android`).
///
/// A file counts as the base branch's when, for the newest base commit `up`
/// that `HEAD` contains, the file on disk equals `up`'s version and `start`
/// itself did not change it since the commit `start` and `up` share. The
/// second half keeps a real edit caught: putting a test the pull request
/// rewrote back to the base version is still an agent edit.
fn base_branch_moves(
    worktree: &Path,
    start: &str,
    base_branch: &str,
    changed: &[String],
) -> HashSet<String> {
    let mut moved = HashSet::new();
    if changed.is_empty() {
        return moved;
    }
    let Some(start_sha) = crate::worktree::resolve_commit(worktree, start) else {
        return moved;
    };
    for tip in base_branch_tips(worktree, base_branch) {
        let Some(up) = merge_base(worktree, "HEAD", &tip) else {
            continue;
        };
        if up == start_sha {
            continue;
        }
        let Some(shared) = merge_base(worktree, &start_sha, &up) else {
            continue;
        };
        // `up` is behind `start`: the tree took nothing from the base branch.
        if shared == up {
            continue;
        }
        let Some(differs_from_up) = diff_names(worktree, &[&up], changed) else {
            continue;
        };
        let start_side = if shared == start_sha {
            HashSet::new()
        } else {
            match diff_names(worktree, &[&shared, &start_sha], changed) {
                Some(s) => s,
                None => continue,
            }
        };
        for f in changed {
            if !differs_from_up.contains(f) && !start_side.contains(f) {
                moved.insert(f.clone());
            }
        }
    }
    moved
}

/// Added/deleted line counts for `files` against `base` via `git diff --numstat`.
/// Binary files (`-`) count as 0; any file absent from `git diff --numstat` falls back to `(0, 0)`.
pub fn diff_numstat_for(worktree: &Path, base: &str, files: &[String]) -> Vec<(String, u64, u64)> {
    if files.is_empty() {
        return Vec::new();
    }
    let mut counts: std::collections::HashMap<String, (u64, u64)> =
        std::collections::HashMap::new();
    let mut cmd = crate::util::git_capture();
    cmd.current_dir(worktree)
        .args(["diff", "--numstat", "--no-renames", base, "--"]);
    for f in files {
        cmd.arg(f);
    }
    if let Ok(o) = cmd.git_output() {
        if o.status.success() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let mut parts = line.splitn(3, '\t');
                let Some(add_s) = parts.next() else { continue };
                let Some(del_s) = parts.next() else { continue };
                let Some(path) = parts.next() else { continue };
                let add = add_s.trim().parse::<u64>().unwrap_or(0);
                let del = del_s.trim().parse::<u64>().unwrap_or(0);
                let path = path.trim().replace('\\', "/");
                counts.insert(path, (add, del));
            }
        }
    }
    files
        .iter()
        .map(|f| {
            let norm = f.replace('\\', "/");
            let (a, d) = counts.get(&norm).copied().unwrap_or((0, 0));
            (f.clone(), a, d)
        })
        .collect()
}

/// Parse `- path (+A/-D)` or legacy `- path` lines from a `(protect_tests)` check output.
pub fn parse_protect_tests_files(output: &str) -> Vec<(String, Option<(u64, u64)>)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let Some(rest) = line.trim().strip_prefix("- ") else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        if let Some(idx) = rest.rfind(" (+") {
            let suffix = &rest[idx + 3..];
            if let Some(inner) = suffix.strip_suffix(')') {
                if let Some((a_s, d_s)) = inner.split_once("/-") {
                    if let (Ok(a), Ok(d)) = (a_s.parse::<u64>(), d_s.parse::<u64>()) {
                        let path = rest[..idx].trim().to_string();
                        if !path.is_empty() {
                            out.push((path, Some((a, d))));
                            continue;
                        }
                    }
                }
            }
        }
        out.push((rest.to_string(), None));
    }
    out
}

fn write_or_remove(path: &Path, bytes: Option<&[u8]>) {
    match bytes {
        Some(b) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, b);
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// An index file of atr's own inside the worktree's git dir, so a checkout
/// for the check never stages anything in the agent's index.
fn scratch_index_path(worktree: &Path) -> Option<std::path::PathBuf> {
    let out = crate::util::git_capture()
        .current_dir(worktree)
        .args(["rev-parse", "--git-path", "atr-protect-index"])
        .git_output()
        .ok()?;
    let rel = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || rel.is_empty() {
        return None;
    }
    let path = if Path::new(&rel).is_absolute() {
        std::path::PathBuf::from(rel)
    } else {
        worktree.join(rel)
    };
    let _ = std::fs::remove_file(&path);
    Some(path)
}

struct TestRestore {
    worktree: std::path::PathBuf,
    saved: Vec<(String, Option<Vec<u8>>)>,
}

impl TestRestore {
    #[cfg(test)]
    fn apply(worktree: &Path, base: &str, files: &[String]) -> Self {
        Self::apply_with(worktree, base, files, &HashMap::new())
    }

    fn apply_with(
        worktree: &Path,
        base: &str,
        files: &[String],
        overrides: &HashMap<String, Option<Vec<u8>>>,
    ) -> Self {
        let mut saved = Vec::new();
        let scratch_index = scratch_index_path(worktree);
        for rel in files {
            let p = worktree.join(rel);
            let bytes = std::fs::read(&p).ok();
            saved.push((rel.clone(), bytes));
            if let Some(pre) = overrides.get(rel) {
                write_or_remove(&p, pre.as_deref());
            } else {
                // `git checkout <rev> -- <path>` also stages that blob. With
                // the real index the put-back below left it staged (`MM` in
                // `git status`, #235), so give git a throwaway index instead.
                let mut cmd = crate::util::git_command();
                cmd.current_dir(worktree)
                    .args(["checkout", base, "--", rel]);
                if let Some(idx) = scratch_index.as_ref() {
                    cmd.env("GIT_INDEX_FILE", idx);
                }
                let _ = cmd.git_status();
            }
        }
        if let Some(idx) = scratch_index.as_ref() {
            let _ = std::fs::remove_file(idx);
        }
        Self {
            worktree: worktree.to_path_buf(),
            saved,
        }
    }

    fn restore(&self) {
        for (rel, bytes) in &self.saved {
            write_or_remove(&self.worktree.join(rel), bytes.as_deref());
        }
    }
}

impl Drop for TestRestore {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Env names to drop from a verify command: it runs the repo's code, so it gets
/// neither atr's own settings nor its tokens unless `[verify] pass_env` lists them.
fn scrubbed_env(cfg: &Config, names: impl Iterator<Item = String>) -> Vec<String> {
    names
        .filter(|k| {
            k.starts_with("ATR_")
                || crate::gh_token::is_token_var(k)
                || *k == cfg.shadow.gh_token_env
                || *k == cfg.telegram.bot_token_env
                || *k == cfg.mcp.token_env
        })
        .filter(|k| !cfg.verify.pass_env.contains(k))
        .collect()
}

async fn run_one(
    command: &str,
    cwd: &Path,
    limit: Duration,
    max_output: usize,
    scrub: &[String],
    child_opts: &ChildOpts,
) -> VerifyCheck {
    let started = Instant::now();
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .stdin(Stdio::null());
    for k in scrub {
        cmd.env_remove(k);
    }
    for (k, v) in &child_opts.env {
        cmd.env(k, v);
    }
    crate::compute::apply_nice(&mut cmd, child_opts.nice);
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return VerifyCheck {
                command: command.into(),
                passed: false,
                exit_code: -1,
                duration_ms: started.elapsed().as_millis() as i64,
                output: format!("spawn failed: {e}"),
                recorded: now_rfc3339(),
            };
        }
    };
    match timeout(limit, child.wait_with_output()).await {
        Ok(Ok(out)) => {
            let mut text = String::new();
            text.push_str(&String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            let code = out.status.code().unwrap_or(-1);
            VerifyCheck {
                command: command.into(),
                passed: out.status.success(),
                exit_code: code,
                duration_ms: started.elapsed().as_millis() as i64,
                output: trim_output(&text, max_output),
                recorded: now_rfc3339(),
            }
        }
        Ok(Err(e)) => VerifyCheck {
            command: command.into(),
            passed: false,
            exit_code: -1,
            duration_ms: started.elapsed().as_millis() as i64,
            output: format!("wait failed: {e}"),
            recorded: now_rfc3339(),
        },
        Err(_) => VerifyCheck {
            command: command.into(),
            passed: false,
            exit_code: -1,
            duration_ms: started.elapsed().as_millis() as i64,
            output: format!(
                "timed out after {}",
                crate::duration::format_duration(limit)
            ),
            recorded: now_rfc3339(),
        },
    }
}

pub fn format_checks(checks: &[VerifyCheck]) -> String {
    if checks.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for c in checks {
        if !out.is_empty() {
            out.push('\n');
        }
        let mark = if c.passed { "pass" } else { "FAIL" };
        out.push_str(&format!("[{mark}] {} (exit {})", c.command, c.exit_code));
        if !c.passed && !c.output.trim().is_empty() {
            out.push('\n');
            out.push_str(c.output.trim());
        }
    }
    out
}

/// `format_checks` for a size-limited block: each check's output keeps its tail.
pub fn format_checks_capped(checks: &[VerifyCheck], max_output: usize) -> String {
    let capped: Vec<VerifyCheck> = checks
        .iter()
        .map(|c| VerifyCheck {
            output: trim_output(&c.output, max_output),
            ..c.clone()
        })
        .collect();
    format_checks(&capped)
}

/// Keep the last bytes: test runners and compilers print the failure at the end.
/// The result, marker included, is at most `max` bytes (for any `max` that fits
/// the marker), so trimming twice changes nothing.
fn trim_output(s: &str, max: usize) -> String {
    let t = s.trim_end();
    if t.len() <= max {
        return t.to_string();
    }
    let marker = |n: usize| format!("…[truncated {n} bytes]…\n");
    // Sized for the largest count: the real one can only have fewer digits.
    let keep = max.saturating_sub(marker(t.len()).len());
    let mut start = t.len() - keep.min(t.len());
    while !t.is_char_boundary(start) {
        start += 1;
    }
    format!("{}{}", marker(start), &t[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn detect_package_json_scripts_only_when_present() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_commands(dir.path()).is_empty());
        std::fs::write(
            dir.path().join("package.json"),
            r#"{"scripts":{"lint":"eslint .","build":"tsc"}}"#,
        )
        .unwrap();
        assert_eq!(
            detect_commands(dir.path()),
            vec!["npm run lint".to_string()]
        );
    }

    #[test]
    fn detect_cargo_when_toml_exists() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        assert_eq!(detect_commands(dir.path()), vec!["cargo test".to_string()]);
    }

    #[test]
    fn per_repo_override_wins() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let cfg_path = dir.path().join("cfg.toml");
        let mut f = std::fs::File::create(&cfg_path).unwrap();
        write!(
            f,
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
[host]
enabled = false
[github]
poll_interval = "60s"
[verify]
enabled = true
commands = ["echo global"]
[[verify.repo]]
path = "{repo}"
commands = ["echo override"]
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            repo = repo.display(),
        )
        .unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        assert_eq!(
            commands_for(&cfg, &repo, &repo),
            vec!["echo override".to_string()]
        );
    }

    #[test]
    fn only_listed_repos_skips_global_detect() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let cfg_path = dir.path().join("cfg.toml");
        let mut f = std::fs::File::create(&cfg_path).unwrap();
        write!(
            f,
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
[host]
enabled = false
[github]
poll_interval = "60s"
[verify]
enabled = true
only_listed_repos = true
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            repo = repo.display(),
        )
        .unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        assert!(cfg.verify.only_listed_repos, "default-on only_listed_repos");
        assert!(
            commands_for(&cfg, &repo, &repo).is_empty(),
            "unlisted repo must not auto-detect"
        );
    }

    #[test]
    fn listed_repo_detects_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let cfg_path = dir.path().join("cfg.toml");
        let mut f = std::fs::File::create(&cfg_path).unwrap();
        write!(
            f,
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
[host]
enabled = false
[github]
poll_interval = "60s"
[verify]
enabled = true
only_listed_repos = true
[[verify.repo]]
path = "{repo}"
enabled = true
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            repo = repo.display(),
        )
        .unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        assert_eq!(
            commands_for(&cfg, &repo, &repo),
            vec!["cargo test".to_string()]
        );
    }

    #[test]
    fn listed_repo_disabled_skips() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let cfg_path = dir.path().join("cfg.toml");
        let mut f = std::fs::File::create(&cfg_path).unwrap();
        write!(
            f,
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
[host]
enabled = false
[github]
poll_interval = "60s"
[verify]
enabled = true
[[verify.repo]]
path = "{repo}"
enabled = false
commands = ["echo should-not-run"]
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dir.path().join("s.db").display(),
            root = dir.path().display(),
            repo = repo.display(),
        )
        .unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = crate::config::load_config(&cfg_path).unwrap();
        assert!(commands_for(&cfg, &repo, &repo).is_empty());
    }

    fn scratch_cfg(dir: &Path, repo: &Path) -> crate::config::Config {
        let cfg_path = dir.join("cfg.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
[host]
enabled = false
[github]
poll_interval = "60s"
[verify]
enabled = true
[[verify.repo]]
path = "{repo}"
commands = ["./verify.sh"]
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("s.db").display(),
                root = dir.display(),
                repo = repo.display(),
            ),
        )
        .unwrap();
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        crate::config::load_config(&cfg_path).unwrap()
    }

    fn ws_task(kind: &str) -> crate::db::Task {
        crate::db::Task {
            key: "scratch-x".into(),
            status: "running".into(),
            workspace_kind: kind.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn no_workspace_task_skips_repo_verify() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("atr-scratch");
        let wt = dir.path().join("_none").join("scratch-x");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        let cfg = scratch_cfg(dir.path(), &repo);
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let v = run(&cfg, &db, "scratch-x", &repo, &wt, 1, &ws_task("none"))
            .await
            .unwrap();
        assert!(v.skipped && v.passed && v.checks.is_empty());
    }

    #[tokio::test]
    async fn triage_task_skips_verify() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("atr-scratch");
        std::fs::create_dir_all(&repo).unwrap();
        let script = repo.join("verify.sh");
        crate::test_exec::write_exec(&script, "#!/bin/sh\necho checks-ran\nexit 1\n");
        let cfg = scratch_cfg(dir.path(), &repo);
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let mut task = ws_task("git");
        // A pr task in this repo would run ./verify.sh (which fails) ...
        assert_eq!(
            commands_for(&cfg, workspace_repo(&task, &repo, &repo), &repo),
            vec!["./verify.sh".to_string()]
        );
        // ... but triage is suggest-only: the same failing checks never run.
        task.output_kind = "triage".into();
        let v = run(&cfg, &db, "scratch-x", &repo, &repo, 1, &task)
            .await
            .unwrap();
        assert!(v.skipped && v.passed && v.checks.is_empty(), "{v:?}");
    }

    #[tokio::test]
    async fn dir_task_matches_verify_repo_by_its_own_folder_only() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("atr-scratch");
        let folder = dir.path().join("plain");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let cfg = scratch_cfg(dir.path(), &repo);
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let v = run(&cfg, &db, "scratch-x", &repo, &folder, 1, &ws_task("dir"))
            .await
            .unwrap();
        assert!(v.skipped && v.checks.is_empty());
        // A git task in the scratch repo still gets its checks.
        assert_eq!(
            commands_for(
                &cfg,
                workspace_repo(&ws_task("git"), &repo, &folder),
                &folder
            ),
            vec!["./verify.sh".to_string()]
        );
    }

    fn dummy_task(skip: bool, labels: &str) -> crate::db::Task {
        crate::db::Task {
            key: "acme-1".into(),
            issue: Some(1),
            status: "running".into(),
            protect_tests_skip: skip,
            labels: labels.into(),
            ..Default::default()
        }
    }

    #[test]
    fn glob_match_defaults() {
        assert!(glob_match("**/*.test.*", "src/foo.test.ts"));
        assert!(glob_match("**/*.spec.*", "a/b.spec.js"));
        assert!(glob_match("**/__tests__/**", "src/__tests__/a.ts"));
        assert!(glob_match("tests/**", "tests/check.sh"));
        assert!(glob_match("**/*.test.*", "foo.test.rs"));
        assert!(!glob_match("**/*.test.*", "src/foo.ts"));
        assert!(!glob_match("tests/**", "src/tests.rs"));
    }

    #[test]
    fn trim_output_keeps_the_tail_with_a_byte_count() {
        assert_eq!(trim_output("short\n", 100), "short");

        let text = format!("{}FAILED tests::the_one", "x".repeat(1000));
        let out = trim_output(&text, 256);
        assert!(out.len() <= 256, "{}", out.len());
        assert!(out.ends_with("FAILED tests::the_one"), "{out}");
        let kept = out.split_once('\n').unwrap().1.len();
        assert!(
            out.starts_with(&format!("…[truncated {} bytes]…\n", text.len() - kept)),
            "{out}"
        );
        assert!(!out.contains(&"x".repeat(300)), "head was kept");
        assert_eq!(
            trim_output(&out, 256),
            out,
            "trimming twice changes nothing"
        );
    }

    #[test]
    fn trim_output_cuts_on_a_utf8_boundary() {
        // Every start offset lands inside or on a multi-byte char at some max.
        let text = "é€😀".repeat(100);
        for max in 40..120 {
            let out = trim_output(&text, max);
            assert!(out.len() <= max, "max {max}: {}", out.len());
            let body = out.split_once('\n').unwrap().1;
            assert!(text.ends_with(body), "max {max}: {out}");
        }
    }

    #[test]
    fn capped_checks_keep_each_tail() {
        let check = VerifyCheck {
            command: "cargo test".into(),
            passed: false,
            exit_code: 101,
            duration_ms: 1,
            output: format!("{}the failure", "x".repeat(70_000)),
            recorded: String::new(),
        };
        let text = format_checks_capped(&[check], 300);
        assert!(text.starts_with("[FAIL] cargo test (exit 101)"), "{text}");
        assert!(text.ends_with("the failure"), "{text}");
        assert!(text.len() < 400, "{}", text.len());
    }

    fn scrub_cfg(pass_env: &[&str]) -> Config {
        let mut cfg = crate::config::parse_config_toml(
            "repo_path = \"/tmp\"\n[[provider]]\nname = \"grok\"\nkind = \"grok\"\n",
        )
        .unwrap();
        cfg.verify.pass_env = pass_env.iter().map(|s| s.to_string()).collect();
        cfg
    }

    #[test]
    fn scrub_drops_atr_and_token_vars_unless_passed() {
        let names = [
            "ATR_CONFIG",
            "ATR_SHADOW_GH_TOKEN",
            "ATR_TELEGRAM_TOKEN",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "MY_BOT_TOKEN",
            "PATH",
            "HOME",
        ]
        .map(String::from);
        let mut cfg = scrub_cfg(&[]);
        cfg.telegram.bot_token_env = "MY_BOT_TOKEN".into();
        let all = scrubbed_env(&cfg, names.iter().cloned());
        assert_eq!(all, names[..6].to_vec());

        cfg.verify.pass_env = vec!["GH_TOKEN".into(), "ATR_CONFIG".into()];
        let kept = scrubbed_env(&cfg, names.iter().cloned());
        assert!(!kept.iter().any(|k| k == "GH_TOKEN" || k == "ATR_CONFIG"));
        assert!(kept.iter().any(|k| k == "GITHUB_TOKEN"));
    }

    #[tokio::test]
    async fn verify_child_does_not_inherit_scrubbed_env() {
        std::env::set_var("ATR_VERIFY_SCRUB_TEST", "junk");
        std::env::set_var("ATR_VERIFY_PASS_TEST", "kept");
        let cfg = scrub_cfg(&["ATR_VERIFY_PASS_TEST"]);
        let scrub = scrubbed_env(
            &cfg,
            ["ATR_VERIFY_SCRUB_TEST", "ATR_VERIFY_PASS_TEST"]
                .into_iter()
                .map(String::from),
        );
        let dir = tempfile::tempdir().unwrap();
        let check = run_one(
            "echo \"${ATR_VERIFY_SCRUB_TEST:-unset} ${ATR_VERIFY_PASS_TEST:-unset}\"",
            dir.path(),
            Duration::from_secs(10),
            4000,
            &scrub,
            &ChildOpts::default(),
        )
        .await;
        assert_eq!(check.output, "unset kept");
    }

    #[tokio::test]
    async fn busy_host_env_and_nice_reach_verify_commands() {
        let dir = tempfile::tempdir().unwrap();
        let opts = ChildOpts {
            env: vec![("CARGO_BUILD_JOBS".into(), "3".into())],
            nice: 5,
        };
        let check = run_one(
            "echo \"$CARGO_BUILD_JOBS $(ps -o nice= -p $$ | tr -d ' ')\"",
            dir.path(),
            Duration::from_secs(10),
            4000,
            &[],
            &opts,
        )
        .await;
        let base = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        assert_eq!(check.output.trim(), format!("3 {}", (base + 5).min(19)));
    }

    #[test]
    fn skip_protect_flag_and_label() {
        let mut cfg = crate::config::VerifyConfig {
            enabled: true,
            timeout: Duration::from_secs(1),
            max_retries: 1,
            no_shell_extra_retries: 1,
            commands: Vec::new(),
            max_output_bytes: 256,
            only_listed_repos: true,
            protect_tests: true,
            protect_tests_skip_label: "atr:tests-ok".into(),
            test_globs: crate::config::default_test_globs(),
            pass_env: Vec::new(),
            repos: Vec::new(),
        };
        assert!(!skip_protect(&cfg, &dummy_task(false, "")));
        assert!(skip_protect(&cfg, &dummy_task(true, "")));
        assert!(skip_protect(
            &cfg,
            &dummy_task(false, "for:legacy,atr:tests-ok")
        ));
        assert!(!skip_protect(&cfg, &dummy_task(false, "for:legacy")));
        cfg.protect_tests = false;
        assert!(skip_protect(&cfg, &dummy_task(false, "")));
    }

    #[test]
    fn restore_keeps_agent_edits_and_new_tests() {
        let dir = tempfile::tempdir().unwrap();
        crate::worktree::init_sample_repo(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::fs::write(dir.path().join("tests/check.sh"), "#!/bin/sh\nexit 1\n").unwrap();
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["add", "tests/check.sh"])
            .status()
            .unwrap();
        std::process::Command::new("git")
            .current_dir(dir.path())
            .args(["commit", "-m", "tests"])
            .status()
            .unwrap();
        std::fs::write(
            dir.path().join("tests/check.sh"),
            "#!/bin/sh\n# AGENT\nexit 0\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("tests/new.spec.ts"), "new\n").unwrap();
        let globs = crate::config::default_test_globs();
        let changed = changed_protected_tests(dir.path(), "main", &globs).unwrap();
        assert_eq!(changed, vec!["tests/check.sh".to_string()], "{changed:?}");
        {
            let guard = TestRestore::apply(dir.path(), "main", &changed);
            let now = std::fs::read_to_string(dir.path().join("tests/check.sh")).unwrap();
            assert!(now.contains("exit 1"), "{now}");
            assert!(!now.contains("AGENT"), "{now}");
            assert!(dir.path().join("tests/new.spec.ts").is_file());
            drop(guard);
        }
        let after = std::fs::read_to_string(dir.path().join("tests/check.sh")).unwrap();
        assert!(after.contains("AGENT"), "{after}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("tests/new.spec.ts")).unwrap(),
            "new\n"
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed: {st}");
    }

    fn repo_with_diverging_tests(root: &Path) -> std::path::PathBuf {
        let repo = root.join("app");
        crate::worktree::init_sample_repo(&repo).unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/check.sh"), "MAIN\n").unwrap();
        git(&repo, &["add", "tests/check.sh"]);
        git(&repo, &["commit", "-m", "tests on main"]);
        git(&repo, &["checkout", "-b", "develop"]);
        std::fs::write(repo.join("tests/check.sh"), "DEVELOP\n").unwrap();
        git(&repo, &["add", "tests/check.sh"]);
        git(&repo, &["commit", "-m", "tests on develop"]);
        repo
    }

    fn protect_cfg(dir: &Path, repo: &Path, commands: &[&str]) -> crate::config::Config {
        let cmds = commands
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let cfg_path = dir.join("cfg.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{repo}"
repo_default_branch = "main"
system_prompt_file = "{root}/p.md"
[host]
enabled = false
[github]
poll_interval = "60s"
[verify]
enabled = true
protect_tests = true
commands = [{cmds}]
[[repo]]
name = "app"
path = "{repo}"
github = "o/app"
base = "develop"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("s.db").display(),
                root = dir.display(),
                repo = repo.display(),
                cmds = cmds,
            ),
        )
        .unwrap();
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        crate::config::load_config(&cfg_path).unwrap()
    }

    fn git_task(repo: &Path) -> crate::db::Task {
        crate::db::Task {
            key: "app-1".into(),
            repo: Some(repo.to_string_lossy().into_owned()),
            status: "running".into(),
            workspace_kind: "git".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_timed_out_diff_is_an_error_not_no_test_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        let globs = crate::config::default_test_globs();
        // The index monitor hook hangs `git diff` (and `git status`).
        assert!(std::process::Command::new("git")
            .args(["config", "core.fsmonitor", "sleep 20 #"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        let err = crate::util::with_git_timeout(std::time::Duration::from_millis(400), || {
            changed_protected_tests(&repo, "main", &globs)
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    }

    #[test]
    fn a_failing_diff_is_an_error_not_no_test_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        let globs = crate::config::default_test_globs();
        let err = changed_protected_tests(&repo, "no-such-base-ref", &globs).unwrap_err();
        assert!(format!("{err:#}").contains("git diff"), "{err:#}");
    }

    #[test]
    fn protect_tests_uses_per_repo_base_not_global_main() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        let cfg = protect_cfg(dir.path(), &repo, &["grep -q DEVELOP tests/check.sh"]);
        let task = git_task(&repo);
        let base = crate::output::base_branch(&cfg, &task);
        assert_eq!(base, "develop");
        assert_eq!(cfg.repo_default_branch, "main");

        let globs = crate::config::default_test_globs();
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "DEVELOP\n"
        );
        let vs_main = changed_protected_tests(&repo, "main", &globs).unwrap();
        assert_eq!(vs_main, vec!["tests/check.sh".to_string()], "{vs_main:?}");
        assert!(
            changed_protected_tests(&repo, &base, &globs)
                .unwrap()
                .is_empty(),
            "worktree matches develop; per-repo base must not flag tests"
        );

        std::fs::write(repo.join("tests/check.sh"), "AGENT\n").unwrap();
        let changed = changed_protected_tests(&repo, &base, &globs).unwrap();
        assert_eq!(changed, vec!["tests/check.sh".to_string()], "{changed:?}");
        {
            let guard = TestRestore::apply(&repo, &base, &changed);
            let now = std::fs::read_to_string(repo.join("tests/check.sh")).unwrap();
            assert_eq!(now, "DEVELOP\n", "restore must use develop, not main");
            drop(guard);
        }
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "AGENT\n"
        );
        {
            let guard = TestRestore::apply(&repo, "main", &changed);
            let wrong = std::fs::read_to_string(repo.join("tests/check.sh")).unwrap();
            assert_eq!(wrong, "MAIN\n", "global main would restore the wrong file");
            drop(guard);
        }
    }

    #[tokio::test]
    async fn protect_tests_run_does_not_flag_base_only_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        let cfg = protect_cfg(dir.path(), &repo, &["grep -q DEVELOP tests/check.sh"]);
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("app-1", &repo.to_string_lossy(), None)
            .unwrap();
        let run_id = db.start_run("app-1", "claude", "").unwrap();
        let task = git_task(&repo);
        let v = run(&cfg, &db, "app-1", &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert!(v.passed, "{v:?}");
        assert!(v.tests_modified.is_empty(), "{v:?}");
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "DEVELOP\n"
        );
    }

    /// Proof head behind the base branch: worktree matches the proof commit,
    /// index still holds the base blob (the r3 `MM` shape). That is not an
    /// agent test edit. An edit on top of the proof commit still is.
    #[tokio::test]
    async fn protect_tests_proof_lane_behind_base_is_not_tests_modified() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        let proof = {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .args(["rev-parse", "develop^"])
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let short = &proof[..8];
        let key = format!("m1-347-{short}-android-r3");
        git(&repo, &["checkout", "--detach", &proof]);
        std::fs::write(repo.join("tests/check.sh"), "DEVELOP\n").unwrap();
        git(&repo, &["add", "tests/check.sh"]);
        std::fs::write(repo.join("tests/check.sh"), "MAIN\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "MAIN\n",
            "worktree stays on the proof blob"
        );
        let staged = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["show", ":tests/check.sh"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(staged.stdout).unwrap(), "DEVELOP\n");

        let cfg = protect_cfg(dir.path(), &repo, &["grep -q '^MAIN$' tests/check.sh"]);
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task(&key, &repo.to_string_lossy(), None).unwrap();
        let mut task = git_task(&repo);
        task.key = key.clone();
        let run_id = db.start_run(&key, "claude", "").unwrap();
        let v = run(&cfg, &db, &key, &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert!(v.passed, "{v:?}");
        assert!(v.tests_modified.is_empty(), "{v:?}");
        assert!(v.reason.is_none(), "{v:?}");

        std::fs::write(repo.join("tests/check.sh"), "AGENT\n").unwrap();
        let cfg = protect_cfg(dir.path(), &repo, &["grep -q '^AGENT$' tests/check.sh"]);
        let run_id = db.start_run(&key, "claude", "").unwrap();
        let v = run(&cfg, &db, &key, &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert!(!v.passed, "{v:?}");
        assert_eq!(
            v.tests_modified,
            vec!["tests/check.sh".to_string()],
            "{v:?}"
        );
        assert_eq!(v.reason.as_deref(), Some("tests_modified"));
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "AGENT\n",
            "protect_tests restores the proof blob only for the check"
        );
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// #235, `app-repo-363-android`: the slot was reset to a local `develop`
    /// that was behind its remote, the run fast-forwarded to `origin/develop`,
    /// and every test file `develop` had changed in between was reported as
    /// an agent test edit. The check for it also left the old blobs staged.
    #[tokio::test]
    async fn protect_tests_does_not_blame_the_run_for_a_base_branch_fast_forward() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        crate::worktree::init_sample_repo(&repo).unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/check.sh"), "OLD\n").unwrap();
        std::fs::write(repo.join("tests/gone.sh"), "OLD\n").unwrap();
        std::fs::write(repo.join("app.txt"), "v1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "develop before"]);
        git(&repo, &["branch", "-M", "develop"]);
        let before = git_out(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        // The remote's develop moved on: new code, a rewritten test and a
        // removed one. The local branch did not follow.
        std::fs::write(repo.join("tests/check.sh"), "NEW\n").unwrap();
        std::fs::remove_file(repo.join("tests/gone.sh")).unwrap();
        std::fs::write(repo.join("app.txt"), "v2\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-m", "develop after"]);
        let after = git_out(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/develop", &after],
        );
        git(&repo, &["reset", "--hard", &before]);

        // What atr does to a reused slot, then what the run did.
        git(
            &repo,
            &["checkout", "-B", "annie/app-363-android", "develop"],
        );
        git(&repo, &["reset", "--hard", "develop"]);
        git(&repo, &["merge", "--ff-only", "origin/develop"]);
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]).trim(), after);
        // The M1 tree as it was found: the index still holds the old blob of
        // a file whose content on disk equals HEAD (`MM`, empty `diff HEAD`).
        git(&repo, &["checkout", &before, "--", "tests/check.sh"]);
        std::fs::write(repo.join("tests/check.sh"), "NEW\n").unwrap();
        let stale = git_out(&repo, &["status", "--porcelain"]);
        assert_eq!(stale, "MM tests/check.sh\n");
        assert!(git_out(&repo, &["diff", "HEAD"]).is_empty());

        // Old tests against the new code fail; the current ones pass. That
        // is the shape that used to end in tests_modified.
        let both = "grep -q NEW tests/check.sh && grep -q v2 app.txt && test ! -e tests/gone.sh";
        let cfg = protect_cfg(dir.path(), &repo, &[both]);
        let globs = crate::config::default_test_globs();
        assert_eq!(
            changed_protected_tests(&repo, "develop", &globs).unwrap(),
            vec!["tests/check.sh".to_string(), "tests/gone.sh".to_string()],
            "both files differ from the stale local develop"
        );
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let key = "app-363-android";
        db.upsert_task(key, &repo.to_string_lossy(), Some(363))
            .unwrap();
        let mut task = git_task(&repo);
        task.key = key.into();
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run(&cfg, &db, key, &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert!(v.passed, "{v:?}");
        assert!(v.tests_modified.is_empty(), "{v:?}");
        assert!(v.reason.is_none(), "{v:?}");
        assert_eq!(
            git_out(&repo, &["status", "--porcelain"]),
            stale,
            "verify must leave the index as it found it"
        );

        // The stale index is put right when the tree is reused.
        assert!(crate::worktree::refresh_stale_index(&repo));
        assert!(git_out(&repo, &["status", "--porcelain"]).is_empty());
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "NEW\n"
        );

        // A real edit on top of the fast-forward is still caught, and the
        // check for it stages nothing.
        std::fs::write(repo.join("tests/check.sh"), "AGENT\n").unwrap();
        let agent = "grep -q AGENT tests/check.sh";
        let cfg = protect_cfg(dir.path(), &repo, &[agent]);
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run(&cfg, &db, key, &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert_eq!(v.reason.as_deref(), Some("tests_modified"), "{v:?}");
        assert_eq!(v.tests_modified, vec!["tests/check.sh".to_string()]);
        assert_eq!(
            git_out(&repo, &["status", "--porcelain"]),
            " M tests/check.sh\n",
            "the check may not stage the base blob"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "AGENT\n"
        );
    }

    /// The other half of the rule: a lane on a pull request head that merges
    /// the base branch gets the base branch's test changes for free, but
    /// putting a test the pull request rewrote back to the base version is an
    /// edit, even though the file then equals the base branch.
    #[tokio::test]
    async fn protect_tests_still_flags_a_pull_request_test_put_back_to_the_base_version() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        std::fs::write(repo.join("tests/other.sh"), "O1\n").unwrap();
        git(&repo, &["add", "tests/other.sh"]);
        git(&repo, &["commit", "-m", "develop adds another test"]);
        git(&repo, &["checkout", "-b", "pr"]);
        std::fs::write(repo.join("tests/check.sh"), "PR\n").unwrap();
        git(&repo, &["commit", "-am", "pull request tightens the test"]);
        let head = git_out(&repo, &["rev-parse", "HEAD"]).trim().to_string();
        git(&repo, &["checkout", "develop"]);
        std::fs::write(repo.join("tests/other.sh"), "O2\n").unwrap();
        git(&repo, &["commit", "-am", "develop moves on"]);

        let key = "app-7-android";
        git(&repo, &["checkout", "--detach", &head]);
        crate::worktree::record_proof_start(&repo, key, &head).unwrap();
        assert_eq!(crate::worktree::baseline_rev(&repo, key, "develop"), head);
        git(&repo, &["merge", "--no-edit", "develop"]);
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/other.sh")).unwrap(),
            "O2\n"
        );
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task(key, &repo.to_string_lossy(), Some(7))
            .unwrap();
        let mut task = git_task(&repo);
        task.key = key.into();

        // Merge only: `tests/other.sh` differs from the head, and the check
        // fails with the head's version of it. Not an agent edit.
        let cfg = protect_cfg(
            dir.path(),
            &repo,
            &["grep -q O2 tests/other.sh && grep -q PR tests/check.sh"],
        );
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run(&cfg, &db, key, &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert!(v.passed, "{v:?}");
        assert!(v.tests_modified.is_empty(), "{v:?}");

        // Now the agent weakens the pull request's test back to develop's.
        std::fs::write(repo.join("tests/check.sh"), "DEVELOP\n").unwrap();
        let cfg = protect_cfg(dir.path(), &repo, &["grep -q DEVELOP tests/check.sh"]);
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run(&cfg, &db, key, &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert_eq!(v.reason.as_deref(), Some("tests_modified"), "{v:?}");
        assert_eq!(
            v.tests_modified,
            vec!["tests/check.sh".to_string()],
            "only the agent's edit, not the merged base change"
        );
    }

    #[tokio::test]
    async fn protect_tests_records_numstat_and_parses_counts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        std::fs::write(repo.join("tests/check.sh"), "AGENT 1\nAGENT 2\n").unwrap();
        let cfg = protect_cfg(dir.path(), &repo, &["grep -q 'AGENT 1' tests/check.sh"]);
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        db.upsert_task("app-2", &repo.to_string_lossy(), None)
            .unwrap();
        let task = git_task(&repo);
        let run_id = db.start_run("app-2", "claude", "").unwrap();
        let v = run(&cfg, &db, "app-2", &repo, &repo, run_id, &task)
            .await
            .unwrap();
        assert_eq!(v.reason.as_deref(), Some("tests_modified"));
        let protect = v
            .checks
            .iter()
            .find(|c| c.command == "(protect_tests)")
            .expect("protect_tests check");
        assert!(
            protect.output.contains("- tests/check.sh (+2/-1)"),
            "{}",
            protect.output
        );
        assert_eq!(
            parse_protect_tests_files(&protect.output),
            vec![("tests/check.sh".to_string(), Some((2, 1)))]
        );
        assert_eq!(
            parse_protect_tests_files("- tests/legacy.rs\n"),
            vec![("tests/legacy.rs".to_string(), None)]
        );
    }

    #[tokio::test]
    async fn cap_retry_does_not_flag_unedited_diverging_tests_as_tests_modified() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        git(&repo, &["checkout", "--detach", "main"]);
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "MAIN\n"
        );

        let cfg = protect_cfg(dir.path(), &repo, &["grep -q '^MAIN$' tests/check.sh"]);
        let globs = test_globs_for(&cfg, &repo, &repo);
        let pre = PreRunTestSnapshot::capture(&repo, globs);

        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let key = "app-repo-356-android";
        db.upsert_task(key, &repo.to_string_lossy(), Some(356))
            .unwrap();
        let mut task = git_task(&repo);
        task.key = key.into();
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run_with_pre_run(&cfg, &db, key, &repo, &repo, run_id, &task, Some(&pre))
            .await
            .unwrap();
        assert!(v.passed, "{v:?}");
        assert!(v.tests_modified.is_empty(), "{v:?}");
        assert!(v.reason.is_none(), "{v:?}");
    }

    #[tokio::test]
    async fn cap_retry_still_catches_test_edited_during_retry_run() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("app");
        crate::worktree::init_sample_repo(&repo).unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/check.sh"), "MAIN\n").unwrap();
        std::fs::write(repo.join("tests/other.sh"), "MAIN_OTHER\n").unwrap();
        git(&repo, &["add", "tests/check.sh", "tests/other.sh"]);
        git(&repo, &["commit", "-m", "tests on main"]);
        git(&repo, &["checkout", "-b", "develop"]);
        std::fs::write(repo.join("tests/check.sh"), "DEVELOP\n").unwrap();
        std::fs::write(repo.join("tests/other.sh"), "DEVELOP_OTHER\n").unwrap();
        git(&repo, &["add", "tests/check.sh", "tests/other.sh"]);
        git(&repo, &["commit", "-m", "tests on develop"]);
        git(&repo, &["checkout", "--detach", "main"]);

        let cfg = protect_cfg(dir.path(), &repo, &["grep -q '^AGENT$' tests/check.sh"]);
        let globs = test_globs_for(&cfg, &repo, &repo);
        let pre = PreRunTestSnapshot::capture(&repo, globs);

        // Retry edits only tests/check.sh; tests/other.sh remains untouched from PR head.
        std::fs::write(repo.join("tests/check.sh"), "AGENT\n").unwrap();

        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let key = "app-repo-356-android";
        db.upsert_task(key, &repo.to_string_lossy(), Some(356))
            .unwrap();
        let mut task = git_task(&repo);
        task.key = key.into();
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run_with_pre_run(&cfg, &db, key, &repo, &repo, run_id, &task, Some(&pre))
            .await
            .unwrap();
        assert!(!v.passed, "{v:?}");
        assert_eq!(v.reason.as_deref(), Some("tests_modified"));
        assert_eq!(v.tests_modified, vec!["tests/check.sh".to_string()]);
        assert_eq!(
            std::fs::read_to_string(repo.join("tests/check.sh")).unwrap(),
            "AGENT\n"
        );
    }

    #[tokio::test]
    async fn cap_retry_catches_committed_test_edit_during_retry_run() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        git(&repo, &["checkout", "--detach", "main"]);

        let cfg = protect_cfg(dir.path(), &repo, &["grep -q '^AGENT$' tests/check.sh"]);
        let globs = test_globs_for(&cfg, &repo, &repo);
        let pre = PreRunTestSnapshot::capture(&repo, globs);

        std::fs::write(repo.join("tests/check.sh"), "AGENT\n").unwrap();
        git(&repo, &["add", "tests/check.sh"]);
        git(&repo, &["commit", "-m", "agent edited test"]);

        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let key = "app-repo-356-android";
        db.upsert_task(key, &repo.to_string_lossy(), Some(356))
            .unwrap();
        let mut task = git_task(&repo);
        task.key = key.into();
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run_with_pre_run(&cfg, &db, key, &repo, &repo, run_id, &task, Some(&pre))
            .await
            .unwrap();
        assert!(!v.passed, "{v:?}");
        assert_eq!(v.reason.as_deref(), Some("tests_modified"));
        assert_eq!(v.tests_modified, vec!["tests/check.sh".to_string()]);
    }

    #[tokio::test]
    async fn cap_retry_returns_verify_failed_when_verify_script_fails_without_test_edits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo_with_diverging_tests(dir.path());
        git(&repo, &["checkout", "--detach", "main"]);

        let cfg = protect_cfg(dir.path(), &repo, &["grep -q '^MISSING$' tests/check.sh"]);
        let globs = test_globs_for(&cfg, &repo, &repo);
        let pre = PreRunTestSnapshot::capture(&repo, globs);

        let db = Db::open(&dir.path().join("s.db")).unwrap();
        let key = "app-repo-356-android";
        db.upsert_task(key, &repo.to_string_lossy(), Some(356))
            .unwrap();
        let mut task = git_task(&repo);
        task.key = key.into();
        let run_id = db.start_run(key, "claude", "").unwrap();
        let v = run_with_pre_run(&cfg, &db, key, &repo, &repo, run_id, &task, Some(&pre))
            .await
            .unwrap();
        assert!(!v.passed, "{v:?}");
        assert!(v.reason.is_none(), "{v:?}");
        assert!(v.tests_modified.is_empty(), "{v:?}");
    }
}

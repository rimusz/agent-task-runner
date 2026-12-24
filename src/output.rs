//! Per-task result capture and delivery.

use crate::app::{ConfigHandle, Shared};
use crate::db::{Db, Task};
use crate::task::{OutputKind, SourceKind, WorkspaceKind};
use crate::util::GitRun;
use crate::util::ResultLogExt;
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub fn result_payload(config: &ConfigHandle, db: &Db, task: &Task) -> Value {
    let raw_diff = if !has_stored_diff(&task.result_diff) {
        task.worktree
            .as_deref()
            .map(|p| git_diff(Path::new(p)))
            .unwrap_or_default()
    } else {
        task.result_diff.clone()
    };
    build_result_payload(config, db, task, raw_diff)
}

pub async fn result_payload_async(config: &ConfigHandle, db: &Db, task: &Task) -> Value {
    let raw_diff = if !has_stored_diff(&task.result_diff) {
        if let Some(wt) = task.worktree.clone() {
            tokio::task::spawn_blocking(move || git_diff(Path::new(&wt)))
                .await
                .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        task.result_diff.clone()
    };
    build_result_payload(config, db, task, raw_diff)
}

fn build_result_payload(config: &ConfigHandle, db: &Db, task: &Task, raw_diff: String) -> Value {
    let cfg = config.snapshot();
    let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&config.path));
    let raw_text = if task.result_text.trim().is_empty() {
        last_text(db, &task.key)
    } else {
        task.result_text.clone()
    };
    let text = crate::dashboard::redact_secret_values(&raw_text, &secrets);
    let diff = crate::dashboard::redact_secret_values(&raw_diff, &secrets);
    let title = crate::dashboard::redact_secret_values(&task.title, &secrets);
    with_task_model(
        json!({
            "key": task.key,
            "status": task.status,
            "title": title,
            "text": text,
            "diff": diff,
            "pr_url": task.result_pr_url,
            "workspace": task.workspace_kind,
            "output": task.output_kind,
            "source": task.source_kind,
            "repo": task.repo,
            "issue": task.issue,
            "worktree": task.worktree,
            "provider": task.provider,
        }),
        task,
    )
}

/// Task JSON views show `model` only when the task has an override.
pub fn with_task_model(mut view: Value, task: &Task) -> Value {
    if !task.model_override.is_empty() {
        view["model"] = json!(task.model_override);
    }
    view["check_only"] = json!(task.check_only);
    view["loop_flows"] = json!(task.loop_flows);
    view["loop_flows_note"] = json!(task.loop_flows_note);
    view
}

pub fn last_text(db: &Db, key: &str) -> String {
    let runs = db.list_runs(Some(key)).unwrap_or_default();
    let Some(last) = runs.last() else {
        return String::new();
    };
    let events = db.events_for_run(last.id).unwrap_or_default();
    crate::handoff::last_assistant_text(&events).unwrap_or_default()
}

/// Sentinel returned by [`git_diff`] when git times out, fails to spawn, or
/// exits non-zero inside a git workspace. Never persisted to `tasks.result_diff`
/// so later reads retry live and callers never mistake it for a real diff.
pub const GIT_DIFF_UNAVAILABLE: &str = "(git diff unavailable)";

/// True when `diff` holds a real diff (neither empty nor [`GIT_DIFF_UNAVAILABLE`]).
pub fn has_stored_diff(diff: &str) -> bool {
    let t = diff.trim();
    !t.is_empty() && t != GIT_DIFF_UNAVAILABLE
}

pub fn git_diff(wt: &Path) -> String {
    if !crate::worktree::is_git_repo(wt) {
        return String::new();
    }
    let timeout = crate::util::git_timeout().min(std::time::Duration::from_secs(15));
    let mut cmd = crate::util::git_capture();
    cmd.args(["diff", "HEAD"]).current_dir(wt);
    match cmd.git_output_within(timeout) {
        Ok(o) if o.status.success() => {
            let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
            if s.len() > 80_000 {
                crate::util::truncate_utf8_in_place(&mut s, 80_000);
                s.push_str("\n…truncated…\n");
            }
            s
        }
        _ => GIT_DIFF_UNAVAILABLE.into(),
    }
}

pub fn capture(config: &ConfigHandle, db: &Db, key: &str) -> Result<Value> {
    capture_with(config, db, key, None)
}

/// Like [`capture`], with the result text given instead of read from the
/// task's own last run (a compare parent has no runs of its own).
pub(crate) fn capture_with(
    config: &ConfigHandle,
    db: &Db,
    key: &str,
    text: Option<&str>,
) -> Result<Value> {
    let Some(task) = db.get_task(key)? else {
        anyhow::bail!("unknown task {key}");
    };
    let text = match text {
        Some(t) => t.to_string(),
        None => last_text(db, key),
    };
    let diff = task
        .worktree
        .as_deref()
        .map(|p| git_diff(Path::new(p)))
        .unwrap_or_default();
    let stored_diff = if has_stored_diff(&diff) {
        diff.as_str()
    } else {
        ""
    };
    db.set_task_result(key, &text, stored_diff, None)?;
    let mut task = task;
    task.result_text = text;
    task.result_diff = stored_diff.to_string();
    Ok(build_result_payload(config, db, &task, diff))
}

pub fn finalize(shared: &Shared, key: &str) -> Result<()> {
    finalize_with_text(shared, key, None)
}

/// Deliver `key`'s output, using `text` as the result text when given.
pub fn finalize_with_text(shared: &Shared, key: &str, text: Option<&str>) -> Result<()> {
    let payload = capture_with(&shared.config, &shared.db, key, text)?;
    let Some(task) = shared.db.get_task(key)? else {
        return Ok(());
    };
    if task.shadow {
        return Ok(());
    }
    // A proof lane's PASS / FLAKY / FAIL for the hub's `atr/ios` and
    // `atr/android` statuses (#356), check-only or not.
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    crate::lane_result::note_proof(&shared.config, &shared.db, &task, text);
    if task.check_only {
        // A check-only task started from chat (`/test <repo> <prompt>`,
        // `/add --check-only`) still answers that chat or Slack thread (#400).
        let chat_started = matches!(
            SourceKind::from_message_source(&task.source_kind),
            SourceKind::Telegram | SourceKind::Slack
        );
        let report_back = shared.config.read().telegram.report_back;
        if !(report_back && chat_started && task.output_kind == "reply") {
            return Ok(());
        }
    }
    let output = OutputKind::parse(&task.output_kind).unwrap_or(OutputKind::Reply);
    let source = SourceKind::from_message_source(&task.source_kind);
    let workspace = WorkspaceKind::parse(&task.workspace_kind)
        .unwrap_or_else(|_| crate::task::infer_workspace_kind(task.repo.as_deref().unwrap_or("")));
    match output {
        OutputKind::Reply => deliver_reply(shared, &task, source, &payload),
        // A hub review lane (#356) posts its verdict comment; any other
        // `text` task keeps its result in atr only.
        OutputKind::Text => {
            crate::review_lane::deliver(&shared.config, &shared.db, &task, &payload)
        }
        OutputKind::Webhook => post_webhook(&task.output_spec, &payload),
        OutputKind::Patch => write_patch(&task, workspace, &payload),
        OutputKind::Branch => push_branch(&shared.config, &shared.db, &task),
        OutputKind::PullRequest => {
            match open_pr(&shared.config, &shared.db, &task, &payload) {
                Ok(Some(_)) if source == SourceKind::Telegram && !task.shadow => {
                    // Send the PR link back to the chat that asked for it.
                    if let Ok(Some(fresh)) = shared.db.get_task(&task.key) {
                        let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        crate::telegram::deliver_task_reply(shared, &fresh, text);
                    }
                }
                Ok(Some(url)) if source == SourceKind::Slack && !task.shadow => {
                    let cfg = shared.config.snapshot();
                    let ch = task.output_spec.trim();
                    if !ch.is_empty() {
                        let body = format!("{}: PR opened\n{url}", task.key);
                        crate::telegram::deliver_slack_task_reply(
                            &shared.db,
                            &shared.fleet,
                            &cfg,
                            &task,
                            ch,
                            &body,
                        );
                    }
                }
                Ok(_) => {}
                Err(e) => return Err(e.context("open pr")),
            }
            Ok(())
        }
        OutputKind::IssueComment => issue_comment(&shared.config, &task, &payload),
        OutputKind::Triage => record_triage(&shared.config, &task, &payload),
    }
}

/// Base branch for a task's repo (`[[repo]] base`, else `repo_default_branch`).
pub fn base_branch(cfg: &crate::config::Config, task: &Task) -> String {
    cfg.repo_for_task(task)
        .map(|e| e.base)
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| cfg.repo_default_branch.clone())
}

fn git_out(wt: &Path, args: &[&str]) -> Option<String> {
    crate::util::git_capture()
        .args(args)
        .current_dir(wt)
        .git_output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// `git <args>` in `wt` for a decision that must not guess: the output, or
/// an error when git did not answer in time or could not run. A command that
/// ran and failed is also an error. A timeout is never read as "nothing
/// there" (#556).
fn git_read(wt: &Path, args: &[&str]) -> Result<String> {
    let out = crate::util::git_capture()
        .args(args)
        .current_dir(wt)
        .git_output()
        .map_err(|e| anyhow::anyhow!("git {}: {e}", args.join(" ")))?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Uncommitted changes in the worktree (`.atr/` is excluded by git). An error
/// when git cannot say, which is never read as "clean".
pub fn has_uncommitted(wt: &Path) -> Result<bool> {
    git_read(wt, &["status", "--porcelain", "--untracked-files=all"]).map(|s| !s.trim().is_empty())
}

/// Commits on HEAD that are not on `base`. An error when git cannot say (it
/// timed out, or `base` is not a ref here), which is never read as `0`.
pub fn commits_ahead(wt: &Path, base: &str) -> Result<u64> {
    let text = git_read(wt, &["rev-list", "--count", &format!("{base}..HEAD")])?;
    text.trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("git rev-list --count printed {:?}", text.trim()))
}

/// True when the worktree has nothing to deliver: no commits past `base`
/// and no uncommitted edits. An error when either could not be read, so an
/// unreadable tree is not a no-op.
pub fn worktree_unchanged(wt: &Path, base: &str) -> Result<bool> {
    Ok(!has_uncommitted(wt)? && commits_ahead(wt, base)? == 0)
}

/// Unambiguous build/test/tool cache directory names (lowercase) whose
/// untracked files are ignored at any depth for check-only tasks (Maestro,
/// Expo, Metro, Xcode/Swift, Gradle, JS/TS frameworks, Python caches).
const CHECK_ONLY_TOOL_DIRS: &[&str] = &[
    "ios",
    "android",
    ".expo",
    ".expo-shared",
    ".metro",
    ".metro-cache",
    "metro-cache",
    ".maestro",
    ".gradle",
    "deriveddata",
    "pods",
    "node_modules",
    ".cache",
    ".build",
    ".swiftpm",
    ".next",
    ".nuxt",
    ".turbo",
    ".vite",
    ".parcel-cache",
    ".svelte-kit",
    ".angular",
    ".astro",
    ".nyc_output",
    "test-results",
    "playwright-report",
    "blob-report",
    ".jest",
    ".vitest",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".nox",
    ".hypothesis",
    ".venv",
    "htmlcov",
    ".eggs",
    "xcuserdata",
    ".kotlin",
    ".cxx",
    "cmakefiles",
];

/// Generic build/output directory names (lowercase) ignored only at the
/// repository root so untracked source files under e.g. `scripts/build/` or
/// `packages/x/dist/` are still caught by the check-only guard.
const CHECK_ONLY_ROOT_ARTIFACT_DIRS: &[&str] =
    &["target", "build", "dist", "coverage", "venv", ".tmp"];

fn short_rev(rev: &str) -> String {
    let t = rev.trim();
    if t.len() >= 12 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        t[..8].to_string()
    } else {
        t.to_string()
    }
}

fn is_check_only_artifact_dir(seg_lower: &str, depth: usize) -> bool {
    CHECK_ONLY_TOOL_DIRS.contains(&seg_lower)
        || (depth == 0 && CHECK_ONLY_ROOT_ARTIFACT_DIRS.contains(&seg_lower))
        || seg_lower.starts_with("maestro-")
        || seg_lower.starts_with("maestro_")
        || seg_lower.starts_with(".maestro-")
        || seg_lower.starts_with(".maestro_")
        || seg_lower.starts_with("metro-cache")
        || seg_lower.starts_with(".metro-cache")
        || seg_lower.starts_with("cmake-build-")
        || seg_lower.ends_with(".xcresult")
        || seg_lower.ends_with(".egg-info")
        || seg_lower.ends_with(".xcuserdatad")
}

fn is_check_only_artifact(path: &str) -> bool {
    let is_dir = path.ends_with('/');
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    let dir_count = if is_dir {
        parts.len()
    } else {
        parts.len().saturating_sub(1)
    };
    for (depth, seg) in parts[..dir_count].iter().enumerate() {
        let lower = seg.to_ascii_lowercase();
        if is_check_only_artifact_dir(&lower, depth) {
            return true;
        }
    }
    if !is_dir {
        if let Some(base) = parts.last() {
            let lower = base.to_ascii_lowercase();
            if lower.starts_with("maestro-")
                || lower.starts_with("maestro_")
                || lower.starts_with(".metro-health-check")
                || lower == "expo-env.d.ts"
                || lower == ".expo-env.d.ts"
                || lower == ".ds_store"
                || lower == ".coverage"
                || lower.starts_with(".coverage.")
                || lower == ".eslintcache"
                || lower == ".stylelintcache"
                || lower == ".prettiercache"
                || lower == "junit.xml"
                || (lower.starts_with("junit-") && lower.ends_with(".xml"))
                || lower == "coverage.xml"
                || lower == "coverage.out"
                || lower == "cover.out"
                || lower.ends_with(".pyc")
                || lower.ends_with(".pyo")
                || lower.ends_with(".tsbuildinfo")
                || lower.ends_with(".profraw")
                || lower.ends_with(".profdata")
                || lower.ends_with(".gcda")
                || lower.ends_with(".gcno")
                || lower.ends_with(".gcov")
                || lower.ends_with(".xcresult")
                || lower.ends_with(".swp")
                || lower.ends_with(".swo")
                || lower.starts_with("npm-debug.log")
                || lower.starts_with("yarn-debug.log")
                || lower.starts_with("yarn-error.log")
                || lower.starts_with("pnpm-debug.log")
                || (lower.starts_with("hs_err_pid") && lower.ends_with(".log"))
            {
                return true;
            }
        }
    }
    false
}

fn is_slot_ignored(path: &str, ignore: &[String]) -> bool {
    let trimmed = path.trim_end_matches('/');
    ignore.iter().any(|i| {
        trimmed == i
            || trimmed
                .strip_prefix(i.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn parse_check_only_status(
    porcelain_z: &str,
    slot_ignore: &[String],
    exact_ignore: &[String],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut fields = porcelain_z.split('\0');
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = (&entry[..2], &entry[3..]);
        if xy.contains('R') || xy.contains('C') {
            fields.next();
        }
        if xy == "??"
            && (is_check_only_artifact(path)
                || is_slot_ignored(path, slot_ignore)
                || exact_ignore.iter().any(|name| path == name))
        {
            continue;
        }
        out.push(path.to_string());
    }
    out
}

/// Uncommitted paths in `wt` that trip the check-only guard (tracked edits and
/// non-artifact untracked files).
pub fn check_only_uncommitted_paths(wt: &Path) -> Result<Vec<String>> {
    check_only_uncommitted_paths_ignoring(wt, &[])
}

/// [`check_only_uncommitted_paths`] with additional exact untracked file names
/// to ignore (e.g. task attachments materialized by atr into the worktree root).
pub fn check_only_uncommitted_paths_ignoring(
    wt: &Path,
    extra_ignored: &[String],
) -> Result<Vec<String>> {
    let status = git_read(
        wt,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
    )?;
    let slot_ignore = crate::worktree::slot_ignore_untracked();
    let exact_ignore: Vec<String> = extra_ignored
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Ok(parse_check_only_status(
        &status,
        &slot_ignore,
        &exact_ignore,
    ))
}

/// Snapshot of remote refs, HEAD reflog, and capture time taken before a
/// check-only run starts, so post-run checks can distinguish a checkout of an
/// existing remote/PR commit from commits the agent created (even if pushed).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckOnlyBaseline {
    pub start_rev: String,
    pub pre_remote_tips: Vec<String>,
    pub pre_reflog_len: usize,
    pub captured_at: i64,
}

impl CheckOnlyBaseline {
    pub fn capture(wt: &Path, start_rev: &str) -> Self {
        let mut pre_remote_tips: Vec<String> = git_out(
            wt,
            &["for-each-ref", "--format=%(objectname)", "refs/remotes"],
        )
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
        pre_remote_tips.extend(fetch_head_shas(wt));
        pre_remote_tips.sort();
        pre_remote_tips.dedup();
        let captured_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self {
            start_rev: start_rev.to_string(),
            pre_remote_tips,
            pre_reflog_len: head_reflog_len(wt),
            captured_at,
        }
    }
}

fn head_reflog_len(wt: &Path) -> usize {
    git_out(wt, &["rev-list", "-g", "--count", "HEAD"])
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0)
}

fn is_commit_creating_reflog(subject: &str) -> bool {
    let s = subject.trim().to_ascii_lowercase();
    if s.ends_with(": fast-forward") {
        return false;
    }
    if s.starts_with("commit:")
        || s.starts_with("commit (")
        || s.starts_with("cherry-pick:")
        || s.starts_with("revert:")
        || s.starts_with("am:")
    {
        return true;
    }
    if s.starts_with("merge ") || s.starts_with("merge:") || s.starts_with("pull") {
        return s.contains("merge made by")
            || s.starts_with("merge:")
            || s.starts_with("merge ")
            || s.contains("(pick)")
            || s.contains("(reword)")
            || s.contains("(edit)")
            || s.contains("(squash)")
            || s.contains("(fixup)")
            || s.contains("(continue)");
    }
    if s.starts_with("rebase") {
        return !(s.starts_with("rebase (start)")
            || s.starts_with("rebase (finish)")
            || s.starts_with("rebase (abort)")
            || s.starts_with("rebase -i (start)")
            || s.starts_with("rebase -i (finish)")
            || s.starts_with("rebase -i (abort)"));
    }
    false
}

/// True when any reflog entry added to `HEAD` after `pre_reflog_len` created a
/// local commit (`commit`, `commit (amend)`, `cherry-pick`, real `merge` /
/// `pull: Merge made by`, commit-rewriting `rebase`, `revert`, `am`).
/// Fast-forward merges/pulls and `rebase (start)/(finish)/(abort)` return false.
fn reflog_created_commits_since(wt: &Path, pre_reflog_len: usize) -> bool {
    let cur = head_reflog_len(wt);
    let added = cur.saturating_sub(pre_reflog_len);
    if added == 0 {
        return false;
    }
    let n = added.to_string();
    git_out(wt, &["log", "-g", "-n", &n, "--format=%gs", "HEAD"])
        .is_some_and(|text| text.lines().any(is_commit_creating_reflog))
}

fn latest_head_reflog_subject(wt: &Path) -> Option<String> {
    git_out(wt, &["log", "-g", "-1", "--format=%gs", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// True when every commit reachable from `HEAD` is also reachable from at least
/// one of `tips` (passing revisions on stdin to avoid OS argv limits).
fn head_reachable_from_tips(wt: &Path, tips: &[String]) -> bool {
    if tips.is_empty() {
        return false;
    }
    let mut input = String::from("HEAD\n");
    for tip in tips {
        input.push_str(&format!("^{tip}\n"));
    }
    let mut cmd = crate::util::git_capture();
    cmd.args(["rev-list", "--count", "--stdin"]).current_dir(wt);
    let Ok(out) = cmd.git_output_stdin(input.into_bytes()) else {
        return false;
    };
    out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "0"
}

/// Commit SHAs listed in this worktree's `FETCH_HEAD` (handles single-ref,
/// multi-ref, and `not-for-merge` fetches).
fn fetch_head_shas(wt: &Path) -> Vec<String> {
    let mut shas = Vec::new();
    if let Some(fh) = git_out(wt, &["rev-parse", "--verify", "FETCH_HEAD"]) {
        let fh = fh.trim();
        if !fh.is_empty() {
            shas.push(fh.to_string());
        }
    }
    if let Some(rel) = git_out(wt, &["rev-parse", "--git-path", "FETCH_HEAD"]) {
        let rel = rel.trim();
        if !rel.is_empty() {
            let p = PathBuf::from(rel);
            let path = if p.is_absolute() { p } else { wt.join(p) };
            if let Ok(text) = std::fs::read_to_string(&path) {
                for line in text.lines() {
                    if let Some(tok) = line.split_whitespace().next() {
                        if tok.len() >= 40 && tok.chars().all(|c| c.is_ascii_hexdigit()) {
                            shas.push(tok.to_string());
                        }
                    }
                }
            }
        }
    }
    shas.sort();
    shas.dedup();
    shas
}

/// True when `head` appears as a fetched commit SHA in this worktree's
/// `FETCH_HEAD` (handles single-ref, multi-ref, and `not-for-merge` fetches).
fn head_in_fetch_head(wt: &Path, head: &str) -> bool {
    fetch_head_shas(wt).iter().any(|s| s == head)
}

/// True when `start_rev..HEAD` has at least one commit and every commit in that
/// range has a committer Unix timestamp strictly before `captured_at`.
fn all_commits_before(wt: &Path, start_rev: &str, captured_at: i64) -> bool {
    if captured_at <= 0 {
        return false;
    }
    let range = format!("{start_rev}..HEAD");
    let Some(out) = git_out(wt, &["log", "--format=%ct", &range]) else {
        return false;
    };
    let mut saw_any = false;
    for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(ct) = line.parse::<i64>() else {
            return false;
        };
        if ct >= captured_at {
            return false;
        }
        saw_any = true;
    }
    saw_any
}

/// Commits on HEAD ahead of `baseline.start_rev` for check-only tasks.
///
/// Treats a checkout or fast-forward (detached or local branch, e.g.
/// `gh pr checkout`, even if a later `git fetch` clobbers `FETCH_HEAD`) onto
/// an existing remote/PR commit as 0 commits ahead, while catching commits
/// created locally (including real merges / `pull: Merge made by`) even if
/// also pushed.
pub fn check_only_commits_ahead_with_baseline(
    wt: &Path,
    baseline: &CheckOnlyBaseline,
) -> Result<u64> {
    let ahead = commits_ahead(wt, &baseline.start_rev)?;
    if ahead == 0 {
        return Ok(0);
    }
    // A commit already reachable from pre-run remote tips or pre-run
    // FETCH_HEAD cannot have been created during this run.
    if head_reachable_from_tips(wt, &baseline.pre_remote_tips) {
        return Ok(0);
    }
    // Any local commit, real merge, pull-merge, or rebase rewrite created
    // during this run trips the guard, even if pushed or fetched back.
    if reflog_created_commits_since(wt, baseline.pre_reflog_len) {
        return Ok(ahead);
    }
    // Allow a PR fetched during the run (`gh pr checkout`, `git fetch origin
    // pull/N/head && git checkout / merge --ff-only FETCH_HEAD`), including
    // when a subsequent `git fetch origin main` clobbered `FETCH_HEAD`:
    // - `FETCH_HEAD` match or pre-baseline commit timestamps when reflog moved
    //   cleanly (or HEAD is detached if reflog is unavailable),
    // - current `refs/remotes` reachability when reflog confirms HEAD moved
    //   without any commit-creating entry.
    let reflog_moved_cleanly = head_reflog_len(wt) > baseline.pre_reflog_len;
    let detached = crate::worktree::current_branch(wt).is_none();
    if (reflog_moved_cleanly || detached)
        && git_out(wt, &["rev-parse", "--verify", "HEAD"])
            .map(|s| s.trim().to_string())
            .is_some_and(|h| !h.is_empty() && head_in_fetch_head(wt, &h))
    {
        return Ok(0);
    }
    if reflog_moved_cleanly
        && git_out(wt, &["rev-list", "--count", "HEAD", "--not", "--remotes"])
            .is_some_and(|u| u.trim() == "0")
    {
        return Ok(0);
    }
    if (reflog_moved_cleanly || detached)
        && all_commits_before(wt, &baseline.start_rev, baseline.captured_at)
    {
        return Ok(0);
    }
    Ok(ahead)
}

/// Stateless variant of [`check_only_commits_ahead_with_baseline`] when no
/// pre-run baseline was captured. Still rejects `HEAD` created by a local
/// commit (even after `git push`) by checking `HEAD`'s latest reflog action.
pub fn check_only_commits_ahead(wt: &Path, start_rev: &str) -> Result<u64> {
    let ahead = commits_ahead(wt, start_rev)?;
    if ahead == 0 {
        return Ok(0);
    }
    let latest_reflog = latest_head_reflog_subject(wt);
    if latest_reflog
        .as_deref()
        .is_some_and(is_commit_creating_reflog)
    {
        return Ok(ahead);
    }
    let detached = crate::worktree::current_branch(wt).is_none();
    if (detached || latest_reflog.is_some())
        && git_out(wt, &["rev-parse", "--verify", "HEAD"])
            .map(|s| s.trim().to_string())
            .is_some_and(|h| !h.is_empty() && head_in_fetch_head(wt, &h))
    {
        return Ok(0);
    }
    // Without a pre-run remote snapshot, only allow a remote-tracking match
    // when HEAD is detached or its latest reflog entry confirms a non-commit
    // move (e.g. `checkout:`, `merge ...: Fast-forward`). If reflog is
    // disabled on a branch, do not let a pushed local commit bypass the guard.
    if (detached || latest_reflog.is_some())
        && git_out(wt, &["rev-list", "--count", "HEAD", "--not", "--remotes"])
            .is_some_and(|u| u.trim() == "0")
    {
        return Ok(0);
    }
    Ok(ahead)
}

/// What a check-only task changed in its git worktree (#312).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckOnlyChanges {
    /// Modified/staged/deleted tracked paths and non-artifact untracked paths.
    pub paths: Vec<String>,
    /// Commits on HEAD ahead of `start_rev` (excluding checkouts of an
    /// existing fetched/remote commit).
    pub commits_ahead: u64,
    /// The revision HEAD was compared against.
    pub start_rev: String,
    /// Why the worktree could not be read (git timed out or failed). A tree
    /// that could not be read is never empty, so it never passes as checked.
    pub unreadable: Option<String>,
}

impl CheckOnlyChanges {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.commits_ahead == 0 && self.unreadable.is_none()
    }

    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(why) = &self.unreadable {
            parts.push(format!("could not read the worktree ({why})"));
        }
        if !self.paths.is_empty() {
            let mut list: Vec<&str> = self.paths.iter().take(20).map(String::as_str).collect();
            if self.paths.len() > 20 {
                list.push("...");
            }
            parts.push(list.join(", "));
        }
        if self.commits_ahead > 0 {
            let noun = if self.commits_ahead == 1 {
                "commit"
            } else {
                "commits"
            };
            let rev = short_rev(&self.start_rev);
            if rev.is_empty() {
                parts.push(format!("{} {noun} ahead", self.commits_ahead));
            } else {
                parts.push(format!("{} {noun} ahead of {rev}", self.commits_ahead));
            }
        }
        parts.join("; ")
    }
}

/// Inspect `wt` for check-only guard violations relative to `start_rev`.
pub fn check_only_changes(wt: &Path, start_rev: &str) -> CheckOnlyChanges {
    check_only_changes_ignoring(wt, start_rev, &[])
}

/// Inspect `wt` for check-only guard violations relative to `start_rev`,
/// ignoring additional untracked paths (e.g. materialized task attachments).
pub fn check_only_changes_ignoring(
    wt: &Path,
    start_rev: &str,
    extra_ignored: &[String],
) -> CheckOnlyChanges {
    changes_from(
        check_only_uncommitted_paths_ignoring(wt, extra_ignored),
        check_only_commits_ahead(wt, start_rev),
        start_rev,
    )
}

/// Inspect `wt` for check-only guard violations relative to a pre-run
/// [`CheckOnlyBaseline`], ignoring additional untracked paths.
pub fn check_only_changes_with_baseline(
    wt: &Path,
    baseline: &CheckOnlyBaseline,
    extra_ignored: &[String],
) -> CheckOnlyChanges {
    changes_from(
        check_only_uncommitted_paths_ignoring(wt, extra_ignored),
        check_only_commits_ahead_with_baseline(wt, baseline),
        &baseline.start_rev,
    )
}

/// The two reads of a check-only inspection as [`CheckOnlyChanges`]: a read
/// that failed leaves `unreadable` set instead of looking like no change.
fn changes_from(
    paths: Result<Vec<String>>,
    commits_ahead: Result<u64>,
    start_rev: &str,
) -> CheckOnlyChanges {
    let mut unreadable = Vec::new();
    let paths = paths.unwrap_or_else(|e| {
        unreadable.push(format!("{e:#}"));
        Vec::new()
    });
    let commits_ahead = commits_ahead.unwrap_or_else(|e| {
        unreadable.push(format!("{e:#}"));
        0
    });
    CheckOnlyChanges {
        paths,
        commits_ahead,
        start_rev: start_rev.to_string(),
        unreadable: (!unreadable.is_empty()).then(|| unreadable.join("; ")),
    }
}

/// Why a finished worker run did nothing (a no-op), or `None` when it
/// produced something to deliver. A no-op is never reported as success.
pub fn noop_reason(cfg: &crate::config::Config, task: &Task, text: &str) -> Option<String> {
    let output = OutputKind::parse(&task.output_kind).unwrap_or(OutputKind::Reply);
    let leak = if crate::triage::has_tool_markup(text) {
        " (the model printed a tool call as plain text instead of calling the tool)"
    } else {
        ""
    };
    match output {
        OutputKind::Triage => {
            let labels = crate::triage::parse_spec(&task.output_spec)
                .map(|s| s.labels)
                .unwrap_or_default();
            crate::triage::parse_suggestion(text, &labels)
                .err()
                .map(|e| format!("no usable triage suggestion: {e:#}{leak}"))
        }
        o if o.needs_git() => {
            let wt = task.worktree.as_deref().map(Path::new)?;
            if !crate::worktree::is_git_repo(wt) {
                return None;
            }
            let base = crate::worktree::baseline_rev(wt, &task.key, &base_branch(cfg, task));
            // A tree git could not read (a timeout) is not a no-op: the run
            // goes on to be verified and delivered, which read it again.
            let unchanged = worktree_unchanged(wt, &base).unwrap_or_else(|e| {
                tracing::warn!(task = %task.key, "could not tell whether the worktree changed: {e:#}");
                false
            });
            if unchanged {
                Some(format!(
                    "no file changes in the worktree (nothing past {}){leak}",
                    short_rev(&base)
                ))
            } else {
                None
            }
        }
        // Replies, text, and webhooks deliver whatever text there is; only
        // an issue comment has nothing to deliver without text.
        OutputKind::IssueComment => {
            if crate::triage::strip_tool_markup(text).trim().is_empty() {
                Some(format!("the model returned no answer text{leak}"))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// True for a task whose green run must leave a commit on the remote or a
/// pull request (#299): a `pr` or `branch` task that is a normal worker run.
/// A shadow run and a check-only run deliver nothing by design, and compare
/// settles its own arms.
pub fn delivery_checked(task: &Task) -> bool {
    let output = OutputKind::parse(&task.output_kind).unwrap_or(OutputKind::Reply);
    matches!(output, OutputKind::PullRequest | OutputKind::Branch)
        && !task.shadow
        && !task.check_only
        && (task.role == "worker" || task.role.is_empty())
        && task.compare_decision.is_empty()
}

/// Commits on HEAD that are not on `base`; `None` when git cannot say (no
/// such base ref here), which is never read as "none".
fn commits_ahead_known(wt: &Path, base: &str) -> Option<u64> {
    git_out(wt, &["rev-list", "--count", &format!("{base}..HEAD")])
        .and_then(|s| s.trim().parse().ok())
}

/// What a `pr` or `branch` task has not delivered after atr tried to deliver
/// it, or `None` when a pushed commit or a pull request exists for its branch
/// (#299). Read after [`finalize`], which commits, pushes and opens the pull
/// request: whatever is still missing then is missing for good.
///
/// - files that are still uncommitted: always a gap, with or without a pull
///   request;
/// - commits no remote has: always a gap too, even with a pull request
///   recorded by an earlier turn (a push origin rejected);
/// - else a recorded pull request is delivery;
/// - else the branch needs at least one commit past the base branch.
pub fn delivery_gap(cfg: &crate::config::Config, task: &Task) -> Option<String> {
    if !delivery_checked(task) {
        return None;
    }
    let wants_pr = OutputKind::parse(&task.output_kind).ok() == Some(OutputKind::PullRequest);
    let no_pr = if wants_pr { " and no pull request" } else { "" };
    let pr = task.result_pr_url.trim();
    let has_pr = pr.starts_with("http://") || pr.starts_with("https://");
    let wt = task
        .worktree
        .as_deref()
        .map(Path::new)
        .filter(|p| crate::worktree::is_git_repo(p));
    let Some(wt) = wt else {
        return (!has_pr).then(|| format!("no git worktree{no_pr}"));
    };
    let facts = match crate::worktree::tree_facts(wt, &task.key) {
        Ok(f) => f,
        Err(e) => {
            return (!has_pr).then(|| format!("git could not read the worktree ({e:#}){no_pr}"))
        }
    };
    let describe = |changed: usize, unpushed: u64| {
        crate::worktree::Undelivered {
            changed,
            unpushed,
            ..crate::worktree::Undelivered::default()
        }
        .describe()
    };
    if facts.changed > 0 {
        return Some(format!("{} in the worktree", describe(facts.changed, 0)));
    }
    // A pull request recorded by an earlier turn is not this turn's
    // delivery: commits origin does not have are a gap with or without it
    // (a later push to the branch that origin rejected).
    if facts.unpushed > 0 {
        let suffix = if has_pr { "" } else { no_pr };
        return Some(format!("{}{suffix}", describe(0, facts.unpushed)));
    }
    if has_pr {
        return None;
    }
    // The commit the tree started at when that was not the base branch (a
    // task on a named branch, a proof lane on a pull request head).
    let base = crate::worktree::baseline_rev(wt, &task.key, &base_branch(cfg, task));
    if commits_ahead_known(wt, &base) == Some(0) {
        return Some(format!("no commit past {}{no_pr}", short_rev(&base)));
    }
    None
}

/// `meta` key prefix of [`note_undelivered`]: `undelivered:<task key>`.
const UNDELIVERED_META: &str = "undelivered:";

/// Record what a task that just came to rest left undelivered in its
/// worktree (`3 uncommitted files`, `1 unpushed commit`), or that it left
/// nothing (#299). Called once per finished turn, so `/status` never runs
/// git for it.
///
/// This is for a task whose output is not checked by [`delivery_gap`]: a
/// `reply` task keeps its edits in the worktree by design and still rests as
/// `waiting`. A worker says so in `/status` (`tasks[].undelivered`), and a
/// hub does not call a coding lane passed on it.
pub fn note_undelivered(db: &Db, key: &str) {
    let left = db
        .get_task(key)
        .ok()
        .flatten()
        .filter(|t| !t.shadow && !t.check_only && !delivery_checked(t))
        .and_then(|t| {
            let wt = t.worktree.as_deref().filter(|s| !s.is_empty())?;
            crate::worktree::undelivered(Path::new(wt), &t.key)
        })
        .map(|u| u.describe())
        .unwrap_or_default();
    let name = format!("{UNDELIVERED_META}{key}");
    // Nothing on record and nothing to say: no row.
    let known = db.meta_get(&name).ok().flatten().unwrap_or_default();
    if known != left {
        if let Err(e) = db.meta_set(&name, &left) {
            tracing::warn!(task = %key, "undelivered note: {e:#}");
        }
    }
}

/// Every task with a non-empty [`note_undelivered`] record, by task key.
pub fn undelivered_notes(db: &crate::db::Db) -> std::collections::HashMap<String, String> {
    db.meta_with_prefix(UNDELIVERED_META)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, left)| !left.trim().is_empty())
        .collect()
}

/// The text atr stores as the result of a task that ended green and
/// delivered nothing (#299). The first line is what `atr status`, the hub
/// and the end-wake show.
/// `delivery_error` is what [`finalize`] returned, if anything (a rejected
/// push, a refused pull request).
pub fn undelivered_report(
    task: &Task,
    gap: &str,
    delivery_error: Option<&str>,
    text: &str,
) -> String {
    let mut out = format!("{}: {gap}", crate::hub::NOTHING_DELIVERED);
    out.push_str(&format!(
        "\nThe run of {} ended green, but its work is not on the remote.",
        task.key
    ));
    if let Some(wt) = task.worktree.as_deref().filter(|s| !s.is_empty()) {
        out.push_str(&format!(" The worktree is kept: {wt}"));
    }
    if let Some(e) = delivery_error.map(str::trim).filter(|e| !e.is_empty()) {
        out.push_str("\nDelivery failed: ");
        out.push_str(e);
    }
    let said = crate::triage::sanitize_comment(text);
    let said: String = said.chars().take(600).collect();
    if !said.trim().is_empty() {
        out.push_str("\nLast model text: ");
        out.push_str(said.trim());
    }
    out
}

/// Why a check-only run that edited files is parked in `needs_attention`.
pub fn check_only_modified_report(changes: &CheckOnlyChanges, text: &str) -> String {
    let said = crate::triage::sanitize_comment(text);
    let said: String = said.chars().take(600).collect();
    let detail = changes.summary();
    let mut out = if detail.is_empty() {
        "check-only task modified files".to_string()
    } else {
        format!("check-only task modified files: {detail}")
    };
    if !said.trim().is_empty() {
        out.push_str("\nLast model text: ");
        out.push_str(said.trim());
    }
    out
}

/// The text atr stores as a no-op task's result.
pub fn noop_report(task: &Task, reason: &str, text: &str) -> String {
    let said = crate::triage::sanitize_comment(text);
    let said: String = said.chars().take(600).collect();
    let mut out = format!("NO-OP {}: {reason}. Nothing was delivered.", task.key);
    if !said.trim().is_empty() {
        out.push_str("\nLast model text: ");
        out.push_str(said.trim());
    }
    out
}

/// `git status` of the main checkout, taken before and after a worktree run
/// so atr notices when an agent escaped its worktree and edited the repo the
/// worktree was cut from. `None` when the folder is not a git checkout.
pub fn main_checkout_snapshot(repo: &Path) -> Option<String> {
    let head = git_out(repo, &["rev-parse", "HEAD"])?;
    let status = git_out(repo, &["status", "--porcelain", "--untracked-files=all"])?;
    Some(format!("HEAD {}\n{status}", head.trim()))
}

/// Paths whose status in the main checkout changed during the run (sorted).
pub fn main_checkout_changes(before: &str, after: &str) -> Vec<String> {
    let lines = |s: &str| -> std::collections::BTreeSet<String> {
        s.lines().skip(1).map(|l| l.to_string()).collect()
    };
    let (b, a) = (lines(before), lines(after));
    let mut out: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for l in a.symmetric_difference(&b) {
        let path = l.get(3..).unwrap_or(l).trim().to_string();
        if !path.is_empty() {
            out.insert(path);
        }
    }
    if before.lines().next() != after.lines().next() {
        out.insert("(HEAD moved)".into());
    }
    out.into_iter().collect()
}

/// Report for a run that touched the main checkout instead of its worktree.
pub fn main_checkout_report(task: &Task, repo: &Path, changed: &[String]) -> String {
    let mut list: Vec<&str> = changed.iter().take(20).map(String::as_str).collect();
    if changed.len() > 20 {
        list.push("...");
    }
    format!(
        "BLOCKED {}: the agent changed the main checkout {} (outside its worktree): {}. \
Nothing was delivered; review and restore those files there.",
        task.key,
        repo.display(),
        list.join(", ")
    )
}

/// The message of the commit atr makes for a task: its title (else its
/// key) and the key, scrubbed of internal details (#408). Pure apart from
/// the host name [`crate::public_text::scrub`] reads.
pub fn commit_message(task: &Task) -> String {
    let title = task.title.trim();
    let title = if title.is_empty() { &task.key } else { title };
    crate::public_text::scrub(&format!("{title}\n\natr task {}", task.key))
}

/// The title of the pull request atr opens for a task: its title, else its
/// key, scrubbed of internal details (#408).
pub fn pr_title(task: &Task) -> String {
    let title = task.title.trim();
    crate::public_text::scrub(if title.is_empty() { &task.key } else { title })
}

/// Commit any uncommitted worktree edits on the task branch (the model
/// never commits). Returns true when a commit was made.
pub fn commit_pending(wt: &Path, task: &Task) -> Result<bool> {
    if !has_uncommitted(wt)? {
        return Ok(false);
    }
    let add = crate::util::git_capture()
        .args(["add", "-A", "--", "."])
        .current_dir(wt)
        .git_output()?;
    if !add.status.success() {
        anyhow::bail!("git add: {}", String::from_utf8_lossy(&add.stderr).trim());
    }
    let msg = commit_message(task);
    let mut commit = crate::util::git_capture();
    // Fall back to a neutral identity only when the repo has none.
    if git_out(wt, &["config", "user.email"]).is_none_or(|s| s.trim().is_empty()) {
        commit.args(["-c", "user.name=atr", "-c", "user.email=atr@localhost"]);
    }
    let out = commit
        .args(["commit", "--no-verify", "-q", "-F", "-"])
        .current_dir(wt)
        .git_output_stdin(msg.into_bytes())?;
    if !out.status.success() {
        anyhow::bail!(
            "git commit: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(true)
}

/// The task's brief: its first message without atr's `# title` line.
fn task_brief(db: &Db, task: &Task) -> String {
    let first = db
        .all_messages(&task.key)
        .ok()
        .and_then(|m| m.into_iter().next())
        .map(|m| m.body)
        .unwrap_or_default();
    let mut body = first.trim().to_string();
    if let Some(rest) = body.strip_prefix(&format!("# {}", task.title.trim())) {
        body = rest.trim().to_string();
    }
    body
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    }
}

/// Insert a "Dropped scratch files" note before the PR body footer.
pub fn with_dropped_note(body: String, dropped: &[String]) -> String {
    note_before_footer(
        body,
        "Dropped scratch files",
        "atr removed these new files before committing (the task did not ask for them):",
        dropped,
    )
}

/// Insert a "Reverted unrequested edits" note before the PR body footer.
pub fn with_reverted_note(body: String, reverted: &[String]) -> String {
    note_before_footer(
        body,
        "Reverted unrequested edits",
        "atr restored these tracked files to the base version (the task did not ask for docs changes):",
        reverted,
    )
}

fn note_before_footer(body: String, heading: &str, intro: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        return body;
    }
    let mut note = format!("\n## {heading}\n{intro}\n");
    for p in paths.iter().take(30) {
        note.push_str(&format!("- `{}`\n", p.replace('`', "")));
    }
    if paths.len() > 30 {
        note.push_str(&format!("- … and {} more\n", paths.len() - 30));
    }
    match body.rfind("\n---\n") {
        Some(i) => format!("{}{}{}", &body[..i], note, &body[i..]),
        None => body + &note,
    }
}

/// A non-empty PR description built from the task, the diff summary, and
/// the model's own summary (sanitized, and scrubbed of internal details
/// such as host names and rule ids, #408).
pub fn pr_body(task: &Task, brief: &str, diffstat: &str, model_text: &str) -> String {
    let mut out = String::from("## Summary\n");
    let title = task.title.trim();
    out.push_str(if title.is_empty() { &task.key } else { title });
    out.push('\n');
    if let Some(n) = task.issue {
        out.push_str(&format!("\nFixes #{n}.\n"));
    }
    // Scrub each part before it is cut (#408): a cut must not leave part of
    // a name the scrubber would have caught.
    let public =
        |t: &str| crate::public_text::scrub(&crate::triage::sanitize_comment_max(t, usize::MAX));
    let brief = public(brief);
    if !brief.trim().is_empty() {
        out.push_str("\n### Task\n");
        for l in clip(brief.trim(), 1500).lines() {
            out.push_str("> ");
            out.push_str(l);
            out.push('\n');
        }
    }
    out.push_str("\n## Changes\n");
    let stat = crate::public_text::scrub(diffstat);
    let stat = stat.trim();
    if stat.is_empty() {
        out.push_str("(no diff summary available)\n");
    } else {
        out.push_str("```text\n");
        out.push_str(&clip(stat, 3000));
        out.push_str("\n```\n");
    }
    out.push_str("\n## Agent notes\n");
    let notes = public(model_text);
    if notes.trim().is_empty() {
        out.push_str("(the agent left no summary)\n");
    } else {
        out.push_str(&clip(notes.trim(), 2500));
        out.push('\n');
    }
    out.push_str(&format!(
        "\n---\nOpened by atr for task `{}`{}. atr committed and pushed this branch; the agent only edited files.\n",
        task.key,
        task.provider
            .as_deref()
            .map(|p| format!(" (provider `{p}`)"))
            .unwrap_or_default()
    ));
    crate::public_text::scrub(&out)
}

fn deliver_reply(shared: &Shared, task: &Task, source: SourceKind, payload: &Value) -> Result<()> {
    match source {
        SourceKind::Github => Ok(()),
        SourceKind::Telegram => {
            // Assistant chat turns are delivered (formatted) by
            // telegram::deliver_assistant_result; posting here too duplicated them.
            if crate::telegram::is_assistant_key(&task.key) {
                return Ok(());
            }
            let cfg = shared.config.snapshot();
            let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
            // Straight to the task's own chat: the `[telegram] events` filter
            // is for background notifications and must not swallow a reply the
            // user asked for.
            if !task.shadow && crate::telegram::deliver_task_reply(shared, task, text) {
                return Ok(());
            }
            let body = if text.trim().is_empty() {
                format!("finished {}", task.key)
            } else {
                let mut s = format!("{}: {text}", task.key);
                if s.chars().count() > 3500 {
                    s = format!("{}…", s.chars().take(3499).collect::<String>());
                }
                s
            };
            // Telegram delivery of the reply text. Tincan already got one
            // `finished` ping from `finish_waiting` (one event = one ping).
            crate::notify::notify_event(
                &cfg.telegram,
                crate::notify::Event::Finished,
                &body,
                task.shadow,
            );
            Ok(())
        }
        SourceKind::Slack => {
            if crate::telegram::is_assistant_key(&task.key) {
                return Ok(());
            }
            let cfg = shared.config.snapshot();
            let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if !task.shadow {
                let ch = task.output_spec.trim();
                if !ch.is_empty() {
                    let body = if text.trim().is_empty() {
                        format!("finished {}", task.key)
                    } else {
                        format!("{}: {text}", task.key)
                    };
                    crate::telegram::deliver_slack_task_reply(
                        &shared.db,
                        &shared.fleet,
                        &cfg,
                        task,
                        ch,
                        &body,
                    );
                }
            }
            Ok(())
        }
        SourceKind::Inbox => {
            let spec = task.output_spec.trim();
            if !spec.is_empty() {
                crate::inbox::write_result_file(Path::new(spec), &task.key, payload);
            }
            Ok(())
        }
        SourceKind::Mcp | SourceKind::Cli | SourceKind::Http => Ok(()),
    }
}

fn post_webhook(url: &str, payload: &Value) -> Result<()> {
    let url = url.trim();
    if url.is_empty() {
        anyhow::bail!("webhook output needs a URL");
    }
    match crate::util::ureq_agent(std::time::Duration::from_secs(10))
        .post(url)
        .set("Content-Type", "application/json")
        .send_json(payload.clone())
    {
        Ok(_) => Ok(()),
        Err(e) => {
            let task = payload.get("key").and_then(Value::as_str);
            tracing::warn!(task, "webhook {url} failed: {e}");
            Ok(())
        }
    }
}

fn write_patch(task: &Task, workspace: WorkspaceKind, payload: &Value) -> Result<()> {
    if workspace != WorkspaceKind::Git {
        anyhow::bail!("patch output needs a git workspace");
    }
    let diff = payload.get("diff").and_then(|v| v.as_str()).unwrap_or("");
    if diff.trim() == GIT_DIFF_UNAVAILABLE {
        anyhow::bail!("cannot write patch for {}: git diff unavailable", task.key);
    }
    let path = patch_path(task);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, diff)?;
    tracing::info!(task = %task.key, path = %path.display(), "wrote patch");
    Ok(())
}

fn patch_path(task: &Task) -> PathBuf {
    let spec = task.output_spec.trim();
    if spec.is_empty() {
        return PathBuf::from(format!("{}.patch", task.key));
    }
    let p = PathBuf::from(spec);
    if p.is_dir() || spec.ends_with('/') || p.extension().is_none() {
        p.join(format!("{}.patch", task.key))
    } else {
        p
    }
}

/// Scratch cleanup (same scope as a PR) then `commit_pending`. A clean tree
/// makes no commit. Commit errors are logged; delivery still tries to push.
fn commit_for_delivery(config: &ConfigHandle, db: &Db, task: &Task, wt: &Path) {
    let cfg = config.snapshot();
    if cfg
        .scratch
        .applies_to(task.provider.as_deref().and_then(|p| cfg.provider(p)))
    {
        let c = crate::scratch::clean_for_task(&cfg, db, &task.key, &task.title, wt);
        if !c.dropped.is_empty() {
            tracing::info!(task = %task.key, "dropped scratch before commit: {}", c.dropped.join(", "));
        }
        if !c.reverted.is_empty() {
            tracing::info!(task = %task.key, "reverted tracked docs before commit: {}", c.reverted.join(", "));
        }
    }
    if let Err(e) = commit_pending(wt, task) {
        tracing::warn!(task = %task.key, "commit before push: {e:#}");
    }
}

/// True when HEAD already matches its upstream (a push would only report
/// "Everything up-to-date"). No upstream means the branch still needs a push.
fn nothing_to_push(wt: &Path) -> bool {
    if git_out(wt, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_none() {
        return false;
    }
    git_out(wt, &["rev-list", "--count", "@{upstream}..HEAD"]).is_some_and(|n| n.trim() == "0")
}

fn push_branch(config: &ConfigHandle, db: &Db, task: &Task) -> Result<()> {
    let Some(wt) = task.worktree.as_deref().map(Path::new) else {
        anyhow::bail!("no worktree to push");
    };
    if !crate::worktree::is_git_repo(wt) {
        anyhow::bail!("branch output needs a git worktree");
    }
    commit_for_delivery(config, db, task, wt);
    if let Some(target) = crate::target_branch::get(db, &task.key) {
        if !target.expected_head.is_empty() {
            push_head(task, wt, Some(&target))
        } else {
            push_target_branch(task, wt, &target)
        }
    } else {
        push_head(task, wt, None)
    }
}

/// The line of `git push` stderr that says why: the rejected ref, else a
/// `fatal:` or `error:` line, else the first line.
fn push_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    text.lines()
        .map(str::trim)
        .find(|l| l.contains("rejected]"))
        .or_else(|| {
            text.lines()
                .map(str::trim)
                .find(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        })
        .map(|l| crate::target_branch::first_line(l.as_bytes()))
        .unwrap_or_else(|| crate::target_branch::first_line(stderr))
}

/// True when `ancestor` is equal to or an ancestor of `descendant` in `wt`.
fn is_ancestor(wt: &Path, ancestor: &str, descendant: &str) -> bool {
    crate::util::git_capture()
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(wt)
        .git_status()
        .is_ok_and(|s| s.success())
}

/// `git push -u origin HEAD`. `Err` says why origin was not updated.
/// When `target` carries `expected_head` (#511), verifies BEFORE returning on
/// `nothing_to_push` that the worktree is on `target.branch`, `HEAD` is a
/// descendant of `expected_head`, and `origin/<target.branch>` is still at
/// `expected_head` (when pushing) or a fast-forward descendant of it (when
/// nothing is left to push). Always uses a strictly non-force push.
fn push_head(task: &Task, wt: &Path, target: Option<&crate::target_branch::Target>) -> Result<()> {
    let nothing = nothing_to_push(wt);
    if let Some(t) = target.filter(|t| !t.expected_head.is_empty()) {
        let cur = git_out(wt, &["symbolic-ref", "--quiet", "HEAD"])
            .and_then(|s| s.trim().strip_prefix("refs/heads/").map(str::to_string))
            .unwrap_or_default();
        if cur != t.branch {
            anyhow::bail!(
                "refusing push: worktree HEAD is on `{cur}`, expected branch `{}`",
                t.branch
            );
        }
        if !is_ancestor(wt, &t.expected_head, "HEAD") {
            anyhow::bail!(
                "refusing delivery: local HEAD is not a fast-forward descendant of expected head {}",
                t.expected_head
            );
        }
        let remote = crate::target_branch::remote_tip(wt, &t.branch)?;
        if nothing {
            if !remote.eq_ignore_ascii_case(&t.expected_head)
                && !is_ancestor(wt, &t.expected_head, &remote)
            {
                anyhow::bail!(
                    "refusing delivery: origin/{} is at {remote}, which is not a fast-forward descendant of expected head {}",
                    t.branch,
                    t.expected_head
                );
            }
            tracing::info!(task = %task.key, "nothing to push");
            return Ok(());
        }
        if !remote.eq_ignore_ascii_case(&t.expected_head) {
            anyhow::bail!(
                "origin/{} is at {remote}, expected {}",
                t.branch,
                t.expected_head
            );
        }
    } else if nothing {
        tracing::info!(task = %task.key, "nothing to push");
        return Ok(());
    }
    let refspec = target
        .map(|t| format!("HEAD:refs/heads/{}", t.branch))
        .unwrap_or_else(|| "HEAD".into());
    let out = crate::util::git_capture()
        .args(["push", "-u", "origin", &refspec])
        .current_dir(wt)
        .git_output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let why = push_error(&o.stderr);
            tracing::warn!(task = %task.key, "git push failed ({}): {why}", o.status);
            anyhow::bail!("git push to origin failed: {why}")
        }
        Err(e) => {
            tracing::warn!(task = %task.key, "git push: {e}");
            anyhow::bail!("git push: {e}")
        }
    }
}

fn git_dir_path(wt: &Path) -> Option<PathBuf> {
    let raw = git_out(wt, &["rev-parse", "--git-dir"])?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    Some(if p.is_absolute() { p } else { wt.join(p) })
}

pub(crate) fn is_mid_rebase(wt: &Path) -> bool {
    git_dir_path(wt)
        .is_some_and(|dir| dir.join("rebase-merge").exists() || dir.join("rebase-apply").exists())
}

fn is_rebase_conflict_output(stdout: &[u8], stderr: &[u8]) -> bool {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    )
    .to_ascii_lowercase();
    text.contains("conflict") || text.contains("could not apply")
}

/// Abort an in-progress rebase and guarantee the worktree is not left
/// mid-rebase. Returns `Err` if `git rebase --abort` itself failed (even after
/// cleaning up stuck rebase metadata and restoring the pre-rebase commit).
pub(crate) fn abort_rebase_cleanly(
    wt: &Path,
    pre_branch: Option<&str>,
    pre_head: Option<&str>,
) -> Result<()> {
    if !is_mid_rebase(wt) {
        return Ok(());
    }
    let mut abort = crate::util::git_capture();
    abort.args(["rebase", "--abort"]).current_dir(wt);
    let abort_err =
        match crate::util::output_with_timeout(&mut abort, std::time::Duration::from_secs(15)) {
            Ok(out) if out.status.success() && !is_mid_rebase(wt) => return Ok(()),
            Ok(out) if !out.status.success() => {
                format!("exit {}: {}", out.status, push_error(&out.stderr))
            }
            Ok(_) => "worktree remained mid-rebase after exit 0".to_string(),
            Err(e) => format!("{e:#}"),
        };
    // Ensure the worktree is never left mid-rebase even when `git rebase --abort` failed.
    if let Some(git_dir) = git_dir_path(wt) {
        for name in ["rebase-merge", "rebase-apply"] {
            let dir = git_dir.join(name);
            if dir.exists() {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }
    if let Some(br) = pre_branch.map(str::trim).filter(|b| !b.is_empty()) {
        let mut co = crate::util::git_capture();
        co.args(["checkout", "-q", "-f", br]).current_dir(wt);
        let _ = crate::util::output_with_timeout(&mut co, std::time::Duration::from_secs(15));
    }
    if let Some(head) = pre_head.map(str::trim).filter(|h| !h.is_empty()) {
        let mut reset = crate::util::git_capture();
        reset.args(["reset", "--hard", "-q", head]).current_dir(wt);
        let _ = crate::util::output_with_timeout(&mut reset, std::time::Duration::from_secs(15));
    }
    if is_mid_rebase(wt) {
        anyhow::bail!("git rebase --abort failed ({abort_err}) and worktree is still mid-rebase");
    }
    anyhow::bail!("git rebase --abort failed ({abort_err}); cleaned up mid-rebase state")
}

/// Fast-forward push to `target.branch` on `origin` (never force-push, #512),
/// for an existing-PR task and for a named `atr add --branch` task alike.
///
/// When `origin/<branch>` moved forward while the task ran, atr fetches it,
/// tries `git rebase --rebase-merges --onto origin/<branch> <start_rev>`, and
/// retries the plain fast-forward push once. On a rebase conflict, atr runs
/// `git rebase --abort` so the worktree keeps the task's commits intact and
/// reports the conflict. If `git rebase --abort` fails, atr clears the stuck
/// rebase state so the worktree is never left mid-rebase and returns an error.
/// On a rewritten/diverged head, fork PR, or protected branch refusal, atr
/// reports clearly and never force-pushes.
pub(crate) fn push_target_branch(
    task: &Task,
    wt: &Path,
    target: &crate::target_branch::Target,
) -> Result<()> {
    if target.cross_repo {
        anyhow::bail!(
            "pull request is from a fork; atr cannot push to a fork branch and will not open a duplicate pull request"
        );
    }
    let branch = target.branch.trim();
    if branch.is_empty() {
        anyhow::bail!(
            "pull request has no target head branch; not opening a duplicate pull request"
        );
    }
    if !crate::target_branch::is_valid_ref(branch) {
        anyhow::bail!(
            "pull request head branch `{branch}` is not a valid git branch name; not opening a duplicate pull request"
        );
    }
    if crate::worktree::current_branch(wt).as_deref() == Some(branch) && nothing_to_push(wt) {
        tracing::info!(task = %task.key, branch, "nothing to push");
        return Ok(());
    }
    let refspec = format!("HEAD:refs/heads/{branch}");
    let run_push = || {
        let mut cmd = crate::util::git_capture();
        cmd.args(["push", "-u", "origin", &refspec]).current_dir(wt);
        crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(120))
    };
    let first = run_push()?;
    if first.status.success() {
        return Ok(());
    }
    let first_why = push_error(&first.stderr);
    // Check whether the remote branch moved while the task ran.
    let fetch_spec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let mut fetch_cmd = crate::util::git_capture();
    fetch_cmd
        .args(["fetch", "--quiet", "--no-tags", "origin", &fetch_spec])
        .current_dir(wt);
    let fetched =
        crate::util::output_with_timeout(&mut fetch_cmd, std::time::Duration::from_secs(120));
    let remote_tip = fetched.ok().filter(|o| o.status.success()).and_then(|_| {
        crate::worktree::resolve_commit(wt, &format!("refs/remotes/origin/{branch}"))
    });
    let moved = remote_tip
        .as_deref()
        .is_some_and(|rt| !crate::worktree::is_merged_into(wt, rt, "HEAD"));
    if moved {
        let rt = remote_tip.as_deref().unwrap();
        let start = crate::worktree::proof_start(wt, &task.key);
        // Require `start` to be an ancestor of BOTH the new remote tip and
        // local HEAD, so we only replay commits built on top of `start` onto a
        // fast-forwarded remote tip (never replaying an unrelated history).
        let can_rebase = start.as_deref().is_some_and(|s| {
            crate::worktree::is_merged_into(wt, s, rt)
                && crate::worktree::is_merged_into(wt, s, "HEAD")
        });
        if !can_rebase {
            tracing::warn!(task = %task.key, branch, "remote branch diverged while task ran; not force-pushing");
            anyhow::bail!("branch `{branch}` diverged while the task ran; not force-pushing");
        }
        let start = start.unwrap();
        let pre_head = crate::worktree::resolve_commit(wt, "HEAD");
        let pre_branch = git_out(wt, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut rebase = crate::util::git_capture();
        if git_out(wt, &["config", "user.email"]).is_none_or(|s| s.trim().is_empty()) {
            rebase.args(["-c", "user.name=atr", "-c", "user.email=atr@localhost"]);
        }
        rebase
            .args(["rebase", "--rebase-merges", "--onto", rt, &start])
            .current_dir(wt);
        let rebased =
            crate::util::output_with_timeout(&mut rebase, std::time::Duration::from_secs(120));
        match rebased {
            Ok(o) if o.status.success() => {
                let retry = run_push()?;
                if retry.status.success() {
                    tracing::info!(
                        task = %task.key,
                        branch,
                        "rebased onto moved branch on origin and pushed fast-forward"
                    );
                    return Ok(());
                }
                let retry_why = push_error(&retry.stderr);
                tracing::warn!(
                    task = %task.key,
                    branch,
                    "git push failed after rebase ({}): {retry_why}",
                    retry.status
                );
                anyhow::bail!(
                    "git push to origin failed after rebase onto moved head (no force-push): {retry_why}"
                );
            }
            other => {
                let (conflict, rebase_why) = match other {
                    Ok(o) => {
                        let conflict =
                            is_mid_rebase(wt) || is_rebase_conflict_output(&o.stdout, &o.stderr);
                        let why = push_error(&o.stderr);
                        (conflict, why)
                    }
                    Err(e) => (false, format!("{e:#}")),
                };
                if let Err(abort_err) =
                    abort_rebase_cleanly(wt, pre_branch.as_deref(), pre_head.as_deref())
                {
                    tracing::error!(
                        task = %task.key,
                        branch,
                        "rebase failed ({rebase_why}) and abort failed: {abort_err:#}"
                    );
                    anyhow::bail!(
                        "branch `{branch}` moved while the task ran; rebase failed ({rebase_why}) and {abort_err:#}; not force-pushing"
                    );
                }
                if conflict {
                    tracing::warn!(
                        task = %task.key,
                        branch,
                        "branch moved while task ran and rebase conflicted; aborted rebase and not force-pushing"
                    );
                    anyhow::bail!(
                        "branch `{branch}` moved while the task ran and rebase conflicted; not force-pushing"
                    );
                }
                tracing::warn!(
                    task = %task.key,
                    branch,
                    "branch moved while task ran and rebase failed: {rebase_why}; not force-pushing"
                );
                anyhow::bail!(
                    "branch `{branch}` moved while the task ran and rebase failed ({rebase_why}); not force-pushing"
                );
            }
        }
    }
    tracing::warn!(task = %task.key, branch, "git push failed ({}): {first_why}", first.status);
    anyhow::bail!("git push to origin failed: {first_why}")
}

/// Push the task branch and open a PR. `Ok(Some(url))` when one was created,
/// `Ok(None)` when there is no worktree; `Err` says why nothing was opened.
///
/// A task on a named branch (`atr add --branch`, #302) or an existing PR
/// (`atr:code` on a PR, #512) updates the open pull request of that branch:
/// the push is the update, and its address is recorded. A new one is opened
/// only against the task's `--base`, and never for an existing PR task.
pub(crate) fn open_pr(
    config: &ConfigHandle,
    db: &Db,
    task: &Task,
    payload: &Value,
) -> Result<Option<String>> {
    let cfg = config.snapshot();
    let Some(wt) = task.worktree.as_deref().map(Path::new) else {
        return Ok(None);
    };
    commit_for_delivery(config, db, task, wt);
    let gh_repo = cfg
        .repo_for_task(task)
        .map(|e| e.github)
        .filter(|g| !g.is_empty());
    let target = crate::target_branch::get(db, &task.key);
    let mut base = base_branch(&cfg, task);
    if let Some(t) = target.as_ref() {
        // The push is the update of the pull request: without it nothing is
        // recorded, and `delivery_gap` still sees the unpushed commits.
        if !t.expected_head.is_empty() {
            push_head(task, wt, Some(t))?;
        } else {
            push_target_branch(task, wt, t)?;
        }
        let pr =
            crate::target_branch::open_pr(&cfg, &config.path, wt, gh_repo.as_deref(), &t.branch);
        let resolved_url = match pr {
            Ok(Some(pr)) => Some(pr.url),
            Ok(None) if t.is_existing_pr() => {
                if !t.pr_url.trim().is_empty() {
                    Some(t.pr_url.trim().to_string())
                } else {
                    gh_repo
                        .as_deref()
                        .zip(t.pr_number)
                        .map(|(r, n)| format!("https://github.com/{r}/pull/{n}"))
                }
            }
            Ok(None) => None,
            Err(_) if t.is_existing_pr() && !t.pr_url.trim().is_empty() => {
                Some(t.pr_url.trim().to_string())
            }
            Err(e) => return Err(e),
        };
        if let Some(url) = resolved_url {
            tracing::info!(task = %task.key, branch = %t.branch, pr = %url, "pushed to the branch of an open pull request");
            db.set_task_result(&task.key, &task.result_text, &task.result_diff, Some(&url))
                .or_log("db.set_task_result");
            return Ok(Some(url));
        }
        if t.is_existing_pr() || t.base.is_empty() {
            anyhow::bail!(
                "branch {} has no open pull request and the task names no base to open one against",
                t.branch
            );
        }
        base = t.base.clone();
    }
    if commits_ahead(wt, &base)? == 0 {
        anyhow::bail!("no commits past {base}; nothing to open a PR for");
    }
    push_head(task, wt, None).or_log("output.push_head");
    let title = pr_title(task);
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let diffstat = git_out(wt, &["diff", "--stat", &format!("{base}...HEAD")]).unwrap_or_default();
    let mut body = pr_body(task, &task_brief(db, task), &diffstat, text);
    body = with_dropped_note(body, &crate::scratch::recorded(wt));
    body = with_reverted_note(body, &crate::scratch::recorded_reverts(wt));
    let body = crate::public_text::scrub(&body);
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .unwrap_or_else(|_| PathBuf::from(&cfg.github.cli));
    let mut args: Vec<String> = vec![
        "pr".into(),
        "create".into(),
        "--title".into(),
        title,
        "--body-file".into(),
        "-".into(),
        "--base".into(),
        base,
    ];
    if let Some(branch) = crate::worktree::current_branch(wt) {
        args.push("--head".into());
        args.push(branch);
    }
    if let Some(ref g) = gh_repo {
        args.push("--repo".into());
        args.push(g.clone());
    }
    let mut cmd = std::process::Command::new(&gh);
    crate::gh_token::apply_std(&mut cmd, &cfg, Some(&config.path), gh_repo.as_deref());
    let out = cmd
        .args(&args)
        .current_dir(wt)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            if let Some(mut w) = c.stdin.take() {
                w.write_all(body.as_bytes())?;
            }
            c.wait_with_output()
        });
    match out {
        Ok(o) if o.status.success() => {
            let url = String::from_utf8_lossy(&o.stdout)
                .lines()
                .find(|l| l.contains("http"))
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                return Ok(None);
            }
            db.set_task_result(&task.key, &task.result_text, &task.result_diff, Some(&url))
                .or_log("db.set_task_result");
            Ok(Some(url))
        }
        Ok(o) => {
            let err = crate::github_auth::redact_secrets(&String::from_utf8_lossy(&o.stderr));
            tracing::warn!(task = %task.key, "gh pr create: {err}");
            let first = err
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("failed");
            anyhow::bail!("gh pr create failed: {}", first.trim())
        }
        Err(e) => {
            tracing::warn!(task = %task.key, "gh pr create: {e}");
            anyhow::bail!("gh pr create: {e}")
        }
    }
}

/// Suggest-only triage: write the suggestion to the local review list.
fn record_triage(config: &ConfigHandle, task: &Task, payload: &Value) -> Result<()> {
    let cfg = config.snapshot();
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let provider = task.provider.clone().unwrap_or_default();
    match crate::triage::record(&cfg, &task.key, &task.output_spec, text, &provider) {
        Ok(s) => tracing::info!(
            task = %task.key,
            label = %s.label,
            "triage suggestion recorded (pending approval; nothing posted)"
        ),
        Err(e) => tracing::warn!(task = %task.key, "triage suggestion: {e:#}"),
    }
    Ok(())
}

fn issue_comment(config: &ConfigHandle, task: &Task, payload: &Value) -> Result<()> {
    let Some(issue) = task.issue else {
        tracing::warn!(task = %task.key, "issue_comment output needs an issue number");
        return Ok(());
    };
    let cfg = config.snapshot();
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .unwrap_or_else(|_| PathBuf::from(&cfg.github.cli));
    let body = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let repo = cfg
        .repo_for_task(task)
        .map(|e| e.github)
        .filter(|g| !g.is_empty());
    // Sanitized text on stdin (`--body-file -`); never a shell string.
    // GitHub's limit, not the 4,000-char triage cap: an answer comment is
    // posted whole, as in v0.1.34.
    if let Err(e) = crate::triage::post_comment_max_for(
        &gh,
        &cfg,
        Some(&config.path),
        repo.as_deref(),
        issue,
        "issue",
        body,
        crate::triage::GITHUB_COMMENT_MAX_CHARS,
    ) {
        tracing::warn!(task = %task.key, "gh issue comment: {e:#}");
    }
    Ok(())
}

/// How every code-lane pull request verdict comment starts (#512). Workers
/// skip such comments when ingesting GitHub comments, like `atr-hub:` and
/// `atr review (`.
pub const CODE_COMMENT_PREFIX: &str = "atr code (";

/// How a code-lane task targeting an existing pull request ended (#512).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeEnding {
    /// Commits were pushed fast-forward to the PR's head branch.
    Delivered {
        branch: String,
        head_sha: Option<String>,
        model_text: String,
    },
    /// Pushing to the PR's head branch was refused (fork PR, protected branch,
    /// rebase conflict on moved head, diverged head, remote error).
    PushRefused {
        branch: String,
        reason: String,
        model_text: String,
    },
    /// Task ended without pushing (no-op, verify failed, agent `VERDICT: FAIL`,
    /// missing/locked branch, cap exhausted, run failed).
    NotDelivered {
        branch: String,
        reason: String,
        model_text: String,
    },
}

fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Build the GitHub comment body for a code-lane task on an existing PR (#512).
/// Always includes a parseable `VERDICT:` line and scrubs internal details
/// through [`crate::triage::public_comment_body`].
pub fn code_pr_comment_body(task_key: &str, ending: &CodeEnding) -> String {
    let branch = match ending {
        CodeEnding::Delivered { branch, .. }
        | CodeEnding::PushRefused { branch, .. }
        | CodeEnding::NotDelivered { branch, .. } => branch.trim(),
    };
    let head = if branch.is_empty() {
        format!("{CODE_COMMENT_PREFIX}{task_key}):")
    } else {
        format!(
            "{CODE_COMMENT_PREFIX}{task_key}, branch `{}`):",
            branch.replace('`', "")
        )
    };
    let (verdict_line, status_note, model_text) = match ending {
        CodeEnding::Delivered {
            branch,
            head_sha,
            model_text,
        } => {
            let verdict_line = match crate::lane_verdict::parse(model_text) {
                Some((_, line)) => line,
                None => "VERDICT: NOT PROVEN — agent output included no VERDICT line".into(),
            };
            let note = match head_sha.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(sha) => format!(
                    "Pushed fast-forward to `{}` (`{}`). No new pull request was opened.",
                    branch.trim().replace('`', ""),
                    short_rev(sha)
                ),
                None => format!(
                    "Updated `{}`. No new pull request was opened.",
                    branch.trim().replace('`', "")
                ),
            };
            (verdict_line, note, model_text.as_str())
        }
        CodeEnding::PushRefused {
            branch,
            reason,
            model_text,
        } => {
            let why_line = clip(&one_line(reason), 160);
            let verdict_line = if why_line.is_empty() {
                "VERDICT: NOT PROVEN — push refused".into()
            } else {
                format!("VERDICT: NOT PROVEN — push refused: {why_line}")
            };
            let target_desc = if branch.trim().is_empty() {
                "the pull request head branch".to_string()
            } else {
                format!("`{}`", branch.trim().replace('`', ""))
            };
            let note = format!(
                "Could not push to {target_desc}: {}\n\natr did not force-push and did not open a duplicate pull request.",
                reason.trim()
            );
            (verdict_line, note, model_text.as_str())
        }
        CodeEnding::NotDelivered {
            branch,
            reason,
            model_text,
        } => {
            let why_line = clip(&one_line(reason), 160);
            let verdict_line = match crate::lane_verdict::parse(model_text) {
                Some((v, line)) if v != crate::lane_verdict::Verdict::Pass => line,
                _ => {
                    if why_line.is_empty() {
                        "VERDICT: NOT PROVEN — nothing was delivered".into()
                    } else {
                        format!("VERDICT: NOT PROVEN — {why_line}")
                    }
                }
            };
            let target_desc = if branch.trim().is_empty() {
                String::new()
            } else {
                format!(" to `{}`", branch.trim().replace('`', ""))
            };
            let note = format!(
                "Nothing was pushed{target_desc}: {}\n\natr did not open a duplicate pull request.",
                reason.trim()
            );
            (verdict_line, note, model_text.as_str())
        }
    };
    let notes =
        crate::public_text::scrub(&crate::triage::sanitize_comment_max(model_text, usize::MAX));
    // Strip any agent VERDICT lines from the quoted summary so the comment
    // carries exactly one authoritative VERDICT line (never a stale PASS
    // underneath a push refusal or delivery failure).
    let notes: String = notes
        .lines()
        .filter(|l| crate::lane_verdict::parse(l).is_none())
        .collect::<Vec<_>>()
        .join("\n");
    let notes = notes.trim();
    let mut body = format!("{head}\n\n{status_note}");
    if !notes.is_empty() {
        body.push_str("\n\n");
        body.push_str(&clip(notes, 2500));
    }
    body.push_str("\n\n");
    body.push_str(&verdict_line);
    crate::triage::public_comment_body(&body, crate::triage::GITHUB_COMMENT_MAX_CHARS)
}

/// Post a code-lane verdict comment on an existing pull request when `key`
/// targets one (#512). No-op for plain issues, CLI tasks, shadow runs, or dry
/// runs. A posting error is logged and never fails the scheduler.
pub fn maybe_post_code_pr_comment(
    config: &ConfigHandle,
    db: &Db,
    cfg: &crate::config::Config,
    key: &str,
    ending: &CodeEnding,
) {
    if cfg.dry_run {
        return;
    }
    let Some(target) = crate::target_branch::get(db, key).filter(|t| t.is_existing_pr()) else {
        return;
    };
    let Some(pr_number) = target.pr_number else {
        return;
    };
    let Some(task) = db.get_task(key).ok().flatten() else {
        return;
    };
    if task.shadow {
        return;
    }
    let body = code_pr_comment_body(&task.key, ending);
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .unwrap_or_else(|_| PathBuf::from(&cfg.github.cli));
    let repo = cfg
        .repo_for_task(&task)
        .map(|e| e.github)
        .filter(|g| !g.is_empty());
    if let Err(e) = crate::triage::post_comment_max_for(
        &gh,
        cfg,
        Some(&config.path),
        repo.as_deref(),
        pr_number,
        "issue",
        &body,
        crate::triage::GITHUB_COMMENT_MAX_CHARS,
    ) {
        tracing::warn!(task = %task.key, pr = pr_number, "code lane PR comment: {e:#}");
    } else {
        tracing::info!(task = %task.key, pr = pr_number, "code lane PR verdict comment posted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use crate::config::load_config;
    use std::sync::Arc;

    struct Env {
        dir: tempfile::TempDir,
        shared: Arc<Shared>,
        repo: PathBuf,
        gh_log: PathBuf,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let repo = d.join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let gh_log = d.join("gh.log");
        let gh = d.join("gh");
        crate::test_exec::write_exec(&gh, format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncase \"$*\" in *--body-file*) cat >> '{}';; esac\necho '---' >> '{}'\nif [ \"$1\" = pr ]; then echo 'https://github.com/o/r/pull/77'; fi\nexit 0\n",
                gh_log.display(),
                gh_log.display(),
                gh_log.display()
            ));
        std::fs::write(d.join("p.md"), "p\n").unwrap();
        let cfg_path = d.join("config.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{d}/s.db"
worktree_root = "{d}/wt"
repo_path = "{repo}"
system_prompt_file = "{d}/p.md"
display_timezone = "UTC"
[github]
cli = "{gh}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                d = d.display(),
                repo = repo.display(),
                gh = gh.display()
            ),
        )
        .unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        let shared = Shared::from_config(cfg_path, cfg).unwrap();
        Env {
            dir,
            shared,
            repo,
            gh_log,
        }
    }

    /// A task whose worktree is the sample repo with one edited file and a
    /// finished run that said `text`.
    fn task(e: &Env, key: &str, out: &str, spec: &str, source: &str, text: &str) {
        let db = &e.shared.db;
        db.upsert_task_spec(
            key,
            &e.repo.display().to_string(),
            Some(5),
            Some("git"),
            Some(out),
            Some(spec),
            Some(source),
        )
        .unwrap();
        db.set_worktree(key, &e.repo.display().to_string()).unwrap();
        db.set_task_title(key, "Fix the thing").unwrap();
        std::fs::write(e.repo.join("README.md"), "test repo\nedited\n").unwrap();
        let run = db.start_run(key, "claude", "m").unwrap();
        db.insert_event(
            run,
            "result",
            &json!({"type":"result","subtype":"success","result": text}).to_string(),
        )
        .unwrap();
        db.finish_run(run, "success", Some(0)).unwrap();
    }

    fn gh_calls(e: &Env) -> String {
        std::fs::read_to_string(&e.gh_log).unwrap_or_default()
    }

    /// A repo whose `git status` hangs (the index monitor hook sleeps), and
    /// a limit short enough to hit in a test: git "does not answer".
    fn hung_status_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t@example.com"],
            &["config", "user.name", "t"],
            &["commit", "-q", "--allow-empty", "-m", "init"],
            &["config", "core.fsmonitor", "sleep 20 #"],
        ] {
            assert!(Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(repo.join("edit.txt"), "x\n").unwrap();
        (dir, repo)
    }

    const SHORT: std::time::Duration = std::time::Duration::from_millis(400);

    #[test]
    fn a_timed_out_status_is_an_error_not_clean_and_not_a_no_op() {
        let e = env();
        task(&e, "o-hang", "pr", "", "cli", "done");
        assert!(Command::new("git")
            .args(["config", "core.fsmonitor", "sleep 20 #"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        let t = e.shared.db.get_task("o-hang").unwrap().unwrap();
        let cfg = e.shared.config.snapshot();
        let repo = e.repo.clone();
        crate::util::with_git_timeout(SHORT, || {
            let err = has_uncommitted(&repo).unwrap_err();
            assert!(format!("{err:#}").contains("timed out"), "{err:#}");
            assert!(worktree_unchanged(&repo, "main").is_err());
            assert!(check_only_uncommitted_paths_ignoring(&repo, &[]).is_err());
            // The run is not reported as a no-op, nor the tree as clean.
            assert_eq!(noop_reason(&cfg, &t, "done"), None);
            // And the commit is not skipped as "nothing to commit".
            let err = commit_pending(&repo, &t).unwrap_err();
            assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        });
    }

    #[test]
    fn a_check_only_tree_that_could_not_be_read_is_not_checked() {
        let (_dir, repo) = hung_status_repo();
        let changes = crate::util::with_git_timeout(SHORT, || check_only_changes(&repo, "main"));
        assert!(!changes.is_empty(), "{changes:?}");
        assert!(changes.unreadable.is_some());
        assert!(changes.summary().contains("could not read the worktree"));
        let baseline = CheckOnlyBaseline {
            start_rev: "main".into(),
            ..Default::default()
        };
        let with_baseline = crate::util::with_git_timeout(SHORT, || {
            check_only_changes_with_baseline(&repo, &baseline, &[])
        });
        assert!(!with_baseline.is_empty());
        // A readable, unchanged tree is still empty.
        let (_dir2, clean) = hung_status_repo();
        assert!(Command::new("git")
            .args(["config", "--unset", "core.fsmonitor"])
            .current_dir(&clean)
            .status()
            .unwrap()
            .success());
        std::fs::remove_file(clean.join("edit.txt")).unwrap();
        assert!(check_only_changes(&clean, "main").is_empty());
    }

    #[test]
    fn an_unreadable_commit_count_is_an_error_not_zero() {
        let dir = tempfile::tempdir().unwrap();
        // Not a repository (and a base that is no ref): git cannot say.
        assert!(commits_ahead(dir.path(), "main").is_err());
        assert!(has_uncommitted(dir.path()).is_err());
        assert!(worktree_unchanged(dir.path(), "main").is_err());
        let changes = check_only_changes(dir.path(), "main");
        assert!(!changes.is_empty(), "{changes:?}");
        assert!(check_only_commits_ahead(dir.path(), "main").is_err());
        let baseline = CheckOnlyBaseline::default();
        assert!(check_only_commits_ahead_with_baseline(dir.path(), &baseline).is_err());
        // A repository where the count is readable still says 0.
        let (_d, repo) = hung_status_repo();
        assert_eq!(commits_ahead(&repo, "main").unwrap(), 0);
    }

    #[test]
    fn assistant_telegram_reply_not_reposted_as_notification() {
        let e = env();
        e.shared.config.write().telegram.enabled = true;
        let payload = json!({"text": "UNIQ-ASSISTANT-`x`"});
        task(&e, "tg12345", "reply", "", "telegram", "hi");
        let at = e.shared.db.get_task("tg12345").unwrap().unwrap();
        deliver_reply(&e.shared, &at, SourceKind::Telegram, &payload).unwrap();
        assert!(!crate::telegram::pending_notify_lines()
            .iter()
            .any(|l| l.contains("UNIQ-ASSISTANT")));
        task(&e, "o-tg", "reply", "", "telegram", "hi");
        let ot = e.shared.db.get_task("o-tg").unwrap().unwrap();
        let payload = json!({"text": "UNIQ-OTHER"});
        deliver_reply(&e.shared, &ot, SourceKind::Telegram, &payload).unwrap();
        assert!(crate::telegram::pending_notify_lines()
            .iter()
            .any(|l| l.contains("UNIQ-OTHER")));
    }

    #[test]
    fn capture_stores_text_and_diff() {
        let e = env();
        task(&e, "o-cap", "text", "", "cli", "ALL DONE");
        let v = capture(&e.shared.config, &e.shared.db, "o-cap").unwrap();
        assert_eq!(v["key"], "o-cap");
        assert!(v["text"].as_str().unwrap().contains("ALL DONE"), "{v}");
        assert!(v["diff"].as_str().unwrap().contains("+edited"), "{v}");
        let t = e.shared.db.get_task("o-cap").unwrap().unwrap();
        assert!(t.result_diff.contains("+edited"));
        assert!(capture(&e.shared.config, &e.shared.db, "missing").is_err());
        // Text output delivers nothing anywhere.
        finalize(&e.shared, "o-cap").unwrap();
        assert!(gh_calls(&e).is_empty());
    }

    #[test]
    fn patch_output_writes_diff_file() {
        let e = env();
        let out = e.dir.path().join("patches");
        task(
            &e,
            "o-patch",
            "patch",
            &format!("{}/", out.display()),
            "cli",
            "x",
        );
        finalize(&e.shared, "o-patch").unwrap();
        let patch = std::fs::read_to_string(out.join("o-patch.patch")).unwrap();
        assert!(patch.contains("+edited"), "{patch}");
    }

    #[test]
    fn patch_output_needs_git_workspace() {
        let t = Task {
            key: "p".into(),
            ..Task::default()
        };
        let err = write_patch(&t, WorkspaceKind::None, &json!({"diff": ""})).unwrap_err();
        assert!(err.to_string().contains("git workspace"));
    }

    #[test]
    fn pr_output_commits_then_opens_pr_with_description() {
        let e = env();
        task(&e, "o-pr", "pr", "", "cli", "summary body");
        e.shared
            .db
            .enqueue_message("o-pr", "# Fix the thing\n\nslugify doubles dashes", "cli")
            .unwrap();
        // The task branch, as atr's worktree would be (base is `main`).
        assert!(Command::new("git")
            .args(["checkout", "-q", "-b", "atr/o-pr"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(has_uncommitted(&e.repo).unwrap());
        finalize(&e.shared, "o-pr").unwrap();
        // atr committed the model's uncommitted edit itself.
        assert!(!has_uncommitted(&e.repo).unwrap());
        assert_eq!(commits_ahead(&e.repo, "main").unwrap(), 1);
        let calls = gh_calls(&e);
        assert!(
            calls.starts_with("pr\ncreate\n--title\nFix the thing\n--body-file\n-\n--base\nmain\n--head\natr/o-pr\n"),
            "{calls}"
        );
        // The description came in on stdin and is never empty.
        assert!(calls.contains("## Summary\nFix the thing"), "{calls}");
        assert!(calls.contains("> slugify doubles dashes"), "{calls}");
        assert!(calls.contains("## Changes"), "{calls}");
        assert!(calls.contains("README.md"), "{calls}");
        assert!(calls.contains("## Agent notes\nsummary body"), "{calls}");
        let t = e.shared.db.get_task("o-pr").unwrap().unwrap();
        assert_eq!(t.result_pr_url, "https://github.com/o/r/pull/77");
    }

    #[test]
    fn github_coding_task_with_pr_output_opens_a_pr_not_idle_reply() {
        // #183: GitHub intake used to hardcode `reply`, which posts nothing
        // for a GitHub source, so a green coding run went idle with its diff
        // dirty in the worktree. With `pr` output it is delivered.
        let e = env();
        task(&e, "gh-reply", "reply", "", "github", "done");
        finalize(&e.shared, "gh-reply").unwrap();
        assert!(gh_calls(&e).is_empty(), "reply on GitHub posts nothing");
        assert!(
            has_uncommitted(&e.repo).unwrap(),
            "reply leaves the diff dirty"
        );

        let out = crate::github::intake_output_kind(&e.shared.config.read(), &["atr:code"], None);
        assert_eq!(out, "pr");
        task(&e, "gh-code", out, "", "github", "summary body");
        assert!(Command::new("git")
            .args(["checkout", "-q", "-b", "atr/gh-code"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        finalize(&e.shared, "gh-code").unwrap();
        assert!(!has_uncommitted(&e.repo).unwrap());
        assert_eq!(commits_ahead(&e.repo, "main").unwrap(), 1);
        let calls = gh_calls(&e);
        assert!(calls.starts_with("pr\ncreate\n"), "{calls}");
        let t = e.shared.db.get_task("gh-code").unwrap().unwrap();
        assert_eq!(t.result_pr_url, "https://github.com/o/r/pull/77");
    }

    fn git_ok(e: &Env, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(&e.repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn gap(e: &Env, key: &str) -> Option<String> {
        let cfg = e.shared.config.snapshot();
        let t = e.shared.db.get_task(key).unwrap().unwrap();
        delivery_gap(&cfg, &t)
    }

    // #299: a green run is "passed" only when a pushed commit or a pull
    // request exists for the task's branch.
    #[test]
    fn delivery_gap_names_uncommitted_edits_and_ends_with_the_pull_request() {
        let e = env();
        // A pull request is opened from a pushed branch: origin takes it.
        let remote = e.dir.path().join("remote.git");
        git_ok(&e, &["init", "-q", "--bare", &remote.display().to_string()]);
        git_ok(
            &e,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        task(&e, "g-pr", "pr", "", "github", "done");
        git_ok(&e, &["checkout", "-q", "-b", "atr/g-pr"]);
        // The state of #299: a green run, the edit still uncommitted.
        assert_eq!(
            gap(&e, "g-pr").as_deref(),
            Some("1 uncommitted file in the worktree")
        );
        finalize(&e.shared, "g-pr").unwrap();
        assert_eq!(
            gap(&e, "g-pr"),
            None,
            "committed, and a pull request is open"
        );
        // A later edit that was never committed is a gap again, pull request
        // or not.
        std::fs::write(e.repo.join("NEW.md"), "more\n").unwrap();
        assert_eq!(
            gap(&e, "g-pr").as_deref(),
            Some("1 uncommitted file in the worktree")
        );
        let t = e.shared.db.get_task("g-pr").unwrap().unwrap();
        let report = undelivered_report(&t, &gap(&e, "g-pr").unwrap(), None, "all done");
        assert_eq!(
            report.lines().next(),
            Some("passed with nothing delivered: 1 uncommitted file in the worktree")
        );
        assert!(report.contains("The worktree is kept: "), "{report}");
        assert!(report.contains("Last model text: all done"), "{report}");
        // A commit origin does not have is a gap too, pull request or not.
        std::fs::remove_file(e.repo.join("NEW.md")).unwrap();
        git_ok(&e, &["commit", "-q", "--allow-empty", "-m", "later turn"]);
        assert_eq!(gap(&e, "g-pr").as_deref(), Some("1 unpushed commit"));
    }

    #[test]
    fn delivery_gap_wants_a_pushed_commit_when_there_is_no_pull_request() {
        let e = env();
        let remote = e.dir.path().join("remote.git");
        git_ok(&e, &["init", "-q", "--bare", &remote.display().to_string()]);
        task(&e, "g-br", "branch", "", "github", "done");
        git_ok(&e, &["checkout", "-q", "-b", "atr/g-br"]);
        assert_eq!(
            gap(&e, "g-br").as_deref(),
            Some("1 uncommitted file in the worktree")
        );
        // Nothing takes the push: the commit exists on this machine only,
        // and delivery says why.
        let err = format!("{:#}", finalize(&e.shared, "g-br").unwrap_err());
        assert!(err.starts_with("git push to origin failed: "), "{err}");
        assert_eq!(gap(&e, "g-br").as_deref(), Some("1 unpushed commit"));
        // With a remote the same delivery pushes it.
        git_ok(
            &e,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        finalize(&e.shared, "g-br").unwrap();
        assert_eq!(gap(&e, "g-br"), None, "the commit is on the remote");

        // A `pr` task with a pushed commit and no pull request is delivered
        // too (the agent may have opened the pull request itself); with no
        // commit at all it is not.
        e.shared
            .db
            .upsert_task_spec("g-br", "", None, None, Some("pr"), None, None)
            .unwrap();
        assert_eq!(gap(&e, "g-br"), None);
        git_ok(&e, &["checkout", "-q", "-b", "atr/g-none", "main"]);
        assert_eq!(
            gap(&e, "g-br").as_deref(),
            Some("no commit past main and no pull request")
        );
    }

    #[test]
    fn delivery_gap_is_only_for_pr_and_branch_worker_tasks() {
        let e = env();
        for (key, out) in [
            ("g-reply", "reply"),
            ("g-text", "text"),
            ("g-patch", "patch"),
        ] {
            task(&e, key, out, "", "github", "done");
            assert_eq!(gap(&e, key), None, "{out} has no delivery to check");
        }
        task(&e, "g-check", "pr", "", "github", "done");
        assert!(gap(&e, "g-check").is_some());
        e.shared.db.set_check_only("g-check", true).unwrap();
        assert_eq!(gap(&e, "g-check"), None, "check-only changes nothing");
        task(&e, "g-shadow", "pr", "", "github", "done");
        e.shared.db.mark_shadow("g-shadow").unwrap();
        assert_eq!(gap(&e, "g-shadow"), None, "a shadow run delivers nothing");
        task(&e, "g-arm", "pr", "", "github", "done");
        e.shared
            .db
            .set_task_role("g-arm", crate::compare::ARM_ROLE)
            .unwrap();
        assert_eq!(gap(&e, "g-arm"), None, "compare settles its own arms");
        // No worktree and no pull request: nothing can have been delivered.
        let t = Task {
            key: "g-none".into(),
            output_kind: "pr".into(),
            ..Task::default()
        };
        let cfg = e.shared.config.snapshot();
        assert_eq!(
            delivery_gap(&cfg, &t).as_deref(),
            Some("no git worktree and no pull request")
        );
        let t = Task {
            result_pr_url: "https://github.com/o/r/pull/1".into(),
            ..t
        };
        assert_eq!(delivery_gap(&cfg, &t), None);
    }

    #[test]
    fn pr_output_with_nothing_to_deliver_opens_no_pr() {
        let e = env();
        task(&e, "o-pr0", "pr", "", "cli", "I already did it");
        assert!(Command::new("git")
            .args(["checkout", "-q", "-f", "-b", "atr/o-pr0"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["checkout", "-q", "--", "."])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        let t = e.shared.db.get_task("o-pr0").unwrap().unwrap();
        let cfg = e.shared.config.snapshot();
        let why = noop_reason(&cfg, &t, "I already did it").unwrap();
        assert!(why.contains("no file changes"), "{why}");
        let err = format!("{:#}", finalize(&e.shared, "o-pr0").unwrap_err());
        assert!(err.contains("nothing to open a PR for"), "{err}");
        assert!(gh_calls(&e).is_empty());
    }

    #[test]
    fn pr_body_is_never_empty() {
        let t = Task {
            key: "k1".into(),
            ..Task::default()
        };
        let b = pr_body(&t, "", "", "");
        assert!(b.contains("## Summary\nk1"), "{b}");
        assert!(b.contains("(the agent left no summary)"), "{b}");
        let leak = pr_body(
            &t,
            "",
            "",
            "done <function=shell><parameter=command>ls</parameter></function>",
        );
        assert!(!leak.contains("<function="), "{leak}");
    }

    #[test]
    fn noop_reasons_by_output_kind() {
        let e = env();
        let cfg = e.shared.config.snapshot();
        let mut t = Task {
            key: "n1".into(),
            output_kind: "issue_comment".into(),
            ..Task::default()
        };
        assert!(noop_reason(&cfg, &t, "an answer").is_none());
        let why = noop_reason(
            &cfg,
            &t,
            "<function=shell><parameter=command>gh issue view 3</parameter></function></tool_call>",
        )
        .unwrap();
        assert!(why.contains("tool call as plain text"), "{why}");
        t.output_kind = "triage".into();
        t.output_spec = crate::triage::format_spec("o/r", 3, &["bug".to_string()]);
        assert!(noop_reason(&cfg, &t, "{\"label\":\"bug\",\"comment\":\"real\"}").is_none());
        assert!(noop_reason(&cfg, &t, "I think it is a bug").is_some());
        let r = noop_report(&t, "no usable triage suggestion", "I think");
        assert!(
            r.starts_with("NO-OP n1: no usable triage suggestion. Nothing was delivered."),
            "{r}"
        );
        let check = check_only_modified_report(
            &CheckOnlyChanges {
                paths: vec!["README.md".into(), "src/lib.rs".into()],
                commits_ahead: 2,
                start_rev: "0123456789abcdef".into(),
                ..Default::default()
            },
            "looks fine",
        );
        assert!(
            check.starts_with(
                "check-only task modified files: README.md, src/lib.rs; 2 commits ahead of 01234567"
            ),
            "{check}"
        );
        assert!(check.contains("looks fine"), "{check}");
        let empty = check_only_modified_report(&CheckOnlyChanges::default(), "looks fine");
        assert!(
            empty.starts_with("check-only task modified files\nLast model text:"),
            "{empty}"
        );
    }

    #[test]
    fn triage_approve_posts_label_and_sanitized_comment_via_stdin() {
        let e = env();
        e.shared
            .config
            .write()
            .repos
            .push(crate::config::RepoEntry {
                name: "r".into(),
                path: e.repo.clone(),
                github: "o/r".into(),
                label: "for:atr".into(),
                enabled: true,
                branch_prefix: String::new(),
                base: "main".into(),
                system_prompt_file: PathBuf::new(),
                max_parallel: 1,
                lessons: None,
                notify_agent: String::new(),
                owner: String::new(),
                pr_watch: None,
                shorthand: false,
            });
        let cfg = e.shared.config.snapshot();
        let spec = crate::triage::format_spec("o/r", 6, &["duplicate".to_string()]);
        let text = "{\"label\":\"duplicate\",\"duplicate_of\":1,\"comment\":\"Same as #1.\\u001b[31m $(rm -rf ~) `x`\"}";
        crate::triage::record(&cfg, "t-6", &spec, text, "local").unwrap();
        assert!(gh_calls(&e).is_empty(), "record must post nothing");
        let s = crate::triage::approve(
            &cfg,
            "t-6",
            &crate::triage::ApproveOpts {
                label: None,
                comment: None,
                no_comment: false,
            },
        )
        .unwrap();
        assert_eq!(s.status, "approved");
        let calls = gh_calls(&e);
        assert!(
            calls.starts_with("issue\nedit\n6\n--repo\no/r\n--add-label\nduplicate\n---\n"),
            "{calls}"
        );
        assert!(
            calls.contains("issue\ncomment\n6\n--repo\no/r\n--body-file\n-\n"),
            "{calls}"
        );
        // Shell metacharacters arrive as inert text on stdin; escapes are gone.
        assert!(calls.contains("Same as #1."), "{calls}");
        assert!(!calls.contains('\u{1b}'), "{calls}");
        // Approving twice is refused.
        assert!(crate::triage::approve(
            &cfg,
            "t-6",
            &crate::triage::ApproveOpts {
                label: None,
                comment: None,
                no_comment: false
            },
        )
        .is_err());
    }

    #[test]
    fn triage_output_records_locally_and_posts_nothing() {
        let e = env();
        let spec =
            crate::triage::format_spec("o/r", 5, &["bug".to_string(), "duplicate".to_string()]);
        task(
            &e,
            "o-tri",
            "triage",
            &spec,
            "cli",
            "```json\n{\"label\":\"bug\",\"comment\":\"Reproduces on main.\"}\n```",
        );
        finalize(&e.shared, "o-tri").unwrap();
        assert!(gh_calls(&e).is_empty(), "triage must not post");
        let cfg = e.shared.config.snapshot();
        let s = crate::triage::load(&crate::triage::store_dir(&cfg), "o-tri").unwrap();
        assert_eq!(s.status, "pending");
        assert_eq!(s.label, "bug");
        assert_eq!((s.repo.as_str(), s.issue), ("o/r", 5));
    }

    #[test]
    fn issue_comment_output_comments_on_issue() {
        let e = env();
        task(&e, "o-ic", "issue_comment", "", "cli", "the answer");
        finalize(&e.shared, "o-ic").unwrap();
        let calls = gh_calls(&e);
        assert!(
            calls.starts_with("issue\ncomment\n5\n--body-file\n-\n"),
            "{calls}"
        );
        assert!(calls.contains("the answer"), "{calls}");
    }

    #[test]
    fn issue_comment_output_is_not_cut_to_the_triage_cap() {
        let e = env();
        let long = format!(
            "{}\nEND-OF-LONG-ANSWER",
            "step ".repeat(crate::triage::MAX_COMMENT_CHARS)
        );
        task(&e, "o-ic-long", "issue_comment", "", "cli", "x");
        let t = e.shared.db.get_task("o-ic-long").unwrap().unwrap();
        issue_comment(&e.shared.config, &t, &json!({ "text": long })).unwrap();
        let calls = gh_calls(&e);
        assert!(
            calls.contains("END-OF-LONG-ANSWER"),
            "comment was truncated"
        );
    }

    /// A review lane task (#356) in `e`'s repo, which now has a GitHub slug,
    /// with a gh that answers the comment list from `comments.json`, written
    /// by `comments` from the sample repo's head.
    fn review_env(comments: impl Fn(&str) -> String) -> (Env, String) {
        let e = env();
        let d = e.dir.path();
        let sha = crate::worktree::resolve_commit(&e.repo, "HEAD").unwrap();
        std::fs::write(d.join("comments.json"), comments(&sha)).unwrap();
        crate::test_exec::write_exec(
            d.join("gh"),
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{log}'\ncase \"$*\" in *--body-file*|*--input*) cat >> '{log}';; esac\necho '---' >> '{log}'\ncase \"$*\" in *comments\\ --paginate*) cat '{c}';; 'api user --jq .login') echo atr-bot;; *PATCH*) [ -e '{pf}' ] && {{ echo 'HTTP 403' >&2; exit 1; }};; esac\nexit 0\n",
                log = e.gh_log.display(),
                c = d.join("comments.json").display(),
                pf = d.join("patch-fails").display()
            ),
        );
        {
            let mut cfg = e.shared.config.write();
            let mut repo = cfg.shorthand_repo();
            repo.name = "acme".into();
            repo.path = e.repo.clone();
            repo.github = "o/r".into();
            repo.shorthand = false;
            cfg.repos = vec![repo];
        }
        let key = "acme-5-review-cli";
        task(
            &e,
            key,
            "text",
            "",
            "github",
            "Checked.\nVERDICT: CHANGES\nsrc/a.rs:3 off by one",
        );
        e.shared
            .db
            .set_task_labels(key, "atr:review-cli,atr:m1:review-cli")
            .unwrap();
        (e, sha)
    }

    #[test]
    fn a_review_lane_posts_one_verdict_comment_for_its_head() {
        let (e, sha) = review_env(|_| "[]".into());
        finalize(&e.shared, "acme-5-review-cli").unwrap();
        let calls = gh_calls(&e);
        assert!(
            calls.contains("api\nrepos/o/r/issues/5/comments\n--paginate"),
            "{calls}"
        );
        assert!(calls.contains("issue\ncomment\n5\n--repo\no/r"), "{calls}");
        assert!(
            calls.contains(&format!(
                "atr review (cli) {sha}: CHANGES\n\nsrc/a.rs:3 off by one"
            )),
            "{calls}"
        );
        assert!(!calls.contains("PATCH"), "{calls}");
    }

    #[test]
    fn a_review_lane_rerun_on_the_same_head_edits_its_comment() {
        let (e, _) = review_env(|sha| {
            format!(
                r#"[[{{"id":39,"body":"atr review (cli) {sha}: PASS\n\nplanted","user":{{"login":"mallory"}}}},{{"id":40,"body":"atr review (cli) 0000000: PASS","user":{{"login":"atr-bot"}}}},{{"id":41,"body":"atr review (cli) {sha}: PASS\n\nNo findings.","user":{{"login":"atr-bot"}}}}]]"#
            )
        });
        finalize(&e.shared, "acme-5-review-cli").unwrap();
        let calls = gh_calls(&e);
        assert!(
            calls.contains("api\n-X\nPATCH\nrepos/o/r/issues/comments/41"),
            "{calls}"
        );
        assert!(
            !calls.contains("comments/39"),
            "not someone else's: {calls}"
        );
        assert!(
            !calls.contains("issue\ncomment"),
            "no second comment: {calls}"
        );
        assert!(calls.contains(": CHANGES"), "{calls}");
    }

    /// #357 security review: an edit GitHub refuses is not a delivered
    /// verdict; the verdict is posted as a new comment instead.
    #[test]
    fn a_review_lane_whose_edit_fails_posts_a_new_comment() {
        let (e, sha) = review_env(|sha| {
            format!(
                r#"[[{{"id":41,"body":"atr review (cli) {sha}: PASS","user":{{"login":"atr-bot"}}}}]]"#
            )
        });
        std::fs::write(e.dir.path().join("patch-fails"), "").unwrap();
        finalize(&e.shared, "acme-5-review-cli").unwrap();
        let calls = gh_calls(&e);
        assert!(
            calls.contains("PATCH\nrepos/o/r/issues/comments/41"),
            "{calls}"
        );
        assert!(calls.contains("issue\ncomment\n5\n--repo\no/r"), "{calls}");
        assert!(
            calls.contains(&format!("atr review (cli) {sha}: CHANGES")),
            "{calls}"
        );
    }

    /// Review on #357: after a failed edit sent the verdict as a new
    /// comment, the next finalize on the same head edits that newer comment
    /// and posts nothing, so failing edits never pile up comments.
    #[test]
    fn a_second_finalize_after_a_failed_edit_edits_the_newer_comment() {
        let (e, sha) = review_env(|sha| {
            format!(
                r#"[[{{"id":41,"body":"atr review (cli) {sha}: PASS","user":{{"login":"atr-bot"}}}}]]"#
            )
        });
        let d = e.dir.path().to_path_buf();
        std::fs::write(d.join("patch-fails"), "").unwrap();
        finalize(&e.shared, "acme-5-review-cli").unwrap();
        assert!(gh_calls(&e).contains("issue\ncomment\n5"), "the fallback");
        // GitHub now lists the fallback too, and edits work again.
        std::fs::write(
            d.join("comments.json"),
            format!(
                r#"[[{{"id":41,"body":"atr review (cli) {sha}: PASS","user":{{"login":"atr-bot"}}}},{{"id":57,"body":"atr review (cli) {sha}: CHANGES","user":{{"login":"atr-bot"}}}}]]"#
            ),
        )
        .unwrap();
        std::fs::remove_file(d.join("patch-fails")).unwrap();
        std::fs::write(&e.gh_log, "").unwrap();
        finalize(&e.shared, "acme-5-review-cli").unwrap();
        let calls = gh_calls(&e);
        assert!(
            calls.contains("PATCH\nrepos/o/r/issues/comments/57"),
            "{calls}"
        );
        assert!(!calls.contains("comments/41"), "{calls}");
        assert!(
            !calls.contains("issue\ncomment"),
            "no third comment: {calls}"
        );
    }

    #[test]
    fn a_finished_lane_records_its_verdict_for_the_hub() {
        let e = env();
        let sha = crate::worktree::resolve_commit(&e.repo, "HEAD").unwrap();
        task(
            &e,
            "acme-5-ios",
            "reply",
            "",
            "github",
            "loops done\nFLAKY 3/5",
        );
        crate::worktree::record_proof_start(&e.repo, "acme-5-ios", &sha).unwrap();
        finalize(&e.shared, "acme-5-ios").unwrap();
        let all = crate::lane_result::all(&e.shared.db);
        let v = &all["acme-5-ios"];
        assert_eq!(v["lane"], "ios");
        assert_eq!(v["sha"], sha.as_str());
        assert_eq!(v["verdict"], "FLAKY");
        assert_eq!((v["passes"].as_u64(), v["of"].as_u64()), (Some(3), Some(5)));
        // A review lane records PASS / CHANGES on the commit it reviewed.
        let (e, sha) = review_env(|_| "[]".into());
        finalize(&e.shared, "acme-5-review-cli").unwrap();
        let all = crate::lane_result::all(&e.shared.db);
        let v = &all["acme-5-review-cli"];
        assert_eq!(
            (v["lane"].as_str(), v["verdict"].as_str(), v["sha"].as_str()),
            (Some("review-cli"), Some("CHANGES"), Some(sha.as_str()))
        );
    }

    #[test]
    fn a_plain_text_task_posts_nothing() {
        let e = env();
        task(&e, "o-text", "text", "", "cli", "VERDICT: PASS");
        finalize(&e.shared, "o-text").unwrap();
        assert!(gh_calls(&e).is_empty());
    }

    #[test]
    fn issue_comment_without_issue_is_skipped() {
        let e = env();
        let t = Task {
            key: "o-noissue".into(),
            ..Task::default()
        };
        issue_comment(&e.shared.config, &t, &json!({"text": "x"})).unwrap();
        assert!(gh_calls(&e).is_empty());
    }

    #[test]
    fn branch_output_pushes_head_to_origin() {
        let e = env();
        let remote = e.dir.path().join("remote.git");
        let ok = Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap();
        assert!(ok.success());
        Command::new("git")
            .args(["remote", "add", "origin", &remote.display().to_string()])
            .current_dir(&e.repo)
            .status()
            .unwrap();
        task(&e, "o-br", "branch", "", "cli", "x");
        finalize(&e.shared, "o-br").unwrap();
        let out = Command::new("git")
            .args([
                "--git-dir",
                &remote.display().to_string(),
                "branch",
                "--list",
                "main",
            ])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).contains("main"));
        let log = Command::new("git")
            .args(["log", "-1", "--format=%s%n%b"])
            .current_dir(&e.repo)
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&log.stdout);
        assert!(log.contains("Fix the thing"), "{log}");
        assert!(log.contains("atr task o-br"), "{log}");
        let readme = Command::new("git")
            .args([
                "--git-dir",
                &remote.display().to_string(),
                "show",
                "main:README.md",
            ])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&readme.stdout).contains("edited"),
            "pushed commit is missing the worktree edit"
        );
        let n = Command::new("git")
            .args(["rev-list", "--count", "HEAD"])
            .current_dir(&e.repo)
            .output()
            .unwrap();
        let n = String::from_utf8_lossy(&n.stdout).trim().to_string();
        // Already committed and pushed: a second delivery must not add an empty commit.
        let t = e.shared.db.get_task("o-br").unwrap().unwrap();
        push_branch(&e.shared.config, &e.shared.db, &t).unwrap();
        let n2 = Command::new("git")
            .args(["rev-list", "--count", "HEAD"])
            .current_dir(&e.repo)
            .output()
            .unwrap();
        assert_eq!(n, String::from_utf8_lossy(&n2.stdout).trim());
        // No worktree: error, not a panic.
        let t = Task::default();
        assert!(push_branch(&e.shared.config, &e.shared.db, &t).is_err());
    }

    #[test]
    fn branch_output_refuses_push_when_origin_differs_from_expected_head() {
        let e = env();
        let remote = e.dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["remote", "add", "origin", &remote.display().to_string()])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["push", "-q", "-u", "origin", "main"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        let orig_tip = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&e.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        // Make a local edit in the worktree to deliver.
        std::fs::write(e.repo.join("README.md"), "local-fix\n").unwrap();
        task(&e, "o-exp", "branch", "", "cli", "x");
        // Set an expected_head that does NOT match origin/main -> push must be refused.
        crate::target_branch::set(
            &e.shared.db,
            "o-exp",
            &crate::target_branch::Target {
                branch: "main".into(),
                base: String::new(),
                expected_head: "0000000000000000000000000000000000000000".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let t = e.shared.db.get_task("o-exp").unwrap().unwrap();
        let err = push_branch(&e.shared.config, &e.shared.db, &t)
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected"), "{err}");
        // Verify remote main was NOT updated.
        let remote_tip = crate::target_branch::remote_tip(&e.repo, "main").unwrap();
        assert_eq!(remote_tip, orig_tip);

        // Now set expected_head to actual origin/main -> push succeeds.
        crate::target_branch::set(
            &e.shared.db,
            "o-exp",
            &crate::target_branch::Target {
                branch: "main".into(),
                base: String::new(),
                expected_head: orig_tip.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        push_branch(&e.shared.config, &e.shared.db, &t).unwrap();
        let new_tip = crate::target_branch::remote_tip(&e.repo, "main").unwrap();
        assert_ne!(new_tip, orig_tip);
    }

    #[test]
    fn branch_output_fails_when_remote_force_moved_even_with_nothing_to_push() {
        let e = env();
        let remote = e.dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["remote", "add", "origin", &remote.display().to_string()])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["push", "-q", "-u", "origin", "main"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        let expected_tip = String::from_utf8(
            Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&e.repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        // Case 1: agent amends/rewrites history and force-pushes so HEAD == @{upstream}
        // (nothing_to_push is true), yet origin/main is NOT a descendant of expected_tip.
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "--amend",
                "--allow-empty",
                "-m",
                "rewritten history",
            ])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["push", "-q", "--force", "origin", "main"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(
            nothing_to_push(&e.repo),
            "worktree must look up-to-date with upstream"
        );

        task(&e, "o-fp", "branch", "", "cli", "x");
        crate::target_branch::set(
            &e.shared.db,
            "o-fp",
            &crate::target_branch::Target {
                branch: "main".into(),
                base: String::new(),
                expected_head: expected_tip.clone(),
                ..Default::default()
            },
        )
        .unwrap();
        let t = e.shared.db.get_task("o-fp").unwrap().unwrap();
        let err = push_branch(&e.shared.config, &e.shared.db, &t)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a fast-forward descendant"), "{err}");

        // Case 2: local HEAD stays at expected_tip (nothing_to_push is true),
        // while an external force-push replaces origin/main with a non-descendant commit.
        let rewritten_tip = crate::target_branch::remote_tip(&e.repo, "main").unwrap();
        assert_ne!(rewritten_tip, expected_tip);
        assert!(Command::new("git")
            .args(["reset", "--hard", "-q", &expected_tip])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        // Update local tracking ref to expected_tip so nothing_to_push is true,
        // while remote origin/main still points at rewritten_tip (not a descendant).
        assert!(Command::new("git")
            .args(["update-ref", "refs/remotes/origin/main", &expected_tip])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        assert!(nothing_to_push(&e.repo));
        let err = push_branch(&e.shared.config, &e.shared.db, &t)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a fast-forward descendant"), "{err}");
    }

    #[test]
    fn branch_output_clean_tree_does_not_empty_commit() {
        let e = env();
        let remote = e.dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["remote", "add", "origin", &remote.display().to_string()])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        task(&e, "o-clean", "branch", "", "cli", "x");
        // `task` dirties README. Put the tree back to the initial commit.
        std::fs::write(e.repo.join("README.md"), "test repo\n").unwrap();
        assert!(!has_uncommitted(&e.repo).unwrap());
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&e.repo)
            .output()
            .unwrap();
        let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
        finalize(&e.shared, "o-clean").unwrap();
        let head2 = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&e.repo)
            .output()
            .unwrap();
        assert_eq!(head, String::from_utf8_lossy(&head2.stdout).trim());
        let remote_head = Command::new("git")
            .args([
                "--git-dir",
                &remote.display().to_string(),
                "rev-parse",
                "main",
            ])
            .output()
            .unwrap();
        assert_eq!(
            head,
            String::from_utf8_lossy(&remote_head.stdout).trim(),
            "clean tree should push the existing commit, not a new one"
        );
    }

    #[test]
    fn webhook_output_posts_payload() {
        use std::io::{Read, Write};
        let e = env();
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf);
                        if let Some(i) = text.find("\r\n\r\n") {
                            let len = text[..i]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= i + 4 + len {
                                break;
                            }
                        }
                    }
                }
            }
            let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
            String::from_utf8_lossy(&buf).into_owned()
        });
        task(
            &e,
            "o-hook",
            "webhook",
            &format!("http://{addr}/hook"),
            "cli",
            "hooked",
        );
        finalize(&e.shared, "o-hook").unwrap();
        let req = h.join().unwrap();
        assert!(req.starts_with("POST /hook"), "{req}");
        assert!(req.contains("\"key\":\"o-hook\""), "{req}");
        assert!(req.contains("hooked"), "{req}");
        assert!(post_webhook("  ", &json!({})).is_err());
    }

    #[test]
    fn inbox_reply_writes_result_file() {
        let e = env();
        let inbox = e.dir.path().join("inbox");
        task(
            &e,
            "o-inbox",
            "reply",
            &inbox.display().to_string(),
            "inbox",
            "inbox answer",
        );
        finalize(&e.shared, "o-inbox").unwrap();
        let text = std::fs::read_to_string(inbox.join("results/o-inbox.json")).unwrap();
        assert!(text.contains("inbox answer"), "{text}");
    }

    #[test]
    fn shadow_task_delivers_nothing() {
        let e = env();
        task(&e, "o-shadow", "pr", "", "cli", "x");
        e.shared.db.mark_shadow("o-shadow").unwrap();
        finalize(&e.shared, "o-shadow").unwrap();
        assert!(gh_calls(&e).is_empty());
    }

    #[test]
    fn git_diff_is_capped_and_empty_outside_git() {
        let e = env();
        std::fs::write(e.repo.join("README.md"), "y\n".repeat(60_000)).unwrap();
        let d = git_diff(&e.repo);
        assert!(d.ends_with("…truncated…\n"));
        assert!(d.len() < 80_100);
        assert_eq!(git_diff(e.dir.path()), "");
    }

    #[test]
    fn git_diff_says_unavailable_on_timeout_or_git_failure() {
        let (_dir, repo) = hung_status_repo();
        let d = crate::util::with_git_timeout(SHORT, || git_diff(&repo));
        assert_eq!(d, GIT_DIFF_UNAVAILABLE);

        // A git directory whose HEAD cannot be resolved exits non-zero.
        let broken = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(broken.path())
            .status()
            .unwrap()
            .success());
        assert_eq!(git_diff(broken.path()), GIT_DIFF_UNAVAILABLE);
    }

    #[test]
    fn failed_diff_is_not_persisted_retries_live_and_fails_patch_delivery() {
        let e = env();
        let patch_out = e.dir.path().join("out.patch");
        task(
            &e,
            "o-patch",
            "patch",
            &patch_out.to_string_lossy(),
            "cli",
            "done",
        );
        std::fs::write(e.repo.join("README.md"), "live edit\n").unwrap();
        assert!(Command::new("git")
            .args(["config", "core.fsmonitor", "sleep 20 #"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());

        crate::util::with_git_timeout(SHORT, || {
            let payload = capture(&e.shared.config, &e.shared.db, "o-patch").unwrap();
            assert_eq!(payload["diff"], GIT_DIFF_UNAVAILABLE);
            // The placeholder is never persisted in `tasks.result_diff`.
            let stored = e.shared.db.get_task("o-patch").unwrap().unwrap();
            assert!(
                stored.result_diff.is_empty(),
                "must not store sentinel: {:?}",
                stored.result_diff
            );
            // Patch output fails instead of writing the placeholder as a patch.
            let err = finalize(&e.shared, "o-patch").unwrap_err();
            assert!(
                format!("{err:#}").contains("git diff unavailable"),
                "{err:#}"
            );
            assert!(
                !patch_out.exists(),
                "patch file must not be written when diff is unavailable"
            );
        });

        // Once git recovers, `result_payload` reads live and returns the real diff.
        assert!(Command::new("git")
            .args(["config", "--unset", "core.fsmonitor"])
            .current_dir(&e.repo)
            .status()
            .unwrap()
            .success());
        let stored = e.shared.db.get_task("o-patch").unwrap().unwrap();
        let recovered = result_payload(&e.shared.config, &e.shared.db, &stored);
        assert!(
            recovered["diff"]
                .as_str()
                .unwrap_or("")
                .contains("+live edit"),
            "expected live diff after recovery, got: {:?}",
            recovered["diff"]
        );
    }

    #[test]
    fn webhook_closed_port_does_not_hang() {
        let start = std::time::Instant::now();
        post_webhook("http://127.0.0.1:1/hook", &json!({"ok": true})).unwrap();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "webhook POST to a closed port must fail fast"
        );
    }

    #[test]
    fn patch_path_from_dir_or_file() {
        let t = Task {
            key: "demo-1".into(),
            output_spec: "/tmp/patches".into(),
            ..Task::default()
        };
        assert_eq!(patch_path(&t), PathBuf::from("/tmp/patches/demo-1.patch"));
        let t = Task {
            key: "demo-1".into(),
            output_spec: "/tmp/out.patch".into(),
            ..Task::default()
        };
        assert_eq!(patch_path(&t), PathBuf::from("/tmp/out.patch"));
    }
    #[test]
    fn main_checkout_edits_are_detected() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        std::fs::write(repo.join("already-dirty.txt"), "x\n").unwrap();
        let before = main_checkout_snapshot(&repo).unwrap();
        assert!(main_checkout_changes(&before, &before).is_empty());
        std::fs::write(repo.join("README.md"), "edited by the agent\n").unwrap();
        std::fs::write(repo.join("scratch.py"), "print(1)\n").unwrap();
        let after = main_checkout_snapshot(&repo).unwrap();
        let changed = main_checkout_changes(&before, &after);
        assert_eq!(
            changed,
            vec!["README.md".to_string(), "scratch.py".to_string()]
        );
        let task = Task {
            key: "fix-1".into(),
            ..Default::default()
        };
        let r = main_checkout_report(&task, &repo, &changed);
        assert!(
            r.starts_with("BLOCKED fix-1: the agent changed the main checkout"),
            "{r}"
        );
        assert!(r.contains("README.md, scratch.py"), "{r}");
    }

    #[test]
    fn check_only_ignores_untracked_build_artifacts_but_catches_tracked_edits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();

        // Untracked Maestro / Expo / Metro artifacts must not trip check-only.
        for rel in [
            "ios/Podfile.lock",
            "android/app/build/outputs/apk/app.apk",
            ".expo/devices.json",
            ".metro-cache/abc",
            "metro-cache/def",
            ".maestro/tests/run-1/commands.json",
            "maestro-output/flow.log",
            "maestro-report.xml",
            ".metro-health-check123",
            "expo-env.d.ts",
        ] {
            let p = repo.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "artifact\n").unwrap();
        }
        assert!(has_uncommitted(&repo).unwrap());
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "{:?}",
            check_only_changes(&repo, "main")
        );

        // Editing a tracked file is caught and named in the report.
        std::fs::write(repo.join("README.md"), "edited\n").unwrap();
        let c = check_only_changes(&repo, "main");
        assert_eq!(c.paths, vec!["README.md".to_string()]);
        let report = check_only_modified_report(&c, "done");
        assert!(
            report.starts_with("check-only task modified files: README.md"),
            "{report}"
        );

        // Restoring README.md makes the tree clean again for check-only.
        assert!(Command::new("git")
            .args(["checkout", "-q", "--", "README.md"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(check_only_changes(&repo, "main").is_empty());

        // A tracked file inside an artifact dir is still caught when edited.
        std::fs::write(repo.join("ios/App.swift"), "let x = 1\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "-f", "ios/App.swift"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "add tracked ios file",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        std::fs::write(repo.join("ios/App.swift"), "let x = 2\n").unwrap();
        let c = check_only_changes(&repo, "HEAD");
        assert!(
            c.paths.contains(&"ios/App.swift".to_string()),
            "{:?}",
            c.paths
        );

        // An ordinary untracked source file is also caught.
        assert!(Command::new("git")
            .args(["checkout", "-q", "--", "ios/App.swift"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/extra.rs"), "fn f() {}\n").unwrap();
        let c = check_only_changes(&repo, "HEAD");
        assert_eq!(c.paths, vec!["src/extra.rs".to_string()]);
    }

    #[test]
    fn check_only_pr_tip_start_rev_and_detached_fetch_head() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        assert!(Command::new("git")
            .args(["remote", "add", "origin", &remote.display().to_string()])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["push", "-q", "-u", "origin", "main"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());

        // PR commit B on top of main (pushed as refs/pull/405/head).
        assert!(Command::new("git")
            .args(["checkout", "-q", "-b", "pr-405"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        std::fs::write(repo.join("pr.txt"), "pr change\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "pr.txt"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "pr tip",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        let pr_sha = git_out(&repo, &["rev-parse", "HEAD"]).unwrap();
        let pr_sha = pr_sha.trim().to_string();
        assert!(Command::new("git")
            .args(["push", "-q", "origin", "HEAD:refs/pull/405/head"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());

        // Ahead of `main` by 1, but 0 ahead of `start_rev = pr_sha`.
        assert_eq!(commits_ahead(&repo, "main").unwrap(), 1);
        assert!(check_only_changes(&repo, &pr_sha).is_empty());

        // A new commit C on top of pr_sha trips the guard with count + rev.
        std::fs::write(repo.join("extra.txt"), "agent commit\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "extra.txt"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "agent extra",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        let c = check_only_changes(&repo, &pr_sha);
        assert_eq!(c.commits_ahead, 1);
        let report = check_only_modified_report(&c, "");
        assert_eq!(
            report,
            format!(
                "check-only task modified files: 1 commit ahead of {}",
                &pr_sha[..8]
            )
        );

        // Detached checkout of FETCH_HEAD (e.g. PR review checking out pull/405/head)
        // does not trip even when start_rev is `main`.
        assert!(Command::new("git")
            .args(["checkout", "-q", "main"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["fetch", "-q", "origin", "refs/pull/405/head"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["checkout", "-q", "--detach", "FETCH_HEAD"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "{:?}",
            check_only_changes(&repo, "main")
        );

        // A local commit on top of that detached FETCH_HEAD still trips.
        std::fs::write(repo.join("local.txt"), "agent commit\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "local.txt"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "local commit",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        let c = check_only_changes(&repo, "main");
        assert!(c.commits_ahead > 0, "{c:?}");
    }

    #[test]
    fn check_only_ignores_common_ecosystem_artifacts_and_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();

        for rel in [
            "target/debug/app",
            "build/output.bin",
            "dist/bundle.js",
            ".next/cache/webpack/data",
            ".turbo/cache/abc",
            ".vite/deps/chunk.js",
            "coverage/lcov.info",
            "test-results/run-1/trace.zip",
            "playwright-report/index.html",
            "__pycache__/mod.cpython-312.pyc",
            ".pytest_cache/v/cache/lastfailed",
            ".mypy_cache/3.12/app.meta.json",
            ".ruff_cache/0.4.0/data",
            "htmlcov/index.html",
            "pkg.egg-info/PKG-INFO",
            ".build/debug/bin",
            "TestResults.xcresult/Info.plist",
            "cmake-build-debug/Makefile",
            ".DS_Store",
            "subdir/.DS_Store",
            ".coverage",
            ".coverage.host.123",
            ".eslintcache",
            "tsconfig.tsbuildinfo",
            "junit.xml",
            "junit-unit.xml",
            "coverage.out",
            "default.profraw",
            "npm-debug.log.0",
            "helper.pyc",
        ] {
            let p = repo.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "artifact\n").unwrap();
        }
        assert!(has_uncommitted(&repo).unwrap());
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "{:?}",
            check_only_changes(&repo, "main")
        );

        // Materialized task attachments are ignored only by exact file name
        // (never as a directory prefix), and caught when not listed.
        std::fs::write(repo.join("spec.txt"), "attached\n").unwrap();
        assert_eq!(
            check_only_changes(&repo, "main").paths,
            vec!["spec.txt".to_string()]
        );
        assert!(check_only_changes_ignoring(&repo, "main", &["spec.txt".to_string()]).is_empty());
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/extra.rs"), "fn f() {}\n").unwrap();
        assert_eq!(
            check_only_changes_ignoring(
                &repo,
                "main",
                &["spec.txt".to_string(), "src".to_string()]
            )
            .paths,
            vec!["src/extra.rs".to_string()],
            "attachment ignore must be an exact file-name match, not a directory prefix"
        );
        std::fs::remove_file(repo.join("src/extra.rs")).unwrap();

        // Tracked files inside artifact dirs or matching attachment names are still caught.
        std::fs::write(repo.join("dist/tracked.js"), "v1\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "-f", "dist/tracked.js"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "track dist file",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        std::fs::write(repo.join("dist/tracked.js"), "v2\n").unwrap();
        let c = check_only_changes_ignoring(&repo, "HEAD", &["spec.txt".to_string()]);
        assert_eq!(c.paths, vec!["dist/tracked.js".to_string()]);

        // Generic names (`build`, `dist`, `target`, ...) are ignored only at
        // repo root: nested `scripts/build/` or `packages/x/dist/` are caught.
        assert!(Command::new("git")
            .args(["checkout", "-q", "--", "dist/tracked.js"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        for nested in ["scripts/build/helper.sh", "packages/x/dist/new.ts"] {
            let p = repo.join(nested);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "code\n").unwrap();
        }
        let c = check_only_changes_ignoring(&repo, "HEAD", &["spec.txt".to_string()]);
        assert_eq!(
            c.paths,
            vec![
                "packages/x/dist/new.ts".to_string(),
                "scripts/build/helper.sh".to_string()
            ]
        );
    }

    #[test]
    fn check_only_allows_branch_checkout_of_fetched_pr_or_remote_branch() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["remote", "add", "origin", &remote.display().to_string()]);
        run(&["push", "-q", "-u", "origin", "main"]);

        // Push a PR ref (not a remote branch) and a normal remote feature branch.
        run(&["checkout", "-q", "-b", "pr-src"]);
        std::fs::write(repo.join("pr.txt"), "pr\n").unwrap();
        run(&["add", "pr.txt"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "-m",
            "pr commit",
        ]);
        let pr_sha = git_out(&repo, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        run(&["push", "-q", "origin", "HEAD:refs/pull/405/head"]);

        run(&["checkout", "-q", "main"]);
        run(&["checkout", "-q", "-b", "feature-remote"]);
        std::fs::write(repo.join("feat.txt"), "feat\n").unwrap();
        run(&["add", "feat.txt"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "-m",
            "feature commit",
        ]);
        run(&["push", "-q", "-u", "origin", "feature-remote"]);
        run(&["checkout", "-q", "main"]);
        run(&["branch", "-q", "-D", "pr-src", "feature-remote"]);

        // 1. `gh pr checkout 405` style: fetch pull/405/head and checkout a local branch.
        run(&["fetch", "-q", "origin", "refs/pull/405/head"]);
        run(&["checkout", "-q", "-b", "pr-405", "FETCH_HEAD"]);
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "local branch checked out at FETCH_HEAD must not trip: {:?}",
            check_only_changes(&repo, "main")
        );

        // 2. Multi-ref fetch where PR commit is on line 2 of FETCH_HEAD.
        run(&[
            "fetch",
            "-q",
            "origin",
            "refs/heads/main",
            "refs/pull/405/head",
        ]);
        run(&["checkout", "-q", "-B", "pr-405-multi", &pr_sha]);
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "multi-ref FETCH_HEAD checkout must not trip: {:?}",
            check_only_changes(&repo, "main")
        );

        // 3. Local branch tracking an existing remote branch (`origin/feature-remote`).
        run(&["checkout", "-q", "feature-remote"]);
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "existing remote branch checkout must not trip: {:?}",
            check_only_changes(&repo, "main")
        );

        // 4. Making an actual local commit on top of that branch MUST still trip.
        std::fs::write(repo.join("agent.txt"), "local\n").unwrap();
        run(&["add", "agent.txt"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "-m",
            "local edit",
        ]);
        let c = check_only_changes(&repo, "main");
        assert!(
            c.commits_ahead > 0,
            "local commit on top of remote branch must trip: {c:?}"
        );
    }

    #[test]
    fn check_only_catches_pushed_local_commits_stateless_and_with_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let run = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["remote", "add", "origin", &remote.display().to_string()]);
        run(&["push", "-q", "-u", "origin", "main"]);

        // Pre-existing remote feature branch and PR ref.
        run(&["checkout", "-q", "-b", "feature-pre"]);
        std::fs::write(repo.join("pre.txt"), "pre\n").unwrap();
        run(&["add", "pre.txt"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "-m",
            "pre-existing feature",
        ]);
        run(&["push", "-q", "-u", "origin", "feature-pre"]);
        run(&["push", "-q", "origin", "HEAD:refs/pull/405/head"]);
        run(&["checkout", "-q", "main"]);
        run(&["branch", "-q", "-D", "feature-pre"]);

        // Capture pre-run baseline on `atr/demo` at `main`.
        run(&["checkout", "-q", "-b", "atr/demo"]);
        let baseline = CheckOnlyBaseline::capture(&repo, "main");

        // 1. Checking out a pre-existing remote branch or fetched PR stays clean.
        run(&["checkout", "-q", "feature-pre"]);
        assert!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).is_empty(),
            "pre-existing remote branch checkout must be clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline, &[])
        );
        run(&["fetch", "-q", "origin", "refs/pull/405/head"]);
        run(&["checkout", "-q", "-b", "pr-405", "FETCH_HEAD"]);
        assert!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).is_empty(),
            "fetched PR checkout must be clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline, &[])
        );

        // 2. Exact repro from PR review: commit on atr/demo AND push to origin.
        run(&["checkout", "-q", "atr/demo"]);
        let baseline = CheckOnlyBaseline::capture(&repo, "main");
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "agent commit",
        ]);
        run(&["push", "-q", "origin", "atr/demo"]);
        // Verify HEAD --not --remotes is now 0, yet BOTH stateless and baseline catch it!
        assert_eq!(
            git_out(
                &repo,
                &["rev-list", "--count", "HEAD", "--not", "--remotes"]
            )
            .unwrap()
            .trim(),
            "0"
        );
        assert_eq!(
            check_only_changes(&repo, "main").commits_ahead,
            1,
            "stateless check must still catch a pushed local commit"
        );
        assert_eq!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).commits_ahead,
            1,
            "baseline check must catch a pushed local commit"
        );

        // 3. Even if the agent also fetches its pushed commit and bounces HEAD via checkout,
        // the baseline reflog + pre_remote_tips check still catches it.
        run(&["fetch", "-q", "origin", "atr/demo"]);
        run(&["checkout", "-q", "main"]);
        run(&["checkout", "-q", "atr/demo"]);
        assert_eq!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).commits_ahead,
            1,
            "commit + push + fetch + checkout bounce must still trip the guard"
        );

        // 4. Even with reflog disabled, pre_remote_tips + stateless branch guard catch a pushed commit.
        run(&["checkout", "-q", "-b", "atr/noreflog", "main"]);
        run(&["config", "core.logAllRefUpdates", "false"]);
        let _ = std::fs::remove_dir_all(repo.join(".git/logs"));
        let baseline_no_reflog = CheckOnlyBaseline::capture(&repo, "main");
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "agent commit without reflog",
        ]);
        run(&["push", "-q", "origin", "atr/noreflog"]);
        assert_eq!(
            check_only_changes_with_baseline(&repo, &baseline_no_reflog, &[]).commits_ahead,
            1,
            "baseline check must catch pushed commit even with reflog disabled"
        );
        assert_eq!(
            check_only_changes(&repo, "main").commits_ahead,
            1,
            "stateless check must catch pushed branch commit when reflog is absent"
        );
        // Even fetching the pushed commit back into FETCH_HEAD with reflog disabled
        // must not fool either baseline or stateless branch checks.
        run(&["fetch", "-q", "origin", "atr/noreflog"]);
        assert_eq!(
            check_only_changes_with_baseline(&repo, &baseline_no_reflog, &[]).commits_ahead,
            1,
            "reflog-disabled commit + push + fetch must still trip baseline guard"
        );
        assert_eq!(
            check_only_changes(&repo, "main").commits_ahead,
            1,
            "reflog-disabled commit + push + fetch must still trip stateless guard"
        );
    }

    #[test]
    fn check_only_fast_forward_and_noop_rebase_are_clean_while_real_merges_trip() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let run_in = |cwd: &Path, args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} in {}",
                cwd.display()
            );
        };
        run_in(
            &repo,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        run_in(&repo, &["push", "-q", "-u", "origin", "main"]);

        // Earlier review left local branch `pr-405` at commit 1 on origin/pr-405.
        run_in(&repo, &["checkout", "-q", "-b", "pr-405"]);
        std::fs::write(repo.join("pr.txt"), "v1\n").unwrap();
        run_in(&repo, &["add", "pr.txt"]);
        run_in(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "pr v1",
            ],
        );
        run_in(&repo, &["push", "-q", "-u", "origin", "pr-405"]);
        run_in(&repo, &["checkout", "-q", "main"]);

        // Simulate PR author pushing commit 2 from a separate clone.
        let author = dir.path().join("author");
        assert!(Command::new("git")
            .args([
                "clone",
                "-q",
                "-b",
                "pr-405",
                &remote.display().to_string(),
                &author.display().to_string(),
            ])
            .status()
            .unwrap()
            .success());
        std::fs::write(author.join("pr.txt"), "v2\n").unwrap();
        run_in(&author, &["add", "pr.txt"]);
        run_in(
            &author,
            &[
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@e",
                "commit",
                "-q",
                "-m",
                "pr v2",
            ],
        );
        run_in(&author, &["push", "-q", "origin", "pr-405"]);

        // 1. Re-review (`gh pr checkout 405` onto existing local `pr-405`):
        // fetch during the run, checkout existing local branch, merge --ff-only.
        let baseline = CheckOnlyBaseline::capture(&repo, "main");
        run_in(&repo, &["fetch", "-q", "origin", "pr-405"]);
        run_in(&repo, &["checkout", "-q", "pr-405"]);
        run_in(
            &repo,
            &["merge", "-q", "--ff-only", "refs/remotes/origin/pr-405"],
        );
        assert!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).is_empty(),
            "fast-forward merge onto fetched PR tip must be clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline, &[])
        );
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "stateless check must treat fast-forward merge onto PR tip as clean: {:?}",
            check_only_changes(&repo, "main")
        );

        // 2. Fast-forward `git rebase origin/pr-405` with no local commits
        // (`rebase (start)` + `rebase (finish)`) must also be clean.
        run_in(&repo, &["checkout", "-q", "-b", "pr-405-rebased", "main"]);
        let baseline_rebase = CheckOnlyBaseline::capture(&repo, "main");
        run_in(&repo, &["rebase", "-q", "origin/pr-405"]);
        assert!(
            check_only_changes_with_baseline(&repo, &baseline_rebase, &[]).is_empty(),
            "fast-forward rebase onto pre-run remote tip must be clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline_rebase, &[])
        );
        assert!(
            check_only_changes(&repo, "main").is_empty(),
            "stateless check must treat fast-forward rebase as clean: {:?}",
            check_only_changes(&repo, "main")
        );

        // 3. A real merge (`git pull --no-rebase`) that creates a new merge commit,
        // even if pushed and fetched back into FETCH_HEAD, MUST trip the guard.
        run_in(&repo, &["checkout", "-q", "-b", "atr/merge-test", "main"]);
        std::fs::write(repo.join("side.txt"), "side\n").unwrap();
        run_in(&repo, &["add", "side.txt"]);
        run_in(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "commit",
                "-q",
                "-m",
                "base side commit",
            ],
        );
        let merge_base_sha = git_out(&repo, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let baseline_merge = CheckOnlyBaseline::capture(&repo, &merge_base_sha);
        run_in(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@e",
                "pull",
                "-q",
                "--no-rebase",
                "--no-edit",
                "origin",
                "pr-405",
            ],
        );
        run_in(&repo, &["push", "-q", "origin", "atr/merge-test"]);
        run_in(&repo, &["fetch", "-q", "origin", "atr/merge-test"]);
        assert!(
            check_only_changes_with_baseline(&repo, &baseline_merge, &[]).commits_ahead > 0,
            "real merge commit via pull + push + fetch must trip baseline guard"
        );
        assert!(
            check_only_changes(&repo, &merge_base_sha).commits_ahead > 0,
            "real merge commit via pull must trip stateless guard"
        );

        // 4. `pull --rebase` commit-rewriting reflog subjects are flagged while
        // fast-forward pulls and rebase start/finish/abort are allowed.
        assert!(is_commit_creating_reflog(
            "pull origin pr-405 --rebase (pick): replay local commit"
        ));
        assert!(is_commit_creating_reflog(
            "pull --rebase (squash): squash commits"
        ));
        assert!(!is_commit_creating_reflog(
            "pull origin pr-405: Fast-forward"
        ));
        assert!(!is_commit_creating_reflog(
            "rebase (start): checkout origin/pr-405"
        ));
        assert!(!is_commit_creating_reflog(
            "rebase (finish): returning to refs/heads/pr-405"
        ));
    }

    #[test]
    fn check_only_pr_checkout_survives_later_fetch_clobbering_fetch_head() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        assert!(Command::new("git")
            .args(["init", "-q", "--bare", &remote.display().to_string()])
            .status()
            .unwrap()
            .success());
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let run_in = |cwd: &Path, args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} in {}",
                cwd.display()
            );
        };
        run_in(
            &repo,
            &["remote", "add", "origin", &remote.display().to_string()],
        );
        run_in(&repo, &["push", "-q", "-u", "origin", "main"]);

        // Separate author clone pushes two PRs after the review repo already exists:
        // 1) refs/pull/406/head (not in refs/remotes/*) with a pre-run committer timestamp.
        // 2) a remote branch `pr-407` with current wall-clock committer timestamp.
        let author = dir.path().join("author");
        assert!(Command::new("git")
            .args([
                "clone",
                "-q",
                "-b",
                "main",
                &remote.display().to_string(),
                &author.display().to_string(),
            ])
            .status()
            .unwrap()
            .success());
        run_in(&author, &["checkout", "-q", "-b", "pr-406"]);
        std::fs::write(author.join("pr406.txt"), "pr 406\n").unwrap();
        run_in(&author, &["add", "pr406.txt"]);
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@e",
                "commit",
                "-q",
                "-m",
                "pr 406 commit",
            ])
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .current_dir(&author)
            .status()
            .unwrap()
            .success());
        let pr406_sha = git_out(&author, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        run_in(
            &author,
            &["push", "-q", "origin", "HEAD:refs/pull/406/head"],
        );

        run_in(&author, &["checkout", "-q", "-b", "pr-407", "main"]);
        std::fs::write(author.join("pr407.txt"), "pr 407\n").unwrap();
        run_in(&author, &["add", "pr407.txt"]);
        run_in(
            &author,
            &[
                "-c",
                "user.name=a",
                "-c",
                "user.email=a@e",
                "commit",
                "-q",
                "-m",
                "pr 407 commit",
            ],
        );
        run_in(&author, &["push", "-q", "origin", "pr-407"]);

        // Capture pre-run baseline at `main` (neither PR is in pre_remote_tips).
        let baseline = CheckOnlyBaseline::capture(&repo, "main");

        // Case 1: Fetch refs/pull/406/head, check it out onto a local branch, then
        // clobber FETCH_HEAD with `git fetch origin main`.
        run_in(&repo, &["fetch", "-q", "origin", "refs/pull/406/head"]);
        run_in(&repo, &["checkout", "-q", "-b", "pr-406", "FETCH_HEAD"]);
        run_in(&repo, &["fetch", "-q", "origin", "main"]);
        assert!(
            !head_in_fetch_head(&repo, &pr406_sha),
            "FETCH_HEAD must have been clobbered by git fetch origin main"
        );
        assert!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).is_empty(),
            "PR checkout followed by git fetch origin main must stay clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline, &[])
        );

        // Case 2: Detached PR checkout followed by `git fetch origin main`.
        run_in(&repo, &["checkout", "-q", "--detach", &pr406_sha]);
        run_in(&repo, &["fetch", "-q", "origin", "main"]);
        assert!(
            check_only_changes_with_baseline(&repo, &baseline, &[]).is_empty(),
            "detached PR checkout followed by git fetch origin main must stay clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline, &[])
        );

        // Case 3: Remote PR branch fetched during the run (even with current timestamp)
        // followed by `git fetch origin main` clobbering FETCH_HEAD.
        run_in(&repo, &["checkout", "-q", "main"]);
        let baseline_407 = CheckOnlyBaseline::capture(&repo, "main");
        run_in(&repo, &["fetch", "-q", "origin", "pr-407"]);
        run_in(&repo, &["checkout", "-q", "-b", "pr-407", "origin/pr-407"]);
        run_in(&repo, &["fetch", "-q", "origin", "main"]);
        assert!(
            check_only_changes_with_baseline(&repo, &baseline_407, &[]).is_empty(),
            "remote PR branch checkout followed by git fetch origin main must stay clean: {:?}",
            check_only_changes_with_baseline(&repo, &baseline_407, &[])
        );
    }

    #[test]
    fn code_pr_comment_body_always_has_verdict_and_scrubs_internal_data() {
        use crate::lane_verdict::{parse, Verdict};

        // Proven ending.
        let proven = code_pr_comment_body(
            "repo-42",
            &CodeEnding::Delivered {
                branch: "feature/x".into(),
                head_sha: Some("1234567890abcdef".into()),
                model_text: "Merged cleanly.\nVERDICT: PASS — all checks green".into(),
            },
        );
        assert!(proven.starts_with(CODE_COMMENT_PREFIX), "{proven}");
        assert_eq!(parse(&proven).map(|(v, _)| v), Some(Verdict::Pass));
        assert!(proven.contains("feature/x") && proven.contains("12345678"));

        // Delivered but agent wrote NOT PROVEN.
        let not_proven = code_pr_comment_body(
            "repo-42",
            &CodeEnding::Delivered {
                branch: "feature/x".into(),
                head_sha: Some("1234567890abcdef".into()),
                model_text: "Could not verify.\nVERDICT: NOT PROVEN — missing fixture".into(),
            },
        );
        assert_eq!(parse(&not_proven).map(|(v, _)| v), Some(Verdict::NotProven));

        // Delivered with NO verdict line in model output: still carries VERDICT: NOT PROVEN.
        let missing = code_pr_comment_body(
            "repo-42",
            &CodeEnding::Delivered {
                branch: "feature/x".into(),
                head_sha: Some("1234567890abcdef".into()),
                model_text: "Applied the merge commit.".into(),
            },
        );
        assert_eq!(parse(&missing).map(|(v, _)| v), Some(Verdict::NotProven));
        assert!(missing.contains("no VERDICT line"), "{missing}");

        // Push refused overrides even a PASS in model text and mentions no force-push / no duplicate PR.
        let refused = code_pr_comment_body(
            "repo-42",
            &CodeEnding::PushRefused {
                branch: "feature/x".into(),
                reason: "protected branch hook declined".into(),
                model_text: "VERDICT: PASS".into(),
            },
        );
        assert_eq!(parse(&refused).map(|(v, _)| v), Some(Verdict::NotProven));
        assert!(refused.contains("push refused"), "{refused}");
        assert!(refused.contains("did not force-push"), "{refused}");
        assert!(refused.contains("duplicate pull request"), "{refused}");

        // Not delivered preserves agent FAIL and overrides PASS.
        let failed = code_pr_comment_body(
            "repo-42",
            &CodeEnding::NotDelivered {
                branch: "feature/x".into(),
                reason: "agent reported VERDICT: FAIL".into(),
                model_text: "Tests broke.\nVERDICT: FAIL — parser panicked".into(),
            },
        );
        assert_eq!(parse(&failed).map(|(v, _)| v), Some(Verdict::Fail));

        let noop_with_pass = code_pr_comment_body(
            "repo-42",
            &CodeEnding::NotDelivered {
                branch: "feature/x".into(),
                reason: "no file changes in the worktree".into(),
                model_text: "VERDICT: PASS".into(),
            },
        );
        assert_eq!(
            parse(&noop_with_pass).map(|(v, _)| v),
            Some(Verdict::NotProven)
        );

        // Public hygiene scrubbing: tailnet addresses and names do not leak.
        let leaky = code_pr_comment_body(
            "repo-42",
            &CodeEnding::PushRefused {
                branch: "feature/x".into(),
                reason: "host-a.tail1234.ts.net at 100.64.1.2 failed".into(),
                model_text: "checked /Users/user/secret".into(),
            },
        );
        assert!(!leaky.contains("tail1234.ts.net"), "{leaky}");
        assert!(!leaky.contains("100.64.1.2"), "{leaky}");
    }

    #[test]
    fn abort_rebase_cleanly_errors_and_clears_mid_rebase_when_git_abort_fails() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "base\n").unwrap();
        run_git(&["add", "f.txt"]);
        run_git(&["commit", "-q", "-m", "base"]);
        run_git(&["checkout", "-q", "-b", "feature/x"]);
        std::fs::write(repo.join("f.txt"), "ours\n").unwrap();
        run_git(&["commit", "-q", "-am", "ours"]);
        let pre_head = run_git(&["rev-parse", "HEAD"]);
        run_git(&["checkout", "-q", "main"]);
        std::fs::write(repo.join("f.txt"), "theirs\n").unwrap();
        run_git(&["commit", "-q", "-am", "theirs"]);
        run_git(&["checkout", "-q", "feature/x"]);

        // Start a conflicting rebase so `.git/rebase-merge` is created.
        let conflicted = Command::new("git")
            .args(["rebase", "main"])
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(!conflicted.status.success(), "expected rebase conflict");
        assert!(is_mid_rebase(&repo), "repo must be mid-rebase");

        // Corrupt `orig-head` so `git rebase --abort` exits non-zero and leaves
        // `.git/rebase-merge` behind.
        std::fs::write(
            repo.join(".git/rebase-merge/orig-head"),
            "not-a-valid-ref\n",
        )
        .unwrap();

        let err = abort_rebase_cleanly(&repo, Some("feature/x"), Some(&pre_head)).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("git rebase --abort failed"), "{msg}");
        assert!(
            !is_mid_rebase(&repo),
            "worktree must never be left mid-rebase after failed abort"
        );
        assert_eq!(run_git(&["rev-parse", "HEAD"]), pre_head);
        assert_eq!(run_git(&["rev-parse", "--abbrev-ref", "HEAD"]), "feature/x");
    }

    #[test]
    fn push_target_branch_refuses_rewritten_history_without_force_push() {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let repo = dir.path().join("repo");
        let peer = dir.path().join("peer");
        let run_git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&remote, &["init", "-q", "--bare"]);
        run_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f.txt"), "base\n").unwrap();
        run_git(&repo, &["add", "f.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "base"]);
        run_git(
            &repo,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        );
        run_git(&repo, &["push", "-q", "-u", "origin", "main"]);

        run_git(&repo, &["checkout", "-q", "-b", "feature/x"]);
        std::fs::write(repo.join("f.txt"), "initial pr commit\n").unwrap();
        run_git(&repo, &["commit", "-q", "-am", "pr commit"]);
        run_git(&repo, &["push", "-q", "-u", "origin", "feature/x"]);
        let start = run_git(&repo, &["rev-parse", "HEAD"]);
        crate::worktree::record_proof_start(&repo, "rewritten-1", &start).unwrap();

        // Local task adds a commit on top of `start`.
        std::fs::write(repo.join("local.txt"), "local work\n").unwrap();
        run_git(&repo, &["add", "local.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "local work"]);

        // Peer rewrites `origin/feature/x` (amended commit) so `start` is no
        // longer an ancestor of the remote tip (`can_rebase == false`).
        run_git(
            dir.path(),
            &[
                "clone",
                "-q",
                "-b",
                "feature/x",
                &remote.to_string_lossy(),
                "peer",
            ],
        );
        std::fs::write(peer.join("f.txt"), "rewritten pr commit\n").unwrap();
        run_git(&peer, &["commit", "-q", "--amend", "-am", "rewritten"]);
        run_git(&peer, &["push", "-q", "--force", "origin", "feature/x"]);
        let rewritten_tip = run_git(&peer, &["rev-parse", "HEAD"]);

        let t = Task {
            key: "rewritten-1".into(),
            ..Task::default()
        };
        let target = crate::target_branch::Target::for_pr(
            99,
            "feature/x",
            "https://github.com/example/repo/pull/99",
            false,
        );
        let err = push_target_branch(&t, &repo, &target).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("diverged while the task ran") && msg.contains("not force-pushing"),
            "{msg}"
        );
        assert_eq!(
            run_git(&remote, &["rev-parse", "feature/x"]),
            rewritten_tip,
            "origin must never be force-pushed"
        );
        assert!(!is_mid_rebase(&repo));
    }
}

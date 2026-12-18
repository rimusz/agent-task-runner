//! Per-PR hub watch (stage 1, #511): plain-code check on the hub, no LLM.
//!
//! Opt-in per hub (`[hub] pr_watch = true`) and per repo (`[[repo]] pr_watch`).
//! With it off, nothing here runs and zero extra GitHub calls are made.
//!
//! On each timer tick (default 5 min):
//! 1. List open PRs on each watched repo and inspect each PR in one GraphQL
//!    call (mergeable state, status-check rollup, unresolved review threads,
//!    latest activity timestamps). Honours per-owner token mapping and backs
//!    off on rate-limit errors.
//! 2. On a merge conflict or red required check, skip if a hub cycle is open
//!    or a fix task is already in flight; otherwise queue ONE same-branch
//!    coding task (`atr add --branch` path, merge base into PR branch, never
//!    rebase, never force-push), deduped by `(repo, PR, head SHA, failure kind)`
//!    and capped at `pr_watch_max_tries` (default 2) per PR (never reset by
//!    pushes). After the last try fails, send the PR back to the repo owner
//!    via the `#424` route and stop. A try that leaves the head unchanged
//!    made no progress: tell the owner once for that head and keep watching
//!    (a new head still gets the tries left under the cap).
//! 3. Report unresolved review threads without auto-fixing them.
//! 4. On any open, labelled PR or active open labelled issue with no commit,
//!    lane result, review, comment or label change for `pr_watch_quiet_after`
//!    (default 120 min), send ONE ping to the repo owner (deduped per quiet
//!    period; no "moving again" ping).

use super::{decide, placement, Avail, Decision, GhState, Hub, Statuses};
use crate::config::Config;
use crate::db::Db;
use crate::hub_config::{IntakeKind, WorkerEntry};
use crate::hub_task::WorkerTaskRequest;
use crate::util::ResultLogExt;
use anyhow::{bail, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

/// `meta` prefix for per-item PR watch records (`pr_watch:item:<repo>#<n>`).
pub const META_ITEM_PREFIX: &str = "pr_watch:item:";
/// `meta` prefix for per-token/owner rate-limit backoff state
/// (`pr_watch:backoff:<bucket>`).
pub const META_BACKOFF_PREFIX: &str = "pr_watch:backoff:";
/// Maximum backoff delay after repeated GitHub rate-limit errors (1 hour).
const MAX_BACKOFF_SECS: u64 = 60 * 60;
/// Minimum backoff delay after a GitHub rate-limit error (5 minutes).
const MIN_BACKOFF_SECS: u64 = 5 * 60;
/// Page size for paginated REST open-PR and open-issue listing (`per_page=100`).
pub(super) const LIST_PAGE_SIZE: usize = 100;
/// Upper bound on REST list pages per repo per tick (2,000 items).
pub(super) const MAX_LIST_PAGES: usize = 20;
/// Maximum consecutive `Unknown` worker `/status` ticks (unreachable worker,
/// missing `tasks`, or empty `tasks` array) before releasing a PR-watch fix
/// lock so hub intake is never blocked indefinitely.
pub(super) const MAX_UNKNOWN_FLIGHT_TICKS: u32 = 3;

/// Single GraphQL query fetching all PR watch fields in one API call per PR.
pub(super) const PR_WATCH_GRAPHQL: &str = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      number
      title
      url
      state
      isDraft
      headRefName
      baseRefName
      headRefOid
      headRepository { nameWithOwner }
      mergeable
      mergeStateStatus
      updatedAt
      labels(first: 50) { nodes { name } }
      commits(last: 1) {
        nodes {
          commit {
            oid
            committedDate
            statusCheckRollup {
              contexts(first: 100) {
                nodes {
                  __typename
                  ... on CheckRun { name status conclusion isRequired(pullRequestNumber: $number) }
                  ... on StatusContext { context state isRequired(pullRequestNumber: $number) }
                }
              }
            }
          }
        }
      }
      reviewThreads(first: 100) { nodes { isResolved isOutdated } }
      reviews(last: 1) { nodes { submittedAt updatedAt } }
      comments(last: 1) { nodes { updatedAt createdAt } }
    }
  }
}"#;

fn default_item_kind() -> String {
    "pr".into()
}

/// Summary row returned by `gh pr list --state open`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrListItem {
    pub number: i64,
    pub title: String,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    /// `owner/repo` that owns the head branch (empty when deleted/unknown).
    pub head_repo: String,
    pub updated_at: String,
    pub labels: Vec<String>,
    pub url: String,
    pub is_draft: bool,
}

/// One check run or commit status from a PR's `statusCheckRollup`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckInfo {
    pub name: String,
    /// For CheckRun: `QUEUED`, `IN_PROGRESS`, `COMPLETED`. For StatusContext: `PENDING`, `SUCCESS`, `FAILURE`, `ERROR`.
    pub status: String,
    /// For CheckRun: `SUCCESS`, `FAILURE`, `TIMED_OUT`, `ACTION_REQUIRED`, `STARTUP_FAILURE`, `CANCELLED`, `NEUTRAL`, `SKIPPED`, etc.
    pub conclusion: String,
    /// `Some(true)` when branch protection/rulesets require this check,
    /// `Some(false)` when explicitly optional, `None` when unknown.
    pub is_required: Option<bool>,
    /// True for a legacy `StatusContext`, false for a `CheckRun`.
    pub is_status_context: bool,
}

/// Full per-PR snapshot returned by one GraphQL call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrSnapshot {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    /// `owner/repo` that owns the head branch (`headRepository.nameWithOwner`;
    /// empty when the fork was deleted or absent).
    pub head_repo: String,
    /// `MERGEABLE`, `CONFLICTING`, `UNKNOWN`
    pub mergeable: String,
    /// `CLEAN`, `DIRTY`, `BLOCKED`, `UNSTABLE`, `BEHIND`, `UNKNOWN`, `DRAFT`, `HAS_HOOKS`
    pub merge_state_status: String,
    pub updated_at: String,
    pub labels: Vec<String>,
    pub last_commit_at: String,
    pub last_review_at: String,
    pub last_comment_at: String,
    pub checks: Vec<CheckInfo>,
    pub unresolved_threads: usize,
}

/// Open issue summary for quiet-ping tracking.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenIssueSnapshot {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub labels: Vec<String>,
    pub updated_at: String,
}

/// Auto-fixable failure kind on a PR head.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Conflict,
    RedCheck,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "conflict",
            Self::RedCheck => "red_check",
        }
    }
}

/// Pure classification of one [`PrSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCheckOutcome {
    pub conflict: bool,
    pub failing_checks: Vec<String>,
    pub unresolved_threads: usize,
    pub failure_kind: Option<FailureKind>,
    pub last_result: String,
    pub detail: String,
}

/// Persistent state for one watched PR or issue stored in `meta`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrWatchRecord {
    pub repo: String,
    pub number: i64,
    #[serde(default = "default_item_kind")]
    pub item_kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub head_branch: String,
    #[serde(default)]
    pub base_branch: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub labels_sig: String,
    #[serde(default)]
    pub last_result: String,
    #[serde(default)]
    pub last_detail: String,
    #[serde(default)]
    pub unresolved_threads: usize,
    #[serde(default)]
    pub failing_checks: Vec<String>,
    #[serde(default)]
    pub last_checked_at: String,
    #[serde(default)]
    pub tries_used: u32,
    #[serde(default)]
    pub seen_keys: Vec<String>,
    #[serde(default)]
    pub active_task_key: String,
    #[serde(default)]
    pub active_worker: String,
    #[serde(default)]
    pub active_head_sha: String,
    #[serde(default)]
    pub active_dkey: String,
    #[serde(default)]
    pub active_unknown_ticks: u32,
    /// The head SHA a fix try finished on without moving it: that try made
    /// no progress, and the same head is never tried twice, so the owner is
    /// told once instead of the PR waiting in silence for a new head (#535).
    #[serde(default)]
    pub no_progress_head: String,
    /// The `no_progress_head` the owner was told about.
    #[serde(default)]
    pub no_progress_told: String,
    #[serde(default)]
    pub sent_back: bool,
    #[serde(default)]
    pub sent_back_to: String,
    #[serde(default)]
    pub last_activity_at: String,
    #[serde(default)]
    pub quiet_pinged_for: String,
    #[serde(default)]
    pub next_action: String,
}

/// Persistent rate-limit backoff state stored in `meta`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackoffState {
    pub until: String,
    pub streak: u32,
    #[serde(default)]
    pub last_error: String,
}

// ------------------------------------------------------------------ storage

pub fn item_meta_key(repo: &str, number: i64) -> String {
    format!("{META_ITEM_PREFIX}{repo}#{number}")
}

pub fn load_record(db: &Db, repo: &str, number: i64) -> Option<PrWatchRecord> {
    let raw = db.meta_get(&item_meta_key(repo, number)).ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_record(db: &Db, rec: &PrWatchRecord) -> Result<()> {
    db.meta_set(
        &item_meta_key(&rec.repo, rec.number),
        &serde_json::to_string(rec)?,
    )
}

pub fn delete_record(db: &Db, repo: &str, number: i64) {
    db.meta_delete(&item_meta_key(repo, number))
        .or_log("db.meta_delete");
}

/// What [`reset_record`] did with a PR's watch record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchReset {
    /// There was no record.
    None,
    /// The record is gone.
    Cleared,
    /// The record was cleared except the lock on this in-flight fix task.
    KeptLock(String),
}

/// `atr hub reset` / `/hub reset`: start the PR's watch over (tries, dedupe
/// keys, send-back). A fix task still in flight keeps its lock (#535): the
/// next tick releases it the usual way (the worker says it finished, or its
/// status stays unknown), so a reset never lets a second fix onto the same
/// branch while the first one runs.
pub fn reset_record(db: &Db, repo: &str, number: i64) -> Result<WatchReset> {
    let Some(rec) = load_record(db, repo, number) else {
        return Ok(WatchReset::None);
    };
    if rec.active_task_key.is_empty() {
        db.meta_delete(&item_meta_key(repo, number))?;
        return Ok(WatchReset::Cleared);
    }
    let key = rec.active_task_key.clone();
    let kept = PrWatchRecord {
        next_action: format!("fix running ({key})"),
        repo: rec.repo,
        number: rec.number,
        item_kind: rec.item_kind,
        active_task_key: rec.active_task_key,
        active_worker: rec.active_worker,
        active_head_sha: rec.active_head_sha,
        active_dkey: rec.active_dkey,
        active_unknown_ticks: rec.active_unknown_ticks,
        ..PrWatchRecord::default()
    };
    // A failed write leaves the old record as it was and says so.
    save_record(db, &kept)?;
    Ok(WatchReset::KeptLock(key))
}

/// Load all persisted PR watch records, sorted by `(repo, number)`.
pub fn load_records(db: &Db) -> Vec<PrWatchRecord> {
    let mut out: Vec<PrWatchRecord> = db
        .meta_with_prefix(META_ITEM_PREFIX)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, raw)| serde_json::from_str::<PrWatchRecord>(&raw).ok())
        .collect();
    out.sort_by(|a, b| a.repo.cmp(&b.repo).then(a.number.cmp(&b.number)));
    out
}

/// Rate-limit backoff bucket for `repo`: the mapped `[github.tokens]` env var
/// name when configured (never the token value), otherwise the lowercased
/// repository owner, or `"default"` if `repo` has no owner segment.
pub fn backoff_bucket(cfg: &Config, repo: &str) -> String {
    let owner = crate::gh_token::repo_owner(repo);
    if let Some(env_name) = crate::gh_token::owner_key(&cfg.github.tokens, owner) {
        return format!("token:{}", env_name.to_ascii_lowercase());
    }
    if !owner.is_empty() {
        return format!("owner:{}", owner.to_ascii_lowercase());
    }
    "default".into()
}

pub fn backoff_meta_key(bucket: &str) -> String {
    format!("{META_BACKOFF_PREFIX}{bucket}")
}

pub fn load_backoff_for(db: &Db, bucket: &str) -> Option<BackoffState> {
    let raw = db.meta_get(&backoff_meta_key(bucket)).ok().flatten()?;
    serde_json::from_str(&raw).ok()
}

pub fn load_all_backoffs(db: &Db) -> Vec<(String, BackoffState)> {
    db.meta_with_prefix(META_BACKOFF_PREFIX)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, raw)| {
            let bucket = k.strip_prefix(META_BACKOFF_PREFIX)?.to_string();
            let state = serde_json::from_str::<BackoffState>(&raw).ok()?;
            Some((bucket, state))
        })
        .collect()
}

fn save_backoff_for(db: &Db, bucket: &str, b: &BackoffState) {
    if let Ok(raw) = serde_json::to_string(b) {
        db.meta_set(&backoff_meta_key(bucket), &raw)
            .or_log("db.meta_set");
    }
}

fn clear_backoff_for(db: &Db, bucket: &str) {
    db.meta_delete(&backoff_meta_key(bucket))
        .or_log("db.meta_delete");
}

/// True when `head_repo` names the same repository as `repo` (case-insensitive).
/// Missing/empty `head_repo` (deleted fork or unknown) returns `false`.
pub fn is_same_repo_pr(repo: &str, head_repo: &str) -> bool {
    let repo = repo.trim();
    let head_repo = head_repo.trim();
    !repo.is_empty() && !head_repo.is_empty() && repo.eq_ignore_ascii_case(head_repo)
}

/// True when `pr_watch` currently tracks an in-flight same-branch fix task on
/// `(repo, number)`, so hub intake will not start a competing cycle on it.
pub fn has_active_fix(db: &Db, repo: &str, number: i64) -> bool {
    load_record(db, repo, number).is_some_and(|r| !r.active_task_key.trim().is_empty())
}

// ------------------------------------------------------------------ pure helpers

/// True when an error string from `gh` indicates a GitHub API rate-limit.
pub fn is_rate_limit_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    [
        "rate limit",
        "rate_limited",
        "secondary rate limit",
        "too many requests",
        "http 429",
        "abuse detection",
        "graphql_rate_limit",
    ]
    .iter()
    .any(|needle| low.contains(needle))
}

/// Exponential rate-limit backoff delay: `max(interval, 5m) * 2^(streak-1)`,
/// capped at 60 minutes.
pub fn backoff_duration(interval: Duration, streak: u32) -> Duration {
    let base = interval.as_secs().max(MIN_BACKOFF_SECS);
    let shift = streak.saturating_sub(1).min(4);
    let secs = base.saturating_mul(1u64 << shift).min(MAX_BACKOFF_SECS);
    Duration::from_secs(secs)
}

/// Dedupe key: `repo#PR:head_sha:failure_kind`.
pub fn dedupe_key(repo: &str, number: i64, head_sha: &str, kind: FailureKind) -> String {
    format!("{repo}#{number}:{}:{}", head_sha.trim(), kind.as_str())
}

/// Sorted, lowercase, comma-joined labels for change detection.
pub fn labels_sig(labels: &[String]) -> String {
    let mut ls: Vec<String> = labels
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    ls.sort();
    ls.dedup();
    ls.join(",")
}

/// Classify a PR snapshot into merge conflict, failing required checks,
/// unresolved review threads, or clean.
/// Only checks explicitly marked `isRequired: true` by branch protection or
/// rulesets trigger an automatic red-check fix; optional (`false`) and unknown
/// (`None`) checks are ignored.
pub fn classify_pr(pr: &PrSnapshot, _review_status_prefix: &str) -> PrCheckOutcome {
    let conflict = pr.mergeable.eq_ignore_ascii_case("CONFLICTING")
        || pr.merge_state_status.eq_ignore_ascii_case("DIRTY");

    let mut failing_checks: Vec<String> = Vec::new();
    for c in &pr.checks {
        // Only checks marked required by branch protection / rulesets trigger
        // an automatic red-check fix. Optional and unknown checks are skipped.
        if c.is_required != Some(true) {
            continue;
        }
        let red = if c.is_status_context {
            matches!(
                c.status.trim().to_ascii_uppercase().as_str(),
                "FAILURE" | "ERROR"
            )
        } else {
            c.status.trim().eq_ignore_ascii_case("COMPLETED")
                && matches!(
                    c.conclusion.trim().to_ascii_uppercase().as_str(),
                    "FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
                )
        };
        if red && !c.name.trim().is_empty() {
            let name = c.name.trim().to_string();
            if !failing_checks.contains(&name) {
                failing_checks.push(name);
            }
        }
    }
    failing_checks.sort();

    let failure_kind = if conflict {
        Some(FailureKind::Conflict)
    } else if !failing_checks.is_empty() {
        Some(FailureKind::RedCheck)
    } else {
        None
    };

    let last_result = if conflict && !failing_checks.is_empty() {
        "conflict_and_red_check"
    } else if conflict {
        "conflict"
    } else if !failing_checks.is_empty() {
        "red_check"
    } else if pr.unresolved_threads > 0 {
        "unresolved_threads"
    } else if pr.mergeable.eq_ignore_ascii_case("UNKNOWN") {
        "unknown"
    } else {
        "clean"
    }
    .to_string();

    let mut parts: Vec<String> = Vec::new();
    if conflict {
        parts.push(format!(
            "merge conflict with {}",
            if pr.base_branch.is_empty() {
                "base"
            } else {
                pr.base_branch.as_str()
            }
        ));
    }
    if !failing_checks.is_empty() {
        parts.push(format!("red checks: {}", failing_checks.join(", ")));
    }
    if pr.unresolved_threads > 0 {
        let word = if pr.unresolved_threads == 1 {
            "unresolved review thread"
        } else {
            "unresolved review threads"
        };
        parts.push(format!("{} {word}", pr.unresolved_threads));
    }
    let detail = parts.join("; ");

    PrCheckOutcome {
        conflict,
        failing_checks,
        unresolved_threads: pr.unresolved_threads,
        failure_kind,
        last_result,
        detail,
    }
}

/// Build the same-branch coding fix prompt.
/// Always instructs: merge base into PR branch, resolve conflicts, fix red
/// checks, and leave pushing to atr's branch-output delivery; NEVER rebase,
/// NEVER run `git push` or force-push.
pub fn build_fix_prompt(
    repo: &str,
    pr: &PrSnapshot,
    kind: FailureKind,
    failing_checks: &[String],
) -> String {
    let repo = sanitize_field(repo);
    let base_clean = sanitize_field(&pr.base_branch);
    let base = if base_clean.is_empty() {
        "main"
    } else {
        base_clean.as_str()
    };
    let head = sanitize_field(&pr.head_branch);
    let short = sanitize_field(&short_sha(&pr.head_sha));
    let clean_checks: Vec<String> = failing_checks
        .iter()
        .map(|c| {
            let s: String = sanitize_field(c)
                .replace('`', "'")
                .chars()
                .take(120)
                .collect();
            s.trim().to_string()
        })
        .filter(|c| !c.is_empty())
        .map(|c| format!("`{c}`"))
        .collect();
    let mut reasons = Vec::new();
    if kind == FailureKind::Conflict || pr.mergeable.eq_ignore_ascii_case("CONFLICTING") {
        reasons.push(format!(
            "Merge conflict between `{head}` and base branch `{base}`."
        ));
    }
    if !clean_checks.is_empty() {
        reasons.push(format!(
            "Red required check(s): {}.",
            clean_checks.join(", ")
        ));
    }
    if reasons.is_empty() {
        reasons.push(format!("PR #{0} needs an automated fix.", pr.number));
    }
    let reason_lines = reasons
        .iter()
        .map(|r| format!("- {r}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Pull request #{} ({repo}) on branch `{head}` (base `{base}`, head `{short}`) needs a same-branch fix:\n\
         {reason_lines}\n\n\
         Instructions:\n\
         1. Fetch `origin` and merge `origin/{base}` into `{head}`, resolving any merge conflicts cleanly (complete the merge commit if git stops on conflicts).\n\
         2. Fix any red checks and run the relevant local verification checks.\n\
         3. Leave your changes in the worktree on `{head}` and do NOT run `git push` — atr commits any remaining changes and pushes `{head}` on delivery (fast-forward only).\n\n\
         Rules:\n\
         - NEVER rebase this branch.\n\
         - NEVER run `git push` or force-push (`--force`, `--force-with-lease`, or `+refspec`). atr performs a fast-forward-only push on delivery and fails closed if `origin/{head}` moved.\n\
         - Keep changes minimal and scoped to resolving the conflict and/or fixing the red check.",
        pr.number
    )
}

/// Build a sanitized task key for a PR-watch fix attempt.
pub fn fix_task_key(repo_name: &str, pr_number: i64, try_num: u32) -> String {
    let prefix: String = repo_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let prefix = prefix.trim_matches('-');
    let prefix = if prefix.is_empty() { "pr" } else { prefix };
    format!("{prefix}-pr-{pr_number}-fix-{try_num}")
}

/// Repo owner for `#424` routing: `[[repo]] owner`, falling back to
/// `hub_notify_agent` only when `[[repo]] owner` is unset.
pub fn owner_for_repo(cfg: &Config, repo: &str) -> Option<String> {
    cfg.repo_owner(repo).or_else(|| {
        let a = cfg.hub_notify_agent(repo);
        (!a.trim().is_empty()).then_some(a)
    })
}

/// Format a human-readable duration such as `2h` or `2h15m` or `45m`.
pub fn fmt_quiet_duration(secs: i64) -> String {
    let secs = secs.max(0) as u64;
    let mins = secs / 60;
    if mins < 60 {
        format!("{mins}m")
    } else {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    }
}

/// First up to 7 Unicode scalar values of a SHA/revision string (char-safe).
pub fn short_sha(sha: &str) -> String {
    sha.trim().chars().take(7).collect()
}

/// Replace control characters (including newlines and carriage returns) in one
/// structured notice field so an untrusted check name, branch or title cannot
/// inject extra lines into a Tincan message.
fn sanitize_field(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Build the `#424` notice when a fork / cross-repo PR needs a fix that
/// `pr_watch` cannot push to the base repository's `origin`.
pub fn format_fork_pr_skipped(rec: &PrWatchRecord, head_repo: &str, owner: &str) -> String {
    let repo = sanitize_field(&rec.repo);
    let owner = sanitize_field(owner);
    let head_repo_clean = sanitize_field(head_repo);
    let source = if head_repo_clean.is_empty() {
        "unknown"
    } else {
        head_repo_clean.as_str()
    };
    let branch = sanitize_field(&rec.head_branch);
    let short = sanitize_field(&short_sha(&rec.head_sha));
    let detail = sanitize_field(if rec.last_detail.is_empty() {
        rec.last_result.as_str()
    } else {
        rec.last_detail.as_str()
    });
    format!(
        "atr pr_watch {repo}#{} skipped fork PR (owner={owner})\nrepo={repo}\npr={}\nhead_repo={source}\nbranch={branch}\nhead={short}\nstate={detail}",
        rec.number, rec.number
    )
}

/// Build the `#424` sent-back message after `tries_used` exhausted.
pub fn format_sent_back(rec: &PrWatchRecord, max_tries: u32, owner: &str) -> String {
    let repo = sanitize_field(&rec.repo);
    let owner = sanitize_field(owner);
    let branch = sanitize_field(&rec.head_branch);
    let short = sanitize_field(&short_sha(&rec.head_sha));
    let detail = sanitize_field(if rec.last_detail.is_empty() {
        rec.last_result.as_str()
    } else {
        rec.last_detail.as_str()
    });
    format!(
        "atr pr_watch {repo}#{} sent back to {owner}\nrepo={repo}\npr={}\nbranch={branch}\nhead={short}\ntries={}/{max_tries}\nstate={detail}",
        rec.number, rec.number, rec.tries_used
    )
}

/// Build the `#424` quiet-ping message naming repo, number, quiet duration
/// and last known state.
pub fn format_quiet_ping(rec: &PrWatchRecord, quiet_secs: i64, owner: &str) -> String {
    let kind = if rec.item_kind == "issue" {
        "issue"
    } else {
        "PR"
    };
    let repo = sanitize_field(&rec.repo);
    let owner = sanitize_field(owner);
    let dur = fmt_quiet_duration(quiet_secs);
    let state = sanitize_field(if !rec.last_detail.is_empty() {
        rec.last_detail.as_str()
    } else if !rec.last_result.is_empty() {
        rec.last_result.as_str()
    } else {
        "open"
    });
    format!(
        "atr pr_watch quiet {kind} {repo}#{} (owner={owner})\nrepo={repo}\nnumber={}\nquiet_for={dur}\nlast_state={state}",
        rec.number, rec.number
    )
}

/// Compute the latest activity timestamp for an item across GitHub timestamps,
/// hub lane/event timestamps, prior stored activity, and observed changes.
pub fn compute_activity_at(
    timestamps: &[&str],
    prev_activity: Option<&str>,
    changed_now: bool,
    now: Timestamp,
) -> Timestamp {
    let mut best: Option<Timestamp> = None;
    let mut consider = |s: &str| {
        if let Some(t) = crate::rfc3339::parse(s) {
            best = Some(match best {
                Some(cur) if cur >= t => cur,
                _ => t,
            });
        }
    };
    for s in timestamps {
        consider(s);
    }
    if let Some(prev) = prev_activity {
        consider(prev);
    }
    if changed_now {
        best = Some(match best {
            Some(cur) if cur >= now => cur,
            _ => now,
        });
    }
    best.unwrap_or(now)
}

// ------------------------------------------------------------------ gh parsing

pub(super) fn gh_open_prs_page_args(repo: &str, per_page: usize, page: usize) -> Vec<String> {
    vec![
        "api".into(),
        format!("repos/{repo}/pulls?state=open&per_page={per_page}&page={page}"),
    ]
}

pub(super) fn gh_open_issues_page_args(repo: &str, per_page: usize, page: usize) -> Vec<String> {
    vec![
        "api".into(),
        format!("repos/{repo}/issues?state=open&per_page={per_page}&page={page}"),
    ]
}

pub fn parse_rest_open_prs(raw: &[u8]) -> Result<Vec<PrListItem>> {
    #[derive(Deserialize)]
    struct Lbl {
        name: String,
    }
    #[derive(Deserialize, Default)]
    struct RepoObj {
        #[serde(default)]
        full_name: String,
    }
    #[derive(Deserialize, Default)]
    struct RefObj {
        #[serde(default, rename = "ref")]
        branch: String,
        #[serde(default)]
        sha: String,
        #[serde(default)]
        repo: Option<RepoObj>,
    }
    #[derive(Deserialize)]
    struct Row {
        number: i64,
        #[serde(default)]
        title: String,
        #[serde(default)]
        head: RefObj,
        #[serde(default)]
        base: RefObj,
        #[serde(default)]
        updated_at: String,
        #[serde(default)]
        labels: Vec<Lbl>,
        #[serde(default)]
        html_url: String,
        #[serde(default)]
        draft: bool,
    }
    let rows: Vec<Row> = serde_json::from_slice(raw)?;
    Ok(rows
        .into_iter()
        .map(|r| PrListItem {
            number: r.number,
            title: r.title,
            head_branch: r.head.branch,
            base_branch: r.base.branch,
            head_sha: r.head.sha,
            head_repo: r.head.repo.map(|repo| repo.full_name).unwrap_or_default(),
            updated_at: r.updated_at,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            url: r.html_url,
            is_draft: r.draft,
        })
        .collect())
}

/// Parse one page of GitHub REST `repos/<repo>/issues?state=open`.
/// Returns `(plain_issues, raw_page_len)`: PR entries (those with a
/// `pull_request` object) are filtered out, while `raw_page_len` counts every
/// element returned by the page so callers can stop paging accurately.
pub fn parse_rest_open_issues(raw: &[u8]) -> Result<(Vec<OpenIssueSnapshot>, usize)> {
    #[derive(Deserialize)]
    struct Lbl {
        name: String,
    }
    #[derive(Deserialize)]
    struct Row {
        number: i64,
        #[serde(default)]
        title: String,
        #[serde(default)]
        html_url: String,
        #[serde(default)]
        labels: Vec<Lbl>,
        #[serde(default)]
        updated_at: String,
        #[serde(default)]
        pull_request: Option<Value>,
    }
    let rows: Vec<Row> = serde_json::from_slice(raw)?;
    let raw_len = rows.len();
    let issues = rows
        .into_iter()
        .filter(|r| r.pull_request.is_none())
        .map(|r| OpenIssueSnapshot {
            number: r.number,
            title: r.title,
            url: r.html_url,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            updated_at: r.updated_at,
        })
        .collect();
    Ok((issues, raw_len))
}

pub(super) fn gh_pr_graphql_args(repo: &str, number: i64) -> Result<Vec<String>> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("invalid repo slug {repo:?}"))?;
    Ok(vec![
        "api".into(),
        "graphql".into(),
        "-f".into(),
        format!("owner={owner}"),
        "-f".into(),
        format!("name={name}"),
        "-F".into(),
        format!("number={number}"),
        "-f".into(),
        format!("query={PR_WATCH_GRAPHQL}"),
    ])
}

pub fn parse_open_prs(raw: &[u8]) -> Result<Vec<PrListItem>> {
    #[derive(Deserialize)]
    struct Lbl {
        name: String,
    }
    #[derive(Deserialize, Default)]
    struct HeadRepo {
        #[serde(default, rename = "nameWithOwner")]
        name_with_owner: String,
    }
    #[derive(Deserialize)]
    struct Row {
        number: i64,
        #[serde(default)]
        title: String,
        #[serde(default, rename = "headRefName")]
        head_branch: String,
        #[serde(default, rename = "baseRefName")]
        base_branch: String,
        #[serde(default, rename = "headRefOid")]
        head_sha: String,
        #[serde(default, rename = "headRepository")]
        head_repo: Option<HeadRepo>,
        #[serde(default, rename = "updatedAt")]
        updated_at: String,
        #[serde(default)]
        labels: Vec<Lbl>,
        #[serde(default)]
        url: String,
        #[serde(default, rename = "isDraft")]
        is_draft: bool,
    }
    let rows: Vec<Row> = serde_json::from_slice(raw)?;
    Ok(rows
        .into_iter()
        .map(|r| PrListItem {
            number: r.number,
            title: r.title,
            head_branch: r.head_branch,
            base_branch: r.base_branch,
            head_sha: r.head_sha,
            head_repo: r.head_repo.map(|hr| hr.name_with_owner).unwrap_or_default(),
            updated_at: r.updated_at,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            url: r.url,
            is_draft: r.is_draft,
        })
        .collect())
}

pub fn parse_open_issues(raw: &[u8]) -> Result<Vec<OpenIssueSnapshot>> {
    #[derive(Deserialize)]
    struct Lbl {
        name: String,
    }
    #[derive(Deserialize)]
    struct Row {
        number: i64,
        #[serde(default)]
        title: String,
        #[serde(default)]
        url: String,
        #[serde(default)]
        labels: Vec<Lbl>,
        #[serde(default, rename = "updatedAt")]
        updated_at: String,
    }
    let rows: Vec<Row> = serde_json::from_slice(raw)?;
    Ok(rows
        .into_iter()
        .map(|r| OpenIssueSnapshot {
            number: r.number,
            title: r.title,
            url: r.url,
            labels: r.labels.into_iter().map(|l| l.name).collect(),
            updated_at: r.updated_at,
        })
        .collect())
}

pub fn parse_pr_graphql(raw: &[u8]) -> Result<Option<PrSnapshot>> {
    let v: Value = serde_json::from_slice(raw)?;
    if let Some(errs) = v.get("errors").and_then(Value::as_array) {
        if !errs.is_empty() {
            let msg = errs
                .iter()
                .filter_map(|e| {
                    let ty = e.get("type").and_then(Value::as_str).unwrap_or("");
                    let m = e.get("message").and_then(Value::as_str).unwrap_or("");
                    if ty.is_empty() && m.is_empty() {
                        None
                    } else if ty.is_empty() {
                        Some(m.to_string())
                    } else {
                        Some(format!("{ty}: {m}"))
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            bail!("graphql error: {msg}");
        }
    }
    let Some(pr) = v
        .get("data")
        .and_then(|d| d.get("repository"))
        .and_then(|r| r.get("pullRequest"))
        .filter(|p| p.is_object())
    else {
        return Ok(None);
    };
    let s = |k: &str| {
        pr.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let state = s("state");
    if !state.is_empty() && !state.eq_ignore_ascii_case("OPEN") {
        return Ok(None);
    }
    let number = pr.get("number").and_then(Value::as_i64).unwrap_or(0);
    if number <= 0 {
        return Ok(None);
    }
    let labels: Vec<String> = pr
        .pointer("/labels/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|n| n.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();

    let mut last_commit_at = String::new();
    let mut head_sha = s("headRefOid");
    let mut checks: Vec<CheckInfo> = Vec::new();
    if let Some(commit) = pr
        .pointer("/commits/nodes/0/commit")
        .filter(|c| c.is_object())
    {
        if head_sha.is_empty() {
            head_sha = commit
                .get("oid")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
        last_commit_at = commit
            .get("committedDate")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Some(nodes) = commit
            .pointer("/statusCheckRollup/contexts/nodes")
            .and_then(Value::as_array)
        {
            for n in nodes {
                let is_ctx = n
                    .get("__typename")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "StatusContext")
                    || n.get("context").is_some();
                let is_required = n.get("isRequired").and_then(Value::as_bool);
                if is_ctx {
                    let name = n
                        .get("context")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let status = n
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    checks.push(CheckInfo {
                        name,
                        status,
                        conclusion: String::new(),
                        is_required,
                        is_status_context: true,
                    });
                } else {
                    let name = n
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let status = n
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let conclusion = n
                        .get("conclusion")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    checks.push(CheckInfo {
                        name,
                        status,
                        conclusion,
                        is_required,
                        is_status_context: false,
                    });
                }
            }
        }
    }

    let unresolved_threads = pr
        .pointer("/reviewThreads/nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|t| {
            t.get("isResolved").and_then(Value::as_bool) != Some(true)
                && t.get("isOutdated").and_then(Value::as_bool) != Some(true)
        })
        .count();

    let head_repo = pr
        .pointer("/headRepository/nameWithOwner")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let last_review_at = pr
        .pointer("/reviews/nodes/0")
        .and_then(|r| {
            r.get("updatedAt")
                .or_else(|| r.get("submittedAt"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();

    let last_comment_at = pr
        .pointer("/comments/nodes/0")
        .and_then(|c| {
            c.get("updatedAt")
                .or_else(|| c.get("createdAt"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();

    Ok(Some(PrSnapshot {
        number,
        title: s("title"),
        url: s("url"),
        state,
        is_draft: pr.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        head_branch: s("headRefName"),
        base_branch: s("baseRefName"),
        head_sha,
        head_repo,
        mergeable: s("mergeable"),
        merge_state_status: s("mergeStateStatus"),
        updated_at: s("updatedAt"),
        labels,
        last_commit_at,
        last_review_at,
        last_comment_at,
        checks,
        unresolved_threads,
    }))
}

// ------------------------------------------------------------------ hub tick

impl Hub<'_> {
    /// Enabled hub repos with per-PR watch turned on.
    pub(super) fn pr_watch_repos(&self) -> Vec<crate::config::RepoEntry> {
        self.cfg
            .enabled_watch_repos()
            .into_iter()
            .filter(|r| self.cfg.hub_pr_watches(r))
            .collect()
    }

    /// Run one per-PR watch pass across all opted-in hub repos (#511).
    /// With `pr_watch` off on all repos, returns immediately with zero GitHub calls.
    pub fn pr_watch_tick(
        &self,
        pre_statuses: Option<&Statuses>,
        intake_paused: bool,
    ) -> Result<()> {
        let repos = self.pr_watch_repos();
        if repos.is_empty() {
            return Ok(());
        }
        let now = self.env.act.now();
        let mut fetched_statuses: Option<Statuses> = None;
        let mut ran_buckets: HashSet<String> = HashSet::new();
        let mut rate_limited_buckets: HashSet<String> = HashSet::new();

        for repo in &repos {
            let slug = repo.github.trim();
            if slug.is_empty() {
                continue;
            }
            let bucket = backoff_bucket(self.cfg, slug);
            if rate_limited_buckets.contains(&bucket) {
                continue;
            }
            if let Some(bo) = load_backoff_for(self.db, &bucket) {
                if crate::rfc3339::parse(&bo.until).is_some_and(|until| until > now) {
                    tracing::debug!(
                        repo = %slug,
                        bucket = %bucket,
                        until = %bo.until,
                        streak = bo.streak,
                        "hub pr_watch: backing off after rate limit"
                    );
                    continue;
                }
            }
            ran_buckets.insert(bucket.clone());

            let open_prs = match self.env.gh.list_open_prs(slug) {
                Ok(list) => list,
                Err(e) => {
                    if self.maybe_backoff(&bucket, &e, now) {
                        rate_limited_buckets.insert(bucket);
                    } else {
                        tracing::warn!(repo = %slug, "hub pr_watch: list open PRs failed: {e:#}");
                    }
                    continue;
                }
            };

            let mut seen_pr_nums: HashSet<i64> = HashSet::new();
            let mut repo_complete = true;
            let mut repo_rate_limited = false;

            for item in &open_prs {
                let pr = match self.env.gh.view_pr_watch(slug, item.number) {
                    Ok(Some(p)) => p,
                    Ok(None) => {
                        delete_record(self.db, slug, item.number);
                        continue;
                    }
                    Err(e) => {
                        if self.maybe_backoff(&bucket, &e, now) {
                            rate_limited_buckets.insert(bucket.clone());
                            repo_rate_limited = true;
                            repo_complete = false;
                            break;
                        }
                        tracing::warn!(repo = %slug, pr = item.number, "hub pr_watch: view PR failed: {e:#}");
                        repo_complete = false;
                        continue;
                    }
                };
                seen_pr_nums.insert(pr.number);
                self.handle_watched_pr(
                    repo,
                    &pr,
                    pre_statuses,
                    &mut fetched_statuses,
                    intake_paused,
                    now,
                )?;
            }

            if repo_rate_limited {
                continue;
            }

            if repo_complete {
                // Prune only PR records confirmed closed or merged by GitHub so
                // an open PR omitted from a capped/shifted page never loses its
                // try cap, dedupe keys or active fix lock.
                for rec in load_records(self.db) {
                    if rec.repo == slug
                        && rec.item_kind == "pr"
                        && !seen_pr_nums.contains(&rec.number)
                    {
                        match self.env.gh.state(slug, rec.number) {
                            Ok(GhState::Closed | GhState::Merged) => {
                                delete_record(self.db, slug, rec.number);
                            }
                            Ok(GhState::Open) => {}
                            Err(e) => {
                                if self.maybe_backoff(&bucket, &e, now) {
                                    rate_limited_buckets.insert(bucket.clone());
                                    repo_rate_limited = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            if repo_rate_limited {
                continue;
            }

            // Quiet ping check for open labelled issues (not PRs) when quiet_after > 0.
            if !self.cfg.hub.pr_watch_quiet_after.is_zero() {
                match self.env.gh.list_open_issues_for_quiet(slug) {
                    Ok(issues) => {
                        if self.handle_quiet_issues(slug, &bucket, &issues, now)? {
                            rate_limited_buckets.insert(bucket);
                            continue;
                        }
                    }
                    Err(e) => {
                        if self.maybe_backoff(&bucket, &e, now) {
                            rate_limited_buckets.insert(bucket);
                            continue;
                        }
                        tracing::warn!(repo = %slug, "hub pr_watch: list open issues failed: {e:#}");
                    }
                }
            }
        }

        for bucket in ran_buckets {
            if !rate_limited_buckets.contains(&bucket) {
                clear_backoff_for(self.db, &bucket);
            }
        }
        Ok(())
    }

    fn maybe_backoff(&self, bucket: &str, err: &anyhow::Error, now: Timestamp) -> bool {
        let msg = format!("{err:#}");
        if !is_rate_limit_error(&msg) {
            return false;
        }
        let streak = load_backoff_for(self.db, bucket).map_or(1, |b| b.streak.saturating_add(1));
        let delay = backoff_duration(self.cfg.hub.pr_watch_interval, streak);
        let until = now + jiff::SignedDuration::from_secs(delay.as_secs() as i64);
        let state = BackoffState {
            until: crate::rfc3339::secs(until),
            streak,
            last_error: msg.chars().take(200).collect(),
        };
        tracing::warn!(
            bucket = %bucket,
            streak,
            until = %state.until,
            "hub pr_watch: GitHub rate limit hit; backing off"
        );
        save_backoff_for(self.db, bucket, &state);
        true
    }

    fn handle_watched_pr(
        &self,
        repo: &crate::config::RepoEntry,
        pr: &PrSnapshot,
        pre_statuses: Option<&Statuses>,
        fetched_statuses: &mut Option<Statuses>,
        intake_paused: bool,
        now: Timestamp,
    ) -> Result<()> {
        let slug = repo.github.trim();
        let prev = load_record(self.db, slug, pr.number);
        let mut rec = prev.clone().unwrap_or_else(|| PrWatchRecord {
            repo: slug.to_string(),
            number: pr.number,
            item_kind: "pr".into(),
            ..PrWatchRecord::default()
        });

        let new_labels_sig = labels_sig(&pr.labels);
        let head_changed = prev.as_ref().is_some_and(|p| {
            !p.head_sha.is_empty()
                && !pr.head_sha.is_empty()
                && !p.head_sha.eq_ignore_ascii_case(&pr.head_sha)
        });
        let labels_changed = prev
            .as_ref()
            .is_some_and(|p| p.labels_sig != new_labels_sig);

        rec.item_kind = "pr".into();
        rec.title = pr.title.clone();
        rec.url = if pr.url.is_empty() {
            format!("https://github.com/{slug}/pull/{}", pr.number)
        } else {
            pr.url.clone()
        };
        rec.head_branch = pr.head_branch.clone();
        rec.base_branch = pr.base_branch.clone();
        rec.head_sha = pr.head_sha.clone();
        rec.labels_sig = new_labels_sig;
        rec.last_checked_at = crate::rfc3339::secs(now);

        let outcome = classify_pr(pr, &self.cfg.hub.review_status_prefix);
        rec.last_result = outcome.last_result.clone();
        rec.last_detail = outcome.detail.clone();
        rec.unresolved_threads = outcome.unresolved_threads;
        rec.failing_checks = outcome.failing_checks.clone();

        // Check whether a previously queued PR-watch fix task is still active.
        // Always check worker status before clearing the lock — never clear it
        // merely because the head SHA changed, or a second writer (or hub
        // intake) could start while the first fix task is still running.
        let mut fix_still_running = false;
        if !rec.active_task_key.is_empty() {
            let statuses = match pre_statuses {
                Some(s) => s,
                None => fetched_statuses.get_or_insert_with(|| self.fetch_all()),
            };
            match task_running_on_worker(statuses, &rec.active_worker, &rec.active_task_key) {
                TaskFlight::Running => {
                    if !rec.active_dkey.is_empty() && !rec.seen_keys.contains(&rec.active_dkey) {
                        rec.tries_used = rec.tries_used.saturating_add(1);
                        rec.seen_keys.push(rec.active_dkey.clone());
                    }
                    rec.active_unknown_ticks = 0;
                    fix_still_running = true;
                }
                TaskFlight::Unknown => {
                    rec.active_unknown_ticks = rec.active_unknown_ticks.saturating_add(1);
                    if rec.active_unknown_ticks < MAX_UNKNOWN_FLIGHT_TICKS {
                        fix_still_running = true;
                    } else {
                        let expired_key = rec.active_task_key.clone();
                        let unconfirmed = !rec.active_dkey.is_empty()
                            && !rec.seen_keys.contains(&rec.active_dkey);
                        if unconfirmed {
                            rec.tries_used = rec.tries_used.saturating_add(1);
                        }
                        tracing::warn!(
                            repo = %slug,
                            pr = pr.number,
                            worker = %rec.active_worker,
                            task = %expired_key,
                            unknown_ticks = rec.active_unknown_ticks,
                            unconfirmed,
                            "hub pr_watch: releasing fix lock after repeated unknown worker status"
                        );
                        self.db
                            .hub_record_event(
                                slug,
                                pr.number,
                                "",
                                "pr_watch_lock_expired",
                                &format!(
                                    "released lock on {expired_key} after {} unknown status ticks",
                                    rec.active_unknown_ticks
                                ),
                            )
                            .or_log("db.hub_record_event");
                        rec.active_task_key.clear();
                        rec.active_worker.clear();
                        rec.active_head_sha.clear();
                        rec.active_dkey.clear();
                        rec.active_unknown_ticks = 0;
                    }
                }
                TaskFlight::FinishedListed => {
                    if !rec.active_dkey.is_empty() && !rec.seen_keys.contains(&rec.active_dkey) {
                        rec.tries_used = rec.tries_used.saturating_add(1);
                        rec.seen_keys.push(rec.active_dkey.clone());
                    }
                    // A branch fix pushes before its task rests: a head that
                    // did not move means the try made no progress.
                    if !rec.active_head_sha.is_empty()
                        && rec.active_head_sha.eq_ignore_ascii_case(&pr.head_sha)
                    {
                        rec.no_progress_head = pr.head_sha.clone();
                    }
                    rec.active_task_key.clear();
                    rec.active_worker.clear();
                    rec.active_head_sha.clear();
                    rec.active_dkey.clear();
                    rec.active_unknown_ticks = 0;
                }
                TaskFlight::Missing => {
                    if !rec.active_dkey.is_empty() && !rec.seen_keys.contains(&rec.active_dkey) {
                        rec.tries_used = rec.tries_used.saturating_add(1);
                    } else if !rec.active_dkey.is_empty()
                        && !rec.active_head_sha.is_empty()
                        && rec.active_head_sha.eq_ignore_ascii_case(&pr.head_sha)
                    {
                        // A confirmed try that is gone from the worker's
                        // list left the head as it was: no progress either.
                        rec.no_progress_head = pr.head_sha.clone();
                    }
                    rec.active_task_key.clear();
                    rec.active_worker.clear();
                    rec.active_head_sha.clear();
                    rec.active_dkey.clear();
                    rec.active_unknown_ticks = 0;
                }
            }
        }

        // Check whether any hub cycle (proof, review, coding, research) is open.
        let lanes = self.db.hub_lanes_for(slug, pr.number)?;
        let cycle_open = !lanes.is_empty() && super::verdict(&lanes).is_none();
        let max_tries = self.cfg.hub.pr_watch_max_tries;
        let mut acted_now = false;

        if let Some(kind) = outcome.failure_kind {
            if cycle_open {
                rec.next_action = "skipped (cycle open)".into();
            } else if fix_still_running {
                rec.next_action = format!("fix running ({})", rec.active_task_key);
            } else if pr.head_repo.trim().is_empty() {
                rec.next_action = "skipped (head repo unknown)".into();
            } else if !is_same_repo_pr(slug, &pr.head_repo) {
                if !rec.sent_back {
                    self.notify_fork_pr(&mut rec, &pr.head_repo);
                    acted_now = true;
                } else if rec.sent_back_to.is_empty() {
                    rec.next_action = "skipped (fork PR)".into();
                } else {
                    rec.next_action = format!("skipped (fork PR; notified {})", rec.sent_back_to);
                }
            } else if rec.sent_back {
                let who = if rec.sent_back_to.is_empty() {
                    "owner"
                } else {
                    rec.sent_back_to.as_str()
                };
                rec.next_action = format!("sent back to {who}");
            } else if rec.tries_used >= max_tries {
                self.send_pr_back(&mut rec, max_tries);
                acted_now = true;
            } else {
                let dkey = dedupe_key(slug, pr.number, &pr.head_sha, kind);
                let no_progress = !rec.no_progress_head.is_empty()
                    && rec.no_progress_head.eq_ignore_ascii_case(&pr.head_sha);
                let told = no_progress && rec.no_progress_told.eq_ignore_ascii_case(&pr.head_sha);
                if rec.seen_keys.contains(&dkey) && no_progress && !told {
                    // The try on this head finished and left it as it was:
                    // it is never tried again, so tell the owner now rather
                    // than wait in silence. A new head (anyone's push) still
                    // gets the tries left under the cap.
                    tracing::info!(
                        repo = %slug,
                        pr = pr.number,
                        tries = rec.tries_used,
                        "hub pr_watch: fix try made no progress; telling the owner"
                    );
                    self.tell_no_progress(&mut rec, max_tries);
                    acted_now = true;
                } else if rec.seen_keys.contains(&dkey) && told {
                    rec.next_action = "already tried on this head (owner told)".into();
                } else if rec.seen_keys.contains(&dkey) {
                    rec.next_action = "already tried on this head".into();
                } else if pr.head_branch.trim().is_empty()
                    || pr
                        .head_branch
                        .trim()
                        .eq_ignore_ascii_case(pr.base_branch.trim())
                {
                    rec.next_action = "missing or invalid head branch".into();
                } else if pr.head_sha.trim().is_empty() {
                    rec.next_action = "missing head SHA".into();
                } else if intake_paused {
                    rec.next_action = "waiting (intake paused)".into();
                } else {
                    let statuses = match pre_statuses {
                        Some(s) => s,
                        None => fetched_statuses.get_or_insert_with(|| self.fetch_all()),
                    };
                    match self.pick_fix_worker(slug, &repo.name, statuses)? {
                        None => {
                            rec.next_action = "waiting for coding worker".into();
                        }
                        Some((worker, worker_repo)) => {
                            let try_num = rec.tries_used + 1;
                            let task_key = fix_task_key(&repo.name, pr.number, try_num);
                            let prompt = build_fix_prompt(slug, pr, kind, &outcome.failing_checks);
                            let title = match kind {
                                FailureKind::Conflict => {
                                    format!("Resolve merge conflict on PR #{}", pr.number)
                                }
                                FailureKind::RedCheck => {
                                    format!("Fix red checks on PR #{}", pr.number)
                                }
                            };
                            let req = WorkerTaskRequest {
                                repo: worker_repo,
                                key: Some(task_key.clone()),
                                title,
                                body: prompt,
                                branch: pr.head_branch.clone(),
                                expected_head: Some(pr.head_sha.clone()),
                                pr: Some(pr.number as u64),
                                labels: self.cfg.hub.coding_class_label.clone(),
                                idempotency_key: format!("pr-watch:{dkey}:try-{try_num}"),
                            };
                            match self.env.act.queue_branch_fix(worker, &req) {
                                Ok(queued_key) => {
                                    rec.tries_used = try_num;
                                    rec.seen_keys.push(dkey.clone());
                                    rec.active_task_key = queued_key.clone();
                                    rec.active_worker = worker.name.clone();
                                    rec.active_head_sha = pr.head_sha.clone();
                                    rec.active_dkey = dkey;
                                    rec.active_unknown_ticks = 0;
                                    rec.next_action = format!("fix queued ({queued_key})");
                                    acted_now = true;
                                    self.db
                                        .hub_record_event(
                                            slug,
                                            pr.number,
                                            "",
                                            "pr_watch_fix_queued",
                                            &format!(
                                            "try {try_num}/{max_tries} on {} ({}): {queued_key}",
                                            worker.name,
                                            kind.as_str()
                                        ),
                                        )
                                        .or_log("db.hub_record_event");
                                    tracing::info!(
                                        repo = %slug,
                                        pr = pr.number,
                                        worker = %worker.name,
                                        task = %queued_key,
                                        kind = kind.as_str(),
                                        "hub pr_watch: queued same-branch fix"
                                    );
                                }
                                Err(e)
                                    if is_ambiguous_queue_error(&e)
                                        || is_idempotency_conflict_error(&e) =>
                                {
                                    // The worker may already have created `task_key` (transport /
                                    // timeout drop after POST, or real idempotency conflict). Hold
                                    // a bounded lock on `task_key` without immediately burning a
                                    // try; subsequent ticks adopt it if worker `/status` lists it
                                    // or release and count a try once bounded retries expire.
                                    rec.active_task_key = task_key.clone();
                                    rec.active_worker = worker.name.clone();
                                    rec.active_head_sha = pr.head_sha.clone();
                                    rec.active_dkey = dkey;
                                    rec.active_unknown_ticks = 0;
                                    rec.next_action =
                                        format!("fix pending confirmation ({task_key})");
                                    acted_now = true;
                                    tracing::warn!(
                                        repo = %slug,
                                        pr = pr.number,
                                        worker = %worker.name,
                                        task = %task_key,
                                        "hub pr_watch: queue outcome uncertain/conflict; holding lock to check worker status: {e:#}"
                                    );
                                }
                                Err(e) => {
                                    rec.tries_used = try_num;
                                    acted_now = true;
                                    tracing::warn!(
                                        repo = %slug,
                                        pr = pr.number,
                                        worker = %worker.name,
                                        tries = try_num,
                                        max_tries,
                                        "hub pr_watch: queue same-branch fix failed: {e:#}"
                                    );
                                    self.db
                                        .hub_record_event(
                                            slug,
                                            pr.number,
                                            "",
                                            "pr_watch_queue_failed",
                                            &format!(
                                                "try {try_num}/{max_tries} on {} ({}): {e}",
                                                worker.name,
                                                kind.as_str()
                                            ),
                                        )
                                        .or_log("db.hub_record_event");
                                    if rec.tries_used >= max_tries {
                                        self.send_pr_back(&mut rec, max_tries);
                                    } else {
                                        rec.next_action = format!("queue failed: {e}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else if outcome.unresolved_threads > 0 {
            rec.next_action = "unresolved review threads (not auto-fixed)".into();
        } else if cycle_open {
            rec.next_action = "cycle open".into();
        } else if fix_still_running {
            rec.next_action = format!("fix running ({})", rec.active_task_key);
        } else {
            rec.next_action = "none".into();
        }

        // Quiet ping check for open, labelled PRs.
        let lane_ts = self.latest_hub_activity_ts(slug, pr.number);
        let ts_refs: Vec<&str> = [
            pr.updated_at.as_str(),
            pr.last_commit_at.as_str(),
            pr.last_review_at.as_str(),
            pr.last_comment_at.as_str(),
            lane_ts.as_deref().unwrap_or(""),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
        let activity = compute_activity_at(
            &ts_refs,
            prev.as_ref().map(|p| p.last_activity_at.as_str()),
            head_changed || labels_changed || acted_now || fix_still_running,
            now,
        );
        rec.last_activity_at = crate::rfc3339::secs(activity);

        if !pr.labels.is_empty()
            && !fix_still_running
            && !self.cfg.hub.pr_watch_quiet_after.is_zero()
        {
            self.maybe_send_quiet_ping(&mut rec, activity, now);
        }

        save_record(self.db, &rec)
    }

    fn notify_fork_pr(&self, rec: &mut PrWatchRecord, head_repo: &str) {
        let Some(owner) = owner_for_repo(self.cfg, &rec.repo) else {
            tracing::info!(
                repo = %rec.repo,
                pr = rec.number,
                head_repo = %head_repo,
                "hub pr_watch: skipped fork PR (no [[repo]] owner or notify_agent configured)"
            );
            rec.sent_back = true;
            rec.next_action = "skipped (fork PR; no owner configured)".into();
            return;
        };
        let msg = format_fork_pr_skipped(rec, head_repo, &owner);
        let id = format!("pr_watch_fork:{}#{}", rec.repo, rec.number);
        match self.env.act.notify_owner(&id, &owner, &msg, true) {
            Ok(()) => {
                rec.sent_back = true;
                rec.sent_back_to = owner.clone();
                rec.next_action = format!("skipped (fork PR; notified {owner})");
                self.db
                    .hub_record_event(
                        &rec.repo,
                        rec.number,
                        "",
                        "pr_watch_fork_skipped",
                        &format!(
                            "fork PR from {} -> notified {owner}",
                            sanitize_field(head_repo)
                        ),
                    )
                    .or_log("db.hub_record_event");
                tracing::info!(
                    repo = %rec.repo,
                    pr = rec.number,
                    head_repo = %head_repo,
                    owner = %owner,
                    "hub pr_watch: skipped fork PR and notified repo owner"
                );
            }
            Err(e) => {
                tracing::warn!(
                    repo = %rec.repo,
                    pr = rec.number,
                    owner = %owner,
                    "hub pr_watch: failed to notify owner of fork PR: {e:#}"
                );
                rec.next_action = format!("skipped (fork PR; notify pending: {e})");
            }
        }
    }

    /// One owner notice for a head a finished try left unchanged. Unlike
    /// [`Self::send_pr_back`] the watch goes on: a new head still gets the
    /// tries left under the cap.
    fn tell_no_progress(&self, rec: &mut PrWatchRecord, max_tries: u32) {
        let head = rec.head_sha.clone();
        let Some(owner) = owner_for_repo(self.cfg, &rec.repo) else {
            rec.no_progress_told = head;
            rec.next_action = "already tried on this head (no owner configured)".into();
            return;
        };
        // The send-back fields, under a first line that says the watch goes
        // on (the PR is not sent back).
        let full = format_sent_back(rec, max_tries, &owner);
        let fields = full.split_once('\n').map_or("", |(_, rest)| rest);
        let msg = format!(
            "atr pr_watch {}#{}: fix try made no progress; telling {}\n{fields}\nreason=the last fix try left the head unchanged; a new head gets the tries left",
            sanitize_field(&rec.repo),
            rec.number,
            sanitize_field(&owner)
        );
        let id = format!("pr_watch_no_progress:{}#{}:{head}", rec.repo, rec.number);
        match self.env.act.notify_owner(&id, &owner, &msg, true) {
            Ok(()) => {
                rec.no_progress_told = head;
                rec.next_action = format!("told {owner} (no progress on this head)");
                self.db
                    .hub_record_event(
                        &rec.repo,
                        rec.number,
                        "",
                        "pr_watch_no_progress",
                        &format!(
                            "told {owner}: try {}/{max_tries} left head {} unchanged",
                            rec.tries_used,
                            short_sha(&rec.head_sha)
                        ),
                    )
                    .or_log("db.hub_record_event");
            }
            Err(e) => {
                tracing::warn!(
                    repo = %rec.repo,
                    pr = rec.number,
                    owner = %owner,
                    "hub pr_watch: failed to notify owner: {e:#}"
                );
                rec.next_action = format!("send-back pending ({owner}): {e}");
            }
        }
    }

    fn send_pr_back(&self, rec: &mut PrWatchRecord, max_tries: u32) {
        let Some(owner) = owner_for_repo(self.cfg, &rec.repo) else {
            tracing::warn!(
                repo = %rec.repo,
                pr = rec.number,
                "hub pr_watch: PR is sent back, but no [[repo]] owner or notify_agent is configured"
            );
            rec.sent_back = true;
            rec.next_action = "stopped (no owner configured)".into();
            return;
        };
        let msg = format_sent_back(rec, max_tries, &owner);
        let id = format!(
            "pr_watch_sent_back:{}#{}:{}",
            rec.repo, rec.number, rec.tries_used
        );
        match self.env.act.notify_owner(&id, &owner, &msg, true) {
            Ok(()) => {
                rec.sent_back = true;
                rec.sent_back_to = owner.clone();
                rec.next_action = format!("sent back to {owner}");
                self.db
                    .hub_record_event(
                        &rec.repo,
                        rec.number,
                        "",
                        "pr_watch_sent_back",
                        &format!(
                            "sent back to {owner} after {}/{max_tries} tries",
                            rec.tries_used
                        ),
                    )
                    .or_log("db.hub_record_event");
                tracing::info!(
                    repo = %rec.repo,
                    pr = rec.number,
                    owner = %owner,
                    "hub pr_watch: sent PR back to repo owner"
                );
            }
            Err(e) => {
                tracing::warn!(
                    repo = %rec.repo,
                    pr = rec.number,
                    owner = %owner,
                    "hub pr_watch: failed to notify owner: {e:#}"
                );
                rec.next_action = format!("send-back pending ({owner}): {e}");
            }
        }
    }

    fn maybe_send_quiet_ping(&self, rec: &mut PrWatchRecord, activity: Timestamp, now: Timestamp) {
        let quiet_secs = now.duration_since(activity).as_secs();
        let threshold = self.cfg.hub.pr_watch_quiet_after.as_secs() as i64;
        if quiet_secs < threshold {
            return;
        }
        if rec.quiet_pinged_for == rec.last_activity_at {
            return;
        }
        let Some(owner) = owner_for_repo(self.cfg, &rec.repo) else {
            tracing::warn!(
                repo = %rec.repo,
                number = rec.number,
                "hub pr_watch: item is quiet, but no [[repo]] owner or notify_agent is configured"
            );
            return;
        };
        let msg = format_quiet_ping(rec, quiet_secs, &owner);
        let id = format!(
            "pr_watch_quiet:{}#{}:{}",
            rec.repo, rec.number, rec.last_activity_at
        );
        match self.env.act.notify_owner(&id, &owner, &msg, false) {
            Ok(()) => {
                rec.quiet_pinged_for = rec.last_activity_at.clone();
                self.db
                    .hub_record_event(
                        &rec.repo,
                        rec.number,
                        "",
                        "pr_watch_quiet_ping",
                        &format!(
                            "quiet for {} -> pinged {owner}",
                            fmt_quiet_duration(quiet_secs)
                        ),
                    )
                    .or_log("db.hub_record_event");
                tracing::info!(
                    repo = %rec.repo,
                    number = rec.number,
                    owner = %owner,
                    quiet_for = %fmt_quiet_duration(quiet_secs),
                    "hub pr_watch: sent quiet ping to repo owner"
                );
            }
            Err(e) => {
                tracing::warn!(
                    repo = %rec.repo,
                    number = rec.number,
                    owner = %owner,
                    "hub pr_watch: failed to send quiet ping: {e:#}"
                );
            }
        }
    }

    /// Check open, labelled hub issues (non-PRs) for quietness before they are done.
    /// Returns `Ok(true)` if a rate-limit error triggered backoff during state checks.
    fn handle_quiet_issues(
        &self,
        slug: &str,
        bucket: &str,
        issues: &[OpenIssueSnapshot],
        now: Timestamp,
    ) -> Result<bool> {
        let listed_issue_nums: HashSet<i64> = issues.iter().map(|i| i.number).collect();
        let mut active_issue_nums: HashSet<i64> = HashSet::new();
        for issue in issues {
            if issue.labels.is_empty() {
                continue;
            }
            let lanes = self.db.hub_lanes_for(slug, issue.number)?;
            let verdict = super::verdict(&lanes);
            let cycle_open = !lanes.is_empty() && verdict.is_none();
            let has_hub_label = self.issue_has_hub_label(&issue.labels);
            // Only watch issues that are actively in the hub workflow and not done ("passed").
            if !cycle_open && (!has_hub_label || verdict == Some("passed")) {
                continue;
            }
            active_issue_nums.insert(issue.number);

            let prev = load_record(self.db, slug, issue.number);
            let mut rec = prev.clone().unwrap_or_else(|| PrWatchRecord {
                repo: slug.to_string(),
                number: issue.number,
                item_kind: "issue".into(),
                ..PrWatchRecord::default()
            });
            let new_sig = labels_sig(&issue.labels);
            let labels_changed = prev.as_ref().is_some_and(|p| p.labels_sig != new_sig);
            rec.item_kind = "issue".into();
            rec.title = issue.title.clone();
            rec.url = if issue.url.is_empty() {
                format!("https://github.com/{slug}/issues/{}", issue.number)
            } else {
                issue.url.clone()
            };
            rec.labels_sig = new_sig;
            rec.last_checked_at = crate::rfc3339::secs(now);
            rec.last_result = if cycle_open {
                "cycle_open".into()
            } else if let Some(v) = verdict {
                v.into()
            } else {
                "labelled".into()
            };
            rec.last_detail = if cycle_open {
                format!(
                    "open cycle ({})",
                    lanes
                        .iter()
                        .map(|l| format!(
                            "{}:{}",
                            if l.lane.is_empty() {
                                "whole"
                            } else {
                                l.lane.as_str()
                            },
                            l.state
                        ))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                rec.last_result.clone()
            };
            rec.next_action = "none".into();

            let lane_ts = self.latest_hub_activity_ts(slug, issue.number);
            let ts_refs: Vec<&str> = [issue.updated_at.as_str(), lane_ts.as_deref().unwrap_or("")]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect();
            let activity = compute_activity_at(
                &ts_refs,
                prev.as_ref().map(|p| p.last_activity_at.as_str()),
                labels_changed,
                now,
            );
            rec.last_activity_at = crate::rfc3339::secs(activity);
            self.maybe_send_quiet_ping(&mut rec, activity, now);
            save_record(self.db, &rec)?;
        }

        // Prune stored issue records that were seen as done/unlabelled in the
        // open list, or confirmed closed/merged by GitHub. Never drop an open
        // issue merely because it was absent from a list page.
        for rec in load_records(self.db) {
            if rec.repo == slug
                && rec.item_kind == "issue"
                && !active_issue_nums.contains(&rec.number)
            {
                if listed_issue_nums.contains(&rec.number) {
                    delete_record(self.db, slug, rec.number);
                } else {
                    match self.env.gh.state(slug, rec.number) {
                        Ok(GhState::Closed | GhState::Merged) => {
                            delete_record(self.db, slug, rec.number);
                        }
                        Ok(GhState::Open) => {}
                        Err(e) => {
                            if self.maybe_backoff(bucket, &e, now) {
                                return Ok(true);
                            }
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    fn issue_has_hub_label(&self, labels: &[String]) -> bool {
        let hub = &self.cfg.hub;
        let matches =
            |want: &str| !want.is_empty() && labels.iter().any(|l| l.eq_ignore_ascii_case(want));
        if hub.intake_labels.iter().any(|l| matches(l)) {
            return true;
        }
        for c in [
            &hub.proof_class_label,
            &hub.coding_class_label,
            &hub.research_class_label,
            &hub.review_class_label,
        ] {
            if matches(c) {
                return true;
            }
        }
        for w in &self.cfg.workers {
            if w.all_labels().iter().any(|l| matches(l)) {
                return true;
            }
        }
        false
    }

    fn latest_hub_activity_ts(&self, repo: &str, number: i64) -> Option<String> {
        let mut best: Option<(Timestamp, String)> = None;
        let mut consider = |s: &str| {
            if let Some(t) = crate::rfc3339::parse(s) {
                if best.as_ref().is_none_or(|(cur, _)| t > *cur) {
                    best = Some((t, s.to_string()));
                }
            }
        };
        if let Ok(lanes) = self.db.hub_lanes_for(repo, number) {
            for l in &lanes {
                consider(&l.created);
            }
        }
        if let Ok(events) = self.db.hub_events_for(repo, number) {
            for e in &events {
                // Don't count our own quiet ping event as fresh activity!
                if e.kind == "pr_watch_quiet_ping" {
                    continue;
                }
                consider(&e.at);
            }
        }
        best.map(|(_, s)| s)
    }

    /// Pick an available coding worker for a same-branch fix on `(repo_slug, repo_name)`,
    /// returning `(worker, repo_identifier_for_worker)`.
    fn pick_fix_worker(
        &self,
        repo_slug: &str,
        repo_name: &str,
        statuses: &Statuses,
    ) -> Result<Option<(&WorkerEntry, String)>> {
        // `POST /worker/task` does not rely on a worker's GitHub label poller,
        // so `github_auth.level == "off"` (GitHub intake disabled) must not
        // disqualify a worker that still has the repo and free coding slots.
        // (`github_auth.level == "fail"` still blocks.)
        let adjusted: Statuses = statuses
            .iter()
            .map(|(k, v)| {
                let v2 = v.as_ref().map(|st| {
                    if st.pointer("/github_auth/level").and_then(Value::as_str) == Some("off") {
                        let mut copy = st.clone();
                        if let Some(obj) =
                            copy.get_mut("github_auth").and_then(Value::as_object_mut)
                        {
                            obj.insert("level".into(), Value::String("ok".into()));
                        }
                        copy
                    } else {
                        st.clone()
                    }
                });
                (k.clone(), v2)
            })
            .collect();
        let (ws, mut views) = self.views(&adjusted)?;
        let names: Vec<&str> = ws.iter().map(|w| w.name.as_str()).collect();
        placement::constrain(
            &mut views,
            &names,
            repo_slug,
            &IntakeKind::Coding,
            &self.cfg.hub,
        );

        let mut worker_repos: Vec<String> = vec![repo_slug.to_string(); ws.len()];
        for (i, (w, v)) in ws.iter().zip(views.iter_mut()).enumerate() {
            if matches!(v.avail, Avail::Blocked(_)) {
                continue;
            }
            if let Some(st) = statuses.get(&w.name).and_then(|s| s.as_ref()) {
                if let Some(rows) = st.get("repos").and_then(Value::as_array) {
                    let found = rows.iter().find_map(|r| {
                        if r.get("enabled").and_then(Value::as_bool) == Some(false) {
                            return None;
                        }
                        if r.get("mode").and_then(Value::as_str) == Some("shadow") {
                            return None;
                        }
                        let gh = r.get("github").and_then(Value::as_str).unwrap_or("");
                        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
                        if (!gh.is_empty() && gh.eq_ignore_ascii_case(repo_slug))
                            || (!name.is_empty() && name.eq_ignore_ascii_case(repo_name))
                        {
                            Some(if !name.is_empty() {
                                name.to_string()
                            } else {
                                repo_slug.to_string()
                            })
                        } else {
                            None
                        }
                    });
                    match found {
                        Some(rname) => worker_repos[i] = rname,
                        None if !rows.is_empty() => {
                            v.avail = Avail::Blocked("does not watch this repo".into());
                        }
                        None => {}
                    }
                }
            }
        }

        match decide(&IntakeKind::Coding, &views) {
            Decision::Assign(picks) => Ok(picks
                .first()
                .map(|p| (ws[p.worker], worker_repos[p.worker].clone()))),
            Decision::Wait => Ok(None),
        }
    }
}

/// True ONLY for a real worker idempotency conflict (`CreateError::Conflict`
/// from `intake::conflict_err`), never for role refusal (`409: this atr runs
/// no tasks`) or arbitrary 4xx/5xx errors whose body happens to mention
/// "conflict" or "idempotency".
fn is_idempotency_conflict_error(err: &anyhow::Error) -> bool {
    let low = format!("{err:#}").to_ascii_lowercase();
    let is_409_or_local =
        low.contains("rejected task (409):") || low.contains("local task create failed:");
    is_409_or_local && low.contains("idempotency key reused with a different request")
}

/// True only for transport/timeout/decode failures where the worker may have
/// created the task without returning an HTTP response. Any explicit HTTP
/// rejection (`rejected task (NNN):`) is definite, never ambiguous.
fn is_ambiguous_queue_error(err: &anyhow::Error) -> bool {
    let low = format!("{err:#}").to_ascii_lowercase();
    if low.contains("rejected task (") {
        return false;
    }
    low.contains("is not reachable")
        || low.contains("timed out")
        || low.contains("timeout")
        || low.contains("connection reset")
        || low.contains("broken pipe")
        || low.contains("unexpected eof")
        || low.contains("decode worker task reply")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskFlight {
    Running,
    FinishedListed,
    Missing,
    Unknown,
}

fn task_running_on_worker(statuses: &Statuses, worker: &str, key: &str) -> TaskFlight {
    let Some(Some(st)) = statuses.get(worker) else {
        return TaskFlight::Unknown;
    };
    let Some(tasks) = st.get("tasks").and_then(Value::as_array) else {
        return TaskFlight::Unknown;
    };
    if tasks.is_empty() {
        return TaskFlight::Unknown;
    }
    match tasks
        .iter()
        .find(|t| t.get("key").and_then(Value::as_str) == Some(key))
    {
        Some(t) => {
            let status = t.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "running" | "queued" | "held") {
                TaskFlight::Running
            } else {
                TaskFlight::FinishedListed
            }
        }
        None => TaskFlight::Missing,
    }
}

// ------------------------------------------------------------------ dashboard view

/// Plain-word status label and severity level for the hub dashboard.
pub fn plain_status(rec: &PrWatchRecord) -> (&'static str, &'static str) {
    match rec.last_result.as_str() {
        "clean" => ("Clean", "ok"),
        "conflict" => ("Merge conflict", "warn"),
        "red_check" => ("Checks failing", "fail"),
        "conflict_and_red_check" => ("Conflict and failing checks", "fail"),
        "unresolved_threads" => ("Unresolved review threads", "warn"),
        "cycle_open" => ("Cycle in progress", "info"),
        "unknown" => ("Checking mergeability", "muted"),
        "labelled" => ("Waiting", "info"),
        "error" => ("Check error", "warn"),
        _ => ("Watched", "muted"),
    }
}

/// Plain-word next action for the hub dashboard (no raw task keys).
pub fn plain_next_action(rec: &PrWatchRecord) -> String {
    let raw = rec.next_action.trim();
    if raw.is_empty() || raw == "none" {
        return "None".into();
    }
    if raw.starts_with("fix queued") {
        return "Automatic fix queued".into();
    }
    if raw.starts_with("fix running") {
        return "Automatic fix running".into();
    }
    if raw.starts_with("fix pending confirmation") {
        return "Checking worker for queued fix".into();
    }
    if raw.starts_with("skipped (cycle open)") {
        return "Waiting for open cycle to finish".into();
    }
    if raw.starts_with("skipped (fork PR") {
        return "Skipped (fork pull request)".into();
    }
    if raw.starts_with("skipped (head repo unknown)") {
        return "Skipped (head repository unknown)".into();
    }
    if raw.starts_with("sent back to ") {
        let who = raw.trim_start_matches("sent back to ");
        return format!("Sent back to {who}");
    }
    if let Some(rest) = raw.strip_prefix("told ") {
        return format!("Told {rest}");
    }
    if raw.starts_with("already tried") {
        return "Already tried on this commit".into();
    }
    if raw.starts_with("waiting (intake paused)") {
        return "Paused (intake paused)".into();
    }
    if raw.starts_with("waiting for coding worker") {
        return "Waiting for a free coding machine".into();
    }
    if raw.starts_with("unresolved review threads") {
        return "Needs review response".into();
    }
    if raw == "cycle open" {
        return "Cycle in progress".into();
    }
    if raw.starts_with("stopped") {
        return "Stopped (no owner to send back to)".into();
    }
    if raw.starts_with("queue failed") {
        return "Could not queue fix".into();
    }
    if raw.starts_with("send-back pending") {
        return "Waiting to notify owner".into();
    }
    raw.to_string()
}

/// Read-only dashboard model for `hub.json["pr_watch"]` (#511).
/// Returns `None` when `pr_watch` is off for every repo and no records exist.
pub fn dashboard_view(
    db: &Db,
    cfg: &Config,
    now: Timestamp,
    fmt_time: &dyn Fn(Timestamp) -> String,
) -> Option<Value> {
    let records = load_records(db);
    let enabled = cfg.hub_pr_watch_any();
    if !enabled && records.is_empty() {
        return None;
    }
    let max_tries = cfg.hub.pr_watch_max_tries;
    let backoff_until = load_all_backoffs(db)
        .into_iter()
        .filter_map(|(_, b)| crate::rfc3339::parse(&b.until))
        .filter(|t| *t > now)
        .max()
        .map(fmt_time);
    let rows: Vec<Value> = records
        .iter()
        .map(|rec| {
            let (status_label, level) = plain_status(rec);
            let checked = crate::rfc3339::parse(&rec.last_checked_at)
                .map(fmt_time)
                .unwrap_or_default();
            let tries_text = if rec.item_kind == "issue" {
                "-".to_string()
            } else {
                format!("{} of {max_tries}", rec.tries_used)
            };
            let head = short_sha(&rec.head_sha);
            serde_json::json!({
                "repo": rec.repo,
                "number": rec.number,
                "kind": if rec.item_kind == "issue" { "issue" } else { "pull request" },
                "label": format!("{} #{}", rec.repo, rec.number),
                "url": rec.url,
                "title": rec.title,
                "branch": rec.head_branch,
                "head": head,
                "status_label": status_label,
                "level": level,
                "tries_used": rec.tries_used,
                "max_tries": max_tries,
                "tries_text": tries_text,
                "unresolved_threads": rec.unresolved_threads,
                "next_action": plain_next_action(rec),
                "checked": checked,
                "detail": rec.last_detail,
            })
        })
        .collect();
    Some(serde_json::json!({
        "enabled": enabled,
        "max_tries": max_tries,
        "count": rows.len(),
        "backoff_until": backoff_until,
        "rows": rows,
    }))
}

//! A task that works on a branch that already exists on `origin` (#302,
//! `atr add --branch <name> [--base <branch>]`), instead of the task's own
//! `<worktree_branch_prefix>/<key>`.
//!
//! The scheduler fetches the branch and starts the tree at its tip
//! ([`fetch`]); a branch that is gone fails the task. Delivery pushes the
//! commits on top of it, so an open pull request for the branch is updated
//! in place. With `--output pr` atr records that pull request
//! ([`open_pr`]) and opens a new one against `--base` only when the branch
//! has none.
//!
//! The target is kept in `meta` as `target_branch:<task key>`.

use crate::util::GitRun;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use crate::config::Config;
use crate::db::Db;

const META: &str = "target_branch:";
const GH_TIMEOUT: Duration = Duration::from_secs(30);
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

fn is_false(b: &bool) -> bool {
    !*b
}

/// The branch a task commits on, and the base of a pull request atr opens
/// for it when it has none.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub branch: String,
    /// Empty: the branch's open pull request is updated, none is opened.
    #[serde(default)]
    pub base: String,
    /// When non-empty, `origin/<branch>` must point to this exact commit SHA
    /// before creating, fetching, or pushing the branch (#511).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub expected_head: String,
    /// Pull request number when this task was created from a label on an
    /// existing pull request (#512).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    /// Pull request URL when known from intake (#512).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pr_url: String,
    /// True when the existing pull request comes from a fork (cross-repository):
    /// its head branch is not on `origin`, so atr refuses instead of pushing to
    /// `origin` or opening a duplicate pull request (#512).
    #[serde(default, skip_serializing_if = "is_false")]
    pub cross_repo: bool,
}

impl Target {
    /// True when this task targets an existing pull request created via PR
    /// label intake (#512).
    pub fn is_existing_pr(&self) -> bool {
        self.pr_number.is_some()
    }

    /// Build a target for an existing pull request (#512). `base` is always
    /// empty so atr updates the existing pull request in place and never opens
    /// a duplicate one. GitHub's `headRefName` is kept verbatim (never stripping
    /// a literal `origin/` prefix).
    pub fn for_pr(number: i64, head_branch: &str, pr_url: &str, cross_repo: bool) -> Self {
        Self {
            branch: head_branch.trim().to_string(),
            base: String::new(),
            expected_head: String::new(),
            pr_number: Some(number),
            pr_url: pr_url.trim().to_string(),
            cross_repo,
        }
    }
}

/// What GitHub's pull-request API says about an existing PR's head branch (#512).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrLookup {
    /// Open pull request with its head branch name, URL, and whether it comes
    /// from a fork (`cross_repo`).
    Open {
        branch: String,
        url: String,
        cross_repo: bool,
    },
    /// Already merged or closed.
    Gone { merged: bool },
}

/// An open pull request whose head is the target branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPr {
    pub url: String,
    pub base: String,
}

/// The `meta` row of `key` (removed with the task).
pub(crate) fn meta_key(key: &str) -> String {
    format!("{META}{key}")
}

pub fn get(db: &Db, key: &str) -> Option<Target> {
    let raw = db.meta_get(&meta_key(key)).ok().flatten()?;
    serde_json::from_str::<Target>(&raw)
        .ok()
        .filter(|t| !t.branch.is_empty() || t.pr_number.is_some())
}

pub fn set(db: &Db, key: &str, target: &Target) -> Result<()> {
    db.meta_set(&meta_key(key), &serde_json::to_string(target)?)
}

/// True when `name` is a valid git branch ref name verbatim (without stripping
/// `origin/` or `refs/heads/`).
pub fn is_valid_ref(name: &str) -> bool {
    let name = name.trim();
    if name.is_empty() || name.starts_with('-') {
        return false;
    }
    crate::util::git_command()
        .args(["check-ref-format", &format!("refs/heads/{name}")])
        .git_status()
        .is_ok_and(|s| s.success())
}

/// Validate a GitHub `headRefName` verbatim (trimmed, validated with
/// [`is_valid_ref`], never stripping a literal `origin/` or `refs/heads/`
/// prefix, matching [`Target::for_pr`]).
pub fn check_verbatim_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        bail!("branch name is empty");
    }
    if !is_valid_ref(name) {
        bail!("`{name}` is not a valid branch name");
    }
    Ok(name.to_string())
}

/// A branch name git accepts. Trimmed; `refs/heads/` and `origin/` in front
/// are dropped, since both name the same branch on the remote.
pub fn check_name(name: &str) -> Result<String> {
    let name = name.trim();
    let name = name.strip_prefix("refs/heads/").unwrap_or(name);
    let name = name.strip_prefix("origin/").unwrap_or(name);
    if name.is_empty() {
        bail!("branch name is empty");
    }
    if name.starts_with('-') {
        bail!("`{name}` is not a branch name");
    }
    if !is_valid_ref(name) {
        bail!("`{name}` is not a valid branch name");
    }
    Ok(name.to_string())
}

/// Validate a git commit SHA expected on `origin/<branch>` (7..=64 hex chars).
pub fn check_head_sha(sha: &str) -> Result<String> {
    let s = sha.trim();
    if s.len() < 7 || s.len() > 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("`{s}` is not a valid commit SHA");
    }
    Ok(s.to_ascii_lowercase())
}

/// What git printed, cut to one line without secrets.
pub(crate) fn first_line(bytes: &[u8]) -> String {
    let text = crate::github_auth::redact_secrets(String::from_utf8_lossy(bytes).trim());
    let line: String = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .chars()
        .take(200)
        .collect();
    if line.is_empty() {
        "no error text".into()
    } else {
        line
    }
}

/// The commit `branch` points at on `origin`. Fails when git cannot ask the
/// remote, and when the remote has no such branch.
pub fn remote_tip(repo: &Path, branch: &str) -> Result<String> {
    let refname = format!("refs/heads/{branch}");
    let mut cmd = crate::util::git_capture();
    cmd.current_dir(repo)
        .args(["ls-remote", "--heads", "origin", &refname]);
    let out = crate::util::output_with_timeout(&mut cmd, GIT_TIMEOUT)?;
    if !out.status.success() {
        bail!(
            "could not read origin of {}: {}",
            repo.display(),
            first_line(&out.stderr)
        );
    }
    parse_ls_remote(&String::from_utf8_lossy(&out.stdout), &refname).ok_or_else(|| {
        anyhow::anyhow!(
            "branch `{branch}` is not on origin of {}; push it first or check the name",
            repo.display()
        )
    })
}

fn parse_ls_remote(text: &str, refname: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (sha, name) = l.split_once('\t')?;
        (name.trim() == refname && !sha.trim().is_empty()).then(|| sha.trim().to_string())
    })
}

/// Check `origin/<branch>` exists and, when `expected_head` is set, points to
/// that exact commit SHA. Returns the remote tip SHA.
pub fn verify_remote_tip(repo: &Path, branch: &str, expected_head: Option<&str>) -> Result<String> {
    let tip = remote_tip(repo, branch)?;
    if let Some(want) = expected_head.map(str::trim).filter(|s| !s.is_empty()) {
        if !tip.eq_ignore_ascii_case(want) {
            bail!("origin/{branch} is at {tip}, expected {want}");
        }
    }
    Ok(tip)
}

/// Fetch `branch` from `origin` into `refs/remotes/origin/<branch>` and give
/// its commit. A branch that is not on the remote (any more) is an error.
pub fn fetch(repo: &Path, branch: &str) -> Result<String> {
    fetch_expected(repo, branch, None)
}

/// Fetch `branch` from `origin` into `refs/remotes/origin/<branch>` and verify
/// both before and after fetch that it points to `expected_head` when set.
pub fn fetch_expected(repo: &Path, branch: &str, expected_head: Option<&str>) -> Result<String> {
    // Two tasks on one branch start together: one fetch at a time, or the
    // second fails on git's lock of `refs/remotes/origin/<branch>`.
    static FETCH: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = FETCH.lock().unwrap_or_else(|e| e.into_inner());
    let expected = expected_head.map(str::trim).filter(|s| !s.is_empty());
    verify_remote_tip(repo, branch, expected)?;
    let spec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let mut cmd = crate::util::git_capture();
    cmd.current_dir(repo)
        .args(["fetch", "--quiet", "--no-tags", "origin", &spec]);
    let out = crate::util::output_with_timeout(&mut cmd, GIT_TIMEOUT)?;
    if !out.status.success() {
        bail!(
            "git fetch origin {branch} failed in {}: {}",
            repo.display(),
            first_line(&out.stderr)
        );
    }
    let fetched = crate::worktree::resolve_commit(repo, &format!("refs/remotes/origin/{branch}"))
        .ok_or_else(|| {
        anyhow::anyhow!("origin/{branch} is not in {} after fetch", repo.display())
    })?;
    if let Some(want) = expected {
        if !fetched.eq_ignore_ascii_case(want) {
            bail!("fetched origin/{branch} at {fetched}, expected {want}");
        }
    }
    Ok(fetched)
}

/// The open pull request whose head is `branch`, if any. `gh_repo` is the
/// `owner/name` of the repo when atr knows it; else `gh` reads it from the
/// checkout in `dir`.
pub fn open_pr(
    cfg: &Config,
    config_path: &Path,
    dir: &Path,
    gh_repo: Option<&str>,
    branch: &str,
) -> Result<Option<OpenPr>> {
    let cli = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .unwrap_or_else(|_| std::path::PathBuf::from(&cfg.github.cli));
    let mut cmd = std::process::Command::new(&cli);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), gh_repo);
    cmd.args([
        "pr",
        "list",
        "--head",
        branch,
        "--state",
        "open",
        "--json",
        "url,baseRefName",
        "--limit",
        "1",
    ]);
    if let Some(r) = gh_repo {
        cmd.args(["--repo", r]);
    }
    cmd.current_dir(dir).stdin(Stdio::null());
    let out = crate::util::output_with_timeout(&mut cmd, GH_TIMEOUT)?;
    if !out.status.success() {
        bail!(
            "gh pr list --head {branch} failed: {}",
            first_line(&out.stderr)
        );
    }
    parse_pr_list(&out.stdout)
}

fn parse_pr_list(stdout: &[u8]) -> Result<Option<OpenPr>> {
    #[derive(Deserialize)]
    struct Row {
        url: String,
        #[serde(rename = "baseRefName", default)]
        base: String,
    }
    let rows: Vec<Row> = serde_json::from_slice(stdout)
        .map_err(|e| anyhow::anyhow!("gh pr list printed no JSON list: {e}"))?;
    Ok(rows
        .into_iter()
        .find(|r| !r.url.trim().is_empty())
        .map(|r| OpenPr {
            url: r.url.trim().to_string(),
            base: r.base,
        }))
}

/// What `atr add --branch` stores, or why it refuses: a `pr` task on a
/// branch with no open pull request needs a base to open one against.
pub fn decide(
    branch: &str,
    base: Option<&str>,
    wants_pr: bool,
    pr: Option<&OpenPr>,
) -> Result<Target> {
    let base = base.map(str::trim).filter(|b| !b.is_empty());
    if !wants_pr && base.is_some() {
        bail!("--base only applies to output pr (it is the base of a pull request atr opens)");
    }
    if wants_pr && pr.is_none() && base.is_none() {
        bail!(
            "branch `{branch}` has no open pull request; pass --base <branch> to open one, \
             or --output branch to only push to it"
        );
    }
    Ok(Target {
        branch: branch.to_string(),
        base: base.unwrap_or_default().to_string(),
        expected_head: String::new(),
        ..Default::default()
    })
}

/// Everything `atr add --branch` checks before a task is created: the name,
/// then [`check_on_origin`]. Returns the target and the open pull request.
pub fn check_for_add(
    cfg: &Config,
    config_path: &Path,
    repo: &Path,
    gh_repo: Option<&str>,
    branch: &str,
    base: Option<&str>,
    wants_pr: bool,
) -> Result<(Target, Option<OpenPr>)> {
    let branch = check_name(branch)?;
    let base = base.map(check_name).transpose()?;
    check_on_origin(
        cfg,
        config_path,
        repo,
        gh_repo,
        &branch,
        base.as_deref(),
        None,
        wants_pr,
    )
}

/// The checks every way in runs before a task on a named branch is created
/// (`atr add`, `POST /tasks`, MCP `add_task`, hub PR watch): the branch is on
/// `origin` of `repo` (and matches `expected_head` when set), and for a `pr`
/// task [`decide`] with its open pull request. `branch` and `base` are already
/// [`check_name`]d.
#[allow(clippy::too_many_arguments)]
pub fn check_on_origin(
    cfg: &Config,
    config_path: &Path,
    repo: &Path,
    gh_repo: Option<&str>,
    branch: &str,
    base: Option<&str>,
    expected_head: Option<&str>,
    wants_pr: bool,
) -> Result<(Target, Option<OpenPr>)> {
    verify_remote_tip(repo, branch, expected_head)?;
    let pr = if wants_pr {
        open_pr(cfg, config_path, repo, gh_repo, branch)?
    } else {
        None
    };
    let mut target = decide(branch, base, wants_pr, pr.as_ref())?;
    if let Some(want) = expected_head.map(str::trim).filter(|s| !s.is_empty()) {
        target.expected_head = want.to_ascii_lowercase();
    }
    Ok((target, pr))
}

#[derive(Debug, Deserialize)]
struct PullMetaJson {
    #[serde(default)]
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    head: Option<PullRefJson>,
    #[serde(default)]
    base: Option<PullRefJson>,
}

#[derive(Debug, Deserialize)]
struct PullRefJson {
    #[serde(rename = "ref", default)]
    ref_name: String,
    #[serde(default)]
    repo: Option<PullRepoJson>,
}

#[derive(Debug, Deserialize)]
struct PullRepoJson {
    #[serde(default)]
    full_name: String,
}

/// Parse `gh api repos/<slug>/pulls/<n>` into the PR's head branch and fork
/// status (#512).
pub(crate) fn parse_pull_meta(stdout: &[u8]) -> Result<PrLookup> {
    let pr: PullMetaJson = serde_json::from_slice(stdout)
        .map_err(|e| anyhow::anyhow!("gh api pulls printed unreadable JSON: {e}"))?;
    if pr.merged {
        return Ok(PrLookup::Gone { merged: true });
    }
    match pr.state.trim().to_ascii_lowercase().as_str() {
        "closed" => return Ok(PrLookup::Gone { merged: false }),
        "open" => {}
        other => bail!("unknown pull request state `{other}`"),
    }
    let head = pr
        .head
        .ok_or_else(|| anyhow::anyhow!("pull request answer has no head ref"))?;
    let branch = head.ref_name.trim().to_string();
    if branch.is_empty() {
        bail!("pull request answer has an empty head ref");
    }
    let head_repo = head
        .repo
        .map(|r| r.full_name.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_repo = pr
        .base
        .and_then(|b| b.repo)
        .map(|r| r.full_name.trim().to_string())
        .filter(|s| !s.is_empty());
    let cross_repo = match (&head_repo, &base_repo) {
        (Some(h), Some(b)) => !h.eq_ignore_ascii_case(b),
        // Head repository deleted (fork removed) while base is known: treat as cross-repo.
        (None, Some(_)) => true,
        _ => false,
    };
    Ok(PrLookup::Open {
        branch,
        url: pr.html_url.trim().to_string(),
        cross_repo,
    })
}

/// Ask GitHub for an existing pull request's head branch and whether it is from
/// a fork (`gh api repos/<slug>/pulls/<number>`, #512).
pub fn lookup_pr(cfg: &Config, config_path: &Path, slug: &str, number: i64) -> Result<PrLookup> {
    let cli = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .unwrap_or_else(|_| std::path::PathBuf::from(&cfg.github.cli));
    let path = format!("repos/{slug}/pulls/{number}");
    let mut cmd = std::process::Command::new(&cli);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), Some(slug));
    cmd.args(["api", &path]).stdin(Stdio::null());
    let out = crate::util::output_with_timeout(&mut cmd, GH_TIMEOUT)?;
    if !out.status.success() {
        bail!("gh api {path} failed: {}", first_line(&out.stderr));
    }
    parse_pull_meta(&out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(st.status.success(), "git {args:?}");
    }

    /// A clone of a bare `origin` that has `main` and `feature/x`.
    fn clone_with_origin(dir: &Path) -> std::path::PathBuf {
        let origin = dir.join("origin.git");
        let seed = dir.join("seed");
        let work = dir.join("work");
        std::fs::create_dir_all(&seed).unwrap();
        git(dir, &["init", "--bare", "-b", "main", "origin.git"]);
        git(&seed, &["init", "-b", "main"]);
        std::fs::write(seed.join("a.txt"), "a\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "init"]);
        git(&seed, &["checkout", "-b", "feature/x"]);
        std::fs::write(seed.join("b.txt"), "b\n").unwrap();
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-m", "feature"]);
        let o = origin.to_string_lossy().to_string();
        git(&seed, &["push", &o, "main", "feature/x"]);
        git(dir, &["clone", "-q", &o, "work"]);
        work
    }

    #[test]
    fn names_are_checked_and_trimmed() {
        assert_eq!(check_name(" feature/x ").unwrap(), "feature/x");
        assert_eq!(check_name("origin/feature/x").unwrap(), "feature/x");
        assert_eq!(check_name("refs/heads/annie/k-1").unwrap(), "annie/k-1");
        assert!(check_name("").is_err());
        assert!(check_name("-x").is_err());
        assert!(check_name("a..b").is_err());
        assert!(check_name("bad name").is_err());
    }

    #[test]
    fn a_pr_task_without_a_pull_request_needs_a_base() {
        let err = decide("feature/x", None, true, None).unwrap_err();
        assert!(
            err.to_string().contains("no open pull request") && err.to_string().contains("--base"),
            "{err}"
        );
        // An empty --base is no base.
        assert!(decide("feature/x", Some("  "), true, None).is_err());
        let with_base = decide("feature/x", Some("main"), true, None).unwrap();
        assert_eq!(with_base.base, "main");
        let pr = OpenPr {
            url: "https://github.com/o/r/pull/400".into(),
            base: "main".into(),
        };
        let on_pr = decide("feature/x", None, true, Some(&pr)).unwrap();
        assert_eq!(on_pr.branch, "feature/x");
        assert_eq!(on_pr.base, "");
        // Only pushing needs no pull request at all.
        assert!(decide("feature/x", None, false, None).is_ok());
        // A base is the base of a pull request: not for output branch.
        let err = decide("feature/x", Some("main"), false, None).unwrap_err();
        assert!(
            err.to_string().contains("--base only applies to output pr"),
            "{err}"
        );
    }

    #[test]
    fn pr_list_reads_the_first_open_pull_request() {
        let one = br#"[{"url":"https://github.com/o/r/pull/400","baseRefName":"develop"}]"#;
        assert_eq!(
            parse_pr_list(one).unwrap(),
            Some(OpenPr {
                url: "https://github.com/o/r/pull/400".into(),
                base: "develop".into()
            })
        );
        assert_eq!(parse_pr_list(b"[]").unwrap(), None);
        assert!(parse_pr_list(b"not json").is_err());
    }

    #[test]
    fn ls_remote_matches_the_exact_branch() {
        let text = "abc\trefs/heads/feature/x-old\ndef\trefs/heads/feature/x\n";
        assert_eq!(
            parse_ls_remote(text, "refs/heads/feature/x").as_deref(),
            Some("def")
        );
        assert_eq!(parse_ls_remote(text, "refs/heads/feature"), None);
    }

    #[test]
    fn a_branch_on_origin_is_fetched_and_a_missing_one_fails_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let work = clone_with_origin(dir.path());
        let tip = remote_tip(&work, "feature/x").unwrap();
        assert_eq!(fetch(&work, "feature/x").unwrap(), tip);
        let err = remote_tip(&work, "feature/gone").unwrap_err().to_string();
        assert!(err.contains("`feature/gone` is not on origin"), "{err}");
        let err = fetch(&work, "feature/gone").unwrap_err().to_string();
        assert!(err.contains("is not on origin"), "{err}");
    }

    #[test]
    fn a_repo_without_origin_is_an_error_not_a_missing_branch() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        let err = remote_tip(dir.path(), "main").unwrap_err().to_string();
        assert!(err.contains("could not read origin"), "{err}");
    }

    #[test]
    fn the_target_is_kept_per_task_in_meta() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        assert_eq!(get(&db, "k"), None);
        let t = Target {
            branch: "annie/app-repo-381".into(),
            base: String::new(),
            expected_head: "deadbeef0123456789abcdef0123456789abcdef".into(),
            ..Default::default()
        };
        set(&db, "k", &t).unwrap();
        assert_eq!(get(&db, "k"), Some(t));
        assert_eq!(get(&db, "other"), None);
    }

    #[test]
    fn expected_head_refuses_mismatched_origin_tip_on_verify_and_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let work = clone_with_origin(dir.path());
        let main_tip = remote_tip(&work, "main").unwrap();
        let feat_tip = remote_tip(&work, "feature/x").unwrap();
        assert_ne!(main_tip, feat_tip);

        // Matching expected head succeeds.
        assert_eq!(
            verify_remote_tip(&work, "feature/x", Some(&feat_tip)).unwrap(),
            feat_tip
        );
        assert_eq!(
            fetch_expected(&work, "feature/x", Some(&feat_tip)).unwrap(),
            feat_tip
        );

        // Mismatched expected head (e.g. fork PR named `main` pointing at a different SHA) fails.
        let wrong = "0000000000000000000000000000000000000000";
        let err = verify_remote_tip(&work, "main", Some(wrong))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected"), "{err}");
        let err = fetch_expected(&work, "main", Some(wrong))
            .unwrap_err()
            .to_string();
        assert!(err.contains("expected"), "{err}");

        assert!(check_head_sha(&feat_tip).is_ok());
        assert!(check_head_sha("not-a-sha!").is_err());
        assert!(check_head_sha("abc").is_err());
    }

    #[test]
    fn pr_target_keeps_pr_metadata_and_reads_legacy_meta() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("s.db")).unwrap();
        // Legacy JSON written before #512 (no pr_number / pr_url / cross_repo).
        db.meta_set(&meta_key("legacy"), r#"{"branch":"feature/x","base":""}"#)
            .unwrap();
        let legacy = get(&db, "legacy").unwrap();
        assert_eq!(legacy.branch, "feature/x");
        assert!(!legacy.is_existing_pr());
        assert!(!legacy.cross_repo);

        let pr = Target::for_pr(
            42,
            "feature/x",
            "https://github.com/example/repo/pull/42",
            false,
        );
        assert!(pr.is_existing_pr());
        assert_eq!(pr.branch, "feature/x");
        assert_eq!(pr.base, "");
        assert_eq!(pr.pr_number, Some(42));
        set(&db, "pr42", &pr).unwrap();
        assert_eq!(get(&db, "pr42"), Some(pr));

        // A literal `origin/release` headRefName from GitHub is kept verbatim.
        let lit = Target::for_pr(
            44,
            "origin/release",
            "https://github.com/example/repo/pull/44",
            false,
        );
        assert_eq!(lit.branch, "origin/release");
        assert!(is_valid_ref(&lit.branch));
        assert!(!is_valid_ref("bad..name"));

        // A fork PR with no local branch name is still returned by `get`.
        let fork = Target::for_pr(43, "", "https://github.com/example/repo/pull/43", true);
        set(&db, "pr43", &fork).unwrap();
        let loaded = get(&db, "pr43").unwrap();
        assert!(loaded.is_existing_pr());
        assert!(loaded.cross_repo);
    }

    #[test]
    fn parse_pull_meta_detects_same_repo_fork_and_closed_prs() {
        let same = br#"{"state":"open","merged":false,"html_url":"https://github.com/o/r/pull/9","head":{"ref":"feature/x","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        assert_eq!(
            parse_pull_meta(same).unwrap(),
            PrLookup::Open {
                branch: "feature/x".into(),
                url: "https://github.com/o/r/pull/9".into(),
                cross_repo: false,
            }
        );
        let fork = br#"{"state":"open","merged":false,"html_url":"https://github.com/o/r/pull/10","head":{"ref":"main","repo":{"full_name":"contrib/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        assert_eq!(
            parse_pull_meta(fork).unwrap(),
            PrLookup::Open {
                branch: "main".into(),
                url: "https://github.com/o/r/pull/10".into(),
                cross_repo: true,
            }
        );
        let deleted_fork = br#"{"state":"open","merged":false,"html_url":"https://github.com/o/r/pull/11","head":{"ref":"fix","repo":null},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        assert_eq!(
            parse_pull_meta(deleted_fork).unwrap(),
            PrLookup::Open {
                branch: "fix".into(),
                url: "https://github.com/o/r/pull/11".into(),
                cross_repo: true,
            }
        );
        let merged = br#"{"state":"closed","merged":true}"#;
        assert_eq!(
            parse_pull_meta(merged).unwrap(),
            PrLookup::Gone { merged: true }
        );
        let closed = br#"{"state":"closed","merged":false}"#;
        assert_eq!(
            parse_pull_meta(closed).unwrap(),
            PrLookup::Gone { merged: false }
        );
    }
}

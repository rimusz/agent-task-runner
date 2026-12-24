//! What a proof lane tests on GitHub (#235).
//!
//! A proof lane can sit in the queue for hours. Before one starts, atr asks
//! GitHub about the task's issue or pull request:
//!
//! - merged or closed: the lane is refused. `app-repo-363-android` started
//!   11 hours after its pull request had merged and reported a failure about
//!   work that was already done.
//! - an open pull request: the lane's tree is reset to the pull request head,
//!   not to the base branch, which may hold later work.
//! - an open issue: nothing changes; it has no head of its own, so the lane
//!   starts at the base branch.
//!
//! When GitHub cannot be asked the lane starts the way it did before this
//! check existed, with a log line. An outage must not fail every proof lane.

use crate::config::Config;
use crate::db::Task;
use crate::util::GitRun;
use serde::Deserialize;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

const GH_TIMEOUT: Duration = Duration::from_secs(30);
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// What GitHub says about a proof lane's issue or pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Open pull request. `head` is its head commit.
    OpenPr { head: String },
    /// Open issue. It names no commit.
    OpenIssue,
    /// Merged or closed. `pr` is false for an issue; an issue is never merged.
    Gone { pr: bool, merged: bool },
}

impl Target {
    /// Why the lane must not start, in the words shown as the task's reason.
    pub fn refusal(&self, slug: &str, number: i64) -> Option<String> {
        let Target::Gone { pr, merged } = self else {
            return None;
        };
        let what = if *pr { "pull request" } else { "issue" };
        let how = if *merged { "merged" } else { "closed" };
        Some(format!(
            "Not started: {what} {slug}#{number} is already {how}."
        ))
    }
}

/// The GitHub repo and number to ask about, when `task` is a proof lane (or
/// a review lane). Other tasks are never checked: `None`. A lane that names
/// no number, or whose repo has no GitHub slug, is `Some(Err(why))`, so the
/// caller can say why the lane starts at the base branch (#404).
pub fn item_for(cfg: &Config, task: &Task) -> Option<Result<(String, i64), String>> {
    // A review lane (#356) reviews the pull request head, so it is checked
    // and started there exactly like a proof lane.
    if task.shadow
        || !(crate::slots::is_proof_lane(cfg, task) || crate::slots::is_review_lane(task))
    {
        return None;
    }
    let number = task.issue.filter(|n| *n > 0).or_else(|| {
        crate::hub::parse_proof_lane_key(&task.key)
            .map(|k| k.issue)
            .filter(|n| *n > 0)
    });
    let Some(number) = number else {
        return Some(Err("the task names no issue or pull request number".into()));
    };
    let Some(repo) = task.repo.as_deref().filter(|r| !r.trim().is_empty()) else {
        return Some(Err("the task names no repo".into()));
    };
    let Some(slug) = crate::proof_scope::github_slug(cfg, repo) else {
        return Some(Err(format!(
            "repo `{repo}` has no GitHub slug (set `github` on its [[repo]] entry)"
        )));
    };
    Some(Ok((slug, number)))
}

#[derive(Debug, Deserialize)]
struct IssueJson {
    #[serde(default)]
    state: String,
    #[serde(default)]
    pull_request: Option<PullRef>,
}

#[derive(Debug, Deserialize)]
struct PullRef {
    #[serde(default)]
    merged_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PullJson {
    #[serde(default)]
    state: String,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    head: Option<HeadJson>,
}

#[derive(Debug, Deserialize)]
struct HeadJson {
    #[serde(default)]
    sha: String,
}

/// `repos/<slug>/issues/<n>` answers for issues and pull requests alike.
/// `Ok(None)` means an open pull request: its head needs the pulls call.
fn parse_issue(json: &[u8]) -> Result<Option<Target>, String> {
    let item: IssueJson =
        serde_json::from_slice(json).map_err(|e| format!("unreadable issue answer: {e}"))?;
    let pr = item.pull_request.is_some();
    match item.state.trim().to_ascii_lowercase().as_str() {
        "open" if pr => Ok(None),
        "open" => Ok(Some(Target::OpenIssue)),
        "closed" => Ok(Some(Target::Gone {
            pr,
            merged: item
                .pull_request
                .and_then(|p| p.merged_at)
                .is_some_and(|m| !m.trim().is_empty()),
        })),
        other => Err(format!("unknown issue state `{other}`")),
    }
}

fn parse_pull(json: &[u8]) -> Result<Target, String> {
    let pull: PullJson =
        serde_json::from_slice(json).map_err(|e| format!("unreadable pull request answer: {e}"))?;
    if pull.merged {
        return Ok(Target::Gone {
            pr: true,
            merged: true,
        });
    }
    match pull.state.trim().to_ascii_lowercase().as_str() {
        "open" => {
            let head = pull
                .head
                .map(|h| h.sha.trim().to_string())
                .unwrap_or_default();
            if head.len() < 7 || !head.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("pull request answer has no head commit".into());
            }
            Ok(Target::OpenPr { head })
        }
        "closed" => Ok(Target::Gone {
            pr: true,
            merged: false,
        }),
        other => Err(format!("unknown pull request state `{other}`")),
    }
}

fn short_error(text: &str) -> String {
    let clean = crate::github_auth::redact_secrets(text.trim());
    let line = clean.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(180).collect();
    if out.is_empty() {
        out.push_str("no error text");
    }
    out
}

fn gh_api(cfg: &Config, config_path: &Path, slug: &str, path: &str) -> Result<Vec<u8>, String> {
    let cli = if cfg.github.cli.trim().is_empty() {
        "gh"
    } else {
        cfg.github.cli.trim()
    };
    let mut cmd = std::process::Command::new(cli);
    crate::gh_token::apply_std(&mut cmd, cfg, Some(config_path), Some(slug));
    cmd.args(["api", path]).stdin(Stdio::null());
    let out = crate::util::output_with_timeout(&mut cmd, GH_TIMEOUT)
        .map_err(|e| short_error(&format!("{e:#}")))?;
    if !out.status.success() {
        return Err(short_error(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(out.stdout)
}

/// Ask GitHub. One call for an issue or a finished pull request, two for an
/// open pull request (the second reads its head commit).
pub fn lookup(cfg: &Config, config_path: &Path, slug: &str, number: i64) -> Result<Target, String> {
    let issue = gh_api(
        cfg,
        config_path,
        slug,
        &format!("repos/{slug}/issues/{number}"),
    )?;
    if let Some(target) = parse_issue(&issue)? {
        return Ok(target);
    }
    let pull = gh_api(
        cfg,
        config_path,
        slug,
        &format!("repos/{slug}/pulls/{number}"),
    )?;
    parse_pull(&pull)
}

/// The remote of `repo` that points at `slug`, else `origin`.
fn remote_for(repo: &Path, slug: &str) -> String {
    let want = slug.trim().trim_end_matches(".git").to_ascii_lowercase();
    let out = crate::util::git_capture()
        .current_dir(repo)
        .args(["remote", "-v"])
        .git_output();
    if let Ok(out) = out {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.split_whitespace();
            let (Some(name), Some(url)) = (parts.next(), parts.next()) else {
                continue;
            };
            let url = url.trim_end_matches('/').to_ascii_lowercase();
            let url = url.trim_end_matches(".git");
            if !want.is_empty()
                && (url.ends_with(&format!("/{want}")) || url.ends_with(&format!(":{want}")))
            {
                return name.to_string();
            }
        }
    }
    "origin".into()
}

/// Make sure the pull request head `sha` is in `repo`, fetching
/// `refs/pull/<number>/head` when it is not. Returns the full commit id.
pub fn ensure_head(repo: &Path, slug: &str, number: i64, sha: &str) -> Result<String, String> {
    if let Some(full) = crate::worktree::resolve_commit(repo, sha) {
        return Ok(full);
    }
    let remote = remote_for(repo, slug);
    let refspec = format!("refs/pull/{number}/head");
    let mut cmd = crate::util::git_capture();
    cmd.current_dir(repo)
        .args(["fetch", "--quiet", "--no-tags", &remote, &refspec]);
    let out = crate::util::output_with_timeout(&mut cmd, FETCH_TIMEOUT)
        .map_err(|e| short_error(&format!("{e:#}")))?;
    if !out.status.success() {
        return Err(format!(
            "git fetch {remote} {refspec} failed: {}",
            short_error(&String::from_utf8_lossy(&out.stderr))
        ));
    }
    crate::worktree::resolve_commit(repo, sha)
        .ok_or_else(|| format!("commit {sha} is not in {remote} {refspec}"))
}

/// What the scheduler does with a proof lane before it touches a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    /// Refused; the text is the reason.
    Refuse(String),
    /// Reset the tree to this pull request head.
    At(String),
    /// Start at the base branch (an open issue, or GitHub could not be asked).
    Base,
}

/// [`lookup`] plus [`ensure_head`], folded into the one decision the
/// scheduler needs. Never fails: every error is logged and gives
/// [`Start::Base`].
pub fn decide(
    cfg: &Config,
    config_path: &Path,
    repo: &Path,
    key: &str,
    slug: &str,
    number: i64,
) -> Start {
    let target = match lookup(cfg, config_path, slug, number) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(
                task = %key,
                "proof lane: could not ask GitHub about {slug}#{number}, starting at the base branch: {e}"
            );
            return Start::Base;
        }
    };
    if let Some(why) = target.refusal(slug, number) {
        return Start::Refuse(why);
    }
    match target {
        Target::OpenPr { head } => match ensure_head(repo, slug, number, &head) {
            Ok(full) => Start::At(full),
            Err(e) => {
                tracing::warn!(
                    task = %key,
                    "proof lane: pull request {slug}#{number} head {head} is not available, starting at the base branch: {e}"
                );
                Start::Base
            }
        },
        Target::OpenIssue => {
            tracing::warn!(
                task = %key,
                "proof lane: {slug}#{number} is an open issue, not a pull request, so it names no head; starting at the base branch"
            );
            Start::Base
        }
        Target::Gone { .. } => Start::Base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_answer_gives_state_and_kind() {
        assert_eq!(
            parse_issue(br#"{"state":"open"}"#).unwrap(),
            Some(Target::OpenIssue)
        );
        assert_eq!(
            parse_issue(br#"{"state":"closed"}"#).unwrap(),
            Some(Target::Gone {
                pr: false,
                merged: false
            })
        );
        assert_eq!(
            parse_issue(br#"{"state":"open","pull_request":{"merged_at":null}}"#).unwrap(),
            None,
            "an open pull request needs its head from the pulls call"
        );
        assert_eq!(
            parse_issue(br#"{"state":"closed","pull_request":{"merged_at":null}}"#).unwrap(),
            Some(Target::Gone {
                pr: true,
                merged: false
            })
        );
        assert_eq!(
            parse_issue(
                br#"{"state":"closed","pull_request":{"merged_at":"2026-12-03T17:06:00Z"}}"#
            )
            .unwrap(),
            Some(Target::Gone {
                pr: true,
                merged: true
            })
        );
        assert!(parse_issue(b"not json").is_err());
        assert!(parse_issue(br#"{"message":"Not Found"}"#).is_err());
    }

    #[test]
    fn pull_answer_gives_head_or_gone() {
        let head = "710ff767127436e41cac39c0383d8e683b497cdc";
        assert_eq!(
            parse_pull(
                format!(r#"{{"state":"open","merged":false,"head":{{"sha":"{head}"}}}}"#)
                    .as_bytes()
            )
            .unwrap(),
            Target::OpenPr { head: head.into() }
        );
        assert_eq!(
            parse_pull(br#"{"state":"closed","merged":true,"head":{"sha":"abc"}}"#).unwrap(),
            Target::Gone {
                pr: true,
                merged: true
            }
        );
        assert_eq!(
            parse_pull(br#"{"state":"closed","merged":false}"#).unwrap(),
            Target::Gone {
                pr: true,
                merged: false
            }
        );
        assert!(parse_pull(br#"{"state":"open","merged":false}"#).is_err());
        assert!(parse_pull(br#"{"state":"open","head":{"sha":"not-a-sha"}}"#).is_err());
    }

    #[test]
    fn refusal_names_the_item_in_plain_words() {
        let merged = Target::Gone {
            pr: true,
            merged: true,
        };
        assert_eq!(
            merged.refusal("ExampleOrg/app-repo", 363).unwrap(),
            "Not started: pull request ExampleOrg/app-repo#363 is already merged."
        );
        let closed = Target::Gone {
            pr: false,
            merged: false,
        };
        assert_eq!(
            closed.refusal("o/app", 5).unwrap(),
            "Not started: issue o/app#5 is already closed."
        );
        assert!(Target::OpenIssue.refusal("o/app", 5).is_none());
        assert!(Target::OpenPr { head: "abc".into() }
            .refusal("o/app", 5)
            .is_none());
    }

    #[test]
    fn remote_for_matches_the_slug_or_falls_back_to_origin() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let git = |args: &[&str]| {
            let st = crate::util::git_command()
                .current_dir(&repo)
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?}");
        };
        assert_eq!(remote_for(&repo, "o/app"), "origin");
        git(&["remote", "add", "fork", "https://github.com/me/app.git"]);
        git(&["remote", "add", "up", "git@github.com:O/App.git"]);
        assert_eq!(remote_for(&repo, "o/app"), "up");
        assert_eq!(remote_for(&repo, "me/app"), "fork");
        assert_eq!(remote_for(&repo, "other/thing"), "origin");
    }
}

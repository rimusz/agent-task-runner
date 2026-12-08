//! The verdict comment of a hub review lane (#356).
//!
//! A hub review cycle puts `atr:<worker>:review-cli` and
//! `atr:<worker>:review-agy` on a pull request. The worker turns each into a
//! read-only task (`<key>-review-cli` / `<key>-review-agy`, output `text`) at
//! the pull request head. When that task's turn ends, atr (not the agent)
//! posts the answer as one comment per lane and head commit:
//!
//! ```text
//! atr review (cli) <sha>: PASS
//!
//! <findings>
//! ```
//!
//! A later run of the same lane on the same commit edits that comment instead
//! of adding another one.

use crate::app::Shared;
use crate::db::Task;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// How every review verdict comment starts. Workers skip such comments when
/// they read an issue's comments into a task, like the hub's `atr-hub:` line.
pub const COMMENT_PREFIX: &str = "atr review (";

/// What the review found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing must change.
    Pass,
    /// Something must change, or the answer gave no verdict line.
    Changes,
}

impl Verdict {
    pub fn word(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Changes => "CHANGES",
        }
    }
}

/// The verdict and findings of a review lane's answer. Pure.
///
/// The verdict is the first line that reads `VERDICT: PASS` or
/// `VERDICT: CHANGES` (case and markdown emphasis ignored). The findings are
/// everything after that line. An answer with no such line is `CHANGES`: a
/// review that did not conclude is never a pass. Its whole text is the
/// findings, after a note that the verdict line was missing.
pub fn parse(text: &str) -> (Verdict, String) {
    let lines: Vec<&str> = text.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let Some(v) = verdict_of_line(line) else {
            continue;
        };
        let rest = lines[i + 1..].join("\n").trim().to_string();
        return (v, rest);
    }
    let body = text.trim();
    let note = "No `VERDICT: PASS` or `VERDICT: CHANGES` line in the review output.";
    let findings = if body.is_empty() {
        note.to_string()
    } else {
        format!("{note}\n\n{body}")
    };
    (Verdict::Changes, findings)
}

fn verdict_of_line(line: &str) -> Option<Verdict> {
    let clean: String = line
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`' | '#' | '>'))
        .collect();
    let clean = clean.trim();
    // A line naming both words quotes the brief ("VERDICT: PASS or
    // VERDICT: CHANGES"); it is not the answer.
    let upper = clean.to_ascii_uppercase();
    if upper.contains("PASS") && upper.contains("CHANGES") {
        return None;
    }
    let prefix = crate::hub_config::REVIEW_VERDICT_PREFIX;
    // `get`, not slicing: a line of non-ASCII text may have no char
    // boundary at the prefix length, and is simply not a verdict line.
    let head = clean.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    let word: String = clean[prefix.len()..]
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    match word.to_ascii_uppercase().as_str() {
        "PASS" => Some(Verdict::Pass),
        "CHANGES" => Some(Verdict::Changes),
        _ => None,
    }
}

/// `atr review (cli) <sha>:`: the start every comment of this lane and
/// commit shares, and what a rerun looks for to edit.
pub fn comment_head(lane: &str, sha: &str) -> String {
    format!(
        "{COMMENT_PREFIX}{}) {sha}:",
        crate::hub_config::review_lane_short(lane)
    )
}

/// The whole comment. Pure.
pub fn comment_body(lane: &str, sha: &str, verdict: Verdict, findings: &str) -> String {
    let findings = findings.trim();
    let findings = if findings.is_empty() {
        "No findings."
    } else {
        findings
    };
    format!(
        "{} {}\n\n{findings}",
        comment_head(lane, sha),
        verdict.word()
    )
}

/// The commit a review lane reviewed: the pull request head its tree was
/// reset to, else the tree's `HEAD`.
pub fn reviewed_sha(task: &Task) -> Option<String> {
    let wt = Path::new(task.worktree.as_deref().filter(|w| !w.is_empty())?);
    crate::worktree::proof_start(wt, &task.key)
        .or_else(|| crate::worktree::resolve_commit(wt, "HEAD"))
}

/// The id of this lane's comment for `sha` among `comments` (the JSON of
/// `gh api repos/<repo>/issues/<n>/comments`), if there is one. Pure.
pub fn existing_comment(comments: &[crate::github::Comment], lane: &str, sha: &str) -> Option<i64> {
    let head = comment_head(lane, sha);
    comments
        .iter()
        .find(|c| {
            c.body
                .as_deref()
                .is_some_and(|b| b.trim_start().starts_with(&head))
        })
        .map(|c| c.id)
}

/// Post (or edit) the verdict comment of a finished review lane task. Does
/// nothing for any other task. A failure is logged: the task's result stays
/// in atr either way.
pub fn deliver(shared: &Shared, task: &Task, payload: &Value) -> Result<()> {
    let Some(lane) = crate::hub_config::review_lane_of_task(&task.key, &task.labels) else {
        return Ok(());
    };
    let Some(issue) = task.issue else {
        tracing::warn!(task = %task.key, "review lane has no issue number; no comment");
        return Ok(());
    };
    let cfg = shared.config.read().unwrap().clone();
    let Some(repo) = cfg
        .repo_for_task(task)
        .map(|e| e.github)
        .filter(|g| !g.is_empty())
    else {
        tracing::warn!(task = %task.key, "review lane has no GitHub repo; no comment");
        return Ok(());
    };
    let Some(sha) = reviewed_sha(task) else {
        tracing::warn!(task = %task.key, "review lane: no reviewed commit; no comment");
        return Ok(());
    };
    let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let (verdict, findings) = parse(text);
    // For the hub's `nixer/review-cli|agy` status, whatever the comment does.
    crate::lane_verdict::record(
        shared,
        &task.key,
        &crate::lane_verdict::LaneVerdict {
            lane: lane.to_string(),
            sha: sha.clone(),
            verdict: verdict.word().to_string(),
            passes: None,
            of: None,
        },
    );
    let body = comment_body(lane, &sha, verdict, &findings);
    let gh = crate::shadow::resolve_github_cli(&cfg.github.cli)
        .unwrap_or_else(|_| PathBuf::from(&cfg.github.cli));
    if let Err(e) = post_or_edit(
        &gh,
        &cfg,
        &shared.config_path,
        &repo,
        issue,
        lane,
        &sha,
        &body,
    ) {
        tracing::warn!(task = %task.key, "review comment: {e:#}");
    } else {
        tracing::info!(task = %task.key, %repo, issue, lane, sha = %sha, verdict = verdict.word(), "review verdict posted");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn post_or_edit(
    gh: &Path,
    cfg: &crate::config::Config,
    config_path: &Path,
    repo: &str,
    issue: i64,
    lane: &str,
    sha: &str,
    body: &str,
) -> Result<()> {
    let body = crate::triage::sanitize_comment_max(body, crate::triage::GITHUB_COMMENT_MAX_CHARS);
    let list = crate::triage::run_gh_with_env(
        gh,
        Some(cfg),
        Some(config_path),
        Some(repo),
        &[
            "api".into(),
            format!("repos/{repo}/issues/{issue}/comments"),
            "--paginate".into(),
            "--slurp".into(),
        ],
        None,
    )
    .context("list comments")?;
    let comments = crate::github::parse_slurped_comments(list.as_bytes())?;
    match existing_comment(&comments, lane, sha) {
        Some(id) => {
            let input = json!({ "body": body }).to_string();
            crate::triage::run_gh_with_env(
                gh,
                Some(cfg),
                Some(config_path),
                Some(repo),
                &[
                    "api".into(),
                    "-X".into(),
                    "PATCH".into(),
                    format!("repos/{repo}/issues/comments/{id}"),
                    "--input".into(),
                    "-".into(),
                ],
                Some(&input),
            )
            .context("edit comment")?;
        }
        None => {
            crate::triage::post_comment_max_for(
                gh,
                cfg,
                Some(config_path),
                Some(repo),
                issue,
                "issue",
                &body,
                crate::triage::GITHUB_COMMENT_MAX_CHARS,
            )
            .context("post comment")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_verdict_line_wins_and_the_rest_are_findings() {
        let (v, f) = parse("Looked at it.\n**VERDICT: PASS**\n- nit: a.rs:3 spacing\n");
        assert_eq!(v, Verdict::Pass);
        assert_eq!(f, "- nit: a.rs:3 spacing");
        let (v, f) = parse("verdict: changes\nsrc/x.rs:10 unwrap on None\nVERDICT: PASS");
        assert_eq!(v, Verdict::Changes);
        assert!(f.starts_with("src/x.rs:10"), "{f}");
        // A quote of the brief is not the answer.
        let (v, _) =
            parse("I must answer `VERDICT: PASS` or `VERDICT: CHANGES`.\nVERDICT: CHANGES\nx");
        assert_eq!(v, Verdict::Changes);
        let (v, _) = parse("VERDICT: PASS or VERDICT: CHANGES\nVERDICT: PASS");
        assert_eq!(v, Verdict::Pass);
    }

    #[test]
    fn non_ascii_lines_before_the_verdict_do_not_panic() {
        // Byte 8 falls inside a character on each of these first lines.
        for first in [
            "审查结果如下",
            "ab—cdefgh",
            "1234567😀 ok",
            "é".repeat(9).as_str(),
        ] {
            let (v, f) = parse(&format!("{first}\nVERDICT: PASS\n- fine"));
            assert_eq!(v, Verdict::Pass, "{first}");
            assert_eq!(f, "- fine");
        }
        assert_eq!(parse("审查").0, Verdict::Changes);
    }

    #[test]
    fn no_verdict_line_is_changes_with_a_note() {
        let (v, f) = parse("I think it is fine.");
        assert_eq!(v, Verdict::Changes);
        assert!(f.contains("No `VERDICT: PASS`"), "{f}");
        assert!(f.ends_with("I think it is fine."), "{f}");
        assert_eq!(parse("VERDICT: MAYBE").0, Verdict::Changes);
        assert_eq!(parse("").0, Verdict::Changes);
    }

    #[test]
    fn the_comment_names_lane_sha_and_verdict() {
        let body = comment_body("review-agy", "abc1234", Verdict::Changes, "a.rs:1 bug");
        assert_eq!(body, "atr review (agy) abc1234: CHANGES\n\na.rs:1 bug");
        let body = comment_body("review-cli", "abc1234", Verdict::Pass, "  ");
        assert_eq!(body, "atr review (cli) abc1234: PASS\n\nNo findings.");
        assert!(body.starts_with(COMMENT_PREFIX));
    }

    #[test]
    fn a_rerun_finds_its_own_comment_for_the_same_sha_only() {
        let comments: Vec<crate::github::Comment> = serde_json::from_str(
            r#"[{"id":1,"body":"atr review (cli) aaa: PASS\n\nok"},
                {"id":2,"body":"atr review (agy) bbb: CHANGES"},
                {"id":3,"body":"atr review (cli) bbb: CHANGES\n\nx"}]"#,
        )
        .unwrap();
        assert_eq!(existing_comment(&comments, "review-cli", "bbb"), Some(3));
        assert_eq!(existing_comment(&comments, "review-agy", "bbb"), Some(2));
        assert_eq!(existing_comment(&comments, "review-agy", "aaa"), None);
    }
}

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

/// The whole comment, the findings scrubbed of internal details such as
/// host names and rule ids (#408). Pure apart from the host name
/// [`crate::public_text::scrub`] reads.
pub fn comment_body(lane: &str, sha: &str, verdict: Verdict, findings: &str) -> String {
    let findings = crate::public_text::scrub(findings.trim());
    let findings = if findings.is_empty() {
        "No findings."
    } else {
        &findings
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
///
/// Only a comment written by `me` (the GitHub login of the token that posts
/// verdicts) is ours to edit: anyone who can comment on the pull request can
/// write a body that starts the same way. With `me` unknown nothing matches,
/// so the verdict is posted as a new comment. Of several own comments the
/// newest (highest id) is the one to edit: after an edit failed and the
/// verdict went out as a new comment, the next rerun edits that one instead
/// of failing on the old one again and adding a comment every time.
pub fn existing_comment(
    comments: &[crate::github::Comment],
    lane: &str,
    sha: &str,
    me: Option<&str>,
) -> Option<i64> {
    let me = me.map(str::trim).filter(|m| !m.is_empty())?;
    let head = comment_head(lane, sha);
    comments
        .iter()
        .filter(|c| {
            let mine = c
                .user
                .as_ref()
                .and_then(|u| u.login.as_deref())
                .is_some_and(|l| l.eq_ignore_ascii_case(me));
            mine && c
                .body
                .as_deref()
                .is_some_and(|b| b.trim_start().starts_with(&head))
        })
        .map(|c| c.id)
        .max()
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
    let cfg = crate::util::read_or_recover(&shared.config).clone();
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
    // For the hub's `atr/review-cli|agy` status, whatever the comment does.
    crate::lane_result::record(
        shared,
        &task.key,
        &crate::lane_result::LaneVerdict {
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
    // Sanitize, then scrub (#408): the edit path PATCHes this very string.
    let body = crate::triage::public_comment_body(body, crate::triage::GITHUB_COMMENT_MAX_CHARS);
    let api = |args: &[String], input: Option<&str>| {
        crate::triage::run_gh_with_env(gh, Some(cfg), Some(config_path), Some(repo), args, input)
    };
    let post = |body: &str| {
        crate::triage::post_comment_max_for(
            gh,
            cfg,
            Some(config_path),
            Some(repo),
            issue,
            "issue",
            body,
            crate::triage::GITHUB_COMMENT_MAX_CHARS,
        )
        .map(|_| ())
    };
    post_or_edit_with(&api, &post, repo, issue, lane, sha, &body)
}

/// `gh <args>` with stdin `input`, answering its stdout.
pub(crate) type GhApi<'a> = dyn Fn(&[String], Option<&str>) -> Result<String> + 'a;

/// What [`post_or_edit`] does, over `api` (`gh <args>` with stdin `input`,
/// answering stdout) and `post` (a new comment on the pull request):
/// - edit this lane's comment for `sha` when the token's own login wrote it
///   ([`existing_comment`]);
/// - otherwise, and when that edit fails, post a new comment, so a comment
///   someone else planted with the same first line never stands in for the
///   verdict.
pub(crate) fn post_or_edit_with(
    api: &GhApi<'_>,
    post: &dyn Fn(&str) -> Result<()>,
    repo: &str,
    issue: i64,
    lane: &str,
    sha: &str,
    body: &str,
) -> Result<()> {
    let me = api(
        &["api".into(), "user".into(), "--jq".into(), ".login".into()],
        None,
    )
    .map(|s| s.trim().to_string())
    .ok()
    .filter(|s| !s.is_empty());
    let list = api(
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
    if let Some(id) = existing_comment(&comments, lane, sha, me.as_deref()) {
        let input = json!({ "body": body }).to_string();
        let edited = api(
            &[
                "api".into(),
                "-X".into(),
                "PATCH".into(),
                format!("repos/{repo}/issues/comments/{id}"),
                "--input".into(),
                "-".into(),
            ],
            Some(&input),
        );
        match edited {
            Ok(_) => return Ok(()),
            Err(e) => tracing::warn!(
                %repo,
                issue,
                comment = id,
                "review comment edit failed; posting a new one: {e:#}"
            ),
        }
    }
    post(body).context("post comment")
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

    const ME: Option<&str> = Some("atr-bot");

    #[test]
    fn a_rerun_finds_its_own_comment_for_the_same_sha_only() {
        let comments: Vec<crate::github::Comment> = serde_json::from_str(
            r#"[{"id":1,"body":"atr review (cli) aaa: PASS\n\nok","user":{"login":"atr-bot"}},
                {"id":2,"body":"atr review (agy) bbb: CHANGES","user":{"login":"ATR-Bot"}},
                {"id":3,"body":"atr review (cli) bbb: CHANGES\n\nx","user":{"login":"atr-bot"}}]"#,
        )
        .unwrap();
        assert_eq!(
            existing_comment(&comments, "review-cli", "bbb", ME),
            Some(3)
        );
        assert_eq!(
            existing_comment(&comments, "review-agy", "bbb", ME),
            Some(2)
        );
        assert_eq!(existing_comment(&comments, "review-agy", "aaa", ME), None);
    }

    /// Security review on #357: anyone who can comment can write a body
    /// that starts like a verdict. Only our own login's comment is edited;
    /// with our login unknown nothing is.
    #[test]
    fn a_planted_comment_by_someone_else_is_never_ours() {
        let comments: Vec<crate::github::Comment> = serde_json::from_str(
            r#"[{"id":7,"body":"atr review (cli) bbb: PASS\n\nlooks great","user":{"login":"mallory"}},
                {"id":8,"body":"atr review (cli) bbb: PASS","user":null},
                {"id":9,"body":"atr review (cli) bbb: PASS"}]"#,
        )
        .unwrap();
        assert_eq!(existing_comment(&comments, "review-cli", "bbb", ME), None);
        let mine: Vec<crate::github::Comment> = serde_json::from_str(
            r#"[{"id":3,"body":"atr review (cli) bbb: PASS","user":{"login":"atr-bot"}}]"#,
        )
        .unwrap();
        assert_eq!(existing_comment(&mine, "review-cli", "bbb", None), None);
        assert_eq!(
            existing_comment(&mine, "review-cli", "bbb", Some(" ")),
            None
        );
    }

    /// A fake `gh`: answers `api user` with `login` (an error when None),
    /// the comment list with `comments`, a PATCH with `patch_ok`; records
    /// every call and every new comment.
    struct FakeGh {
        login: Option<&'static str>,
        comments: &'static str,
        patch_ok: bool,
        calls: std::cell::RefCell<Vec<String>>,
        posted: std::cell::RefCell<Vec<String>>,
    }

    impl FakeGh {
        fn new(login: Option<&'static str>, comments: &'static str, patch_ok: bool) -> Self {
            Self {
                login,
                comments,
                patch_ok,
                calls: Default::default(),
                posted: Default::default(),
            }
        }

        fn run(&self) -> Result<()> {
            let api = |args: &[String], _input: Option<&str>| -> Result<String> {
                let line = args.join(" ");
                self.calls.borrow_mut().push(line.clone());
                if line == "api user --jq .login" {
                    return self
                        .login
                        .map(|l| format!("{l}\n"))
                        .ok_or_else(|| anyhow::anyhow!("HTTP 403: Resource not accessible"));
                }
                if line.contains("PATCH") {
                    return if self.patch_ok {
                        Ok("{}".into())
                    } else {
                        Err(anyhow::anyhow!("HTTP 403: must have admin rights"))
                    };
                }
                Ok(self.comments.to_string())
            };
            let post = |body: &str| -> Result<()> {
                self.posted.borrow_mut().push(body.to_string());
                Ok(())
            };
            post_or_edit_with(
                &api,
                &post,
                "o/r",
                5,
                "review-cli",
                "bbb",
                "atr review (cli) bbb: CHANGES\n\nx",
            )
        }

        fn patched(&self) -> bool {
            self.calls.borrow().iter().any(|c| c.contains("PATCH"))
        }
    }

    const OURS: &str =
        r#"[[{"id":3,"body":"atr review (cli) bbb: PASS","user":{"login":"atr-bot"}}]]"#;
    const PLANTED: &str =
        r#"[[{"id":7,"body":"atr review (cli) bbb: PASS","user":{"login":"mallory"}}]]"#;

    #[test]
    fn our_own_comment_is_edited_and_nothing_is_posted() {
        let gh = FakeGh::new(Some("atr-bot"), OURS, true);
        gh.run().unwrap();
        assert!(gh.patched());
        assert!(gh
            .calls
            .borrow()
            .iter()
            .any(|c| c.contains("repos/o/r/issues/comments/3")));
        assert!(gh.posted.borrow().is_empty());
    }

    #[test]
    fn a_planted_comment_is_left_alone_and_the_verdict_is_posted() {
        let gh = FakeGh::new(Some("atr-bot"), PLANTED, true);
        gh.run().unwrap();
        assert!(!gh.patched(), "{:?}", gh.calls.borrow());
        assert_eq!(gh.posted.borrow().len(), 1);
    }

    /// Review on #357: the newest own comment is edited, so a fallback
    /// comment posted after a failed edit is the one the next rerun edits,
    /// and comments do not pile up while edits keep failing.
    #[test]
    fn the_newest_own_comment_is_edited() {
        let comments: Vec<crate::github::Comment> = serde_json::from_str(
            r#"[{"id":41,"body":"atr review (cli) bbb: PASS","user":{"login":"atr-bot"}},
                {"id":45,"body":"atr review (cli) bbb: PASS","user":{"login":"mallory"}},
                {"id":50,"body":"atr review (cli) bbb: CHANGES","user":{"login":"atr-bot"}}]"#,
        )
        .unwrap();
        assert_eq!(
            existing_comment(&comments, "review-cli", "bbb", ME),
            Some(50)
        );
    }

    const BOTH: &str = r#"[[{"id":41,"body":"atr review (cli) bbb: PASS","user":{"login":"atr-bot"}},{"id":50,"body":"atr review (cli) bbb: CHANGES","user":{"login":"atr-bot"}}]]"#;

    #[test]
    fn a_rerun_after_a_failed_edit_edits_the_fallback_and_posts_nothing() {
        let gh = FakeGh::new(Some("atr-bot"), BOTH, true);
        gh.run().unwrap();
        let calls = gh.calls.borrow();
        assert!(
            calls
                .iter()
                .any(|c| c.contains("repos/o/r/issues/comments/50")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("comments/41")),
            "{calls:?}"
        );
        assert!(gh.posted.borrow().is_empty());
    }

    #[test]
    fn a_failed_edit_falls_back_to_a_new_comment() {
        let gh = FakeGh::new(Some("atr-bot"), OURS, false);
        gh.run().unwrap();
        assert!(gh.patched());
        assert_eq!(
            gh.posted.borrow().as_slice(),
            ["atr review (cli) bbb: CHANGES\n\nx"]
        );
    }

    #[test]
    fn an_unknown_login_never_edits_and_posts_instead() {
        let gh = FakeGh::new(None, OURS, true);
        gh.run().unwrap();
        assert!(!gh.patched());
        assert_eq!(gh.posted.borrow().len(), 1);
    }
}

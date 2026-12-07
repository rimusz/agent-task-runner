//! `atr repair output <key>` (#301): give a task the output it should have
//! had, and deliver the work it left in its worktree.
//!
//! Before #299 a comment follow-up reset a coding task's stored output to
//! `reply`, so a green run left its edits in the worktree and opened no pull
//! request. `atr doctor` names such tasks (`coding output`); this repairs one.

use anyhow::{bail, Result};

use crate::app::{Shared, SubmitOpts, SubmitOutcome};
use crate::task::{OutputKind, WorkspaceKind};

/// The message of the turn a repair queues.
pub const DELIVER_PROMPT: &str = "Deliver the work of this task. Its output was reply, so the \
edits of the last turn were left in the Worktree and nothing was delivered. Check the Worktree, \
finish anything that is left, and end with a short summary of what you changed and why. atr \
delivers the result when this turn ends.";

/// What a repair did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repaired {
    pub key: String,
    pub before: String,
    pub after: String,
    /// A delivery turn was queued.
    pub queued: bool,
    /// One line for the operator.
    pub note: String,
}

/// Store `output` (default: what the task's labels give, else `pr`) as the
/// output of `key`. A task that rests in `waiting`, `needs_attention` or
/// `failed` also gets a follow-up turn ([`DELIVER_PROMPT`]): delivery happens
/// when a turn ends, so that turn commits, pushes and opens the pull request
/// through the normal path, with the delivery check of #299. A task that is
/// queued or running delivers at the end of the turn it is in; a `done` or
/// `cancelled` task only gets the new output.
pub fn output(shared: &Shared, key: &str, output: Option<&str>) -> Result<Repaired> {
    let Some(task) = shared.db.get_task(key)? else {
        bail!("unknown task {key}");
    };
    let cfg = crate::util::read_or_recover(&shared.config).clone();
    let want = match output.map(str::trim).filter(|s| !s.is_empty()) {
        Some(o) => OutputKind::parse(o)?,
        None => crate::github::labelled_output(&cfg, &task)
            .and_then(|o| OutputKind::parse(o).ok())
            .unwrap_or(OutputKind::PullRequest),
    };
    let workspace = WorkspaceKind::parse(&task.workspace_kind)
        .unwrap_or_else(|_| crate::task::infer_workspace_kind(task.repo.as_deref().unwrap_or("")));
    if want.needs_git() && workspace != WorkspaceKind::Git {
        bail!(
            "task {key} has no git workspace ({}); output {} needs one",
            task.workspace_kind,
            want.as_str()
        );
    }
    let after = want.as_str().to_string();
    let mut done = Repaired {
        key: key.to_string(),
        before: task.output_kind.clone(),
        after: after.clone(),
        queued: false,
        note: String::new(),
    };
    if task.output_kind == after {
        done.note = format!("{key}: output is already {after}; nothing changed");
        return Ok(done);
    }
    shared.db.set_output_kind(key, &after)?;
    let changed = format!("{key}: output {} -> {after}", task.output_kind);
    done.note = match task.status.as_str() {
        "waiting" | "needs_attention" | "failed" => {
            let outcome = shared.submit_with_model(
                key,
                DELIVER_PROMPT,
                "cli",
                None,
                None,
                false,
                false,
                SubmitOpts::default(),
                None,
            )?;
            done.queued = true;
            match outcome {
                SubmitOutcome::Accepted => {
                    format!("{changed}; queued a turn that delivers the work")
                }
                SubmitOutcome::Queued => {
                    format!("{changed}; a turn is running, the delivery follow-up runs after it")
                }
            }
        }
        "queued" | "running" | "held" => {
            format!("{changed}; the turn it is in delivers the work when it ends")
        }
        other => format!("{changed}; the task is {other}, so no turn was queued"),
    };
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(dir: &std::path::Path, extra: &str) -> std::sync::Arc<Shared> {
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(dir.join("prompt.md"), "p\n").unwrap();
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{work}"
repo_path = "{repo}"
system_prompt_file = "{prompt}"
[log]
path = "{log}"
[mcp]
token_file = "{token}"
[github]
coding_labels = ["atr:code"]
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("state.db").display(),
                work = dir.join("work").display(),
                repo = repo.display(),
                prompt = dir.join("prompt.md").display(),
                log = dir.join("atr.log").display(),
                token = dir.join("http.token").display(),
            ),
        )
        .unwrap();
        Shared::open(path).unwrap()
    }

    fn github_task(s: &Shared, key: &str, labels: &str, status: &str) {
        let repo = s.config.read().unwrap().repo_path.display().to_string();
        s.db.upsert_task_spec(
            key,
            &repo,
            Some(381),
            Some("git"),
            Some("reply"),
            None,
            Some("github"),
        )
        .unwrap();
        s.db.set_task_labels(key, labels).unwrap();
        s.db.set_status(key, status).unwrap();
    }

    #[test]
    fn a_waiting_coding_task_gets_pr_and_a_delivery_turn() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s, "stage-381", "atr:code", "waiting");
        let r = output(&s, "stage-381", None).unwrap();
        assert_eq!((r.before.as_str(), r.after.as_str()), ("reply", "pr"));
        assert!(r.queued, "{r:?}");
        let t = s.db.get_task("stage-381").unwrap().unwrap();
        assert_eq!(t.output_kind, "pr");
        assert_eq!(t.status, "queued");
        assert_eq!(t.source_kind, "github", "the repair keeps the source");
        assert_eq!(t.labels, "atr:code");
        let msgs = s.db.pending_messages("stage-381").unwrap();
        assert!(msgs.iter().any(|m| m.body == DELIVER_PROMPT), "{msgs:?}");
        // Run again: nothing left to change, nothing queued.
        let again = output(&s, "stage-381", None).unwrap();
        assert!(!again.queued);
        assert!(again.note.contains("already pr"), "{}", again.note);
    }

    #[test]
    fn the_output_follows_coding_output_and_an_explicit_choice_wins() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "coding_output = \"branch\"");
        github_task(&s, "a-1", "atr:code", "needs_attention");
        assert_eq!(output(&s, "a-1", None).unwrap().after, "branch");
        github_task(&s, "a-2", "atr:code", "needs_attention");
        assert_eq!(output(&s, "a-2", Some("pr")).unwrap().after, "pr");
        // No coding label: the default is pr.
        github_task(&s, "a-3", "for:atr", "waiting");
        assert_eq!(output(&s, "a-3", None).unwrap().after, "pr");
    }

    #[test]
    fn a_running_or_done_task_gets_the_output_and_no_turn() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s, "q-1", "atr:code", "queued");
        let r = output(&s, "q-1", None).unwrap();
        assert!(!r.queued);
        assert!(r.note.contains("the turn it is in delivers"), "{}", r.note);
        github_task(&s, "d-1", "atr:code", "done");
        let r = output(&s, "d-1", None).unwrap();
        assert!(!r.queued);
        assert_eq!(s.db.get_task("d-1").unwrap().unwrap().status, "done");
        assert_eq!(s.db.get_task("d-1").unwrap().unwrap().output_kind, "pr");
    }

    #[test]
    fn refuses_an_unknown_task_a_bad_output_and_a_task_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        assert!(output(&s, "nope", None).is_err());
        github_task(&s, "g-1", "atr:code", "waiting");
        assert!(output(&s, "g-1", Some("carrier-pigeon")).is_err());
        s.db.upsert_task_spec(
            "n-1",
            "",
            None,
            Some("none"),
            Some("reply"),
            None,
            Some("cli"),
        )
        .unwrap();
        s.db.set_status("n-1", "waiting").unwrap();
        let e = output(&s, "n-1", Some("pr")).unwrap_err().to_string();
        assert!(e.contains("no git workspace"), "{e}");
        assert_eq!(s.db.get_task("n-1").unwrap().unwrap().output_kind, "reply");
    }
}

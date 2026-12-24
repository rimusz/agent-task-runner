//! `atr repair output <key>` (#301): give a task the output it should have
//! had, and deliver the work it left in its worktree.
//!
//! Before #299 a comment follow-up reset a coding task's stored output to
//! `reply`, so a green run left its edits in the worktree and opened no pull
//! request. `atr doctor` names such tasks (`coding output`); this repairs one.

use anyhow::{bail, Result};

use crate::app::Shared;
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
/// output of `key`, and queue a turn that delivers the work when the task
/// needs one: delivery happens when a turn ends, so that turn commits, pushes
/// and opens the pull request through the normal path, with the delivery
/// check of #299.
///
/// - `waiting`, `needs_attention`, `failed`: a turn ([`DELIVER_PROMPT`]) is
///   queued and the task goes back to `queued`.
/// - `held` (an `after:` dependency failed): the turn is queued and the task
///   stays `held` with its dependencies; it runs when they are released.
/// - `queued` or `running`: the turn it is in delivers when it ends.
/// - `done`, `cancelled`: only the output changes.
///
/// The output and the turn are written in one transaction
/// ([`crate::db::Db::repair_output`]): a repair that fails changes nothing,
/// and running it again repairs. A task that already has the output but
/// still needs its delivery turn gets it.
pub fn output(shared: &Shared, key: &str, output: Option<&str>) -> Result<Repaired> {
    let Some(task) = shared.db.get_task(key)? else {
        bail!("unknown task {key}");
    };
    let cfg = shared.config.snapshot();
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
    let Some(r) = shared
        .db
        .repair_output(key, &after, DELIVER_PROMPT, "cli")?
    else {
        bail!("unknown task {key}");
    };
    if r.queued {
        shared.run.kick.notify_waiters();
    }
    let changed = if r.before == after {
        format!("{key}: output is already {after}")
    } else {
        format!("{key}: output {} -> {after}", r.before)
    };
    let note = match (r.queued, r.status.as_str()) {
        (true, "held") => format!(
            "{changed}; queued a turn that delivers the work, it runs when the task's dependencies are released"
        ),
        (true, _) => format!("{changed}; queued a turn that delivers the work"),
        (false, "queued" | "running") => {
            format!("{changed}; the turn it is in delivers the work when it ends")
        }
        (false, "waiting" | "needs_attention" | "failed" | "held") => {
            format!("{changed}; its delivery turn is already queued")
        }
        (false, other) => format!("{changed}; the task is {other}, so no turn was queued"),
    };
    Ok(Repaired {
        key: key.to_string(),
        before: r.before,
        after,
        queued: r.queued,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ConfigHandle;
    use crate::db::Db;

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

    fn github_task(config: &ConfigHandle, db: &Db, key: &str, labels: &str, status: &str) {
        let repo = config.read().repo_path.display().to_string();
        db.upsert_task_spec(
            key,
            &repo,
            Some(381),
            Some("git"),
            Some("reply"),
            None,
            Some("github"),
        )
        .unwrap();
        db.set_task_labels(key, labels).unwrap();
        db.set_status(key, status).unwrap();
    }

    #[test]
    fn a_waiting_coding_task_gets_pr_and_a_delivery_turn() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s.config, &s.db, "stage-381", "atr:code", "waiting");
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
        github_task(&s.config, &s.db, "a-1", "atr:code", "needs_attention");
        assert_eq!(output(&s, "a-1", None).unwrap().after, "branch");
        github_task(&s.config, &s.db, "a-2", "atr:code", "needs_attention");
        assert_eq!(output(&s, "a-2", Some("pr")).unwrap().after, "pr");
        // No coding label: the default is pr.
        github_task(&s.config, &s.db, "a-3", "for:atr", "waiting");
        assert_eq!(output(&s, "a-3", None).unwrap().after, "pr");
    }

    #[test]
    fn a_running_or_done_task_gets_the_output_and_no_turn() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s.config, &s.db, "q-1", "atr:code", "queued");
        let r = output(&s, "q-1", None).unwrap();
        assert!(!r.queued);
        assert!(r.note.contains("the turn it is in delivers"), "{}", r.note);
        github_task(&s.config, &s.db, "d-1", "atr:code", "done");
        let r = output(&s, "d-1", None).unwrap();
        assert!(!r.queued);
        assert_eq!(s.db.get_task("d-1").unwrap().unwrap().status, "done");
        assert_eq!(s.db.get_task("d-1").unwrap().unwrap().output_kind, "pr");
    }

    /// The output and the delivery turn are one write (#301 review): when
    /// queueing the turn fails, `reply` stays stored, so `atr doctor` still
    /// names the task, and the next repair does the whole job.
    #[test]
    fn a_repair_whose_turn_cannot_be_queued_changes_nothing_and_can_be_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s.config, &s.db, "stage-381", "atr:code", "waiting");
        s.db.execute_batch_for_test(
            "CREATE TRIGGER refuse_messages BEFORE INSERT ON messages
             BEGIN SELECT RAISE(ABORT, 'refused for the test'); END;",
        )
        .unwrap();
        let e = output(&s, "stage-381", None).unwrap_err().to_string();
        assert!(e.contains("refused for the test"), "{e}");
        let t = s.db.get_task("stage-381").unwrap().unwrap();
        assert_eq!(t.output_kind, "reply", "the output is rolled back");
        assert_eq!(t.status, "waiting");
        assert!(s.db.pending_messages("stage-381").unwrap().is_empty());
        let cfg = s.config.snapshot();
        let tasks = s.db.list_tasks().unwrap();
        assert_eq!(
            crate::github::coding_tasks_stored_as_reply(&cfg, &tasks),
            vec![("stage-381".to_string(), "pr")],
            "doctor still names it"
        );

        s.db.execute_batch_for_test("DROP TRIGGER refuse_messages")
            .unwrap();
        let r = output(&s, "stage-381", None).unwrap();
        assert!(r.queued, "{r:?}");
        let t = s.db.get_task("stage-381").unwrap().unwrap();
        assert_eq!(
            (t.output_kind.as_str(), t.status.as_str()),
            ("pr", "queued")
        );
    }

    /// A task that has the output already (a repair by hand, or one before
    /// this change) but no delivery turn still gets one.
    #[test]
    fn a_task_with_the_output_and_no_delivery_turn_gets_one() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s.config, &s.db, "f-1", "atr:code", "failed");
        s.db.upsert_task_spec("f-1", "", None, Some("git"), Some("pr"), None, None)
            .unwrap();
        let r = output(&s, "f-1", None).unwrap();
        assert!(r.queued, "{r:?}");
        assert!(r.note.contains("already pr"), "{}", r.note);
        let t = s.db.get_task("f-1").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        assert_eq!(s.db.pending_messages("f-1").unwrap().len(), 1);
    }

    /// A `held` task finished its turn (the prompt is consumed) and waits for
    /// an `after:` dependency that failed. The repair queues its delivery
    /// turn and leaves it held, with its dependencies, so it runs when they
    /// are released (#301 review).
    #[test]
    fn a_held_task_gets_a_pending_turn_and_keeps_its_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        github_task(&s.config, &s.db, "h-1", "atr:code", "waiting");
        let id =
            s.db.enqueue_message("h-1", "do the work", "github")
                .unwrap();
        let run = s.db.start_run("h-1", "claude", "test-model").unwrap();
        s.db.mark_consumed(&[id], run).unwrap();
        s.db.set_task_deps("h-1", "dep-1").unwrap();
        s.db.set_status("h-1", "held").unwrap();
        assert!(s.db.pending_messages("h-1").unwrap().is_empty());

        let r = output(&s, "h-1", None).unwrap();
        assert!(r.queued, "{r:?}");
        assert!(r.note.contains("dependencies are released"), "{}", r.note);
        let t = s.db.get_task("h-1").unwrap().unwrap();
        assert_eq!(t.status, "held");
        assert_eq!(t.deps, "dep-1", "the dependencies are kept");
        assert_eq!(t.output_kind, "pr");
        let msgs = s.db.pending_messages("h-1").unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].body, DELIVER_PROMPT);
        // Again: the turn is pending already, nothing more is queued.
        assert!(!output(&s, "h-1", None).unwrap().queued);
        assert_eq!(s.db.pending_messages("h-1").unwrap().len(), 1);
    }

    #[test]
    fn refuses_an_unknown_task_a_bad_output_and_a_task_without_git() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        assert!(output(&s, "nope", None).is_err());
        github_task(&s.config, &s.db, "g-1", "atr:code", "waiting");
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

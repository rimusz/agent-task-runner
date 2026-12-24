//! #292: a task that a stop of `atr serve` interrupts is queued again, never
//! failed. No test here signals a service or talks to launchd: the stop is
//! the function `atr serve` calls on SIGTERM, and the agent CLI is a script.

use super::reconcile::{last_finished_was_restarted, RESTART_RESULT};
use super::*;
use crate::app::RunState;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// A git repo, a config and an agent CLI under `dir`. The CLI notes each
/// start in `<dir>/starts`, keeps its prompt as `<dir>/prompt-<n>`, and
/// stays live until `<dir>/release` exists. The `[host]` load gate is off:
/// on a busy host (a CI runner in the middle of the test run) it keeps a
/// queued task queued, and these tests are about the stop, not about it.
fn world(dir: &Path, extra: &str) -> (PathBuf, Arc<Shared>) {
    let repo = dir.join("app");
    if !repo.exists() {
        crate::worktree::init_sample_repo(&repo).unwrap();
    }
    let cli = dir.join("claude");
    crate::test_exec::write_exec(
        &cli,
        format!(
            r#"#!/bin/sh
D='{d}'
case "$1" in --version) echo "2.1.287 (Claude Code)"; exit 0 ;; esac
n=$(($(wc -l < "$D/starts" 2>/dev/null || echo 0) + 1))
cat > "$D/prompt-$n"
echo '{{"type":"system","subtype":"init","session_id":"sess-stop"}}'
echo "$$" >> "$D/starts"
i=0
while [ ! -e "$D/release" ] && [ "$i" -lt 2400 ]; do
  echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"working"}}]}}}}'
  sleep 0.05
  i=$((i + 1))
done
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"sess-stop","usage":{{"input_tokens":3,"output_tokens":1}}}}'
"#,
            d = dir.display()
        ),
    );
    std::fs::write(dir.join("p.md"), "sys\n").unwrap();
    let cfg_path = dir.join("c.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{wt}"
repo_path = "{repo}"
repo_default_branch = "main"
system_prompt_file = "{pf}"
display_timezone = "UTC"
kill_grace = "200ms"
[cache]
worktree_pool = false
[host]
enabled = false
[github]
poll_interval = "60s"
cli = "{gh}"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
"#,
            gh = if Path::new("/bin/true").exists() {
                "/bin/true"
            } else {
                "/usr/bin/true"
            },
            db = dir.join("s.db").display(),
            wt = dir.join("wt").display(),
            repo = repo.display(),
            pf = dir.join("p.md").display(),
            cli = cli.display(),
        ),
    )
    .unwrap();
    let cfg = crate::config::load_config(&cfg_path).unwrap();
    (repo, Shared::from_config(cfg_path, cfg).unwrap())
}

fn starts(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("starts"))
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

async fn until(what: &str, ready: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(120);
    while !ready() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sleeper() -> std::process::Child {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("sleep")
        .arg("120")
        .process_group(0)
        .spawn()
        .unwrap()
}

fn gone(child: &mut std::process::Child) -> bool {
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// `key` as the dispatcher leaves it while its CLI runs: `running`, an open
/// run that consumed the task's message, and the in-flight entry with the
/// pid to kill.
fn in_flight(db: &Db, run_state: &RunState, key: &str, body: &str, pid: u32) -> i64 {
    db.upsert_task(key, "/etc", None).unwrap();
    if !body.is_empty() {
        db.enqueue_message(key, body, "test").unwrap();
    }
    db.set_status(key, "running").unwrap();
    let run = db.start_run(key, "claude", "").unwrap();
    let ids: Vec<i64> = db
        .pending_messages(key)
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    db.mark_consumed(&ids, run).unwrap();
    if pid > 0 {
        db.set_run_pid(run, pid).unwrap();
    }
    crate::util::lock_or_recover(&run_state.inflight).insert(
        key.to_string(),
        InFlight {
            provider: "claude".into(),
            pid,
            run_id: run,
            kill: Arc::new(Mutex::new((pid > 0).then_some(pid))),
            shadow: false,
        },
    );
    run
}

fn run_row(db: &Db, key: &str, id: i64) -> crate::db::RunRow {
    db.list_runs(Some(key))
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap()
}

fn outcomes(db: &Db, key: &str) -> Vec<(String, Option<i64>)> {
    db.list_runs(Some(key))
        .unwrap()
        .into_iter()
        .map(|r| (r.outcome.unwrap_or_else(|| "open".into()), r.exit_code))
        .collect()
}

/// A new `atr serve` on the same state db: nothing is in flight in it.
fn next_start(dir: &Path) -> Arc<Shared> {
    world(dir, "").1
}

#[test]
fn a_stop_ends_the_open_run_as_restarted_and_queues_the_task_again() {
    let dir = tempfile::tempdir().unwrap();
    let (_, shared) = world(dir.path(), "");
    let mut cli = sleeper();
    let run = in_flight(
        &shared.db,
        &shared.run,
        "task-stop",
        "do the work",
        cli.id(),
    );
    assert!(!shared.is_stopping());

    let stopped = stop_runs_begin(&shared);
    assert!(shared.is_stopping());
    assert_eq!(stopped.len(), 1);
    assert!(stopped[0].queued, "{stopped:?}");
    // The run: `restarted`, with the code of a stop, not of a death.
    let r = run_row(&shared.db, "task-stop", run);
    assert_eq!(r.outcome.as_deref(), Some("restarted"));
    assert_eq!(r.exit_code, Some(i64::from(STOP_EXIT_CODE)));
    assert!(r.ended.is_some());
    // The task: queued, with the note and the message that starts the
    // next turn.
    let t = shared.db.get_task("task-stop").unwrap().unwrap();
    assert_eq!(t.status, "queued");
    assert_eq!(t.result_text, RESTART_RESULT);
    let pending = shared.db.pending_messages("task-stop").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].body, prompt::RESTART_CONTINUE);
    assert_eq!(pending[0].source, "restart");
    assert_eq!(
        prompt::turn_preamble(r.outcome.as_deref()),
        Some(prompt::RESTART_PREAMBLE)
    );
    // The CLI is gone.
    assert!(gone(&mut cli), "the agent CLI was not killed");
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &stopped), 1);
    assert_eq!(
        shared.db.get_task("task-stop").unwrap().unwrap().status,
        "queued"
    );

    // A second stop (the guard of `serve` after the signal) does nothing.
    assert!(stop_runs_begin(&shared).is_empty());
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &[]), 0);
    // The next start has nothing to recover and nothing to fail.
    let next = next_start(dir.path());
    assert_eq!(recover_restart_orphans(&next).unwrap(), 0);
    assert_eq!(reconcile(&next).unwrap(), 0);
    assert_eq!(
        next.db.get_task("task-stop").unwrap().unwrap().status,
        "queued"
    );
}

/// A task is `running` from the claim on: while its workspace is prepared
/// (no run yet) and during the checks after its turn (the run is closed).
#[test]
fn a_task_stopped_between_two_turns_is_queued_again() {
    let dir = tempfile::tempdir().unwrap();
    let (_, shared) = world(dir.path(), "");
    // Claimed, workspace being prepared: its message is not consumed yet.
    shared.db.upsert_task("task-prep", "/etc", None).unwrap();
    shared
        .db
        .enqueue_message("task-prep", "do the work", "test")
        .unwrap();
    shared.db.set_status("task-prep", "running").unwrap();
    crate::util::lock_or_recover(&shared.run.inflight).insert(
        "task-prep".into(),
        InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: 0,
            kill: Arc::new(Mutex::new(None)),
            shadow: false,
        },
    );
    // Its turn ended well and the checks after it are running.
    let done = in_flight(&shared.db, &shared.run, "task-checks", "do the work", 0);
    shared.db.finish_run(done, "success", Some(0)).unwrap();

    let stopped = stop_runs_begin(&shared);
    assert_eq!(stopped.len(), 2);
    assert!(stopped.iter().all(|s| !s.queued), "{stopped:?}");
    // Not touched before the run tasks ended.
    for key in ["task-prep", "task-checks"] {
        assert_eq!(shared.db.get_task(key).unwrap().unwrap().status, "running");
    }
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &stopped), 2);

    let t = shared.db.get_task("task-prep").unwrap().unwrap();
    assert_eq!(
        (t.status.as_str(), t.result_text.as_str()),
        ("queued", RESTART_RESULT)
    );
    let pending = shared.db.pending_messages("task-prep").unwrap();
    assert_eq!(pending.len(), 1, "its own message starts the turn");
    assert_eq!(pending[0].body, "do the work");
    assert!(shared.db.list_runs(Some("task-prep")).unwrap().is_empty());

    let t = shared.db.get_task("task-checks").unwrap().unwrap();
    assert_eq!(
        (t.status.as_str(), t.result_text.as_str()),
        ("queued", RESTART_RESULT)
    );
    let pending = shared.db.pending_messages("task-checks").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].body, prompt::RESTART_CONTINUE);
    // The turn that ended keeps its outcome.
    assert_eq!(
        outcomes(&shared.db, "task-checks"),
        vec![("success".to_string(), Some(0))]
    );
}

/// The issue's case as a rule: one task, stopped mid-turn 20 times in a
/// row, is queued again every time. And the stops do not use up the one
/// automatic resume a death of `atr serve` gets.
#[test]
fn a_task_stopped_20_times_is_queued_20_times_and_keeps_its_automatic_resume() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().join("task-wt");
    std::fs::create_dir_all(&wt).unwrap();
    let key = "task-many";
    for round in 1..=20 {
        // Each round is its own `atr serve` on the same state db.
        let shared = next_start(dir.path());
        assert_eq!(
            recover_restart_orphans(&shared).unwrap(),
            0,
            "round {round}"
        );
        let mut cli = sleeper();
        let body = if round == 1 { "do the work" } else { "" };
        let run = in_flight(&shared.db, &shared.run, key, body, cli.id());
        shared
            .db
            .set_worktree(key, &wt.display().to_string())
            .unwrap();
        // The resumed turn consumed the continue message of the stop before.
        assert!(shared.db.pending_messages(key).unwrap().is_empty());

        let stopped = stop_runs_begin(&shared);
        assert_eq!(
            stop_runs_finish(&shared.config, &shared.db, &stopped),
            1,
            "round {round}"
        );
        let t = shared.db.get_task(key).unwrap().unwrap();
        assert_eq!(t.status, "queued", "round {round}: {}", t.result_text);
        assert_eq!(t.result_text, RESTART_RESULT, "round {round}");
        assert_eq!(shared.db.pending_messages(key).unwrap().len(), 1);
        let r = run_row(&shared.db, key, run);
        assert_eq!(
            (r.outcome.as_deref(), r.exit_code),
            (Some("restarted"), Some(i64::from(STOP_EXIT_CODE))),
            "round {round}"
        );
        assert!(!counts_as_auto_requeue(&r));
        assert!(!last_finished_was_restarted(&shared.db, key, -1).unwrap());
        assert!(gone(&mut cli), "round {round}: the CLI was not killed");
    }
    let shared = next_start(dir.path());
    let all = outcomes(&shared.db, key);
    assert_eq!(all.len(), 20);
    assert!(
        all.iter()
            .all(|o| *o == ("restarted".to_string(), Some(i64::from(STOP_EXIT_CODE)))),
        "{all:?}"
    );

    // Now `atr serve` is killed mid-turn (no stop): the run stays open and
    // the next start resumes the task, once, although it was "restarted"
    // 20 times before.
    let died = |shared: &Shared| {
        shared.db.set_status(key, "running").unwrap();
        let run = shared.db.start_run(key, "claude", "").unwrap();
        let ids: Vec<i64> = shared
            .db
            .pending_messages(key)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        shared.db.mark_consumed(&ids, run).unwrap();
        shared.db.set_run_pid(run, 1_999_999_990).unwrap();
        shared.db.set_run_owner(run, None).unwrap();
        shared.db.set_task_owner(key, None).unwrap();
        run
    };
    let run21 = died(&shared);
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 1);
    let r = run_row(&shared.db, key, run21);
    assert_eq!(
        (r.outcome.as_deref(), r.exit_code),
        (Some("restarted"), Some(i64::from(DIED_EXIT_CODE)))
    );
    assert!(counts_as_auto_requeue(&r));
    assert_eq!(shared.db.get_task(key).unwrap().unwrap().status, "queued");
    // A second death in a row is not resumed again: that rule is kept.
    died(&shared);
    assert_eq!(recover_restart_orphans(&shared).unwrap(), 0);
    assert!(reconcile(&shared).unwrap() >= 1);
    assert_eq!(
        shared.db.get_task(key).unwrap().unwrap().status,
        "needs_attention"
    );
}

/// `[selfheal]` re-queues a task once when its agent process is gone. A
/// run that a stop ended before does not count as that one time.
#[test]
fn a_stop_does_not_use_up_the_selfheal_requeue() {
    let dir = tempfile::tempdir().unwrap();
    let (_, shared) = world(dir.path(), "");
    let wt = dir.path().join("task-wt");
    std::fs::create_dir_all(&wt).unwrap();
    let mut cli = sleeper();
    in_flight(
        &shared.db,
        &shared.run,
        "task-heal",
        "do the work",
        cli.id(),
    );
    shared
        .db
        .set_worktree("task-heal", &wt.display().to_string())
        .unwrap();
    let stopped = stop_runs_begin(&shared);
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &stopped), 1);
    assert!(gone(&mut cli));

    // The resumed turn's process dies under a running `atr serve`.
    let next = next_start(dir.path());
    next.db.set_status("task-heal", "running").unwrap();
    let run2 = next.db.start_run("task-heal", "claude", "").unwrap();
    let ids: Vec<i64> = next
        .db
        .pending_messages("task-heal")
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    next.db.mark_consumed(&ids, run2).unwrap();
    next.db.set_run_pid(run2, 1_999_999_989).unwrap();
    assert!(reconcile(&next).unwrap() >= 1);
    assert_eq!(
        run_row(&next.db, "task-heal", run2).outcome.as_deref(),
        Some("reaped")
    );
    let t = next.db.get_task("task-heal").unwrap().unwrap();
    assert_eq!(t.status, "queued", "{}", t.result_text);
}

/// A start of `atr serve` waits for a left-over CLI it killed to be gone,
/// and a process that only waits to be collected by its parent counts as
/// gone: it runs nothing any more.
#[test]
fn pid_exited_is_true_for_a_dead_and_for_an_uncollected_process() {
    use super::reconcile::pid_exited;
    let mut child = sleeper();
    let pid = i64::from(child.id());
    assert!(!pid_exited(pid));
    crate::runner::terminate_tree_now(child.id());
    // Killed and not yet collected by this process (its parent).
    let end = Instant::now() + Duration::from_secs(30);
    while !pid_exited(pid) {
        assert!(
            Instant::now() < end,
            "a killed process never counted as gone"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(pid_alive(pid), "the test wanted an uncollected process");
    assert!(child.wait().is_ok());
    assert!(pid_exited(pid));
    assert!(pid_exited(1_999_999_988));
}

#[test]
fn a_stop_with_restart_resume_off_queues_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (_, shared) = world(dir.path(), "[restart]\nresume = false");
    let mut cli = sleeper();
    let run = in_flight(&shared.db, &shared.run, "task-off", "do the work", cli.id());
    let stopped = stop_runs_begin(&shared);
    assert_eq!(stopped.len(), 1);
    assert!(!stopped[0].queued);
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &stopped), 0);
    // As before #292: the CLI is killed, the run and the task are left for
    // the next start, which does not resume with this setting.
    assert!(gone(&mut cli));
    assert_eq!(run_row(&shared.db, "task-off", run).outcome, None);
    assert_eq!(
        shared.db.get_task("task-off").unwrap().unwrap().status,
        "running"
    );
}

/// A task that was cancelled or put on hold in the same moment keeps that
/// state: the stop only queues what is `running`.
#[test]
fn a_stop_leaves_a_cancelled_or_held_task_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (_, shared) = world(dir.path(), "");
    let cancelled = in_flight(&shared.db, &shared.run, "task-cancelled", "work", 0);
    shared
        .db
        .finish_run(cancelled, "cancelled", Some(-1))
        .unwrap();
    shared.db.set_status("task-cancelled", "cancelled").unwrap();
    let held = in_flight(&shared.db, &shared.run, "task-held", "work", 0);
    shared
        .db
        .set_hold("task-held", "waiting for a human", false)
        .unwrap();

    let stopped = stop_runs_begin(&shared);
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &stopped), 0);
    assert_eq!(
        shared
            .db
            .get_task("task-cancelled")
            .unwrap()
            .unwrap()
            .status,
        "cancelled"
    );
    assert_eq!(
        run_row(&shared.db, "task-cancelled", cancelled)
            .outcome
            .as_deref(),
        Some("cancelled")
    );
    assert!(shared
        .db
        .pending_messages("task-cancelled")
        .unwrap()
        .is_empty());
    let t = shared.db.get_task("task-held").unwrap().unwrap();
    assert_eq!(t.hold_reason, "waiting for a human");
    assert_ne!(t.result_text, RESTART_RESULT);
    assert_eq!(run_row(&shared.db, "task-held", held).outcome, None);
}

/// The race of #292, made certain: the run task is alive when the stop
/// kills its CLI, sees the process die and goes on to its bookkeeping. It
/// must read the run as ended by the stop and leave the task queued. (In
/// `atr serve` the run task is ended too; here it is not, so its
/// bookkeeping runs every time.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_run_task_does_not_fail_a_task_whose_cli_the_stop_killed() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    let (repo, shared) = world(&dir, "");
    let key = "task-race";
    shared
        .db
        .upsert_task(key, &repo.display().to_string(), None)
        .unwrap();
    shared
        .db
        .enqueue_message(key, "do the work", "test")
        .unwrap();
    // As the dispatcher does: in flight first, then the claim.
    crate::util::lock_or_recover(&shared.run.inflight).insert(
        key.into(),
        InFlight {
            provider: "claude".into(),
            pid: 0,
            run_id: 0,
            kill: Arc::new(Mutex::new(None)),
            shadow: false,
        },
    );
    assert!(shared.db.claim_task(key).unwrap());
    let provider = shared.config.read().provider("claude").unwrap().clone();
    let run_task = tokio::spawn(run_claimed(shared.clone(), key.into(), provider));
    let d = dir.clone();
    until("the CLI to run", move || starts(&d) == 1).await;
    let s = shared.clone();
    until("the pid of the CLI", move || {
        crate::util::lock_or_recover(&s.run.inflight)
            .get(key)
            .is_some_and(|i| i.run_id > 0 && i.kill.lock().unwrap().is_some_and(|p| p > 0))
    })
    .await;
    let cli_pid: i64 = std::fs::read_to_string(dir.join("starts"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let stopped = stop_runs_begin(&shared);
    assert_eq!(stopped.len(), 1);
    assert!(stopped[0].queued);
    assert!(
        stopped[0].task.is_none(),
        "this run task is not the dispatcher's"
    );
    // The run task goes through its bookkeeping and returns without error.
    run_task.await.unwrap().unwrap();
    assert_eq!(stop_runs_finish(&shared.config, &shared.db, &stopped), 1);

    let t = shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "queued", "{}", t.result_text);
    assert_eq!(t.result_text, RESTART_RESULT);
    assert_eq!(
        outcomes(&shared.db, key),
        vec![("restarted".to_string(), Some(i64::from(STOP_EXIT_CODE)))]
    );
    let pending = shared.db.pending_messages(key).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].body, prompt::RESTART_CONTINUE);
    // Not a failure of the provider: no cooldown.
    assert_eq!(shared.db.cooldown_until("claude").unwrap(), None);
    until("the CLI to be gone", move || {
        super::reconcile::pid_exited(cli_pid)
    })
    .await;

    // The next `atr serve` runs the task again, and the agent is told that
    // its turn was cut off.
    let next = next_start(&dir);
    assert_eq!(recover_restart_orphans(&next).unwrap(), 0);
    dispatch_available(&next).await.unwrap();
    let d = dir.clone();
    until("the resumed turn", move || starts(&d) == 2).await;
    let second = std::fs::read_to_string(dir.join("prompt-2")).unwrap();
    assert!(second.contains(prompt::RESTART_PREAMBLE), "{second}");
    assert!(second.contains(prompt::RESTART_CONTINUE), "{second}");
    std::fs::write(dir.join("release"), "").unwrap();
    let n = next.clone();
    until("the resumed turn to end", move || {
        n.db.get_task(key)
            .unwrap()
            .is_some_and(|t| t.status != "running" && t.status != "queued")
    })
    .await;
    let t = next.db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "waiting", "{}", t.result_text);
    assert_eq!(
        outcomes(&next.db, key),
        vec![
            ("restarted".to_string(), Some(i64::from(STOP_EXIT_CODE))),
            ("success".to_string(), Some(0)),
        ]
    );
}

/// The whole stop as `atr serve` runs it on SIGTERM: the dispatcher's run
/// task is ended and waited for, nothing is in flight afterwards, and
/// nothing is dispatched any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_runs_ends_the_run_tasks_of_the_dispatcher() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    let (repo, shared) = world(&dir, "");
    let key = "task-dispatched";
    shared
        .db
        .upsert_task(key, &repo.display().to_string(), None)
        .unwrap();
    shared
        .db
        .enqueue_message(key, "do the work", "test")
        .unwrap();
    shared.db.set_status(key, "queued").unwrap();
    dispatch_available(&shared).await.unwrap();
    assert_eq!(crate::util::lock_or_recover(&shared.run.run_tasks).len(), 1);
    let d = dir.clone();
    until("the CLI to run", move || starts(&d) == 1).await;
    let s = shared.clone();
    until("the pid of the CLI", move || {
        crate::util::lock_or_recover(&s.run.inflight)
            .get(key)
            .is_some_and(|i| i.kill.lock().unwrap().is_some_and(|p| p > 0))
    })
    .await;
    let cli_pid: i64 = std::fs::read_to_string(dir.join("starts"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let began = Instant::now();
    assert_eq!(stop_runs(&shared).await, 1);
    let took = began.elapsed();
    assert!(took < Duration::from_secs(30), "the stop took {took:?}");
    // The run task is over: its in-flight slot is dropped with it.
    assert!(crate::util::lock_or_recover(&shared.run.inflight).is_empty());
    assert!(crate::util::lock_or_recover(&shared.run.run_tasks).is_empty());
    let t = shared.db.get_task(key).unwrap().unwrap();
    assert_eq!(t.status, "queued", "{}", t.result_text);
    assert_eq!(
        outcomes(&shared.db, key),
        vec![("restarted".to_string(), Some(i64::from(STOP_EXIT_CODE)))]
    );
    until("the CLI to be gone", move || {
        super::reconcile::pid_exited(cli_pid)
    })
    .await;

    // A stopping `atr serve` starts nothing, though the task is queued.
    dispatch_available(&shared).await.unwrap();
    assert!(crate::util::lock_or_recover(&shared.run.inflight).is_empty());
    assert_eq!(starts(&dir), 1);
    assert_eq!(shared.db.get_task(key).unwrap().unwrap().status, "queued");
}

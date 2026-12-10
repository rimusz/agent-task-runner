//! #282: what gc removes, and above all what it must leave alone.

use super::*;
use crate::app::Shared;
use crate::worktree;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct Rig {
    dir: tempfile::TempDir,
    shared: Arc<Shared>,
    repo: PathBuf,
    root: PathBuf,
}

fn git(cwd: &Path, args: &[&str]) {
    let out = crate::util::git_capture()
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_out(cwd: &Path, args: &[&str]) -> String {
    let out = crate::util::git_capture()
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repo with a remote (`origin`, a bare repo beside it) that ignores
/// `target/`, and a state db. `gc` is the body of the `[gc]` table.
fn rig(gc: &str, pool: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    std::fs::write(base.join("p.md"), "p\n").unwrap();
    let repo = base.join("repo");
    worktree::init_sample_repo(&repo).unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-qm", "ignore build output"]);
    let remote = base.join("remote.git");
    git(&base, &["init", "-q", "--bare", "remote.git"]);
    git(
        &repo,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&repo, &["push", "-q", "origin", "main"]);
    let root = base.join("work");
    let cfg = format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{base}/s.db"
worktree_root = "{base}/work"
repo_path = "{base}/repo"
system_prompt_file = "{base}/p.md"
display_timezone = "UTC"
[cache]
worktree_pool = {pool}
[gc]
{gc}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
        base = base.display(),
    );
    let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
    let parsed = crate::config::Config::from_raw(raw).unwrap();
    let shared = Shared::from_config(base.join("c.toml"), parsed).unwrap();
    Rig {
        dir,
        shared,
        repo,
        root,
    }
}

fn old(days: i64) -> String {
    crate::rfc3339::millis(Timestamp::now() - SignedDuration::from_hours(24 * days))
}

impl Rig {
    /// A per-task worktree and its task row, at `status`.
    fn task_tree(&self, key: &str, status: &str) -> PathBuf {
        let wt = worktree::ensure_worktree(&self.repo, &self.root, key, "atr", "main").unwrap();
        git(&wt, &["config", "user.email", "atr@example.test"]);
        git(&wt, &["config", "user.name", "atr"]);
        self.task_row(key, &wt, status);
        wt
    }

    fn task_row(&self, key: &str, wt: &Path, status: &str) {
        let db = &self.shared.db;
        db.upsert_task(key, &self.repo.display().to_string(), None)
            .unwrap();
        db.set_worktree(key, &wt.display().to_string()).unwrap();
        db.set_status(key, status).unwrap();
    }

    /// A pool slot checked out for `key`, and the task row at `status`.
    fn slot(&self, n: u32, key: &str, status: &str) -> PathBuf {
        let wt = worktree::acquire_pool_worktree(
            &self.repo, &self.root, "claude", n, key, "atr", "main", true, false,
        )
        .unwrap();
        self.task_row(key, &wt, status);
        wt
    }

    /// Make a tree and its task look unused for `days`.
    fn age(&self, key: &str, wt: &Path, days: i64) {
        self.shared
            .db
            .set_timestamps(key, &old(days), &old(days))
            .unwrap();
        let when =
            std::time::SystemTime::now() - std::time::Duration::from_secs(days as u64 * 86400);
        let admin = pool::admin_dir(wt).expect("linked worktree");
        for p in [
            wt.to_path_buf(),
            wt.join(".atr"),
            admin.join("HEAD"),
            admin.join("logs").join("HEAD"),
        ] {
            if let Ok(f) = std::fs::File::open(&p) {
                f.set_modified(when).unwrap();
            }
        }
    }

    fn commit(&self, wt: &Path, file: &str) {
        std::fs::write(wt.join(file), "work\n").unwrap();
        git(wt, &["add", file]);
        git(wt, &["commit", "-qm", "work"]);
    }

    fn push(&self, wt: &Path) {
        git(wt, &["push", "-q", "-u", "origin", "HEAD"]);
    }

    fn task(&self, key: &str) -> crate::db::Task {
        self.shared.db.get_task(key).unwrap().unwrap()
    }

    fn gc(&self, dry_run: bool) -> GcReport {
        run(&self.shared, dry_run, false, None, None, None).unwrap()
    }
}

// ---- task end ----------------------------------------------------------

/// The one case that removes: at rest, clean, every commit pushed.
#[test]
fn clean_delivered_tree_is_removed_when_the_task_ends() {
    let r = rig("", false);
    let wt = r.task_tree("demo-1", "waiting");
    r.commit(&wt, "feature.txt");
    r.push(&wt);
    let head = git_out(&wt, &["rev-parse", "HEAD"]);

    let outcome = on_task_end(&r.shared, "demo-1");
    assert_eq!(outcome, Outcome::Removed { dest: wt.clone() });
    assert!(!wt.exists(), "the tree is gone");
    assert_eq!(r.task("demo-1").worktree, None, "the row forgets the path");
    assert_eq!(r.task("demo-1").status, "waiting", "the task is untouched");
    // Nothing is lost: the work is on the remote and on the local branch.
    assert_eq!(git_out(&r.repo, &["rev-parse", "atr/demo-1"]), head);
    assert_eq!(
        git_out(&r.repo, &["rev-parse", "refs/remotes/origin/atr/demo-1"]),
        head
    );
}

/// A task that changed nothing has nothing to deliver.
#[test]
fn tree_of_a_task_that_changed_nothing_is_removed_for_every_resting_status() {
    let r = rig("", false);
    for (key, status) in [
        ("ok-1", "waiting"),
        ("ok-2", "done"),
        ("ok-3", "failed"),
        ("ok-4", "cancelled"),
    ] {
        let wt = r.task_tree(key, status);
        assert_eq!(
            on_task_end(&r.shared, key),
            Outcome::Removed { dest: wt.clone() },
            "{status}"
        );
        assert!(!wt.exists(), "{status}");
    }
}

#[test]
fn dirty_tree_survives_the_task_end() {
    let r = rig("", false);
    for (key, status) in [("dirty-1", "waiting"), ("dirty-2", "failed")] {
        let wt = r.task_tree(key, status);
        std::fs::write(wt.join("notes.txt"), "half done\n").unwrap();
        std::fs::write(wt.join("README.md"), "edited\n").unwrap();
        let outcome = on_task_end(&r.shared, key);
        assert!(
            matches!(&outcome, Outcome::Kept { why, .. } if why == "2 uncommitted files"),
            "{outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("notes.txt")).unwrap(),
            "half done\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md")).unwrap(),
            "edited\n"
        );
        assert_eq!(
            r.task(key).worktree.as_deref(),
            Some(wt.to_str().unwrap()),
            "the row still names the tree"
        );
    }
    // The gc run keeps them too, and says why.
    let report = r.gc(false);
    assert!(report.ended.is_empty(), "{report:?}");
    assert_eq!(report.ended_kept.len(), 2, "{report:?}");
    assert!(report.text(false).contains("2 uncommitted files"));
}

/// Committed but never pushed: the commits are only on the task's own branch.
#[test]
fn undelivered_task_keeps_its_tree() {
    let r = rig("", false);
    let wt = r.task_tree("undel-1", "waiting");
    r.commit(&wt, "feature.txt");
    let outcome = on_task_end(&r.shared, "undel-1");
    assert!(
        matches!(&outcome, Outcome::Kept { why, .. } if why == "1 unpushed commit"),
        "{outcome:?}"
    );
    assert!(wt.join("feature.txt").exists());

    // Pushed, then one more local commit: still undelivered.
    r.push(&wt);
    r.commit(&wt, "more.txt");
    assert!(matches!(
        on_task_end(&r.shared, "undel-1"),
        Outcome::Kept { .. }
    ));
    assert!(wt.exists());
    assert!(r.gc(false).ended.is_empty());
    assert!(wt.exists(), "a gc run keeps it as well");

    // Delivered at last: now it goes.
    r.push(&wt);
    assert_eq!(
        on_task_end(&r.shared, "undel-1"),
        Outcome::Removed { dest: wt.clone() }
    );
}

/// `needs_attention` and `held` keep the tree whatever is in it, even a
/// clean tree whose work is all pushed.
#[test]
fn needs_attention_and_held_tasks_keep_their_trees() {
    let r = rig("", false);
    for (key, status) in [("na-1", "needs_attention"), ("hold-1", "held")] {
        let wt = r.task_tree(key, status);
        r.commit(&wt, "feature.txt");
        r.push(&wt);
        let outcome = on_task_end(&r.shared, key);
        assert!(
            matches!(&outcome, Outcome::Kept { why, .. } if why.starts_with(status)),
            "{outcome:?}"
        );
        assert!(wt.join("feature.txt").exists(), "{status}");
    }
    let dirty = r.task_tree("na-2", "needs_attention");
    std::fs::write(dirty.join("notes.txt"), "look at me\n").unwrap();
    assert!(matches!(
        on_task_end(&r.shared, "na-2"),
        Outcome::Kept { .. }
    ));
    let report = r.gc(false);
    assert!(
        report.ended.is_empty() && report.worktrees.is_empty(),
        "{report:?}"
    );
    for key in ["na-1", "hold-1", "na-2"] {
        assert!(Path::new(r.task(key).worktree.as_deref().unwrap()).exists());
    }
}

/// A task that is not over: queued, running, or at rest with a follow-up
/// already waiting.
#[test]
fn a_task_that_is_not_over_keeps_its_tree() {
    let r = rig("", false);
    for (key, status) in [("q-1", "queued"), ("run-1", "running")] {
        let wt = r.task_tree(key, status);
        assert_eq!(on_task_end(&r.shared, key), Outcome::Nothing, "{status}");
        assert!(wt.exists());
    }
    let wt = r.task_tree("follow-1", "waiting");
    r.shared
        .db
        .enqueue_message("follow-1", "one more thing", "cli")
        .unwrap();
    r.shared.db.set_status("follow-1", "waiting").unwrap();
    assert_eq!(on_task_end(&r.shared, "follow-1"), Outcome::Nothing);
    assert!(wt.exists());

    let wt = r.task_tree("open-1", "waiting");
    let _run = r.shared.db.start_run("open-1", "claude", "m").unwrap();
    r.shared.db.set_status("open-1", "waiting").unwrap();
    assert_eq!(on_task_end(&r.shared, "open-1"), Outcome::Nothing);
    assert!(wt.exists());
}

/// Only a linked worktree named after the task, under `worktree_root`, is
/// ever judged. A repo checkout or a folder workspace is never removed.
#[test]
fn only_a_per_task_worktree_is_ever_removed() {
    let r = rig("", false);
    let db = &r.shared.db;
    // A folder workspace: the task works in the repo itself.
    r.task_row("dir-1", &r.repo, "waiting");
    assert_eq!(on_task_end(&r.shared, "dir-1"), Outcome::Nothing);
    assert!(r.repo.join("README.md").exists());

    // A clone that sits inside worktree_root under the task's name.
    let clone = r.root.join("repo").join("clone-1");
    std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
    git(
        &r.root,
        &[
            "clone",
            "-q",
            &r.repo.to_string_lossy(),
            &clone.to_string_lossy(),
        ],
    );
    r.task_row("clone-1", &clone, "waiting");
    assert_eq!(on_task_end(&r.shared, "clone-1"), Outcome::Nothing);
    assert!(clone.join("README.md").exists());

    // Another task's tree: the row points at a tree that is not its own.
    let other = r.task_tree("owner-1", "running");
    r.task_row("visitor-1", &other, "waiting");
    assert_eq!(on_task_end(&r.shared, "visitor-1"), Outcome::Nothing);
    assert!(other.exists());

    // A tree outside worktree_root.
    let outside = worktree::ensure_worktree(
        &r.repo,
        &r.dir.path().join("elsewhere"),
        "out-1",
        "atr",
        "main",
    )
    .unwrap();
    r.task_row("out-1", &outside, "waiting");
    assert_eq!(on_task_end(&r.shared, "out-1"), Outcome::Nothing);
    assert!(outside.exists());

    // A shadow task's tree waits for shadow_min_age.
    let shadow = r.task_tree("sh-1", "waiting");
    db.mark_shadow("sh-1").unwrap();
    assert!(matches!(
        on_task_end(&r.shared, "sh-1"),
        Outcome::Kept { .. }
    ));
    assert!(shadow.exists());

    // A compare arm is compare's to clean up.
    let arm = r.task_tree("cmp-1-a", "waiting");
    db.set_task_role("cmp-1-a", crate::compare::ARM_ROLE)
        .unwrap();
    assert_eq!(on_task_end(&r.shared, "cmp-1-a"), Outcome::Nothing);
    assert!(arm.exists());
}

#[test]
fn on_task_end_off_keeps_every_tree() {
    let r = rig("on_task_end = \"off\"", false);
    let wt = r.task_tree("off-1", "waiting");
    assert_eq!(on_task_end(&r.shared, "off-1"), Outcome::Nothing);
    assert!(wt.exists());
    let report = r.gc(false);
    assert!(report.ended_how.is_empty());
    assert!(!report.text(false).contains("finished tasks"));
    assert!(wt.exists(), "young: worktree_retention still applies");
}

/// `on_task_end = "save"`: a failed task's leftovers are saved under
/// `refs/atr/leftover/<task>-<ts>` first. A finished task that has not
/// delivered, and `needs_attention`, still keep their trees.
#[test]
fn save_mode_saves_the_leftovers_of_a_failed_task_before_removing_its_tree() {
    let r = rig("on_task_end = \"save\"", false);
    let wt = r.task_tree("fail-1", "failed");
    r.commit(&wt, "committed.txt");
    let head = git_out(&wt, &["rev-parse", "HEAD"]);
    std::fs::write(wt.join("draft.txt"), "draft\n").unwrap();
    std::fs::write(wt.join("README.md"), "edited\n").unwrap();

    let Outcome::Saved { dest, leftover } = on_task_end(&r.shared, "fail-1") else {
        panic!("expected the leftovers to be saved");
    };
    assert_eq!(dest, wt);
    assert!(!wt.exists());
    assert!(
        leftover.starts_with("refs/atr/leftover/fail-1-"),
        "{leftover}"
    );
    let show = |path: &str| git_out(&r.repo, &["show", &format!("{leftover}:{path}")]);
    assert_eq!(show("draft.txt"), "draft");
    assert_eq!(show("README.md"), "edited");
    assert_eq!(show("committed.txt"), "work");
    assert_eq!(
        git_out(&r.repo, &["rev-parse", &format!("{leftover}^")]),
        head,
        "the snapshot sits on the task's last commit"
    );

    // Clean, but its commit was never pushed: the ref is the commit.
    let wt = r.task_tree("fail-2", "cancelled");
    r.commit(&wt, "only-local.txt");
    let head = git_out(&wt, &["rev-parse", "HEAD"]);
    let Outcome::Saved { leftover, .. } = on_task_end(&r.shared, "fail-2") else {
        panic!("expected the commit to be saved");
    };
    assert_eq!(git_out(&r.repo, &["rev-parse", &leftover]), head);
    assert!(!wt.exists());

    // Never for work that may still be delivered or needs a person.
    for (key, status) in [("wait-1", "waiting"), ("na-1", "needs_attention")] {
        let wt = r.task_tree(key, status);
        std::fs::write(wt.join("draft.txt"), "draft\n").unwrap();
        assert!(
            matches!(on_task_end(&r.shared, key), Outcome::Kept { .. }),
            "{status}"
        );
        assert!(wt.join("draft.txt").exists(), "{status}");
    }
}

/// Untracked tool caches (`.boost/`) are not work (#212), so they do not
/// keep a tree. A file git ignores does not either.
#[test]
fn tool_caches_and_ignored_build_output_do_not_keep_a_tree() {
    let r = rig("", false);
    let wt = r.task_tree("cache-1", "waiting");
    std::fs::create_dir_all(wt.join(".boost")).unwrap();
    std::fs::write(wt.join(".boost/index.json"), "{}\n").unwrap();
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    std::fs::write(wt.join("target/debug/app"), "binary\n").unwrap();
    assert_eq!(
        on_task_end(&r.shared, "cache-1"),
        Outcome::Removed { dest: wt.clone() }
    );
    assert!(!wt.exists());
}

/// A dry run lists and removes nothing; the gc run removes a finished
/// task's clean tree whatever its age.
#[test]
fn gc_run_removes_finished_clean_trees_and_a_dry_run_only_lists_them() {
    let r = rig("", false);
    let clean = r.task_tree("clean-1", "waiting");
    let dirty = r.task_tree("dirty-1", "waiting");
    std::fs::write(dirty.join("notes.txt"), "x\n").unwrap();

    let dry = r.gc(true);
    let text = dry.text(true);
    assert!(
        text.contains("[gc] on_task_end=delivered would delete worktrees of finished tasks: 1"),
        "{text}"
    );
    assert!(
        text.contains(&format!("  worktree\t{}", clean.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("  keep\t{}\t1 uncommitted file", dirty.display())),
        "{text}"
    );
    assert!(clean.exists(), "a dry run removes nothing");
    assert!(!dry.nothing_removed());

    let real = r.gc(false);
    assert_eq!(real.ended, vec![clean.display().to_string()]);
    assert!(!clean.exists());
    assert!(dirty.join("notes.txt").exists());

    let again = r.gc(false);
    assert!(again.nothing_removed(), "{again:?}");
    assert_eq!(again.kept_summary(), "1 worktree, 0 pool slots");
}

/// The once-a-minute pass finds a task that came to rest without a run
/// ending (a cancel, the task timeout), and only a recent one.
#[test]
fn sweep_removes_the_tree_of_a_task_that_ended_lately() {
    let r = rig("", false);
    let recent = r.task_tree("recent-1", "failed");
    let earlier = r.task_tree("earlier-1", "failed");
    r.shared.db.set_finished_at("earlier-1", &old(2)).unwrap();
    let dirty = r.task_tree("dirty-1", "failed");
    std::fs::write(dirty.join("notes.txt"), "x\n").unwrap();

    task_end::sweep_recent(&r.shared, task_end::RECENT);
    assert!(!recent.exists());
    assert!(earlier.exists(), "left to the daily run");
    assert!(dirty.exists());
}

/// `atr cancel` ends a task: a clean tree goes, a dirty one stays.
#[test]
fn cancel_removes_a_clean_tree_and_keeps_a_dirty_one() {
    let r = rig("", false);
    let clean = r.task_tree("c-1", "queued");
    let dirty = r.task_tree("c-2", "queued");
    std::fs::write(dirty.join("notes.txt"), "x\n").unwrap();
    r.shared.cancel("c-1", false).unwrap();
    r.shared.cancel("c-2", false).unwrap();
    assert!(!clean.exists());
    assert!(dirty.join("notes.txt").exists());
}

// ---- pool slots --------------------------------------------------------

/// A finished task with undelivered work holds its slot (#183). gc never
/// touches it, however long it has been idle, and never its build output.
#[test]
fn held_pool_slot_survives_gc() {
    let r = rig("", true);
    let slot = r.slot(0, "held-1", "waiting");
    git(&slot, &["config", "user.email", "atr@example.test"]);
    git(&slot, &["config", "user.name", "atr"]);
    r.commit(&slot, "feature.txt");
    std::fs::create_dir_all(slot.join("target")).unwrap();
    std::fs::write(slot.join("target/app"), "binary\n").unwrap();
    r.age("held-1", &slot, 60);

    for dry in [true, false] {
        let report = r.gc(dry);
        assert!(report.pool_removed.is_empty(), "{report:?}");
        assert!(report.pool_cleaned.is_empty(), "{report:?}");
        let (path, why) = &report.pool_kept[0];
        assert_eq!(Path::new(path), slot);
        assert!(
            why.starts_with("held by held-1") && why.contains("1 unpushed commit"),
            "{why}"
        );
    }
    assert!(slot.join("feature.txt").exists());
    assert!(slot.join("target/app").exists());

    // Uncommitted work holds it just the same.
    let slot2 = r.slot(1, "held-2", "needs_attention");
    std::fs::write(slot2.join("notes.txt"), "look\n").unwrap();
    r.age("held-2", &slot2, 60);
    let report = r.gc(false);
    assert!(report.pool_removed.is_empty(), "{report:?}");
    assert!(slot2.join("notes.txt").exists());
}

#[test]
fn idle_clean_slot_is_removed_and_one_used_lately_stays() {
    let r = rig("", true);
    let idle = r.slot(0, "old-1", "waiting");
    r.age("old-1", &idle, 8);
    let lately = r.slot(1, "new-1", "waiting");
    r.age("new-1", &lately, 6);

    let dry = r.gc(true);
    assert_eq!(dry.pool_removed, vec![idle.display().to_string()]);
    assert!(idle.exists(), "a dry run removes nothing");
    assert!(dry
        .text(true)
        .contains("[gc] pool_idle_days=7 would delete idle pool slots: 1"));

    let report = r.gc(false);
    assert_eq!(report.pool_removed, vec![idle.display().to_string()]);
    assert_eq!(report.pool_recent, 1);
    assert!(!idle.exists());
    assert!(lately.exists());
    // The next task that needs the slot gets it back.
    let again = r.slot(0, "next-1", "running");
    assert_eq!(again, idle);
    assert!(again.join("README.md").exists());
}

/// A slot a task is queued, running or `needs_attention` on is in use,
/// whatever the clock says. A slot this state db does not know is not ours.
#[test]
fn slot_in_use_and_unknown_slot_survive() {
    let r = rig("", true);
    let mut slots = Vec::new();
    for (n, (key, status)) in [
        ("q-1", "queued"),
        ("run-1", "running"),
        ("na-1", "needs_attention"),
        ("hold-1", "held"),
    ]
    .into_iter()
    .enumerate()
    {
        let slot = r.slot(n as u32, key, status);
        r.age(key, &slot, 60);
        slots.push(slot);
    }
    // A slot directory with no task row and no slot row.
    let unknown = r.slot(7, "gone-1", "waiting");
    r.age("gone-1", &unknown, 60);
    r.shared.db.delete_task("gone-1").unwrap();

    let report = r.gc(false);
    assert!(report.pool_removed.is_empty(), "{report:?}");
    for slot in slots.iter().chain([&unknown]) {
        assert!(slot.join("README.md").exists(), "{}", slot.display());
    }
    let why = |slot: &Path| {
        report
            .pool_kept
            .iter()
            .find(|(p, _)| Path::new(p) == slot)
            .map(|(_, why)| why.clone())
            .unwrap_or_default()
    };
    assert_eq!(why(&slots[0]), "q-1 is queued");
    assert_eq!(why(&slots[2]), "na-1 is needs_attention");
    assert_eq!(why(&unknown), "not known to this state db");
}

/// An idle slot that is not clean keeps every file that is work. Only
/// what git ignores under a `pool_clean` directory goes.
#[test]
fn idle_dirty_slot_keeps_its_work_and_loses_only_ignored_build_output() {
    let r = rig("", true);
    let slot = r.slot(0, "fail-1", "failed");
    std::fs::write(slot.join("notes.txt"), "half done\n").unwrap();
    std::fs::write(slot.join("README.md"), "edited\n").unwrap();
    std::fs::create_dir_all(slot.join("target/debug")).unwrap();
    std::fs::write(slot.join("target/debug/app"), vec![7u8; 64 * 1024]).unwrap();
    // A tracked file under target/ is work, not build output.
    std::fs::write(slot.join("target/keep.txt"), "tracked\n").unwrap();
    git(&slot, &["add", "-f", "target/keep.txt"]);
    r.age("fail-1", &slot, 30);

    let dry = r.gc(true);
    assert!(dry.pool_removed.is_empty(), "{dry:?}");
    assert_eq!(dry.pool_cleaned.len(), 1, "{dry:?}");
    assert!(slot.join("target/debug/app").exists(), "dry run");

    let report = r.gc(false);
    assert!(report.pool_removed.is_empty(), "{report:?}");
    assert_eq!(report.pool_cleaned.len(), 1, "{report:?}");
    assert!(
        report.pool_cleaned[0].starts_with(&slot.join("target").display().to_string()),
        "{report:?}"
    );
    assert!(!slot.join("target/debug").exists(), "build output is gone");
    assert_eq!(
        std::fs::read_to_string(slot.join("target/keep.txt")).unwrap(),
        "tracked\n"
    );
    assert_eq!(
        std::fs::read_to_string(slot.join("notes.txt")).unwrap(),
        "half done\n"
    );
    assert_eq!(
        std::fs::read_to_string(slot.join("README.md")).unwrap(),
        "edited\n"
    );
    assert!(report
        .pool_kept
        .iter()
        .any(|(_, why)| why.starts_with("not clean:")));
}

/// Commits on a detached HEAD that no ref has would be lost with the tree.
#[test]
fn idle_slot_with_commits_on_no_branch_survives() {
    let r = rig("", true);
    let slot = r.slot(0, "det-1", "failed");
    git(&slot, &["config", "user.email", "atr@example.test"]);
    git(&slot, &["config", "user.name", "atr"]);
    git(&slot, &["checkout", "-q", "--detach"]);
    r.commit(&slot, "orphan.txt");
    r.age("det-1", &slot, 30);
    let report = r.gc(false);
    assert!(report.pool_removed.is_empty(), "{report:?}");
    assert!(slot.join("orphan.txt").exists());
    assert!(
        report.pool_kept[0].1.contains("1 commit on no branch"),
        "{report:?}"
    );
}

#[test]
fn pool_idle_days_zero_never_removes_a_slot() {
    let r = rig("pool_idle_days = 0", true);
    let slot = r.slot(0, "old-1", "waiting");
    r.age("old-1", &slot, 400);
    let report = r.gc(false);
    assert!(report.pool_removed.is_empty(), "{report:?}");
    assert!(slot.exists());
}

// ---- disk threshold ----------------------------------------------------

/// Below `min_free_gb` gc runs at once, without `daily`, and takes the
/// build output of every free slot. Held slots and work stay.
#[test]
fn low_disk_runs_gc_at_once_and_cleans_build_output_of_free_slots() {
    let r = rig("daily = \"\"\nmin_free_gb = 10", true);
    let free = r.slot(0, "done-1", "waiting");
    std::fs::create_dir_all(free.join("target")).unwrap();
    std::fs::write(free.join("target/app"), "binary\n").unwrap();
    let held = r.slot(1, "held-1", "waiting");
    std::fs::write(held.join("notes.txt"), "work\n").unwrap();
    std::fs::create_dir_all(held.join("target")).unwrap();
    std::fs::write(held.join("target/app"), "binary\n").unwrap();

    let now = Timestamp::now();
    let plenty = Some(50 * 1024);
    assert!(!maybe_low_disk(&r.shared, plenty, now), "enough space");
    assert!(!maybe_low_disk(&r.shared, None, now), "unknown is not low");
    assert!(free.join("target/app").exists());

    let low = Some(3 * 1024);
    assert!(maybe_low_disk(&r.shared, low, now));
    assert!(!free.join("target").exists(), "build output is gone");
    assert!(
        free.join("README.md").exists(),
        "used lately: the slot stays"
    );
    assert!(
        held.join("target/app").exists(),
        "a held slot is not touched"
    );
    assert!(held.join("notes.txt").exists());

    // Still low a minute later: not again within the hour.
    assert!(!maybe_low_disk(
        &r.shared,
        low,
        now + SignedDuration::from_mins(1)
    ));
    assert!(maybe_low_disk(
        &r.shared,
        low,
        now + SignedDuration::from_mins(61)
    ));
}

#[test]
fn min_free_gb_zero_is_off() {
    let r = rig("", true);
    assert!(!maybe_low_disk(&r.shared, Some(1), Timestamp::now()));
}

/// The report of a manual run says when the disk is low.
#[test]
fn report_names_the_low_disk_rule() {
    let r = rig("min_free_gb = 10", true);
    let opts = Opts {
        dry_run: true,
        free_mb: Some(2048),
        ..Opts::default()
    };
    let text = run_opts(&r.shared, &opts).unwrap().text(true);
    assert!(
        text.contains("free space 2.0 GB is below [gc] min_free_gb=10"),
        "{text}"
    );
}

// ---- daily run ---------------------------------------------------------

fn capture_info(f: impl FnOnce()) -> String {
    use std::io::Write;
    use tracing_subscriber::fmt::MakeWriter;

    #[derive(Clone)]
    struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }
    let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Buf(buf.clone()))
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .with_target(false)
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let bytes = buf.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// The daily run is on by default, runs once a day, and a run that removes
/// nothing still leaves a line that says so and what was kept.
#[test]
fn daily_run_is_on_by_default_and_logs_a_line_when_nothing_is_removed() {
    let r = rig("daily = \"00:00\"", false);
    let dirty = r.task_tree("dirty-1", "waiting");
    std::fs::write(dirty.join("notes.txt"), "x\n").unwrap();

    let logs = capture_info(|| maybe_daily(&r.shared));
    assert!(
        logs.contains(
            "gc daily: nothing to remove (kept 1 worktree, 0 pool slots; `atr gc --dry-run` lists them)"
        ),
        "{logs}"
    );
    assert!(dirty.exists());
    let again = capture_info(|| maybe_daily(&r.shared));
    assert!(!again.contains("gc daily"), "once a day: {again}");

    // Something to remove: the line is the report.
    let r = rig("daily = \"00:00\"", false);
    let clean = r.task_tree("clean-1", "waiting");
    let logs = capture_info(|| maybe_daily(&r.shared));
    assert!(
        logs.contains("gc daily: gc") && logs.contains("worktrees of finished tasks: 1"),
        "{logs}"
    );
    assert!(!clean.exists());
}

#[test]
fn daily_defaults_to_three_and_an_empty_value_turns_it_off() {
    let parse = |gc: &str| {
        let r = rig(gc, true);
        let cfg = r.shared.config.read().unwrap().clone();
        cfg.gc
    };
    let default = parse("");
    assert_eq!(default.daily_time(), Some((3, 0)), "absent key");
    assert!(!default.daily_off());
    assert_eq!(default.on_task_end, crate::config::TaskEndGc::Delivered);
    assert_eq!(default.pool_idle_days, 7);
    assert_eq!(default.pool_clean, vec!["target".to_string()]);
    assert!(default.pool_git_gc);
    assert_eq!(default.min_free_gb, 0, "the disk threshold is opt-in");
    assert_eq!(default.warn_size_gb, 20);

    for off in ["daily = \"\"", "daily = \"off\"", "daily = \" OFF \""] {
        let gc = parse(off);
        assert!(gc.daily_off(), "{off}");
        assert_eq!(gc.daily_time(), None, "{off}");
    }
    let typo = parse("daily = \"3am\"");
    assert!(!typo.daily_off());
    assert_eq!(typo.daily_time(), None, "a typo runs nothing");
    assert_eq!(parse("daily = \"25:00\"").daily_time(), None);
    assert_eq!(parse("daily = \"04:30\"").daily_time(), Some((4, 30)));

    // With `daily` off nothing runs by itself.
    let r = rig("daily = \"\"", false);
    let clean = r.task_tree("clean-1", "waiting");
    r.shared.db.set_finished_at("clean-1", &old(2)).unwrap();
    let logs = capture_info(|| tick(&r.shared));
    assert!(!logs.contains("gc daily"), "{logs}");
    assert!(clean.exists());
}

#[test]
fn bad_on_task_end_is_a_config_error_and_bad_pool_clean_entries_are_dropped() {
    let raw: crate::config::RawConfig = toml::from_str(
        r#"
[gc]
on_task_end = "always"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
    )
    .unwrap();
    let err = crate::config::Config::from_raw(raw).unwrap_err();
    assert!(
        format!("{err:#}").contains("[gc] on_task_end must be delivered, save or off"),
        "{err:#}"
    );

    let r = rig(
        "pool_clean = [\"target/\", \"../up\", \"/abs\", \"build/out\"]",
        true,
    );
    let cfg = r.shared.config.read().unwrap().clone();
    assert_eq!(cfg.gc.pool_clean, vec!["target", "build/out"]);
}

/// A hub-only process owns no worktree: it never looks at one.
#[test]
fn hub_only_process_leaves_worktrees_alone() {
    let r = rig("", false);
    let wt = r.task_tree("demo-1", "waiting");
    r.shared.role.set(crate::app::Role::Hub).unwrap();
    assert_eq!(on_task_end(&r.shared, "demo-1"), Outcome::Nothing);
    let report = r.gc(false);
    assert!(report.ended_how.is_empty() && report.pool_how.is_empty());
    assert!(wt.exists());
}

// ---- disk usage --------------------------------------------------------

#[test]
fn usage_counts_slots_task_trees_and_leftovers() {
    let r = rig("on_task_end = \"save\"", true);
    let slot = r.slot(0, "slot-1", "waiting");
    std::fs::write(slot.join("big.bin"), vec![1u8; 256 * 1024]).unwrap();
    let live = r.task_tree("live-1", "running");
    std::fs::write(live.join("big.bin"), vec![1u8; 128 * 1024]).unwrap();
    let done = r.task_tree("done-1", "waiting");
    std::fs::write(done.join("notes.txt"), "x\n").unwrap();
    // One saved leftover ref.
    let failed = r.task_tree("fail-1", "failed");
    std::fs::write(failed.join("draft.txt"), "x\n").unwrap();
    assert!(matches!(
        on_task_end(&r.shared, "fail-1"),
        Outcome::Saved { .. }
    ));

    let cfg = r.shared.config.read().unwrap().clone();
    let u = disk::measure(&cfg, &r.shared.db, disk::MEASURE_BUDGET);
    assert_eq!((u.pool_slots, u.task_trees), (1, 2), "{u:?}");
    assert_eq!(u.leftover_trees, 1, "done-1 is finished: {u:?}");
    assert_eq!(u.leftover_refs, 1, "{u:?}");
    assert!(u.pool_bytes >= 256 * 1024, "{u:?}");
    assert!(u.task_bytes >= 128 * 1024, "{u:?}");
    assert_eq!(u.total_bytes, u.pool_bytes + u.task_bytes);
    assert!(!u.partial);

    // The stored measure is what `usage` hands back within a day.
    disk::store(&r.shared.db, &u);
    std::fs::write(live.join("more.bin"), vec![1u8; 512 * 1024]).unwrap();
    assert_eq!(disk::usage(&cfg, &r.shared.db), u);
    let mut stale = u.clone();
    stale.at = old(2);
    disk::store(&r.shared.db, &stale);
    assert!(disk::usage(&cfg, &r.shared.db).task_bytes > u.task_bytes);
    // A gc run changes the disk: the stored measure is dropped.
    assert!(disk::load(&r.shared.db).is_some());
    r.gc(false);
    assert_eq!(disk::load(&r.shared.db), None);
    r.gc(true);
    assert_eq!(disk::load(&r.shared.db), None, "a dry run stores nothing");

    assert_eq!(disk::human(900 * 1024 * 1024), "900 MB");
    assert_eq!(disk::human(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");
    let none = disk::dir_bytes(&live, std::time::Duration::ZERO);
    assert!(none.partial, "no time means a partial count");
}

/// #296: the `worktree_retention` rule keeps the clean tree of a `held` or
/// `needs_attention` task however old, in the real run as in the dry run.
#[test]
fn worktree_retention_keeps_held_and_needs_attention_trees() {
    let r = rig("", false);
    let mut kept = Vec::new();
    for (key, status) in [("na-old", "needs_attention"), ("hold-old", "held")] {
        let wt = r.task_tree(key, status);
        r.commit(&wt, "feature.txt");
        r.push(&wt);
        r.age(key, &wt, 60);
        kept.push(wt);
    }
    let gone = r.task_tree("done-old", "done");
    r.age("done-old", &gone, 60);

    for dry_run in [true, false] {
        let report = r.gc(dry_run);
        let all = format!("{:?} {:?}", report.worktrees, report.ended);
        for wt in &kept {
            assert!(!all.contains(&wt.display().to_string()), "{report:?}");
        }
    }
    for wt in &kept {
        assert!(wt.join("feature.txt").exists());
    }
    assert!(!gone.exists(), "a finished old tree is still removed");
}

#[test]
fn gc_expires_old_broken_quarantines_and_doctor_reports_remaining() {
    let r = rig("", true);
    let broken_dir = r.root.join("repo/.atr/broken");
    std::fs::create_dir_all(&broken_dir).unwrap();
    let now = Timestamp::now().as_second();
    // Expired (> 14 days old) and recent (1 hour old) broken quarantine dirs.
    let expired = broken_dir.join(format!("claude-0.broken-{}", now - 30 * 86_400));
    let recent = broken_dir.join(format!("claude-1.broken-{}", now - 3_600));
    std::fs::create_dir_all(&expired).unwrap();
    std::fs::write(expired.join("old.txt"), vec![1u8; 64 * 1024]).unwrap();
    std::fs::create_dir_all(&recent).unwrap();
    std::fs::write(recent.join("fresh.txt"), vec![2u8; 64 * 1024]).unwrap();

    // A live task tree whose key happens to look like `<name>.broken-1` (plus a
    // `_none` scratch dir with the same pattern) must NEVER be touched by gc or
    // miscounted by doctor as a broken quarantine.
    let live_tricky = r.task_tree("x.broken-1", "running");
    std::fs::write(live_tricky.join("wip.txt"), "live work\n").unwrap();
    let none_tricky = r.root.join("_none/fix.broken-1");
    std::fs::create_dir_all(&none_tricky).unwrap();
    std::fs::write(none_tricky.join("note.txt"), "scratch\n").unwrap();

    // Disk measure counts `.atr/broken/` in total_bytes without inflating pool_slots/pool_bytes.
    let cfg = r.shared.config.read().unwrap().clone();
    let usage = disk::measure(&cfg, &r.shared.db, disk::MEASURE_BUDGET);
    assert_eq!(
        usage.pool_slots, 0,
        "quarantines must not inflate pool_slots"
    );
    assert_eq!(
        usage.pool_bytes, 0,
        "quarantines must not inflate pool_bytes"
    );
    assert!(
        usage.total_bytes >= 128 * 1024,
        "quarantines still count toward total_bytes: {usage:?}"
    );

    // Doctor reports only the 2 real quarantines (never x.broken-1 or _none/fix.broken-1).
    let mut checks = Vec::new();
    crate::doctor::broken_worktrees_check(&mut checks, &cfg);
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].name, "broken worktrees");
    assert!(checks[0].detail.contains("2 quarantined broken worktrees"));
    assert!(!checks[0].detail.contains("x.broken-1"));

    // Dry-run lists only the expired quarantine and deletes nothing.
    let dry = r.gc(true);
    assert!(
        dry.worktrees.contains(&expired.display().to_string()),
        "{:?}",
        dry.worktrees
    );
    assert!(!dry.worktrees.contains(&recent.display().to_string()));
    assert!(!dry.worktrees.contains(&live_tricky.display().to_string()));
    assert!(!dry.worktrees.contains(&none_tricky.display().to_string()));
    assert!(expired.exists() && recent.exists() && live_tricky.exists() && none_tricky.exists());

    // Real gc removes only the expired quarantine; recent quarantine and live
    // `x.broken-1` / `_none/fix.broken-1` trees survive untouched.
    let real = r.gc(false);
    assert!(real.worktrees.contains(&expired.display().to_string()));
    assert!(!expired.exists(), "expired quarantine should be removed");
    assert!(recent.exists(), "recent quarantine should be kept");
    assert!(
        live_tricky.join("wip.txt").exists(),
        "live task tree x.broken-1 must survive gc"
    );
    assert!(
        none_tricky.join("note.txt").exists(),
        "_none/fix.broken-1 must survive gc"
    );

    // Doctor now reports only the 1 remaining quarantine.
    let mut after = Vec::new();
    crate::doctor::broken_worktrees_check(&mut after, &cfg);
    assert_eq!(after.len(), 1);
    assert!(after[0].detail.contains("1 quarantined broken worktree "));

    // `worktree_retention = 0` treats quarantines as already expired (matching task-tree gc).
    r.shared.config.write().unwrap().gc.worktree_retention = std::time::Duration::ZERO;
    let zero = r.gc(false);
    assert!(
        zero.worktrees.contains(&recent.display().to_string()),
        "{:?}",
        zero.worktrees
    );
    assert!(
        !recent.exists(),
        "0s retention must expire recent quarantine"
    );
}

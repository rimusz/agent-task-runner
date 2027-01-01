//! Credit carry-over for app proof lanes (#504).
//!
//! A full iOS pass can take most of an hour. When a lane stalls or fails
//! half way, a retry used to run every flow again. With
//! `[proof.repo.<name>] carry_over = true` the agent appends one line per
//! flow run to `$ATR_PROOF_CREDIT_FILE` while it works (`PASS full
//! customer.smoke`, `FAIL loop2 provider.smoke`, `LOOPS 5 7`). When the run
//! ends, whatever its outcome, atr merges those lines into a credit record
//! for the repo and lane, kept in the state db with the head commit and the
//! Dev Client build it ran on.
//!
//! The next run of that lane (a resume, a retry, or a new task for the same
//! head) is told which flow runs already passed and runs only the rest. The
//! credit counts only on the same head commit and the same Dev Client build
//! (`crate::proof_preflight::build`): either one changed and the record is
//! dropped. A lane whose verdict is `PASS` drops it too: there is nothing
//! left to retry. The task that used carried credit shows it on `/status`
//! (`tasks[].proof_credit`, also added to `verdict_line`).

use crate::proof_scope::LoopRule;
use crate::util::ResultLogExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The file the agent appends to, in the task's runtime files folder.
pub const FILE_NAME: &str = "proof-credit.txt";
/// The env var that names [`FILE_NAME`] for the agent.
pub const ENV: &str = "ATR_PROOF_CREDIT_FILE";
/// `meta` prefix of a repo and lane's credit record.
const META: &str = "proof_credit:";
/// `meta` prefix of what a task carried over (removed with the task).
const USED: &str = "proof_credit_used:";
/// Per task: its noted progress is about another commit ([`mark_stale`]).
const STALE: &str = "proof_credit_stale:";

/// What passed on one head and Dev Client build.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Credit {
    pub head: String,
    pub build: String,
    /// The task and run that last added to it.
    pub task: String,
    pub run: i64,
    /// `full:<flow>` / `loop<N>:<flow>`, sorted.
    pub passed: Vec<String>,
    /// The loop count chosen for this head, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loops: Option<u32>,
}

/// What a task carried over from an earlier run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Used {
    pub from_task: String,
    pub from_run: i64,
    pub count: usize,
    /// The loop count fixed for this head, when the record had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loops: Option<u32>,
}

impl Used {
    /// `3 flow runs carried over from run 41 (app-repo-12-ios)`.
    pub fn note(&self) -> String {
        let what = if self.count == 1 {
            "flow run"
        } else {
            "flow runs"
        };
        format!(
            "{} {what} carried over from run {} ({})",
            self.count, self.from_run, self.from_task
        )
    }
}

/// The agent's lines, last word per flow run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    pub passed: BTreeSet<String>,
    pub failed: BTreeSet<String>,
    /// `LOOPS <n>`.
    pub loops: Option<u32>,
    /// `LOOPS <n> <minutes>`.
    pub loop_minutes: Option<f64>,
}

/// Parse the credit file. Lines: `PASS <phase> <flow>`, `FAIL <phase>
/// <flow>` (also `<phase>:<flow>`), phase `full` or `loop<N>`, and `LOOPS
/// <n> [<minutes>]`. Words in any case; a flow outside `suite` and any other
/// line are ignored. A later line for the same flow run wins.
pub fn parse_progress(text: &str, suite: &[String]) -> Progress {
    let mut p = Progress::default();
    for line in text.lines() {
        let words: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ':')
            .filter(|w| !w.is_empty())
            .collect();
        let Some(head) = words.first() else {
            continue;
        };
        if head.eq_ignore_ascii_case("loops") {
            if let Some(n) = words.get(1).and_then(|w| w.parse::<u32>().ok()) {
                if n > 0 {
                    p.loops = Some(n);
                    p.loop_minutes = words
                        .get(2)
                        .and_then(|w| w.trim_end_matches("min").parse::<f64>().ok())
                        .filter(|m| m.is_finite() && *m >= 0.0);
                }
            }
            continue;
        }
        let pass = if head.eq_ignore_ascii_case("pass") || head.eq_ignore_ascii_case("passed") {
            true
        } else if head.eq_ignore_ascii_case("fail") || head.eq_ignore_ascii_case("failed") {
            false
        } else {
            continue;
        };
        let (Some(phase), Some(flow)) = (words.get(1).and_then(|w| phase(w)), words.get(2)) else {
            continue;
        };
        let Some(flow) = suite.iter().find(|s| s.eq_ignore_ascii_case(flow)) else {
            continue;
        };
        let id = format!("{phase}:{flow}");
        if pass {
            p.failed.remove(&id);
            p.passed.insert(id);
        } else {
            p.passed.remove(&id);
            p.failed.insert(id);
        }
    }
    p
}

/// `full` or `loop<N>` (N >= 1), lower case.
fn phase(word: &str) -> Option<String> {
    let w = word.to_ascii_lowercase();
    if w == "full" {
        return Some(w);
    }
    let n: u32 = w.strip_prefix("loop")?.parse().ok()?;
    (n > 0).then(|| format!("loop{n}"))
}

/// Whether a stored record may be carried over to a run on `head` with
/// Dev Client `build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Validity {
    Valid,
    /// Nothing stored.
    None,
    /// The head commit is not the record's: drop the record.
    HeadChanged,
    /// The Dev Client build is not the record's: drop the record.
    BuildChanged,
    /// atr cannot tell (no head or no build now): carry nothing, keep the
    /// record.
    Unknown,
}

pub fn check(record: Option<&Credit>, head: &str, build: Option<&str>) -> Validity {
    let Some(r) = record else {
        return Validity::None;
    };
    let Some(build) = build.filter(|b| !b.is_empty()) else {
        return Validity::Unknown;
    };
    if head.is_empty() {
        return Validity::Unknown;
    }
    if r.head != head {
        return Validity::HeadChanged;
    }
    if r.build != build {
        return Validity::BuildChanged;
    }
    Validity::Valid
}

/// The record after a run: what was carried, plus what passed in this run,
/// minus what failed in it. The loop count is the carried one, else the
/// count the agent chose when the rule allows it, else the rule's count for
/// the loop minutes it measured. `None` when nothing is left to keep.
pub fn merge(
    carried: Option<&Credit>,
    progress: &Progress,
    rule: LoopRule,
    head: &str,
    build: &str,
    task: &str,
    run: i64,
) -> Option<Credit> {
    let mut passed: BTreeSet<String> = carried
        .map(|c| c.passed.iter().cloned().collect())
        .unwrap_or_default();
    passed.extend(progress.passed.iter().cloned());
    for f in &progress.failed {
        passed.remove(f);
    }
    let loops = carried.and_then(|c| c.loops).or_else(|| {
        progress
            .loops
            .filter(|n| rule.allows(*n))
            .or_else(|| progress.loop_minutes.map(|m| rule.count_for(m)))
    });
    if passed.is_empty() && loops.is_none() {
        return None;
    }
    Some(Credit {
        head: head.to_string(),
        build: build.to_string(),
        task: task.to_string(),
        run,
        passed: passed.into_iter().collect(),
        loops,
    })
}

/// The `## Proof credit` block: how to report progress, and what is carried
/// over when anything is.
pub fn prompt_block(file: &Path, carried: Option<&Credit>) -> String {
    let mut out = format!(
        "## Proof credit\n\
         After each flow run, append one line to ${ENV} ({}): `PASS <phase> <flow>` or `FAIL <phase> <flow>`, \
         phase `full` or `loop1`, `loop2`, …. When you decide the loop count, append `LOOPS <N> <M>` \
         (M = minutes one loop takes). A retry of this lane on the same head and Dev Client build skips what passed.\n",
        file.display()
    );
    if let Some(c) = carried.filter(|c| !c.passed.is_empty() || c.loops.is_some()) {
        let short: String = c.head.chars().take(12).collect();
        if !c.passed.is_empty() {
            out.push_str(&format!(
                "Carried over from run {} ({}) on head {short} and Dev Client build {}: these flow runs already passed \
                 and keep their credit. Do not run them again and count them as passed: {}.\n\
                 Run only the other flow runs of each phase. Put \"{} flow runs carried over from run {}\" in your VERDICT line.\n",
                c.run,
                c.task,
                c.build,
                c.passed.join(", "),
                c.passed.len(),
                c.run,
            ));
        }
        if let Some(n) = c.loops {
            out.push_str(&format!(
                "The loop count for this head is {n} (decided in run {}).\n",
                c.run
            ));
        }
    }
    out
}

/// The state db key of a repo and lane's record.
pub fn record_key(repo_id: &str, lane: &str) -> String {
    format!("{META}{}:{lane}", repo_id.to_ascii_lowercase())
}

pub fn used_key(task: &str) -> String {
    format!("{USED}{task}")
}

/// The meta key of [`mark_stale`].
pub fn stale_key(task: &str) -> String {
    format!("{STALE}{task}")
}

pub fn load(db: &crate::db::Db, key: &str) -> Option<Credit> {
    db.meta_get(key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
}

fn store(db: &crate::db::Db, key: &str, credit: Option<&Credit>) {
    let res = match credit {
        Some(c) => match serde_json::to_string(c) {
            Ok(json) => db.meta_set(key, &json),
            Err(_) => return,
        },
        None => db.meta_delete(key),
    };
    if let Err(e) = res {
        tracing::warn!("proof credit {key}: {e:#}");
    }
}

/// Drop a repo and lane's record: its next run runs every flow again.
pub fn drop_record(db: &crate::db::Db, record_key: &str) {
    store(db, record_key, None);
}

/// What `task` carried over, for `/status`.
pub fn used(db: &crate::db::Db, task: &str) -> Option<Used> {
    db.meta_get(&used_key(task))
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
}

/// `line` with the carry-over note added, unless the line names it already.
pub fn verdict_line_with(line: &str, used: Option<&Used>) -> String {
    match used {
        Some(u) if u.count > 0 && !line.to_ascii_lowercase().contains("carried over") => {
            format!("{line} ({})", u.note())
        }
        _ => line.to_string(),
    }
}

/// One run's carry-over state, from [`begin`] to [`finish`].
#[derive(Debug, Clone)]
pub struct RunCredit {
    pub record_key: String,
    pub head: String,
    pub build: String,
    pub file: PathBuf,
    pub suite: Vec<String>,
    pub rule: LoopRule,
    /// The valid record at the start of the run.
    pub carried: Option<Credit>,
}

impl RunCredit {
    /// The loop count fixed by the carried record.
    pub fn fixed_loops(&self) -> Option<u32> {
        self.carried.as_ref().and_then(|c| c.loops)
    }
}

/// What [`begin`] needs about the task.
pub struct BeginIn<'a> {
    pub task_key: &'a str,
    /// The GitHub slug or the repo name: the record is per repo and lane.
    pub repo_id: &'a str,
    pub lane: &'a str,
    pub head: Option<&'a str>,
    pub build: Option<&'a str>,
    pub files_dir: &'a Path,
    pub suite: Vec<String>,
    pub rule: LoopRule,
    /// A turn that resumes the same session: keep the file as it is.
    pub resume: bool,
}

/// Note that what `task` noted as passed is about another commit than its
/// next run starts at (#659). The note is in the state db and is set before
/// the tree is moved, so a run that stops between the two, or one whose
/// [`forget_progress`] fails, still has it on the next try.
pub fn mark_stale(db: &crate::db::Db, task: &str) -> anyhow::Result<()> {
    db.meta_set(&stale_key(task), "1")
}

/// True until [`forget_progress`] has dropped what [`mark_stale`] named. A
/// state db that does not answer counts as stale: forgetting once too often
/// only runs a flow again.
pub fn is_stale(db: &crate::db::Db, task: &str) -> bool {
    !matches!(db.meta_get(&stale_key(task)), Ok(None))
}

/// Drop what `task_key` noted as passed so far: the credit file in
/// `files_dir` and what the task says it carried over. For a proof lane
/// whose next run starts at another commit than its last (#659): [`begin`]
/// keeps both on a resumed session, and they are about the commit the tree
/// was at. The stored record of the repo and lane is checked against the
/// head by [`begin`] itself.
///
/// The file is left empty, never missing: a reset of the tree removes it,
/// a resumed [`begin`] does not make one, and the runner names the file for
/// the agent only when it is there. An error means the old lines may still
/// be there: the caller does not start the run, and [`is_stale`] stays true
/// for the next try.
pub fn forget_progress(db: &crate::db::Db, task_key: &str, files_dir: &Path) -> anyhow::Result<()> {
    use anyhow::Context;
    let file = files_dir.join(FILE_NAME);
    std::fs::create_dir_all(files_dir)
        .with_context(|| format!("create {}", files_dir.display()))?;
    // A new file, not a write into the old one: a file that cannot be
    // written can often still be replaced.
    let _ = std::fs::remove_file(&file);
    std::fs::write(&file, "").with_context(|| format!("empty {}", file.display()))?;
    let left = std::fs::metadata(&file)
        .with_context(|| format!("read {}", file.display()))?
        .len();
    anyhow::ensure!(left == 0, "{} is not empty", file.display());
    db.meta_delete(&used_key(task_key))?;
    db.meta_delete(&stale_key(task_key))
}

/// Before a carry-over lane's run: check the stored record, drop it when the
/// head or the build changed, note what this task carries over, and start
/// the credit file (kept on a resumed turn). `None` when atr cannot tell
/// the head or the build: the run then carries nothing and records nothing.
pub fn begin(db: &crate::db::Db, input: BeginIn<'_>) -> Option<RunCredit> {
    let key = input.task_key;
    let file = input.files_dir.join(FILE_NAME);
    if !input.resume {
        let _ = std::fs::remove_file(&file);
        db.meta_delete(&used_key(key)).or_log("db.meta_delete");
    }
    let (Some(head), Some(build)) = (
        input.head.filter(|h| !h.is_empty()),
        input.build.filter(|b| !b.is_empty()),
    ) else {
        tracing::info!(
            task = %key,
            "proof credit: off for this run (head or Dev Client build unknown)"
        );
        return None;
    };
    let record_key = record_key(input.repo_id, input.lane);
    let stored = load(db, &record_key);
    let carried = match check(stored.as_ref(), head, Some(build)) {
        Validity::Valid => stored,
        Validity::HeadChanged | Validity::BuildChanged => {
            tracing::info!(
                task = %key,
                "proof credit dropped: the head commit or the Dev Client build changed"
            );
            store(db, &record_key, None);
            None
        }
        Validity::None | Validity::Unknown => None,
    };
    if !input.resume {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).or_log("proof_credit.create_dir");
        }
        std::fs::write(&file, "").or_log("proof_credit.reset_file");
        if let Some(c) = carried
            .as_ref()
            .filter(|c| !c.passed.is_empty() || c.loops.is_some())
        {
            let u = Used {
                from_task: c.task.clone(),
                from_run: c.run,
                count: c.passed.len(),
                loops: c.loops,
            };
            tracing::info!(task = %key, "proof credit: {}", u.note());
            if let Ok(json) = serde_json::to_string(&u) {
                db.meta_set(&used_key(key), &json).or_log("db.meta_set");
            }
        }
    }
    Some(RunCredit {
        record_key,
        head: head.to_string(),
        build: build.to_string(),
        file,
        suite: input.suite,
        rule: input.rule,
        carried,
    })
}

/// After the run, whatever its outcome: merge the credit file into the
/// record. A build that is not the one the run started on (or that cannot
/// be read now) adds nothing; one that changed drops the record. A `PASS`
/// verdict drops it: the lane is proven.
pub fn finish(
    db: &crate::db::Db,
    rc: &RunCredit,
    task_key: &str,
    run_id: i64,
    build_now: Option<&str>,
    passed_verdict: bool,
) {
    if passed_verdict {
        store(db, &rc.record_key, None);
        return;
    }
    match build_now {
        Some(b) if b == rc.build => {}
        Some(_) => {
            tracing::info!(
                task = %task_key,
                "proof credit dropped: the Dev Client build changed during the run"
            );
            store(db, &rc.record_key, None);
            return;
        }
        None => {
            tracing::info!(
                task = %task_key,
                "proof credit: Dev Client build unreadable after the run, nothing added"
            );
            return;
        }
    }
    let text = std::fs::read_to_string(&rc.file).unwrap_or_default();
    let progress = parse_progress(&text, &rc.suite);
    // Only the record still stored for this head and build. The copy from
    // `begin` is not written back: a source edit can drop the record after
    // this run loaded it, and this finish must not put that copy back (#701).
    let current = load(db, &rc.record_key)
        .filter(|c| check(Some(c), &rc.head, Some(&rc.build)) == Validity::Valid);
    let merged = merge(
        current.as_ref(),
        &progress,
        rc.rule,
        &rc.head,
        &rc.build,
        task_key,
        run_id,
    );
    store(db, &rc.record_key, merged.as_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suite() -> Vec<String> {
        ["customer.smoke", "provider.smoke", "customer.account"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }

    fn rule() -> LoopRule {
        LoopRule {
            fast: 5,
            slow: 3,
            minutes: 10,
        }
    }

    fn rec(head: &str, build: &str, passed: &[&str]) -> Credit {
        Credit {
            head: head.into(),
            build: build.into(),
            task: "app-repo-12-ios".into(),
            run: 41,
            passed: passed.iter().map(|s| s.to_string()).collect(),
            loops: None,
        }
    }

    #[test]
    fn progress_lines_last_word_wins_and_unknown_lines_are_ignored() {
        let text = "PASS full customer.smoke\n\
                    fail full Provider.Smoke\n\
                    PASS full provider.smoke\n\
                    PASS loop1 customer.smoke\n\
                    FAIL loop2:customer.smoke\n\
                    PASS loop0 customer.smoke\n\
                    PASS full nope.flow\n\
                    some prose\n\
                    LOOPS 3 14.5\n";
        let p = parse_progress(text, &suite());
        assert_eq!(
            p.passed.iter().cloned().collect::<Vec<_>>(),
            vec![
                "full:customer.smoke",
                "full:provider.smoke",
                "loop1:customer.smoke"
            ]
        );
        assert_eq!(
            p.failed.iter().cloned().collect::<Vec<_>>(),
            vec!["loop2:customer.smoke"]
        );
        assert_eq!(p.loops, Some(3));
        assert_eq!(p.loop_minutes, Some(14.5));
    }

    #[test]
    fn credit_is_valid_only_on_the_same_head_and_build() {
        let r = rec("abc", "ios-1", &["full:customer.smoke"]);
        assert_eq!(check(None, "abc", Some("ios-1")), Validity::None);
        assert_eq!(check(Some(&r), "abc", Some("ios-1")), Validity::Valid);
        assert_eq!(check(Some(&r), "def", Some("ios-1")), Validity::HeadChanged);
        assert_eq!(
            check(Some(&r), "abc", Some("ios-2")),
            Validity::BuildChanged
        );
        assert_eq!(check(Some(&r), "abc", None), Validity::Unknown);
        assert_eq!(check(Some(&r), "", Some("ios-1")), Validity::Unknown);
    }

    #[test]
    fn merge_keeps_passes_reruns_failures_and_fixes_the_loop_count() {
        let carried = Credit {
            loops: None,
            ..rec(
                "abc",
                "ios-1",
                &["full:customer.smoke", "loop1:provider.smoke"],
            )
        };
        let p = parse_progress(
            "FAIL loop1 provider.smoke\nPASS full customer.account\nLOOPS 4 6\n",
            &suite(),
        );
        let m = merge(
            Some(&carried),
            &p,
            rule(),
            "abc",
            "ios-1",
            "app-repo-12-ios-r2",
            52,
        )
        .unwrap();
        assert_eq!(
            m.passed,
            vec!["full:customer.account", "full:customer.smoke"]
        );
        // 4 is no count the rule gives: the measured minutes decide (6 <= 10).
        assert_eq!(m.loops, Some(5));
        assert_eq!((m.task.as_str(), m.run), ("app-repo-12-ios-r2", 52));
        // A carried count stays.
        let carried = Credit {
            loops: Some(3),
            ..carried
        };
        let p = parse_progress("LOOPS 5 2\n", &suite());
        let m = merge(Some(&carried), &p, rule(), "abc", "ios-1", "k", 1).unwrap();
        assert_eq!(m.loops, Some(3));
        // Nothing passed and no count: nothing to keep.
        let p = parse_progress("FAIL full customer.smoke\n", &suite());
        assert!(merge(None, &p, rule(), "abc", "ios-1", "k", 1).is_none());
        // A slow loop with no count named.
        let p = parse_progress("LOOPS x\nPASS full customer.smoke\n", &suite());
        let p = Progress {
            loop_minutes: Some(25.0),
            ..p
        };
        assert_eq!(
            merge(None, &p, rule(), "abc", "ios-1", "k", 1)
                .unwrap()
                .loops,
            Some(3)
        );
    }

    #[test]
    fn begin_and_finish_carry_over_and_invalidate() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("state.db")).unwrap();
        let files = dir.path().join("files");
        fn input<'a>(key: &'a str, head: &'a str, build: &'a str, files: &'a Path) -> BeginIn<'a> {
            BeginIn {
                task_key: key,
                repo_id: "example/app-repo",
                lane: "ios",
                head: Some(head),
                build: Some(build),
                files_dir: files,
                suite: suite(),
                rule: rule(),
                resume: false,
            }
        }
        // First run: two flows pass, then the run stalls.
        let rc = begin(&db, input("t1", "abc", "ios-1", &files)).unwrap();
        assert!(rc.carried.is_none());
        assert_eq!(std::fs::read_to_string(&rc.file).unwrap(), "");
        std::fs::write(
            &rc.file,
            "PASS full customer.smoke\nPASS full provider.smoke\nFAIL full customer.account\n",
        )
        .unwrap();
        finish(&db, &rc, "t1", 41, Some("ios-1"), false);
        let stored = load(&db, &record_key("example/app-repo", "ios")).unwrap();
        assert_eq!(stored.passed.len(), 2);

        // A new task on the same head and build carries both over.
        let rc = begin(&db, input("t2", "abc", "ios-1", &files)).unwrap();
        assert_eq!(rc.carried.as_ref().unwrap().passed.len(), 2);
        let u = used(&db, "t2").unwrap();
        assert_eq!(u.note(), "2 flow runs carried over from run 41 (t1)");
        let block = prompt_block(&rc.file, rc.carried.as_ref());
        assert!(
            block.contains("full:customer.smoke, full:provider.smoke"),
            "{block}"
        );
        assert!(
            block.contains("2 flow runs carried over from run 41"),
            "{block}"
        );
        assert_eq!(
            verdict_line_with("VERDICT: PASS 5/5", Some(&u)),
            "VERDICT: PASS 5/5 (2 flow runs carried over from run 41 (t1))"
        );
        assert_eq!(
            verdict_line_with("VERDICT: PASS (2 flow runs carried over)", Some(&u)),
            "VERDICT: PASS (2 flow runs carried over)"
        );

        // The build changes during that run: the record is dropped.
        finish(&db, &rc, "t2", 52, Some("ios-2"), false);
        assert!(load(&db, &record_key("example/app-repo", "ios")).is_none());

        // Build it up again, then a new head drops it at the start.
        let rc = begin(&db, input("t3", "abc", "ios-2", &files)).unwrap();
        std::fs::write(&rc.file, "PASS full customer.smoke\n").unwrap();
        finish(&db, &rc, "t3", 60, Some("ios-2"), false);
        assert!(load(&db, &record_key("example/app-repo", "ios")).is_some());
        let rc = begin(&db, input("t4", "def", "ios-2", &files)).unwrap();
        assert!(rc.carried.is_none());
        assert!(used(&db, "t4").is_none());
        assert!(load(&db, &record_key("example/app-repo", "ios")).is_none());

        // A PASS verdict drops it as well.
        std::fs::write(&rc.file, "PASS full customer.smoke\n").unwrap();
        finish(&db, &rc, "t4", 61, Some("ios-2"), false);
        assert!(load(&db, &record_key("example/app-repo", "ios")).is_some());
        finish(&db, &rc, "t4", 62, Some("ios-2"), true);
        assert!(load(&db, &record_key("example/app-repo", "ios")).is_none());

        // No build known: no credit for that run.
        assert!(begin(
            &db,
            BeginIn {
                build: None,
                ..input("t5", "def", "ios-2", &files)
            }
        )
        .is_none());
    }

    /// #701: a source edit drops the shared record after another run has
    /// already copied it. That run's finish must not write the copy back.
    #[test]
    fn a_dropped_record_is_not_restored_from_the_copy_a_run_carried() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("state.db")).unwrap();
        let files = dir.path().join("files");
        fn input<'a>(key: &'a str, files: &'a Path) -> BeginIn<'a> {
            BeginIn {
                task_key: key,
                repo_id: "example/app-repo",
                lane: "ios",
                head: Some("abc"),
                build: Some("ios-1"),
                files_dir: files,
                suite: suite(),
                rule: rule(),
                resume: false,
            }
        }
        let rc = begin(&db, input("t1", &files)).unwrap();
        std::fs::write(
            &rc.file,
            "PASS full customer.smoke\nPASS full provider.smoke\n",
        )
        .unwrap();
        finish(&db, &rc, "t1", 41, Some("ios-1"), false);

        let rc = begin(&db, input("t2", &files)).unwrap();
        assert_eq!(rc.carried.as_ref().unwrap().passed.len(), 2);
        drop_record(&db, &record_key("example/app-repo", "ios"));
        std::fs::write(&rc.file, "PASS full customer.account\n").unwrap();
        finish(&db, &rc, "t2", 52, Some("ios-1"), false);
        let stored = load(&db, &record_key("example/app-repo", "ios")).unwrap();
        assert_eq!(stored.passed, vec!["full:customer.account"]);
    }

    /// #659: the lane's next run starts at a new head, on a resumed
    /// session. What it noted on the old head is not credit for the new one.
    #[test]
    fn progress_noted_on_another_head_is_forgotten_before_a_resumed_turn() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("state.db")).unwrap();
        let files = dir.path().join("files");
        let mk = |head: &'static str, resume| BeginIn {
            task_key: "t1",
            repo_id: "app-repo",
            lane: "android",
            head: Some(head),
            build: Some("android-1"),
            files_dir: &files,
            suite: suite(),
            rule: rule(),
            resume,
        };
        // A stalled run on the old head: the line is in the file only.
        let rc = begin(&db, mk("abc", false)).unwrap();
        std::fs::write(&rc.file, "PASS full customer.smoke\n").unwrap();
        db.meta_set(&used_key("t1"), "{}").unwrap();
        assert!(!is_stale(&db, "t1"));

        mark_stale(&db, "t1").unwrap();
        assert!(is_stale(&db, "t1"));
        forget_progress(&db, "t1", &files).unwrap();
        assert_eq!(std::fs::read_to_string(&rc.file).unwrap(), "");
        assert_eq!(db.meta_get(&used_key("t1")).unwrap(), None);
        assert!(!is_stale(&db, "t1"), "forgotten: nothing left to do");

        // The order of a real run: the reset of the tree removed the file,
        // then the progress is forgotten, then the resumed turn begins. The
        // file must be there, empty, or the agent is never told its name.
        std::fs::write(&rc.file, "PASS full customer.smoke\n").unwrap();
        std::fs::remove_file(&rc.file).unwrap();
        forget_progress(&db, "t1", &files).unwrap();
        let rc = begin(&db, mk("def", true)).unwrap();
        assert!(rc.file.is_file(), "the resumed turn has a credit file");
        assert_eq!(std::fs::read_to_string(&rc.file).unwrap(), "");

        // The resumed turn on the new head records only what ran on it.
        std::fs::write(&rc.file, "PASS full provider.smoke\n").unwrap();
        finish(&db, &rc, "t1", 2, Some("android-1"), false);
        let stored = load(&db, &record_key("app-repo", "android")).unwrap();
        assert_eq!(stored.passed, vec!["full:provider.smoke"]);

        // A files folder that is not there yet is made.
        let fresh = dir.path().join("fresh");
        forget_progress(&db, "t1", &fresh).unwrap();
        assert_eq!(std::fs::read_to_string(fresh.join(FILE_NAME)).unwrap(), "");
    }

    /// #659 review: progress that cannot be dropped is an error, and the
    /// task stays marked until it can.
    #[test]
    fn progress_that_cannot_be_forgotten_is_an_error_and_stays_marked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("state.db")).unwrap();
        let files = dir.path().join("files");
        std::fs::create_dir_all(&files).unwrap();
        let file = files.join(FILE_NAME);
        std::fs::write(&file, "PASS full customer.smoke\n").unwrap();
        db.meta_set(&used_key("t1"), "{}").unwrap();
        mark_stale(&db, "t1").unwrap();
        let mode = |path: &Path, m: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(m)).unwrap();
        };
        // A read-only file in a read-only folder: it can be neither
        // replaced nor written.
        mode(&file, 0o444);
        mode(&files, 0o555);
        if std::fs::write(files.join("probe"), "").is_ok() {
            // Root writes anywhere: the case cannot be made here.
            mode(&files, 0o755);
            return;
        }
        let err = forget_progress(&db, "t1", &files).unwrap_err();
        assert!(format!("{err:#}").contains(FILE_NAME), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "PASS full customer.smoke\n"
        );
        assert!(is_stale(&db, "t1"), "still to do on the next try");
        assert!(db.meta_get(&used_key("t1")).unwrap().is_some());

        // The next try, with the folder writable again.
        mode(&files, 0o755);
        forget_progress(&db, "t1", &files).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
        assert!(!is_stale(&db, "t1"));
    }

    #[test]
    fn a_resumed_turn_keeps_the_file_and_merges_into_the_record() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&dir.path().join("state.db")).unwrap();
        let files = dir.path().join("files");
        let mk = |resume| BeginIn {
            task_key: "t1",
            repo_id: "app-repo",
            lane: "android",
            head: Some("abc"),
            build: Some("android-1"),
            files_dir: &files,
            suite: suite(),
            rule: rule(),
            resume,
        };
        let rc = begin(&db, mk(false)).unwrap();
        std::fs::write(&rc.file, "PASS full customer.smoke\n").unwrap();
        finish(&db, &rc, "t1", 1, Some("android-1"), false);
        let rc = begin(&db, mk(true)).unwrap();
        // The file is not truncated on a resume.
        assert_eq!(
            std::fs::read_to_string(&rc.file).unwrap(),
            "PASS full customer.smoke\n"
        );
        std::fs::write(
            &rc.file,
            "PASS full customer.smoke\nPASS full provider.smoke\n",
        )
        .unwrap();
        finish(&db, &rc, "t1", 2, Some("android-1"), false);
        let stored = load(&db, &record_key("app-repo", "android")).unwrap();
        assert_eq!(
            stored.passed,
            vec!["full:customer.smoke", "full:provider.smoke"]
        );
        // Build unreadable after a run: nothing is added, the record stays.
        std::fs::write(&rc.file, "PASS full customer.account\n").unwrap();
        finish(&db, &rc, "t1", 3, None, false);
        assert_eq!(
            load(&db, &record_key("app-repo", "android"))
                .unwrap()
                .passed
                .len(),
            2
        );
    }
}

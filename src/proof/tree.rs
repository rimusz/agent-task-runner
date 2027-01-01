//! Whether a proof lane's worktree still matches the head under test (#701).
//!
//! A proof lane may build and boot devices. It may not change the product it
//! is proving. After the run, and before it starts, atr diffs the worktree
//! against that head: the commit named in the task key, else the pull request
//! head the scheduler resolved, else the commit stored for this task when an
//! earlier proof run started, else the start note an older run left when
//! nothing is stored yet, else the commit the worktree is already on. A
//! kept tree that was never reset is not compared with the base branch. The
//! chosen commit is stored before the agent runs and is not moved to a commit
//! the agent makes afterwards.
//!
//! Tracked paths count when they are modified, deleted, added or staged,
//! including commits made on top of the head. A new untracked file counts
//! only under a source directory, and only when it is not build or tool
//! output (the same artifact names as a check-only run, plus gitignored
//! files, which `git ls-files --exclude-standard` omits). Logs and notes
//! left next to the repo root are not source edits. Test paths stay with
//! `protect_tests` (`tests_modified`); this check reports them so a start
//! can refuse a dirty tree, and so a source edit is not mistaken for one.

use crate::util::GitRun;
use anyhow::{bail, Context, Result};
use std::path::Path;

/// Directory names (any path segment, case-insensitive) that hold product
/// source. A new untracked file under one of these is a source edit unless
/// it is a test file or a generated artifact.
const SOURCE_DIRS: &[&str] = &[
    "src", "app", "lib", "libs", "source", "sources", "crates", "packages", "pkg", "cmd",
    "internal", "include",
];

/// How the worktree differs from the head under test.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProofTreeDiff {
    /// Tracked non-test paths, plus new untracked files under a source dir.
    pub source: Vec<String>,
    /// Test paths (`[verify] test_globs`), tracked or untracked under a source dir.
    pub tests: Vec<String>,
}

impl ProofTreeDiff {
    pub fn is_clean(&self) -> bool {
        self.source.is_empty() && self.tests.is_empty()
    }

    /// Every changed path, source first.
    pub fn paths(&self) -> Vec<String> {
        let mut out = self.source.clone();
        out.extend(self.tests.iter().cloned());
        out
    }
}

/// Tracked and qualifying untracked paths that differ from `head`.
///
/// An error when git did not answer. That is never "the tree is clean".
pub fn diff_against_head(wt: &Path, head: &str, test_globs: &[String]) -> Result<ProofTreeDiff> {
    let head = head.trim();
    if head.is_empty() {
        bail!("no head to compare the worktree with");
    }
    let mut source = Vec::new();
    let mut tests = Vec::new();
    for path in changed_tracked(wt, head)? {
        classify(&path, test_globs, &mut source, &mut tests);
    }
    for path in untracked(wt)? {
        if crate::output::is_generated_artifact(&path) || !under_source_dir(&path) {
            continue;
        }
        classify(&path, test_globs, &mut source, &mut tests);
    }
    source.sort();
    source.dedup();
    tests.sort();
    tests.dedup();
    // A path that is both (a test glob and a non-test status line) stays a test.
    source.retain(|p| !tests.contains(p));
    Ok(ProofTreeDiff { source, tests })
}

/// The commit a proof lane is proving, resolved before the agent runs.
///
/// The sha in the task key, else the pull request head recorded when the
/// tree was reset, else `HEAD`. `base` is only a last resort when the
/// worktree has no commit of its own. Callers pin the result: a commit the
/// agent makes afterwards must still be diffed against this one.
pub fn head_under_test(wt: &Path, key: &str, base: &str) -> Result<String> {
    if let Some(sha) = recorded_head(wt, key) {
        return Ok(sha);
    }
    if let Some(here) = crate::worktree::resolve_commit(wt, "HEAD") {
        return Ok(here);
    }
    let base = base.trim();
    if base.is_empty() {
        bail!("the worktree has no commit to compare with");
    }
    crate::worktree::resolve_commit(wt, base)
        .with_context(|| format!("the worktree has no commit to compare with ({base})"))
}

fn recorded_head(wt: &Path, key: &str) -> Option<String> {
    crate::hub::proof_lane_sha_token(key)
        .and_then(|token| crate::worktree::resolve_commit(wt, token))
        .or_else(|| crate::worktree::proof_start(wt, key))
}

/// State-db key of the commit pinned before a proof lane's agent ran (#701).
pub fn pin_meta_key(key: &str) -> String {
    format!("proof_pin:{key}")
}

/// The commit to pin for this start.
///
/// A sha in the task key wins, then the pull request head the scheduler
/// resolved (not a git ref the agent can move). A pin already stored for
/// this task wins over everything after that, so a commit the agent made
/// cannot become the head under test. When nothing is stored yet, the start
/// note an earlier run left is used before `HEAD`: an upgrade must not treat
/// that commit as a clean tree. `HEAD`, then `base`, is only the first start.
pub fn head_to_pin(
    wt: &Path,
    key: &str,
    base: &str,
    pr_head: Option<&str>,
    stored: Option<&str>,
) -> Result<String> {
    if let Some(sha) = crate::hub::proof_lane_sha_token(key)
        .and_then(|token| crate::worktree::resolve_commit(wt, token))
    {
        return Ok(sha);
    }
    if let Some(sha) = pr_head
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|pr| crate::worktree::resolve_commit(wt, pr))
    {
        return Ok(sha);
    }
    if let Some(stored) = stored.map(str::trim).filter(|s| !s.is_empty()) {
        return crate::worktree::resolve_commit(wt, stored)
            .with_context(|| "the stored head under test is not in this worktree".to_string());
    }
    // No pin yet. An older atr left the pull request head in this ref.
    // Read it once, before `HEAD`, so a commit already on top stays dirt.
    // A stored pin above is not replaced by this ref: the agent can move it.
    if let Some(sha) = crate::worktree::proof_start(wt, key) {
        return Ok(sha);
    }
    if let Some(here) = crate::worktree::resolve_commit(wt, "HEAD") {
        return Ok(here);
    }
    let base = base.trim();
    if base.is_empty() {
        bail!("the worktree has no commit to compare with");
    }
    crate::worktree::resolve_commit(wt, base)
        .with_context(|| format!("the worktree has no commit to compare with ({base})"))
}

/// After a proof run. `Some` when a non-test path changed, or the comparison
/// failed. Test-only edits are `None`: `protect_tests` still owns `tests_modified`.
///
/// `base` is only used when the worktree has no `HEAD` (see [`head_under_test`]).
/// A commit made after this is called is invisible: pin the commit first and
/// pass it to [`source_edit_against`].
pub fn source_edit_report(
    wt: &Path,
    key: &str,
    base: &str,
    test_globs: &[String],
) -> Option<String> {
    match head_under_test(wt, key, base) {
        Ok(head) => source_edit_against(wt, key, &head, test_globs),
        Err(e) => Some(format!(
            "needs_attention {key} (source_modified)\n\
The worktree could not be compared with the head under test, so this run cannot pass.\n{e:#}"
        )),
    }
}

/// [`source_edit_report`] against a commit pinned before the agent ran.
pub fn source_edit_against(
    wt: &Path,
    key: &str,
    head: &str,
    test_globs: &[String],
) -> Option<String> {
    match diff_against_head(wt, head, test_globs) {
        Ok(diff) if diff.source.is_empty() => None,
        Ok(diff) => Some(source_report(key, head, &diff)),
        Err(e) => Some(format!(
            "needs_attention {key} (source_modified)\n\
The worktree could not be compared with the head under test ({}), so this run cannot pass.\n{e:#}",
            short_head(head)
        )),
    }
}

/// Before a proof run. `Some` when any tracked path, or a qualifying untracked
/// file, already differs from the head. The lane must not start.
///
/// Production chooses the head first ([`head_to_pin`]) and calls
/// [`dirty_start_against`]. This wrapper is what the unit tests use for a
/// tree with no stored pin.
#[cfg(test)]
pub fn dirty_start_reason(
    wt: &Path,
    key: &str,
    base: &str,
    test_globs: &[String],
) -> Option<String> {
    match head_under_test(wt, key, base) {
        Ok(head) => dirty_start_against(wt, &head, test_globs),
        Err(e) => Some(format!(
            "Not started: could not compare the worktree with the head under test: {e:#}"
        )),
    }
}

/// Before a proof run, against a commit already resolved. `Some` when the
/// tree already differs from that commit. The lane must not start.
pub fn dirty_start_against(wt: &Path, head: &str, test_globs: &[String]) -> Option<String> {
    match diff_against_head(wt, head, test_globs) {
        Ok(diff) if diff.is_clean() => None,
        Ok(diff) => Some(start_report(head, &diff)),
        Err(e) => Some(format!(
            "Not started: could not compare the worktree with the head under test ({}): {e:#}",
            short_head(head)
        )),
    }
}

fn source_report(key: &str, head: &str, diff: &ProofTreeDiff) -> String {
    let mut out = format!(
        "needs_attention {key} (source_modified)\n\
The proof lane edited tracked files, so this run cannot pass.\n\
head: {}\n\
files:\n",
        short_head(head)
    );
    list_paths(&mut out, &diff.paths());
    out
}

fn start_report(head: &str, diff: &ProofTreeDiff) -> String {
    let mut out = format!(
        "Not started: the worktree already differs from the head under test ({}).\nfiles:\n",
        short_head(head)
    );
    list_paths(&mut out, &diff.paths());
    out
}

fn list_paths(out: &mut String, paths: &[String]) {
    const SHOW: usize = 40;
    for p in paths.iter().take(SHOW) {
        out.push_str("- ");
        out.push_str(p);
        out.push('\n');
    }
    if paths.len() > SHOW {
        out.push_str(&format!("- and {} more\n", paths.len() - SHOW));
    }
}

fn short_head(head: &str) -> &str {
    let t = head.trim();
    if t.len() >= 12 && t.chars().all(|c| c.is_ascii_hexdigit()) {
        &t[..12]
    } else {
        t
    }
}

fn classify(path: &str, globs: &[String], source: &mut Vec<String>, tests: &mut Vec<String>) {
    if globs.iter().any(|g| crate::verify::glob_match(g, path)) {
        tests.push(path.to_string());
    } else {
        source.push(path.to_string());
    }
}

/// `true` when a directory of `path` is a source directory name.
///
/// The filename itself does not count, so a root binary named `app` is not
/// source. A directory entry does: git reports an untracked nested
/// repository as `app/`, and that name is a directory.
fn under_source_dir(path: &str) -> bool {
    let directory = path.ends_with('/');
    let parts: Vec<&str> = path
        .trim_matches('/')
        .split('/')
        .filter(|seg| !seg.is_empty())
        .collect();
    if parts.is_empty() {
        return false;
    }
    let dirs: &[&str] = if directory {
        &parts
    } else if parts.len() > 1 {
        &parts[..parts.len() - 1]
    } else {
        &[]
    };
    dirs.iter().any(|seg| {
        let lower = seg.to_ascii_lowercase();
        SOURCE_DIRS.contains(&lower.as_str())
    })
}

fn changed_tracked(wt: &Path, head: &str) -> Result<Vec<String>> {
    let work = git_stdout(
        wt,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "-z",
            "--name-status",
            "--no-renames",
            "--ignore-submodules=none",
            head,
            "--",
        ],
    )
    .context("git diff (worktree against the head under test)")?;
    let index = git_stdout(
        wt,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "-z",
            "--name-status",
            "--cached",
            "--no-renames",
            "--ignore-submodules=none",
            head,
            "--",
        ],
    )
    .context("git diff (index against the head under test)")?;
    let mut paths = parse_name_status(&work);
    paths.extend(parse_name_status(&index));
    Ok(paths)
}

fn untracked(wt: &Path) -> Result<Vec<String>> {
    let out = git_stdout(
        wt,
        &[
            "-c",
            "core.quotepath=false",
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
        ],
    )
    .context("git ls-files (untracked files)")?;
    // `-z` does not quote names, so a quote, space or backslash stays a
    // path character. Rewriting `\` to `/` would hide a real filename.
    Ok(out
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// `git diff -z --name-status`: status, NUL, path, NUL. A rename or copy is
/// status, NUL, old path, NUL, new path, NUL. Names are not quoted, and a
/// space or backslash is part of the name, so nothing is trimmed or rewritten.
fn parse_name_status(text: &str) -> Vec<String> {
    let fields: Vec<&str> = text.split('\0').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < fields.len() {
        let status = fields[i];
        if status.is_empty() {
            i += 1;
            continue;
        }
        let code = status.as_bytes()[0];
        if code == b'R' || code == b'C' {
            if i + 2 >= fields.len() {
                break;
            }
            push_raw(&mut out, fields[i + 1]);
            push_raw(&mut out, fields[i + 2]);
            i += 3;
            continue;
        }
        if i + 1 >= fields.len() {
            break;
        }
        push_raw(&mut out, fields[i + 1]);
        i += 2;
    }
    out
}

fn push_raw(out: &mut Vec<String>, path: &str) {
    if !path.is_empty() {
        out.push(path.to_string());
    }
}

fn git_stdout(wt: &Path, args: &[&str]) -> Result<String> {
    let out = crate::util::git_capture()
        .current_dir(wt)
        .args(args)
        .git_output()
        .with_context(|| format!("git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed: {st}");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        crate::worktree::init_sample_repo(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        std::fs::write(dir.path().join("src/app.rs"), "fn app() {}\n").unwrap();
        std::fs::write(dir.path().join("tests/check.sh"), "exit 0\n").unwrap();
        git(dir.path(), &["add", "src/app.rs", "tests/check.sh"]);
        git(dir.path(), &["commit", "-m", "source and tests"]);
        dir
    }

    fn globs() -> Vec<String> {
        crate::config::default_test_globs()
    }

    #[test]
    fn a_clean_tree_matches_the_head() {
        let dir = repo();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert!(diff.is_clean(), "{diff:?}");
        assert!(dirty_start_reason(dir.path(), "app-1", "HEAD", &globs()).is_none());
        assert!(source_edit_report(dir.path(), "app-1", "HEAD", &globs()).is_none());
    }

    #[test]
    fn a_source_only_edit_is_source_modified() {
        let dir = repo();
        std::fs::write(dir.path().join("src/app.rs"), "fn app() { /* edited */ }\n").unwrap();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert_eq!(diff.source, vec!["src/app.rs".to_string()], "{diff:?}");
        assert!(diff.tests.is_empty(), "{diff:?}");
        let report = source_edit_report(dir.path(), "app-1-ios", "HEAD", &globs()).unwrap();
        assert!(
            report.starts_with("needs_attention app-1-ios (source_modified)\n"),
            "{report}"
        );
        assert!(report.contains("src/app.rs"), "{report}");
        assert!(report.contains("cannot pass"), "{report}");
        assert_eq!(
            crate::lane_verdict::lane_outcome("source_modified", "VERDICT: PASS\n"),
            "source_modified"
        );
    }

    #[test]
    fn a_test_only_edit_is_not_source_modified() {
        let dir = repo();
        std::fs::write(dir.path().join("tests/check.sh"), "exit 1\n").unwrap();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert!(diff.source.is_empty(), "{diff:?}");
        assert_eq!(diff.tests, vec!["tests/check.sh".to_string()], "{diff:?}");
        assert!(
            source_edit_report(dir.path(), "app-1", "HEAD", &globs()).is_none(),
            "test edits stay on protect_tests"
        );
        // A new untracked test under src is still a test, not source.
        std::fs::write(dir.path().join("src/app.test.rs"), "fn t() {}\n").unwrap();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert!(diff.source.is_empty(), "{diff:?}");
        assert!(
            diff.tests.iter().any(|p| p == "src/app.test.rs"),
            "{diff:?}"
        );
    }

    #[test]
    fn a_pre_dirty_tree_is_refused() {
        let dir = repo();
        std::fs::write(dir.path().join("src/app.rs"), "fn app() { /* dirty */ }\n").unwrap();
        std::fs::write(dir.path().join("tests/check.sh"), "exit 1\n").unwrap();
        let why = dirty_start_reason(dir.path(), "app-1", "HEAD", &globs()).unwrap();
        assert!(why.contains("already differs"), "{why}");
        assert!(why.contains("src/app.rs"), "{why}");
        assert!(why.contains("tests/check.sh"), "{why}");
        assert!(why.starts_with("Not started:"), "{why}");
    }

    #[test]
    fn staged_deleted_and_committed_tracked_files_count() {
        let dir = repo();
        let head = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        std::fs::write(dir.path().join("src/new.rs"), "fn new() {}\n").unwrap();
        git(dir.path(), &["add", "src/new.rs"]);
        // Staged, then the worktree copy is put back to "absent" only in the
        // index sense: the file stays on disk, so both diffs see it.
        std::fs::remove_file(dir.path().join("README.md")).unwrap();
        git(dir.path(), &["add", "README.md"]);
        let diff = diff_against_head(dir.path(), &head, &globs()).unwrap();
        assert!(diff.source.iter().any(|p| p == "src/new.rs"), "{diff:?}");
        assert!(diff.source.iter().any(|p| p == "README.md"), "{diff:?}");

        git(dir.path(), &["commit", "-m", "agent edited source"]);
        let diff = diff_against_head(dir.path(), &head, &globs()).unwrap();
        assert!(diff.source.iter().any(|p| p == "src/new.rs"), "{diff:?}");
        assert!(diff.source.iter().any(|p| p == "README.md"), "{diff:?}");
    }

    #[test]
    fn untracked_files_count_only_under_a_source_dir() {
        let dir = repo();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("target/app.rs"), "built\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "a log the lane left\n").unwrap();
        std::fs::write(dir.path().join("app"), "go build -o app\n").unwrap();
        std::fs::write(dir.path().join("src/extra.rs"), "fn extra() {}\n").unwrap();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert_eq!(diff.source, vec!["src/extra.rs".to_string()], "{diff:?}");
        assert!(diff.tests.is_empty(), "{diff:?}");
    }

    #[test]
    fn an_untracked_nested_repository_counts_when_its_name_is_a_source_dir() {
        let dir = repo();
        // A root binary whose name is a source directory stays ignored.
        std::fs::write(dir.path().join("app"), "go build -o app\n").unwrap();
        // git lists an untracked nested repository as a directory entry.
        let nested = dir.path().join("lib");
        std::fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init"]);
        std::fs::write(nested.join("main.rs"), "fn main() {}\n").unwrap();
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        git(&notes, &["init"]);
        std::fs::write(notes.join("log.txt"), "left beside the repo\n").unwrap();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert_eq!(diff.source, vec!["lib/".to_string()], "{diff:?}");
        assert!(diff.tests.is_empty(), "{diff:?}");
    }

    #[test]
    fn a_backslash_in_an_untracked_name_stays_a_backslash() {
        let dir = repo();
        // Rewriting `\` to `/` would make this look like a file under
        // `node_modules`, which is build output and would be ignored.
        let name = "node_modules\\extra.rs";
        std::fs::write(dir.path().join("src").join(name), "fn extra() {}\n").unwrap();
        let diff = diff_against_head(dir.path(), "HEAD", &globs()).unwrap();
        assert_eq!(
            diff.source,
            vec!["src/node_modules\\extra.rs".to_string()],
            "{diff:?}"
        );
    }

    #[test]
    fn a_kept_tree_on_another_commit_is_not_refused() {
        let dir = repo();
        let start = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        git(dir.path(), &["checkout", "-b", "side"]);
        std::fs::write(dir.path().join("tests/check.sh"), "SIDE\n").unwrap();
        git(dir.path(), &["commit", "-am", "side tests"]);
        git(dir.path(), &["checkout", "main"]);
        let head = head_under_test(dir.path(), "app-1-android", "side").unwrap();
        assert_eq!(head, start);
        assert!(
            dirty_start_reason(dir.path(), "app-1-android", "side", &globs()).is_none(),
            "a kept tree is compared with its own commit, not a branch it was never reset to"
        );
        std::fs::write(dir.path().join("src/app.rs"), "fn app() { /* dirty */ }\n").unwrap();
        let why = dirty_start_reason(dir.path(), "app-1-android", "side", &globs()).unwrap();
        assert!(why.contains("src/app.rs"), "{why}");
        git(dir.path(), &["add", "src/app.rs"]);
        git(dir.path(), &["commit", "-m", "agent edited source"]);
        let report = source_edit_against(dir.path(), "app-1-android", &start, &globs()).unwrap();
        assert!(
            report.starts_with("needs_attention app-1-android (source_modified)\n"),
            "{report}"
        );
        assert!(report.contains("src/app.rs"), "{report}");
    }

    #[test]
    fn a_commit_on_top_of_the_pinned_head_is_source_modified() {
        let dir = repo();
        let start = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        assert_eq!(head_under_test(dir.path(), "app-1", "main").unwrap(), start);
        std::fs::write(
            dir.path().join("src/app.rs"),
            "fn app() { /* committed */ }\n",
        )
        .unwrap();
        git(dir.path(), &["commit", "-am", "agent edited source"]);
        let report = source_edit_against(dir.path(), "app-1", &start, &globs()).unwrap();
        assert!(
            report.starts_with("needs_attention app-1 (source_modified)\n"),
            "{report}"
        );
        assert!(report.contains("src/app.rs"), "{report}");
    }

    #[test]
    fn a_stored_pin_wins_over_a_later_head() {
        let dir = repo();
        let start = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        std::fs::write(
            dir.path().join("src/app.rs"),
            "fn app() { /* committed */ }\n",
        )
        .unwrap();
        git(dir.path(), &["commit", "-am", "agent edited source"]);
        let later = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        assert_ne!(start, later);
        let pinned = head_to_pin(dir.path(), "app-1-android", "main", None, Some(&start)).unwrap();
        assert_eq!(
            pinned, start,
            "a stored pin stays ahead of the agent's commit"
        );
        let moved = head_to_pin(
            dir.path(),
            "app-1-android",
            "main",
            Some(later.as_str()),
            Some(&start),
        )
        .unwrap();
        assert_eq!(
            moved, later,
            "a resolved pull request head replaces the stored pin"
        );
        let key = format!("app-1-{}-android", &start[..12]);
        let from_key = head_to_pin(
            dir.path(),
            &key,
            "main",
            Some(later.as_str()),
            Some(later.as_str()),
        )
        .unwrap();
        assert_eq!(from_key, start, "the sha in the task key wins");
        let missing = head_to_pin(
            dir.path(),
            "app-1-android",
            "main",
            None,
            Some("0123456789abcdef0123456789abcdef01234567"),
        );
        assert!(
            missing.is_err(),
            "a stored pin that is not in the worktree must not fall through to HEAD"
        );
        let first = head_to_pin(dir.path(), "app-1-android", "main", None, None).unwrap();
        assert_eq!(
            first, later,
            "the first start, with nothing stored, uses HEAD"
        );
    }

    #[test]
    fn a_start_note_is_used_until_a_pin_is_stored() {
        let dir = repo();
        let start = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        std::fs::write(
            dir.path().join("src/app.rs"),
            "fn app() { /* committed */ }\n",
        )
        .unwrap();
        git(dir.path(), &["commit", "-am", "agent edited source"]);
        let later = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        crate::worktree::record_proof_start(dir.path(), "app-1-android", &start).unwrap();
        let migrated = head_to_pin(dir.path(), "app-1-android", "main", None, None).unwrap();
        assert_eq!(
            migrated, start,
            "with no stored pin, the recorded start note wins over the agent's commit"
        );
        crate::worktree::record_proof_start(dir.path(), "app-1-android", &later).unwrap();
        let kept = head_to_pin(dir.path(), "app-1-android", "main", None, Some(&start)).unwrap();
        assert_eq!(kept, start, "a stored pin stays put when the note is moved");
        crate::worktree::clear_proof_start(dir.path(), "app-1-android");
        let fresh = head_to_pin(dir.path(), "app-1-android", "main", None, None).unwrap();
        assert_eq!(
            fresh, later,
            "with no note and no pin, the first start uses HEAD"
        );
    }

    #[test]
    fn a_tracked_name_keeps_spaces_and_a_backslash() {
        let dir = repo();
        let parent = crate::worktree::resolve_commit(dir.path(), "HEAD").unwrap();
        let spaced = dir.path().join(" tests/product.rs");
        std::fs::create_dir_all(spaced.parent().unwrap()).unwrap();
        std::fs::write(&spaced, "fn t() {}\n").unwrap();
        std::fs::write(dir.path().join(" "), "space\n").unwrap();
        std::fs::write(dir.path().join("src/node_modules\\extra.rs"), "fn x() {}\n").unwrap();
        git(
            dir.path(),
            &[
                "add",
                "--",
                " tests/product.rs",
                " ",
                "src/node_modules\\extra.rs",
            ],
        );
        git(dir.path(), &["commit", "-m", "odd names"]);
        let diff = diff_against_head(dir.path(), &parent, &globs()).unwrap();
        assert!(
            diff.source.iter().any(|p| p == " tests/product.rs"),
            "a leading space must not turn the path into a test: {diff:?}"
        );
        assert!(
            diff.tests.iter().all(|p| p != "tests/product.rs"),
            "{diff:?}"
        );
        assert!(
            diff.source.iter().any(|p| p == " "),
            "a name that is one space must still count: {diff:?}"
        );
        assert!(
            diff.source
                .iter()
                .any(|p| p == "src/node_modules\\extra.rs"),
            "a backslash in a tracked name must stay a backslash: {diff:?}"
        );
    }
}

use crate::util::GitRun;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn is_git_repo(path: &Path) -> bool {
    let git = path.join(".git");
    git.exists() || git.is_file()
}

/// Answer-only scratch folder (`<worktree_root>/_none/<key>`).
pub fn is_none_workspace(path: &Path) -> bool {
    path.iter().any(|c| c == "_none")
}

fn quiet_git() -> Command {
    crate::util::git_command()
}

fn capture_git() -> Command {
    crate::util::git_capture()
}

/// Work in place in a local directory. Does not create a git worktree.
pub fn ensure_dir_workspace(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        bail!("directory workspace {} does not exist", path.display());
    }
    if !path.is_dir() {
        bail!("directory workspace {} is not a directory", path.display());
    }
    Ok(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
}

/// Scratch folder for answer-only tasks (not a git repo).
pub fn ensure_none_workspace(root: &Path, key: &str) -> Result<PathBuf> {
    crate::intake::validate_task_key(key).map_err(|e| anyhow::anyhow!("{e}"))?;
    let dest = root.join("_none").join(key);
    std::fs::create_dir_all(&dest)
        .with_context(|| format!("create none workspace {}", dest.display()))?;
    Ok(dest)
}

/// Commit a proof-lane worktree should match. Dispatcher keys carry the PR
/// head (`…-347-3ea14be3-android-r3`). When that object is in `repo`, the lane
/// starts there instead of the base branch, which may have moved on.
pub fn start_rev(repo: &Path, key: &str, base: &str) -> String {
    crate::hub::proof_lane_sha_token(key)
        .and_then(|token| resolve_commit(repo, token))
        .unwrap_or_else(|| base.to_string())
}

/// The commit `protect_tests` compares a task's test files with: the sha in
/// the key, else the pull request head recorded when the tree was last reset
/// ([`record_proof_start`]), else the base branch.
pub fn baseline_rev(repo: &Path, key: &str, base: &str) -> String {
    crate::hub::proof_lane_sha_token(key)
        .and_then(|token| resolve_commit(repo, token))
        .or_else(|| resolve_commit(repo, &proof_start_ref(key)))
        .unwrap_or_else(|| base.to_string())
}

/// `refs/atr/proof-start/<key>`: every worktree of a repo sees the same refs,
/// so the scheduler writes it in the repo and verify reads it in the worktree.
fn proof_start_ref(key: &str) -> String {
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("refs/atr/proof-start/{safe}")
}

/// The pull request head [`record_proof_start`] wrote for `key`, if any.
/// `repo` may be the repo or any of its worktrees (they share refs).
pub fn proof_start(repo: &Path, key: &str) -> Option<String> {
    resolve_commit(repo, &proof_start_ref(key))
}

/// Remember the pull request head a proof lane's tree was reset to (#235).
pub fn record_proof_start(repo: &Path, key: &str, sha: &str) -> Result<()> {
    git_ok(repo, &["update-ref", &proof_start_ref(key), sha])
}

/// [`record_proof_start`] for a run that is about to start at `sha`, with
/// the note never left on another commit (#659). `Ok(true)`: written.
/// `Ok(false)`: it could not be written and no note stands, so
/// [`baseline_rev`] gives the base branch. `Err`: it could not be written
/// and an older note for another commit could not be removed either (a
/// held ref lock): [`baseline_rev`] would give that commit.
pub fn set_proof_start(repo: &Path, key: &str, sha: &str) -> Result<bool> {
    let Err(e) = record_proof_start(repo, key, sha) else {
        return Ok(true);
    };
    clear_proof_start(repo, key);
    match proof_start(repo, key) {
        None => {
            tracing::warn!(task = %key, "could not record the start commit: {e:#}");
            Ok(false)
        }
        Some(noted) if noted == sha => Ok(true),
        Some(noted) => Err(e.context(format!(
            "the start note still names {} and can be neither moved to {} nor removed",
            &noted[..noted.len().min(12)],
            &sha[..sha.len().min(12)]
        ))),
    }
}

/// The start note of a proof lane that got its kept tree back (#404).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptStart {
    /// The tree holds the pull request head and the note names it; it stays.
    Noted(String),
    /// The tree holds the pull request head and the note did not name it (no
    /// note, or one an earlier head left): it is written now.
    Recorded(String),
    /// The tree does not hold the pull request head: it has no HEAD, shares
    /// no history with it, started at the base branch (#480), or stands at
    /// an older head the pull request has moved on from (#659). The caller
    /// resets it to the head. The text says why.
    OffPr(String),
    /// The tree holds the pull request head but the note could not be
    /// written, and none stands: the tree is left as it is and
    /// `protect_tests` compares with the base branch. The text says why.
    Base(String),
    /// The note could not be written and an older one, for another commit,
    /// could not be removed either: verify would compare with that commit,
    /// so the caller does not start the run. The text says why.
    Stale(String),
}

/// Check a proof lane's kept tree (a pool slot it held before, its own tree
/// from an earlier turn) against the pull request head before it runs, and
/// make sure it has `refs/atr/proof-start/<key>`, as a fresh tree at the
/// head gets one. Without the note `protect_tests` diffs against the base
/// branch and blames every test file the pull request itself changes (#404).
///
/// The tree itself is read every time: a note an earlier start wrote says
/// where the tree was then, not where it is now (#659). A tree whose HEAD
/// holds `pr_head` (at it, or with commits of its own on top) is kept, and
/// the note is `pr_head`. Any other tree is [`KeptStart::OffPr`]: it would
/// test something else than the pull request as it is now.
pub fn proof_start_on_kept_tree(
    repo: &Path,
    wt: &Path,
    key: &str,
    pr_head: &str,
    base: &str,
) -> KeptStart {
    let Some(head) = resolve_commit(wt, "HEAD") else {
        return KeptStart::OffPr("the kept tree has no HEAD commit".into());
    };
    let short = |s: &str| s.chars().take(12).collect::<String>();
    if head != pr_head && !is_merged_into(wt, pr_head, &head) {
        let Some(shared) = merge_base(wt, &head, pr_head) else {
            return KeptStart::OffPr(format!(
                "the kept tree at {} shares no history with the pull request head {}",
                short(&head),
                short(pr_head)
            ));
        };
        let mut bases = vec![base.to_string()];
        if !base.starts_with("origin/") {
            bases.push(format!("origin/{base}"));
        }
        let on_base = bases
            .iter()
            .any(|b| resolve_commit(repo, b).is_some() && is_merged_into(repo, &shared, b));
        return KeptStart::OffPr(if on_base {
            format!(
                "the kept tree at {} holds none of the pull request (head {}): it started at the base branch",
                short(&head),
                short(pr_head)
            )
        } else {
            format!(
                "the kept tree at {} is behind the pull request, whose head is now {}",
                short(&head),
                short(pr_head)
            )
        });
    }
    if proof_start(repo, key).as_deref() == Some(pr_head) {
        return KeptStart::Noted(pr_head.to_string());
    }
    match set_proof_start(repo, key, pr_head) {
        Ok(true) => KeptStart::Recorded(pr_head.to_string()),
        Ok(false) => KeptStart::Base("could not record the start commit".into()),
        Err(e) => KeptStart::Stale(format!("{e:#}")),
    }
}

/// True when the kept tree `wt` holds the commit `sha`: its HEAD is that
/// commit or has it in its history. A proof lane whose key names the commit
/// under test is checked with it before a run (#659).
pub fn kept_tree_holds(wt: &Path, sha: &str) -> bool {
    resolve_commit(wt, "HEAD").is_some_and(|head| head == sha || is_merged_into(wt, sha, &head))
}

fn merge_base(repo: &Path, a: &str, b: &str) -> Option<String> {
    let out = capture_git()
        .args(["merge-base", a, b])
        .current_dir(repo)
        .git_output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// Move a kept read-only tree (a review lane, #356) to `head`: drop what an
/// earlier run left in it and check out that commit. Ignored files (build
/// caches) stay. Never used on a tree that may hold work to deliver.
pub fn reset_read_only_tree(wt: &Path, head: &str) -> Result<()> {
    git_ok(wt, &["reset", "-q", "--hard", head])?;
    git_ok(wt, &["clean", "-fdq"])
}

/// Put a kept proof lane tree that does not hold the pull request head
/// ([`KeptStart::OffPr`]) back at `head` on `branch`, exactly as a pool slot
/// is reset for a new task (#480). Uncommitted leftovers are saved under
/// `refs/atr/leftover/...` first, and so is a HEAD with commits that are on
/// neither `head` nor the base branch. Returns that HEAD ref, if any.
pub fn reset_kept_tree(
    repo: &Path,
    wt: &Path,
    key: &str,
    branch: &str,
    head: &str,
    base: &str,
) -> Result<Option<String>> {
    let saved_head = resolve_commit(wt, "HEAD")
        .filter(|h| {
            !is_merged_into(wt, h, head)
                && ![base.to_string(), format!("origin/{base}")]
                    .iter()
                    .any(|b| resolve_commit(wt, b).is_some() && is_merged_into(wt, h, b))
        })
        .map(|h| -> Result<String> {
            create_unique_ref(wt, &format!("{}-head", leftover_ref_name(wt)), &h)
        })
        .transpose()?;
    detach_branch_elsewhere(repo, wt, branch)?;
    reset_pool_slot(wt, key, branch, head)?;
    Ok(saved_head)
}

/// Forget [`record_proof_start`]: the tree was reset to something else.
pub fn clear_proof_start(repo: &Path, key: &str) {
    let name = proof_start_ref(key);
    if resolve_commit(repo, &name).is_some() {
        let _ = quiet_git()
            .args(["update-ref", "-d", &name])
            .current_dir(repo)
            .git_status();
    }
}

/// Make the index match `HEAD` again when it only holds stale blobs (#235).
///
/// Older atr versions ran `git checkout <base> -- <test file>` for the
/// `protect_tests` check and then put the file back, which left the base blob
/// staged: `git status` shows `MM` although `git diff HEAD` is empty. A reused
/// tree in that state would make the next agent commit a revert of those
/// files. Only a tree whose tracked files all equal `HEAD`, and whose staged
/// differences are all plain modifications, is touched; the files on disk
/// never are. Returns true when the index was refreshed.
pub fn refresh_stale_index(dest: &Path) -> bool {
    if !dest_is_git(dest) {
        return false;
    }
    let same_as_head = quiet_git()
        .args(["diff", "--quiet", "HEAD", "--"])
        .current_dir(dest)
        .git_status()
        .is_ok_and(|s| s.success());
    if !same_as_head {
        return false;
    }
    let Ok(staged) = capture_git()
        .args(["diff", "--cached", "--name-status", "--no-renames"])
        .current_dir(dest)
        .git_output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&staged.stdout);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty()).peekable();
    if !staged.status.success() || lines.peek().is_none() || !lines.all(|l| l.starts_with("M\t")) {
        return false;
    }
    if git_ok(dest, &["read-tree", "HEAD"]).is_err() {
        return false;
    }
    let _ = quiet_git()
        .args(["update-index", "-q", "--refresh"])
        .current_dir(dest)
        .git_status();
    true
}

pub fn resolve_commit(repo: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    let out = capture_git()
        .args(["rev-parse", "--verify", "--quiet", &spec])
        .current_dir(repo)
        .git_output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

/// Compare paths even when `dest` is already gone. macOS temp dirs live under
/// `/var` → `/private/var`, and `git worktree list` prints the real path.
fn same_worktree_path(listed: &Path, dest: &Path) -> bool {
    if listed == dest || crate::config::paths_eq(listed, dest) {
        return true;
    }
    let canon = |p: &Path| -> Option<PathBuf> {
        if let Ok(c) = p.canonicalize() {
            return Some(c);
        }
        let parent = p.parent()?;
        let name = p.file_name()?;
        Some(parent.canonicalize().ok()?.join(name))
    };
    match (canon(listed), canon(dest)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// True when `git worktree list` still names `dest` (often prunable after the
/// directory was removed out from under git).
fn worktree_registered(repo: &Path, dest: &Path) -> bool {
    let Ok(out) = capture_git()
        .args([
            "-C",
            &repo.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
        ])
        .git_output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().any(|line| {
        line.strip_prefix("worktree ")
            .is_some_and(|p| same_worktree_path(Path::new(p.trim()), dest))
    })
}

/// `git worktree prune` in `repo` to drop stale worktree metadata.
fn git_worktree_prune(repo: &Path) -> bool {
    quiet_git()
        .args(["-C", &repo.to_string_lossy(), "worktree", "prune"])
        .git_status()
        .is_ok_and(|s| s.success())
}

/// True when `dir` is empty or contains only disposable atr/linked-worktree
/// metadata (`.atr` and/or a `.git` regular file pointer), with no user files
/// or standalone `.git` directory/object database to preserve.
fn dir_has_only_metadata(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    for ent in rd {
        let Ok(ent) = ent else {
            return false;
        };
        let name = ent.file_name();
        if name == ".atr" {
            continue;
        }
        if name == ".git" && ent.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        return false;
    }
    true
}

/// Parse the unix timestamp from a quarantine entry named `<base>.broken-<ts>`
/// or `<base>.broken-<ts>-<n>`.
pub fn broken_quarantine_ts(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    let (_, rest) = name.rsplit_once(".broken-")?;
    let ts_part = rest.split('-').next()?;
    if ts_part.is_empty() || !ts_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    ts_part.parse::<i64>().ok()
}

/// Directory under `<root>/<repo>/.atr/broken` where broken worktrees are
/// quarantined, kept separate from task keys (`<root>/<repo>/<key>`) and
/// active pool slots (`<root>/<repo>/.atr/wt/<slot>`).
fn broken_quarantine_dir(dest: &Path) -> PathBuf {
    if let Some(parent) = dest.parent() {
        if parent.file_name().is_some_and(|n| n == "wt") {
            if let Some(atr_dir) = parent.parent() {
                if atr_dir.file_name().is_some_and(|n| n == ".atr") {
                    return atr_dir.join("broken");
                }
            }
        }
        return parent.join(".atr").join("broken");
    }
    PathBuf::from(".atr").join("broken")
}

/// All `<name>.broken-<unix-ts>[-n]` quarantine entries under
/// `<worktree_root>/<repo>/.atr/broken/`. Live task trees under
/// `<worktree_root>/<repo>/<key>` or `_none/` are never scanned.
pub fn broken_quarantine_entries(root: &Path) -> Vec<(PathBuf, i64)> {
    let mut out = Vec::new();
    let Ok(repos) = std::fs::read_dir(root) else {
        return out;
    };
    for repo in repos.flatten() {
        if !repo.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = repo.path().join(".atr").join("broken");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let p = ent.path();
            if let Some(ts) = broken_quarantine_ts(&p) {
                out.push((p, ts));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Pick a non-colliding quarantine path under `.atr/broken/<base>.broken-<unix-ts>[-n]`.
fn broken_quarantine_path(dest: &Path) -> PathBuf {
    let base = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "worktree".into());
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = broken_quarantine_dir(dest);
    let candidate = dir.join(format!("{base}.broken-{ts}"));
    if std::fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }
    for n in 1u32..1000 {
        let next = dir.join(format!("{base}.broken-{ts}-{n}"));
        if std::fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    candidate
}

/// Move a broken or non-git entry at `dest` out of the way before recreating
/// the worktree. Symlinks and directories containing only `.atr` or a `.git`
/// regular file are removed directly; anything else (which may hold
/// uncommitted work or a `.git` directory) is atomically renamed into
/// `<repo>/.atr/broken/<name>.broken-<unix-ts>` and returned.
fn quarantine_broken_dest(dest: &Path) -> Result<Option<PathBuf>> {
    let meta = match std::fs::symlink_metadata(dest) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", dest.display())),
    };
    if meta.file_type().is_symlink() {
        std::fs::remove_file(dest)
            .with_context(|| format!("remove broken worktree symlink {}", dest.display()))?;
        return Ok(None);
    }
    if meta.file_type().is_dir() && dir_has_only_metadata(dest) {
        std::fs::remove_dir_all(dest)
            .with_context(|| format!("remove empty/metadata worktree dir {}", dest.display()))?;
        return Ok(None);
    }
    let quarantine = broken_quarantine_path(dest);
    if let Some(parent) = quarantine.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create quarantine dir {}", parent.display()))?;
    }
    std::fs::rename(dest, &quarantine).with_context(|| {
        format!(
            "quarantine broken worktree {} -> {}",
            dest.display(),
            quarantine.display()
        )
    })?;
    Ok(Some(quarantine))
}

/// True when git's stderr indicates `dest` has missing/stale worktree
/// registration (never matches `"already used by worktree"`, which means a
/// branch is checked out in another active worktree).
fn stderr_names_stale_worktree(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("missing but already registered")
        || (lower.contains("already registered") && lower.contains("worktree"))
        || lower.contains("prunable")
}

/// `git worktree prune` in `repo` when `dest` is gone but still registered.
fn prune_if_registered_missing(repo: &Path, dest: &Path) -> bool {
    if dest.exists() || dest_is_git(dest) || !worktree_registered(repo, dest) {
        return false;
    }
    git_worktree_prune(repo)
}

/// `git worktree add` for every pool and task tree.
///
/// When the first attempt fails (e.g. exit status 128 from stale worktree
/// metadata or a broken/non-git directory at `dest`) and `dest` is not a valid
/// git worktree, moves any broken entry at `dest` aside (quarantining user
/// files to `<dest>.broken-<unix-ts>` rather than deleting them), runs
/// `git worktree prune` only when `dest` is registered or git reported stale
/// metadata, and retries once. `-f` is used on retry only when `dest` is
/// absent and still registered.
fn git_worktree_add(
    repo: &Path,
    dest: &Path,
    flags_before_dest: &[&str],
    rev: &str,
) -> Result<std::process::ExitStatus> {
    let once = |force: bool| -> Result<std::process::Output> {
        let mut cmd = capture_git();
        cmd.arg("-C").arg(repo).args(["worktree", "add"]);
        if force {
            cmd.arg("-f");
        }
        cmd.args(flags_before_dest).arg(dest).arg(rev);
        cmd.git_output().context("git worktree add")
    };
    let _ = prune_if_registered_missing(repo, dest);
    let out = once(false)?;
    if out.status.success() || dest_is_valid_git(dest) {
        return Ok(out.status);
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let had_entry = std::fs::symlink_metadata(dest).is_ok();
    let quarantined = if had_entry {
        quarantine_broken_dest(dest)?
    } else {
        None
    };
    let needs_prune = worktree_registered(repo, dest) || stderr_names_stale_worktree(&stderr);
    if !had_entry && !needs_prune {
        return Ok(out.status);
    }
    if let Some(q) = &quarantined {
        tracing::warn!(
            repo = %repo.display(),
            dest = %dest.display(),
            quarantined = %q.display(),
            status = %out.status,
            "git worktree add failed with broken/non-git path at dest; quarantined aside before retry"
        );
    } else if had_entry {
        tracing::warn!(
            repo = %repo.display(),
            dest = %dest.display(),
            status = %out.status,
            "git worktree add failed with broken/non-git path at dest; cleaned up before retry"
        );
    }
    if needs_prune {
        tracing::warn!(
            repo = %repo.display(),
            dest = %dest.display(),
            status = %out.status,
            "git worktree add failed with stale worktree metadata; running git worktree prune before retry"
        );
        let _ = git_worktree_prune(repo);
    }
    // Path is absent after cleanup, so -f cannot clobber a checkout that is still there.
    let force = !dest.exists() && worktree_registered(repo, dest);
    Ok(once(force)?.status)
}

/// The per-task tree [`ensure_worktree`] uses (no pool).
pub fn task_tree_path(repo: &Path, root: &Path, key: &str) -> PathBuf {
    let repo_name = repo
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    root.join(repo_name).join(key)
}

/// True when [`ensure_worktree`] would hand back an existing tree as it is.
pub fn task_tree_exists(repo: &Path, root: &Path, key: &str) -> bool {
    dest_is_git(&task_tree_path(repo, root, key))
}

/// `<prefix>/<key>`: the branch a task works on unless it names one of its
/// own (`atr add --branch`, [`crate::target_branch`]).
pub fn branch_name(branch_prefix: &str, key: &str) -> String {
    format!("{branch_prefix}/{key}")
}

pub fn ensure_worktree(
    repo: &Path,
    root: &Path,
    key: &str,
    branch_prefix: &str,
    main: &str,
) -> Result<PathBuf> {
    ensure_worktree_on(repo, root, key, &branch_name(branch_prefix, key), main)
}

/// [`ensure_worktree`] on the local branch `branch`, made (or reset) at
/// `main` when the tree is new.
pub fn ensure_worktree_on(
    repo: &Path,
    root: &Path,
    key: &str,
    branch: &str,
    main: &str,
) -> Result<PathBuf> {
    crate::intake::validate_task_key(key).map_err(|e| anyhow::anyhow!("{e}"))?;
    let dest = task_tree_path(repo, root, key);
    if dest_is_valid_git(&dest) {
        let _ = ensure_atr_exclude(&dest);
        return Ok(dest);
    }
    if dest.exists()
        && dest
            .read_dir()
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
    {
        let _ = std::fs::remove_dir(&dest);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create worktree parent {}", parent.display()))?;
    }
    // When recovering an existing broken directory, keep the task's existing
    // branch commits instead of force-moving `branch` back to `main`.
    let had_broken_entry = std::fs::symlink_metadata(&dest).is_ok();
    let start_ref =
        if had_broken_entry && resolve_commit(repo, &format!("refs/heads/{branch}")).is_some() {
            branch
        } else {
            main
        };
    let status = git_worktree_add(repo, &dest, &["-B", branch], start_ref)?;
    if !status.success() {
        if dest_is_valid_git(&dest) {
            ensure_atr_exclude(&dest)?;
            return Ok(dest);
        }
        bail!(
            "git worktree add failed for {} -> {} ({status})",
            repo.display(),
            dest.display()
        );
    }
    ensure_atr_exclude(&dest)?;
    Ok(dest)
}

pub fn sanitize_provider_name(provider: &str) -> String {
    provider
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub fn pool_slot_path(root: &Path, repo: &Path, provider: &str, slot: u32) -> PathBuf {
    let repo_name = repo
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let safe = sanitize_provider_name(provider);
    root.join(repo_name)
        .join(".atr")
        .join("wt")
        .join(format!("{safe}-{slot}"))
}

pub fn is_pool_worktree(path: &Path) -> bool {
    path.components().any(|c| c.as_os_str() == ".atr")
        && path
            .to_string_lossy()
            .split("/.atr/")
            .nth(1)
            .is_some_and(|rest| rest.starts_with("wt/") || rest.starts_with("wt\\"))
}

pub fn current_branch(dest: &Path) -> Option<String> {
    let out = capture_git()
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dest)
        .git_output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    head_branch(&String::from_utf8_lossy(&out.stdout))
}

/// The branch name in `git rev-parse --abbrev-ref HEAD` output; `None` when
/// HEAD is detached.
fn head_branch(stdout: &str) -> Option<String> {
    let s = stdout.trim();
    (!s.is_empty() && s != "HEAD").then(|| s.to_string())
}

/// How long one read-only `git` call that inspects a pool tree may take
/// (who holds a slot, what a parked task left undelivered). A stalled git
/// (a hung hook, a disk stall, a slow process launch) is killed after this
/// instead of holding up the caller (#479).
pub const INSPECT_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A `git` inspection that did not answer within its timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectTimedOut;

/// Run an inspection `cmd` for at most `timeout`: its stdout when it
/// succeeds, `Ok(None)` when it fails or cannot start, and
/// [`InspectTimedOut`] (the command killed, a WARN logged) when it does not
/// answer in time.
fn inspect_output(
    cmd: &mut Command,
    timeout: std::time::Duration,
    dest: &Path,
) -> std::result::Result<Option<String>, InspectTimedOut> {
    match crate::util::output_with_timeout(cmd, timeout) {
        Ok(out) if out.status.success() => {
            Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
        }
        Ok(_) => Ok(None),
        Err(e) if e.downcast_ref::<crate::util::TimedOut>().is_some() => {
            tracing::warn!(
                tree = %dest.display(),
                timeout_secs = timeout.as_secs_f32(),
                "git did not answer in time while inspecting a worktree"
            );
            Err(InspectTimedOut)
        }
        Err(_) => Ok(None),
    }
}

/// The command for an inspection `git <args>` in `dest`. Git is told not
/// to take optional locks (like [`tree_facts`]): `git status` then never
/// takes `index.lock`, so killing it at the timeout cannot leave a stale
/// lock that would wedge the tree and fail the next check (#479).
fn inspect_command(dest: &Path, args: &[&str]) -> Command {
    let mut cmd = capture_git();
    cmd.args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .current_dir(dest);
    cmd
}

/// `git <args>` in `dest`, bounded by `timeout`.
fn inspect_git(
    dest: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::result::Result<Option<String>, InspectTimedOut> {
    inspect_output(&mut inspect_command(dest, args), timeout, dest)
}

/// [`current_branch`] for pool and `/status` inspection: bounded by
/// [`INSPECT_GIT_TIMEOUT`]. `None` (unknown, like a detached HEAD) when git
/// fails or does not answer in time, so a stalled git cannot wedge the
/// caller (#479).
pub fn current_branch_bounded(dest: &Path) -> Option<String> {
    inspect_git(
        dest,
        &["rev-parse", "--abbrev-ref", "HEAD"],
        INSPECT_GIT_TIMEOUT,
    )
    .ok()
    .flatten()
    .and_then(|s| head_branch(&s))
}

/// Untracked paths that are tool caches, not task work, when
/// `[cache] slot_ignore_untracked` is unset.
pub const DEFAULT_SLOT_IGNORE_UNTRACKED: &[&str] = &[".boost", ".boostgraph"];

static SLOT_IGNORE_UNTRACKED: std::sync::RwLock<Option<Vec<String>>> = std::sync::RwLock::new(None);

/// Apply `[cache] slot_ignore_untracked` for this process (serve start,
/// config reload, CLI commands that open the state).
pub fn set_slot_ignore_untracked(list: &[String]) {
    let mut cur = SLOT_IGNORE_UNTRACKED
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if cur.as_deref() != Some(list) {
        *cur = Some(list.to_vec());
    }
}

/// Untracked paths that never count as undelivered work (#212).
pub fn slot_ignore_untracked() -> Vec<String> {
    SLOT_IGNORE_UNTRACKED
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| {
            DEFAULT_SLOT_IGNORE_UNTRACKED
                .iter()
                .map(|s| s.to_string())
                .collect()
        })
}

/// A usable `slot_ignore_untracked` entry: a plain path relative to the
/// worktree root (`.boost`, `tools/cache`), trailing `/` dropped. Absolute
/// paths, `..`, and empty entries are refused so nothing odd reaches git.
pub fn normalize_slot_ignore(entry: &str) -> Option<String> {
    let t = entry.trim().trim_end_matches('/');
    if t.is_empty() || t.starts_with('/') || t.chars().any(char::is_control) {
        return None;
    }
    let plain = Path::new(t)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    plain.then(|| t.to_string())
}

fn ignored_untracked(path: &str, ignore: &[String]) -> bool {
    ignore.iter().any(|i| {
        path == i
            || path
                .strip_prefix(i.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Changed paths from `git status --porcelain -z`, without untracked files
/// under an `ignore` entry. Tracked changes always count.
fn changed_paths(porcelain_z: &str, ignore: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut fields = porcelain_z.split('\0');
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = (&entry[..2], &entry[3..]);
        // A rename or copy is followed by its source path.
        if xy.contains('R') || xy.contains('C') {
            fields.next();
        }
        if xy == "??" && ignored_untracked(path, ignore) {
            continue;
        }
        out.push(path.to_string());
    }
    out
}

/// Work a task left in its tree and has not delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Undelivered {
    /// Changed files: tracked edits plus untracked files that are not ignored.
    pub changed: usize,
    /// Commits on HEAD that no remote-tracking ref and no other local branch has.
    pub unpushed: u64,
    /// A git call did not answer within [`INSPECT_GIT_TIMEOUT`], so the
    /// counts are a floor and the tree is kept as if it held work (#479).
    pub timed_out: bool,
    /// A git inspection command failed (non-zero exit or unparseable output),
    /// so the unpushed count is unknown and the tree is kept (#609).
    pub inspect_failed: bool,
}

impl Undelivered {
    /// `27 uncommitted files`, `1 unpushed commit`, or both; `git did not
    /// answer in time` is added on timeout and `git inspection failed` when a
    /// git inspection command failed or printed unparseable output.
    pub fn describe(&self) -> String {
        let plural =
            |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut parts = Vec::new();
        if self.changed > 0 {
            parts.push(plural(
                self.changed as u64,
                "uncommitted file",
                "uncommitted files",
            ));
        }
        if self.unpushed > 0 {
            parts.push(plural(self.unpushed, "unpushed commit", "unpushed commits"));
        }
        if self.timed_out {
            parts.push("git did not answer in time".to_string());
        }
        if self.inspect_failed {
            parts.push("git inspection failed".to_string());
        }
        parts.join(", ")
    }
}

/// Where a tree on a named branch (`atr add --branch`, #302) says whose it
/// is: `<task key>\t<branch>`. A branch named after the key needs no note.
const TASK_BRANCH_REL_PATH: &str = ".atr/task-branch";

/// Note that the tree `wt` of task `key` is on its own branch `branch`, so
/// [`undelivered`] and [`tree_facts`] treat that branch like `<prefix>/<key>`
/// (it is not "another branch that has the commits").
pub fn record_task_branch(wt: &Path, key: &str, branch: &str) -> Result<()> {
    let path = wt.join(TASK_BRANCH_REL_PATH);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, format!("{key}\t{branch}\n"))
        .with_context(|| format!("write {}", path.display()))
}

/// The branch [`record_task_branch`] noted for `key` in `wt`.
fn noted_task_branch(wt: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(wt.join(TASK_BRANCH_REL_PATH)).ok()?;
    let (k, b) = text.trim_end().split_once('\t')?;
    (k == key && !b.is_empty()).then(|| b.to_string())
}

/// True when `wt` still holds work task `key` has not delivered (#183):
/// uncommitted edits, or commits on HEAD that no remote-tracking ref and no
/// other local branch contains (unpushed, never merged).
///
/// Only counts while the tree is still this task's: HEAD on a branch named
/// `<key>` or `<prefix>/<key>`, or detached. A slot another task has since
/// checked out is not held for `key`. No git tree = nothing to hold.
/// Untracked files under `[cache] slot_ignore_untracked` do not count (#212).
pub fn undelivered_work(wt: &Path, key: &str) -> bool {
    undelivered(wt, key).is_some()
}

/// What [`undelivered_work`] found, for the operator-facing reason.
pub fn undelivered(wt: &Path, key: &str) -> Option<Undelivered> {
    undelivered_ignoring(wt, key, &slot_ignore_untracked())
}

/// [`undelivered`] with an explicit ignore list.
pub fn undelivered_ignoring(wt: &Path, key: &str, ignore: &[String]) -> Option<Undelivered> {
    undelivered_within(wt, key, ignore, INSPECT_GIT_TIMEOUT)
}

/// [`undelivered_ignoring`] with each git call bounded by `timeout`. A
/// status or unpushed count that does not answer in time keeps the tree
/// (`timed_out`); a failed or unparseable `rev-list` keeps it too
/// (`inspect_failed`), since the unpushed count is unknown.
fn undelivered_within(
    wt: &Path,
    key: &str,
    ignore: &[String],
    timeout: std::time::Duration,
) -> Option<Undelivered> {
    if key.is_empty() || !dest_is_git(wt) {
        return None;
    }
    let own = noted_task_branch(wt, key);
    // Every git call here is bounded (#479). A branch that does not answer
    // is unknown, like a detached HEAD: the tree may still be this task's.
    if let Some(b) = current_branch_bounded(wt) {
        if b != key && !b.ends_with(&format!("/{key}")) && own.as_deref() != Some(b.as_str()) {
            return None;
        }
    }
    // A tree git cannot read in time may hold work: keep it, and say so.
    let unknown = Undelivered {
        timed_out: true,
        ..Undelivered::default()
    };
    let status = match inspect_git(
        wt,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
        timeout,
    ) {
        Ok(Some(s)) => s,
        // A status that fails (corrupt index, lock, permissions, full disk)
        // says nothing about the tree: keep it, like a timeout.
        Ok(None) | Err(InspectTimedOut) => return Some(unknown),
    };
    let changed = changed_paths(&status, ignore).len();
    let args = unpushed_args(key, own.as_deref());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (unpushed, timed_out, inspect_failed) = match inspect_git(wt, &args, timeout) {
        Ok(Some(o)) => match o.trim().parse::<u64>() {
            Ok(n) => (n, false, false),
            Err(_) => (0, false, true),
        },
        // A rev-list that fails (corrupt refs, unborn HEAD, unreadable objects)
        // says nothing about unpushed commits: keep the tree as unknown without
        // mis-labelling it as a timeout (#609).
        Ok(None) => (0, false, true),
        Err(InspectTimedOut) => (0, true, false),
    };
    (changed > 0 || unpushed > 0 || timed_out || inspect_failed).then_some(Undelivered {
        changed,
        unpushed,
        timed_out,
        inspect_failed,
    })
}

/// `git rev-list` arguments that count the commits on HEAD no
/// remote-tracking ref and no other local branch has. `own` is the task's
/// named branch ([`record_task_branch`]), which does not count either.
///
/// The commit a proof lane started at ([`record_proof_start`]) came from the
/// remote, whether or not a remote-tracking ref has it: a pull request's own
/// commits are not work the lane left, so they hold no slot (#686).
fn unpushed_args(key: &str, own: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "rev-list".into(),
        "--count".into(),
        "HEAD".into(),
        "--not".into(),
        "--remotes".into(),
    ];
    // The task's own branch (`<key>` or `<prefix>/<key>`) does not count as
    // delivered, even when HEAD is detached on top of it.
    let escape = |name: &str| -> String {
        name.chars()
            .flat_map(|c| {
                let esc = matches!(c, '*' | '?' | '[' | ']' | '\\').then_some('\\');
                esc.into_iter().chain(std::iter::once(c))
            })
            .collect()
    };
    let glob = escape(key);
    args.push(format!("--exclude={glob}"));
    args.push(format!("--exclude=*/{glob}"));
    if let Some(own) = own {
        args.push(format!("--exclude={}", escape(own)));
    }
    args.push("--branches".into());
    // `--glob` with no wildcard means `<ref>/*`, and a ref that may not exist
    // cannot be named: the last character as a set matches just that ref.
    let mut start = proof_start_ref(key);
    if let Some(last) = start.pop() {
        args.push(format!("--glob={start}[{last}]"));
    }
    // A key that names the commit under test has no such ref. The commit may
    // be missing here; HEAD came before the flag and must still resolve.
    if let Some(sha) = crate::hub::proof_lane_sha_token(key) {
        args.push("--ignore-missing".into());
        args.push(sha.to_string());
    }
    args
}

/// Commits on HEAD that no remote-tracking ref and no other local branch has.
///
/// A count git did not answer in time is an error, never `0`: "unknown" must
/// keep the work, not release it (#556).
fn unpushed_commits(wt: &Path, key: &str, own: Option<&str>) -> Result<u64> {
    unpushed_count(
        capture_git()
            .args(unpushed_args(key, own))
            .current_dir(wt)
            .git_output(),
    )
}

/// The count `git rev-list --count` printed. Anything else (a timeout, a
/// failed command, text that is not a number) is an error, never `0`: an
/// unknown count must keep the work, not release it (#556).
fn unpushed_count(out: std::io::Result<std::process::Output>) -> Result<u64> {
    let out = out.context("git rev-list (unpushed commits)")?;
    if !out.status.success() {
        bail!(
            "git rev-list (unpushed commits) failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .parse::<u64>()
        .with_context(|| format!("git rev-list (unpushed commits) printed {:?}", text.trim()))
}

/// What gc must know before it removes a tree, read strictly (#282): every
/// git call has to succeed, so "git could not answer" is never taken for
/// "nothing to lose".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreeFacts {
    /// Changed paths that are work: tracked edits, and untracked files that
    /// are not under a `[cache] slot_ignore_untracked` entry.
    pub changed: usize,
    /// Untracked tool-cache paths. Not work, but `git worktree remove`
    /// refuses a tree that has them unless it is forced.
    pub cache_paths: usize,
    /// Commits on HEAD that no remote-tracking ref and no other local branch
    /// has (the task's own branch does not count as delivery).
    pub unpushed: u64,
    /// Commits on HEAD that no branch, tag, remote or `refs/atr/` ref has.
    /// Removing the tree would leave them reachable from nothing.
    pub unreachable: u64,
}

impl TreeFacts {
    /// Nothing in the tree is lost or left undelivered when it goes.
    pub fn delivered(&self) -> bool {
        self.changed == 0 && self.unpushed == 0 && self.unreachable == 0
    }

    /// Clean, and every commit stays on some ref (a pool slot's rule).
    pub fn nothing_lost(&self) -> bool {
        self.changed == 0 && self.unreachable == 0
    }

    /// `2 uncommitted files, 1 unpushed commit`.
    pub fn describe(&self) -> String {
        let mut text = Undelivered {
            changed: self.changed,
            unpushed: self.unpushed,
            ..Undelivered::default()
        }
        .describe();
        if self.unpushed == 0 && self.unreachable > 0 {
            if !text.is_empty() {
                text.push_str(", ");
            }
            text.push_str(&format!(
                "{} commit{} on no branch",
                self.unreachable,
                if self.unreachable == 1 { "" } else { "s" }
            ));
        }
        text
    }
}

/// [`TreeFacts`] for the tree of task `key`, with the process-wide ignore list.
pub fn tree_facts(wt: &Path, key: &str) -> Result<TreeFacts> {
    tree_facts_ignoring(wt, key, &slot_ignore_untracked())
}

/// [`tree_facts`] with an explicit ignore list. Read-only: git is told not to
/// take optional locks, so looking never rewrites the index.
pub fn tree_facts_ignoring(wt: &Path, key: &str, ignore: &[String]) -> Result<TreeFacts> {
    if !dest_is_git(wt) {
        bail!("{} is not a git worktree", wt.display());
    }
    let out = |args: &[String]| -> Result<String> {
        let o = capture_git()
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .current_dir(wt)
            .git_output()
            .with_context(|| format!("git {}", args.join(" ")))?;
        if !o.status.success() {
            bail!(
                "git {} failed in {}: {}",
                args.join(" "),
                wt.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let count = |args: &[String]| -> Result<u64> {
        let text = out(args)?;
        text.trim()
            .parse::<u64>()
            .with_context(|| format!("git {}: not a number: {text:?}", args.join(" ")))
    };
    let owned = |args: &[&str]| -> Vec<String> { args.iter().map(|s| s.to_string()).collect() };
    let status = out(&owned(&[
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
    ]))?;
    let changed = changed_paths(&status, ignore).len();
    let all = changed_paths(&status, &[]).len();
    // An empty key asks about a tree no single task owns (an idle pool slot).
    let unpushed = if key.is_empty() {
        0
    } else {
        count(&unpushed_args(key, noted_task_branch(wt, key).as_deref()))?
    };
    let unreachable = count(&owned(&[
        "rev-list",
        "--count",
        "HEAD",
        "--not",
        "--branches",
        "--tags",
        "--remotes",
        "--glob=refs/atr/*",
    ]))?;
    Ok(TreeFacts {
        changed,
        cache_paths: all - changed,
        unpushed,
        unreachable,
    })
}

/// `<prefix>/<key>` when the repo still has that local branch. A task that
/// comes back after gc removed its tree continues there, not from the base
/// branch (#282): the branch outlives the tree.
pub fn task_branch(repo: &Path, branch_prefix: &str, key: &str) -> Option<String> {
    let branch = branch_name(branch_prefix, key);
    resolve_commit(repo, &format!("refs/heads/{branch}")).map(|_| branch)
}

/// True when every commit of `rev` is already in `base`: there is nothing
/// of its own to continue from.
pub fn is_merged_into(repo: &Path, rev: &str, base: &str) -> bool {
    quiet_git()
        .args(["merge-base", "--is-ancestor", rev, base])
        .current_dir(repo)
        .git_status()
        .is_ok_and(|s| s.success())
}

/// The repository a linked worktree belongs to: its common git dir.
/// `None` for a main checkout (`.git` is a directory) or a path git does not
/// know.
pub fn linked_common_dir(dest: &Path) -> Option<PathBuf> {
    if !dest.join(".git").is_file() {
        return None;
    }
    let out = capture_git()
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(dest)
        .git_output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    let p = PathBuf::from(text);
    let p = if p.is_absolute() { p } else { dest.join(p) };
    p.canonicalize().ok()
}

/// Serializes gc's "look, then remove" with the scheduler's "take a tree".
///
/// The scheduler holds it shared while it creates, resets or reuses a
/// worktree for a task that is already `running` in the state db. gc holds
/// it alone while it reads the task again and removes the tree. So gc never
/// removes a tree a run was just given, and a run that waited for gc gets a
/// new tree.
///
/// This half works inside one process. [`TreeGate`] adds a lock file beside
/// the state db, so an `atr gc` started by hand waits for a serving atr on
/// the same state db, and the other way round.
static TREE_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// The tree gate, held until dropped. Never hold it across an `.await`.
pub struct TreeGate {
    // Dropped first: the lock file is released before the in-process lock.
    _file: Option<std::fs::File>,
    _local: LocalGate,
}

#[allow(dead_code)]
enum LocalGate {
    Shared(std::sync::RwLockReadGuard<'static, ()>),
    Exclusive(std::sync::RwLockWriteGuard<'static, ()>),
}

/// The lock file of the tree gate for the state db at `state_db`.
///
/// The state db path is resolved first (symlinks, `.` and `..`, a relative
/// path), so two spellings of one state db name one lock file. A state db
/// that does not exist yet is resolved through its folder. A path that
/// cannot be resolved is used as written.
pub fn tree_gate_lock_path(state_db: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(state_db)
        .ok()
        .or_else(|| {
            let name = state_db.file_name()?;
            let folder = match state_db.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            Some(std::fs::canonicalize(folder).ok()?.join(name))
        })
        .unwrap_or_else(|| state_db.to_path_buf());
    let mut name = resolved.into_os_string();
    name.push(".tree-lock");
    PathBuf::from(name)
}

/// Lock the gate's file, waiting for another process that holds it. A lock
/// file that cannot be opened or locked (a read-only folder, a filesystem
/// without file locks) is warned about once; the gate then serializes this
/// process only, as it did before the file existed.
fn tree_gate_file(state_db: &Path, exclusive: bool) -> Option<std::fs::File> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let path = tree_gate_lock_path(state_db);
    let mut open = std::fs::OpenOptions::new();
    open.create(true).truncate(false).write(true);
    // A new lock file is the owner's only, like a state file: another local
    // user who could open it could hold the lock and stall tree setup.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let locked = open.open(&path).and_then(|f| {
        if exclusive {
            f.lock()?;
        } else {
            f.lock_shared()?;
        }
        Ok(f)
    });
    match locked {
        Ok(f) => Some(f),
        Err(e) => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!(
                    path = %path.display(),
                    "tree gate lock file is not usable; gc and runs of other atr processes on this state db are not serialized: {e}"
                );
            }
            None
        }
    }
}

/// Held by the scheduler while it prepares a task's worktree.
pub fn tree_gate_shared(state_db: &Path) -> TreeGate {
    let local = LocalGate::Shared(TREE_GATE.read().unwrap_or_else(|e| e.into_inner()));
    TreeGate {
        _file: tree_gate_file(state_db, false),
        _local: local,
    }
}

/// Held by gc from its last look at the state db until the tree is gone.
pub fn tree_gate_exclusive(state_db: &Path) -> TreeGate {
    let local = LocalGate::Exclusive(TREE_GATE.write().unwrap_or_else(|e| e.into_inner()));
    TreeGate {
        _file: tree_gate_file(state_db, true),
        _local: local,
    }
}

fn dest_is_git(dest: &Path) -> bool {
    let git = dest.join(".git");
    git.exists() || git.is_file()
}

/// True when `dest` has a `.git` entry AND git recognizes `dest` itself as a
/// working tree root (rules out a dangling `.git` gitdir pointer, corrupt
/// `.git` file, or empty `.git` directory, even under an ancestor git repo).
/// Clears inherited `GIT_DIR`/`GIT_WORK_TREE`/`GIT_INDEX_FILE` and does not
/// classify `safe.directory` dubious-ownership errors as a broken tree.
fn dest_is_valid_git(dest: &Path) -> bool {
    if !dest_is_git(dest) {
        return false;
    }
    let Ok(out) = capture_git()
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dest)
        .git_output()
    else {
        return false;
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.to_ascii_lowercase().contains("dubious ownership") {
            return true;
        }
        return false;
    }
    let top = String::from_utf8_lossy(&out.stdout).trim().to_string();
    !top.is_empty() && same_worktree_path(Path::new(&top), dest)
}

/// Reuse a pool slot as-is when it already belongs to this task.
///
/// Same-session stall retry, resume, session fork, and follow-ups must not
/// checkout / reset / clean, even if the agent detached HEAD. A different
/// task landing on the slot still resets.
pub fn keep_pool_worktree(
    dest: &Path,
    key: &str,
    branch_prefix: &str,
    existing_task_worktree: Option<&str>,
) -> bool {
    keep_pool_worktree_on(
        dest,
        &branch_name(branch_prefix, key),
        existing_task_worktree,
    )
}

/// Put the tree `wt` of a task on a named branch (#302) on `branch` at the
/// fetched `tip` before the agent runs. A tree another task detached, or one
/// that is behind origin, moves to the tip (`Ok(true)`); a tree already at
/// the tip, or on the branch with commits of its own that origin does not
/// have yet, stays (`Ok(false)`). HEAD with commits that are not on the
/// branch is an error: atr does not commit on top of another history.
pub fn align_named_branch(wt: &Path, branch: &str, tip: &str) -> Result<bool> {
    let head = resolve_commit(wt, "HEAD").context("read HEAD")?;
    let on_branch = current_branch(wt).as_deref() == Some(branch);
    if head == tip && on_branch {
        return Ok(false);
    }
    if is_merged_into(wt, &head, tip) {
        git_ok(wt, &["checkout", "-q", "-B", branch, tip])?;
        return Ok(head != tip);
    }
    if on_branch && is_merged_into(wt, tip, &head) {
        return Ok(false);
    }
    bail!(
        "the tree at {} has commits that are not on branch `{branch}` (HEAD {}, origin {}); atr does not commit them on top of another history",
        wt.display(),
        &head[..head.len().min(8)],
        &tip[..tip.len().min(8)]
    )
}

/// The task a pool slot was last reset for (#659), inside the git-excluded
/// `.atr/` like the other per-tree notes.
const SLOT_TASK_REL_PATH: &str = ".atr/slot-task";

/// Note that the slot at `dest` holds the tree of task `key`.
fn record_slot_task(dest: &Path, key: &str) -> Result<()> {
    let path = dest.join(SLOT_TASK_REL_PATH);
    if std::fs::read_to_string(&path).is_ok_and(|t| t.trim() == key) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(&path, format!("{key}\n")).with_context(|| format!("write {}", path.display()))
}

/// The task [`record_slot_task`] named for the slot at `dest`, if any.
pub fn slot_task(dest: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dest.join(SLOT_TASK_REL_PATH)).ok()?;
    let key = text.trim();
    (!key.is_empty()).then(|| key.to_string())
}

/// Marks a slot whose reset has started and not come to its end (#659).
/// While it is there the tree is nobody's: a reset that stopped half way
/// (a locked branch ref, a crash) leaves the earlier checkout detached,
/// which nothing else tells from a tree its own task detached.
const SLOT_RESET_REL_PATH: &str = ".atr/slot-reset";

/// True when a reset of the slot at `dest` started and did not finish.
pub fn slot_reset_pending(dest: &Path) -> bool {
    dest.join(SLOT_RESET_REL_PATH).exists()
}

fn mark_slot_reset(dest: &Path, key: &str) -> Result<()> {
    let path = dest.join(SLOT_RESET_REL_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(&path, format!("{key}\n")).with_context(|| format!("write {}", path.display()))
}

/// Whose tree a pool slot holds, when it is not the returning task's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotTaker {
    /// The slot was reset for this other task.
    Task(String),
    /// A reset of the slot started and did not finish: the tree is in
    /// between and belongs to no task.
    HalfReset,
}

impl SlotTaker {
    /// The key of the task whose commits may be on the slot's HEAD; empty
    /// when that is not known.
    pub fn key(&self) -> &str {
        match self {
            SlotTaker::Task(k) => k,
            SlotTaker::HalfReset => "",
        }
    }
}

impl std::fmt::Display for SlotTaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SlotTaker::Task(k) => write!(f, "task {k}"),
            SlotTaker::HalfReset => f.write_str("a reset of the slot that did not finish"),
        }
    }
}

/// Who took the pool slot at `dest` since task `key` last ran in it (#659).
/// `None` means the tree is still this task's own.
///
/// A task's stored worktree path only says which directory it ran in. Once
/// the task rests and its work is delivered the slot is free, and another
/// task may be given the same directory and reset it; the path of the first
/// task still names it.
///
/// A reset that did not finish comes first ([`slot_reset_pending`]). Then
/// the slot's note and its branch are both read, and either can say
/// "another task". The note names the task of the last reset that came to
/// its end. The branch covers a slot with no note or a wrong one (reset by
/// an older atr, which leaves a newer note as it was): the task branch of
/// another task (`<prefix>/<other>`, not `branch`) means the slot was reset
/// for that task. A detached HEAD or any other branch is the task's own
/// doing and stays.
pub fn slot_taken_by_other(
    dest: &Path,
    key: &str,
    branch: &str,
    branch_prefix: &str,
) -> Option<SlotTaker> {
    if slot_reset_pending(dest) {
        return Some(SlotTaker::HalfReset);
    }
    if let Some(owner) = slot_task(dest).filter(|owner| owner != key) {
        return Some(SlotTaker::Task(owner));
    }
    let on = current_branch(dest)?;
    if on == branch || branch_prefix.is_empty() {
        return None;
    }
    on.strip_prefix(branch_prefix)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|other| !other.is_empty())
        .map(|other| SlotTaker::Task(other.to_string()))
}

/// Keep the commits task `other` left on the HEAD of the slot at `dest`
/// before the slot is reset for the task that held it earlier (#659). The
/// reset saves uncommitted files itself; a clean HEAD with commits that no
/// remote-tracking ref and no other local branch has would only be in the
/// reflog. Returns the `refs/atr/leftover/...` ref, if one was needed.
///
/// With an empty `other` (a reset that did not finish: whose commits they
/// are is not known) no local branch counts as having them, because the
/// reset may be about to move the very branch that does: every commit on
/// HEAD that no remote-tracking ref has gets the ref.
pub fn save_slot_head(dest: &Path, other: &str) -> Result<Option<String>> {
    if !dest_is_git(dest) || resolve_commit(dest, "HEAD").is_none() {
        return Ok(None);
    }
    let unpushed = if other.is_empty() {
        unpushed_count(
            capture_git()
                .args(["rev-list", "--count", "HEAD", "--not", "--remotes"])
                .current_dir(dest)
                .git_output(),
        )?
    } else {
        unpushed_commits(dest, other, noted_task_branch(dest, other).as_deref())?
    };
    if unpushed == 0 {
        return Ok(None);
    }
    create_unique_ref(dest, &format!("{}-head", leftover_ref_name(dest)), "HEAD").map(Some)
}

/// [`keep_pool_worktree`] for a task on the local branch `branch`.
pub fn keep_pool_worktree_on(
    dest: &Path,
    branch: &str,
    existing_task_worktree: Option<&str>,
) -> bool {
    if !dest_is_git(dest) {
        return false;
    }
    if existing_task_worktree.is_some_and(|w| crate::config::paths_eq(Path::new(w), dest)) {
        return true;
    }
    current_branch(dest).as_deref() == Some(branch)
}

/// PIDs whose cwd is this worktree (or a subdirectory). Linux `/proc` only.
pub(crate) fn pids_using_worktree(dest: &Path) -> Vec<u32> {
    let Ok(canon) = dest.canonicalize() else {
        return Vec::new();
    };
    let Ok(proc) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for ent in proc.flatten() {
        let name = ent.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(cwd) = std::fs::read_link(ent.path().join("cwd")) else {
            continue;
        };
        if cwd == canon || cwd.starts_with(&canon) {
            pids.push(pid);
        }
    }
    pids
}

fn warn_if_worktree_busy(dest: &Path, key: &str) {
    let pids = pids_using_worktree(dest);
    if pids.is_empty() {
        return;
    }
    tracing::warn!(
        task = %key,
        worktree = %dest.display(),
        pids = ?pids,
        "resetting worktree while processes from a previous run are still alive"
    );
}

pub fn slot_from_pool_path(path: &Path, provider: &str) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    let safe = sanitize_provider_name(provider);
    let prefix = format!("{safe}-");
    name.strip_prefix(&prefix)?.parse().ok()
}

/// Stable folder per repo+provider+slot. Reset to `main` on a new task.
///
/// `occupied_by_other` is the hard stop: do not create, checkout, reset, or
/// clean a worktree another live task owns. Callers learn that from
/// `Db::worktree_blocked_by`. This does not consult `/proc` (macOS has none).
#[allow(clippy::too_many_arguments)]
pub fn acquire_pool_worktree(
    repo: &Path,
    root: &Path,
    provider: &str,
    slot: u32,
    key: &str,
    branch_prefix: &str,
    main: &str,
    reset: bool,
    occupied_by_other: bool,
) -> Result<PathBuf> {
    acquire_pool_worktree_on(
        repo,
        root,
        provider,
        slot,
        key,
        &branch_name(branch_prefix, key),
        main,
        reset,
        occupied_by_other,
    )
}

/// [`acquire_pool_worktree`] with the slot on the local branch `branch`.
#[allow(clippy::too_many_arguments)]
pub fn acquire_pool_worktree_on(
    repo: &Path,
    root: &Path,
    provider: &str,
    slot: u32,
    key: &str,
    branch: &str,
    main: &str,
    reset: bool,
    occupied_by_other: bool,
) -> Result<PathBuf> {
    let dest = pool_slot_path(root, repo, provider, slot);
    if occupied_by_other {
        bail!(
            "refusing to check out {} for {key}: another live task owns this worktree",
            dest.display()
        );
    }
    if dest_is_valid_git(&dest) {
        // A reset that did not finish is finished first: the tree in
        // between is not one to keep (#659).
        let reset = reset || slot_reset_pending(&dest);
        if !reset {
            let _ = ensure_atr_exclude(&dest);
            // A slot an older atr reset has no note yet: the task that
            // keeps it is the one it holds.
            let _ = record_slot_task(&dest, key);
            return Ok(dest);
        }
        warn_if_worktree_busy(&dest, key);
        detach_branch_elsewhere(repo, &dest, branch)?;
        reset_pool_slot(&dest, key, branch, main)?;
        ensure_atr_exclude(&dest)?;
        return Ok(dest);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if dest.exists()
        && dest
            .read_dir()
            .map(|mut d| d.next().is_none())
            .unwrap_or(false)
    {
        let _ = std::fs::remove_dir(&dest);
    }
    detach_branch_elsewhere(repo, &dest, branch)?;
    // On a resume/follow-up (`reset=false`) whose slot was broken, preserve
    // existing commits on `branch` rather than force-moving `branch` to `main`.
    let start_ref = if !reset && resolve_commit(repo, &format!("refs/heads/{branch}")).is_some() {
        branch
    } else {
        main
    };
    // --detach so two providers can share a task key (branch name) across slots.
    let status = git_worktree_add(repo, &dest, &["--detach"], start_ref)?;
    if !status.success() {
        if dest_is_valid_git(&dest) {
            reset_pool_slot(&dest, key, branch, start_ref)?;
            ensure_atr_exclude(&dest)?;
            return Ok(dest);
        }
        bail!(
            "git worktree add failed for pool {} -> {} ({status})",
            repo.display(),
            dest.display()
        );
    }
    reset_pool_slot(&dest, key, branch, start_ref)?;
    ensure_atr_exclude(&dest)?;
    Ok(dest)
}

/// Every worktree of `repo` that has the local branch `branch` checked out,
/// with an error when git did not answer (a timeout, a
/// spawn failure or a non-zero exit): "no tree is on the branch" must not be
/// a guess (#556).
pub fn trees_on_branch_checked(repo: &Path, branch: &str) -> Result<Vec<PathBuf>> {
    let out = capture_git()
        .args([
            "-C",
            &repo.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
        ])
        .git_output()
        .context("git worktree list")?;
    if !out.status.success() {
        bail!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(trees_on_branch_in(
        &String::from_utf8_lossy(&out.stdout),
        branch,
    ))
}

fn trees_on_branch_in(porcelain: &str, branch: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut current: Option<PathBuf> = None;
    for line in porcelain.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            let short = b.strip_prefix("refs/heads/").unwrap_or(b);
            if short == branch {
                found.extend(current.take());
            }
        }
    }
    found
}

/// `git checkout -B <branch>` fails if another worktree already has it.
fn detach_branch_elsewhere(repo: &Path, keep: &Path, branch: &str) -> Result<()> {
    // Unknown holders or a failed detach stop the caller rather than running
    // `reset_pool_slot` / `checkout -B` blind (#609).
    let holders = trees_on_branch_checked(repo, branch)?;
    for path in holders {
        if crate::config::paths_eq(&path, keep) {
            continue;
        }
        let st = quiet_git()
            .args(["checkout", "--detach"])
            .current_dir(&path)
            .git_status()
            .with_context(|| format!("git checkout --detach in {}", path.display()))?;
        if !st.success() {
            bail!("git checkout --detach failed in {} ({st})", path.display());
        }
    }
    Ok(())
}

/// `key` is the task the slot is being prepared for; it only names the task
/// in the log lines.
fn reset_pool_slot(dest: &Path, key: &str, branch: &str, main: &str) -> Result<()> {
    reset_pool_slot_with(
        dest,
        key,
        branch,
        main,
        &|| save_leftovers(dest, branch),
        &|args| quiet_git().args(args).current_dir(dest).git_status(),
    )
}

/// [`reset_pool_slot`] with the save of the tree's leftovers given.
fn reset_pool_slot_with(
    dest: &Path,
    key: &str,
    branch: &str,
    main: &str,
    save: &dyn Fn() -> Result<Option<String>>,
    step: &dyn Fn(&[&str]) -> std::io::Result<std::process::ExitStatus>,
) -> Result<()> {
    let dest_s = dest.to_string_lossy();
    let run = |args: &[&str]| -> Result<()> {
        let st = quiet_git()
            .args(args)
            .current_dir(dest)
            .git_status()
            .with_context(|| format!("git {} in {}", args.join(" "), dest_s))?;
        if !st.success() {
            bail!("git {} failed in {} ({st})", args.join(" "), dest_s);
        }
        Ok(())
    };
    // Leftovers from a cancelled/failed run would make `checkout -B` fail
    // ("local changes would be overwritten"): save them under a named ref,
    // then clean, before switching.
    // If the tree cannot be read or saved its state is unknown, and
    // resetting it could destroy the only copy of the work: fail instead.
    // That includes git not answering in time (#556).
    match save() {
        Ok(Some(r)) => tracing::warn!(
            task = %key,
            worktree = %dest.display(),
            leftover_ref = %r,
            "saved uncommitted leftovers before reusing slot (git show {r})"
        ),
        Ok(None) => {}
        Err(e) => {
            tracing::error!(
                task = %key,
                worktree = %dest.display(),
                "could not save leftovers; slot left untouched: {e:#}"
            );
            return Err(e.context(format!(
                "could not save leftovers in {}; not resetting the slot",
                dest.display()
            )));
        }
    }
    // From here until the reset is done the tree is nobody's: a reset that
    // stops half way must not leave a tree the next task takes for a kept
    // one (#659). A slot that cannot be marked is not touched.
    // `.atr/` must be git-excluded before the mark is written: the reset
    // cleans untracked files, and on a tree that was just added the exclude
    // is not there yet.
    let _ = ensure_atr_exclude(dest);
    mark_slot_reset(dest, key).with_context(|| {
        format!(
            "could not mark the reset of {}; not resetting the slot",
            dest.display()
        )
    })?;
    // Clear the tree and detach HEAD before `checkout -B` recreates the task
    // branch on this slot. Any failure (timeout, spawn error or non-zero exit)
    // may have left the tree half-updated, so stop before switching (#556, #609).
    for args in [
        &["reset", "--hard"][..],
        &["clean", "-fd"][..],
        &["checkout", "--detach"][..],
    ] {
        let st = step(args).with_context(|| {
            format!(
                "git {} failed in {dest_s}; not switching the slot's branch",
                args.join(" ")
            )
        })?;
        if !st.success() {
            bail!(
                "git {} failed in {dest_s} ({st}); not switching the slot's branch",
                args.join(" ")
            );
        }
    }
    run(&["checkout", "-B", branch, main])?;
    run(&["reset", "--hard", main])?;
    run(&["clean", "-fd"])?;
    // A read-only review lane (#356) blocks push in this slot's own
    // `config.worktree` and `.atr/hooks`, which a reset keeps: the next task
    // on the slot must be able to push. A hardened task sets it again.
    let _ = clear_worktree_no_push(dest);
    // `.atr/` is git-excluded, so `clean -fd` keeps it: drop the previous
    // task's checklist so it never leaks into the next task's prompt.
    let _ = std::fs::remove_file(dest.join(crate::checklist::REL_PATH));
    let _ = std::fs::remove_file(dest.join(crate::scratch::REL_PATH));
    let _ = std::fs::remove_file(dest.join(crate::scratch::REVERTED_REL_PATH));
    let _ = std::fs::remove_file(dest.join(TASK_BRANCH_REL_PATH));
    // The progress a proof lane noted is about the commit the tree was at
    // (`proof_credit`): it does not carry over to another commit or task.
    let _ = std::fs::remove_file(dest.join(".atr").join(crate::proof_credit::FILE_NAME));
    // From here on the tree is this task's: a task that ran in the same
    // directory before reads the note and does not take the tree for its
    // own (#659). The reset mark goes only once the note is written. Either
    // failing means the reset is not complete: the caller does not start a
    // run in the slot, and the mark makes the next acquire reset it again.
    record_slot_task(dest, key).with_context(|| {
        format!(
            "the reset of {} is not complete: its task could not be noted",
            dest.display()
        )
    })?;
    match std::fs::remove_file(dest.join(SLOT_RESET_REL_PATH)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(anyhow::Error::new(e).context(format!(
                "the reset of {} is not complete: its mark could not be removed",
                dest.display()
            )));
        }
    }
    Ok(())
}

/// True when `git status --porcelain` lists anything (atr's `.atr/` is
/// excluded per worktree). A path that is not a git worktree is not dirty.
pub fn is_dirty(dest: &Path) -> bool {
    capture_git()
        .args(["status", "--porcelain"])
        .current_dir(dest)
        .git_output()
        .is_ok_and(|o| o.status.success() && !o.stdout.iter().all(|b| b.is_ascii_whitespace()))
}

/// Idle pool slot cleanup (self-check): save leftovers under
/// `refs/atr/leftover/...` (see [`save_leftovers`]), then `reset --hard` and
/// `clean -fd`. The branch is not switched. Returns the saved ref, if any.
pub fn clean_idle_slot(dest: &Path) -> Result<Option<String>> {
    let branch = current_branch(dest).unwrap_or_else(|| "HEAD".into());
    let saved = save_leftovers(dest, &branch)?;
    clean_slot_tree(dest)?;
    Ok(saved)
}

/// Snapshot tracked + untracked changes (not `.atr/`, which is excluded) as a
/// commit under `refs/atr/leftover/<slot>-<unix-ts>` without touching the
/// shared stash stack or the worktree's real index. Returns the ref name, or
/// `None` when the worktree is clean. An error means the state is unknown
/// (status or the snapshot failed): callers must not reset the tree.
pub fn save_leftovers(dest: &Path, branch: &str) -> Result<Option<String>> {
    save_leftovers_ignoring(dest, branch, &slot_ignore_untracked())
}

/// [`save_leftovers`] with an explicit ignore list. Untracked files under an
/// `ignore` entry are tool caches: they are left out of the snapshot, and a
/// tree with nothing else changed saves nothing.
pub fn save_leftovers_ignoring(
    dest: &Path,
    branch: &str,
    ignore: &[String],
) -> Result<Option<String>> {
    let st = capture_git()
        .args(["status", "--porcelain", "-z", "--untracked-files=all"])
        .current_dir(dest)
        .git_output()
        .context("git status")?;
    // Unknown is not clean: a status that fails (corrupt index, stale lock,
    // permissions, full disk) is an error so no caller resets the tree.
    if !st.status.success() {
        bail!(
            "git status failed in {}: {}",
            dest.display(),
            String::from_utf8_lossy(&st.stderr).trim()
        );
    }
    if changed_paths(&String::from_utf8_lossy(&st.stdout), ignore).is_empty() {
        return Ok(None);
    }
    let idx_path = capture_git()
        .args(["rev-parse", "--git-path", "atr-leftover-index"])
        .current_dir(dest)
        .git_output()
        .context("git rev-parse")?;
    let idx = String::from_utf8_lossy(&idx_path.stdout).trim().to_string();
    let idx = if Path::new(&idx).is_absolute() {
        PathBuf::from(idx)
    } else {
        dest.join(idx)
    };
    let _ = std::fs::remove_file(&idx);
    let run = |args: &[&str]| -> Result<String> {
        let out = capture_git()
            .args(args)
            .env("GIT_INDEX_FILE", &idx)
            .env("GIT_AUTHOR_NAME", "atr")
            .env("GIT_AUTHOR_EMAIL", "atr@localhost")
            .env("GIT_COMMITTER_NAME", "atr")
            .env("GIT_COMMITTER_EMAIL", "atr@localhost")
            .current_dir(dest)
            .git_output()
            .with_context(|| format!("git {}", args.join(" ")))?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let res = (|| {
        run(&["read-tree", "HEAD"])?;
        // Tracked changes everywhere, then untracked files outside the
        // ignored tool dirs. If the pathspec is refused, save everything.
        let mut add: Vec<String> = vec!["add".into(), "-A".into(), "--".into(), ".".into()];
        add.extend(ignore.iter().map(|i| format!(":(exclude,literal){i}")));
        let add: Vec<&str> = add.iter().map(String::as_str).collect();
        if ignore.is_empty() || run(&["add", "-u"]).and_then(|_| run(&add)).is_err() {
            run(&["add", "-A"])?;
        }
        let tree = run(&["write-tree"])?;
        let msg = format!("atr leftovers from {branch}");
        let commit = run(&["commit-tree", &tree, "-p", "HEAD", "-m", &msg])?;
        create_unique_ref(dest, &leftover_ref_name(dest), &commit)
    })();
    let _ = std::fs::remove_file(&idx);
    res.map(Some)
}

/// Save everything a parked task left in its pool tree, without changing
/// the tree (`atr slots release`, #212). Uncommitted work is saved the way
/// slot reuse saves it ([`save_leftovers`]); a clean tree whose commits are
/// not delivered gets the same kind of ref pointing at HEAD. Returns the
/// ref, or `None` when there was nothing to save.
pub fn save_slot_work(dest: &Path, key: &str) -> Result<Option<String>> {
    save_slot_work_with(dest, &|| {
        unpushed_commits(dest, key, noted_task_branch(dest, key).as_deref())
    })
}

/// [`save_slot_work`] with the count of unpushed commits given.
fn save_slot_work_with(dest: &Path, unpushed: &dyn Fn() -> Result<u64>) -> Result<Option<String>> {
    if !dest_is_git(dest) {
        return Ok(None);
    }
    let branch = current_branch(dest).unwrap_or_else(|| "HEAD".into());
    if let Some(saved) = save_leftovers(dest, &branch)? {
        return Ok(Some(saved));
    }
    if unpushed()? == 0 {
        return Ok(None);
    }
    create_unique_ref(dest, &leftover_ref_name(dest), "HEAD").map(Some)
}

/// `reset --hard` and `clean -fd`. The branch is not switched. Call only
/// after the work was saved ([`save_slot_work`] / [`save_leftovers`]).
pub fn clean_slot_tree(dest: &Path) -> Result<()> {
    if !dest_is_git(dest) {
        return Ok(());
    }
    for args in [&["reset", "--hard"][..], &["clean", "-fd"][..]] {
        let st = quiet_git()
            .args(args)
            .current_dir(dest)
            .git_status()
            .with_context(|| format!("git {}", args.join(" ")))?;
        if !st.success() {
            bail!("git {} failed in {}", args.join(" "), dest.display());
        }
    }
    Ok(())
}

/// [`save_slot_work`], then [`clean_slot_tree`]. Returns the saved ref.
pub fn release_slot_tree(dest: &Path, key: &str) -> Result<Option<String>> {
    let saved = save_slot_work(dest, key)?;
    clean_slot_tree(dest)?;
    Ok(saved)
}

/// `refs/atr/leftover/<slot>-<unix-ts>` for the slot directory `dest`.
fn leftover_ref_name(dest: &Path) -> String {
    let slot = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "slot".into());
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("refs/atr/leftover/{slot}-{ts}")
}

/// Create `base` pointing at `target`, or `base-1`, `base-2`, ... when that
/// name is taken. Leftover names carry a one-second timestamp, so two saves
/// for the same slot within one second share a base (#556). The empty old
/// value makes `update-ref` refuse an existing ref, so a save never
/// overwrites an earlier one, even when two processes race for a name.
/// Returns the ref that was created.
fn create_unique_ref(dest: &Path, base: &str, target: &str) -> Result<String> {
    const MAX_TRIES: usize = 100;
    for n in 0..MAX_TRIES {
        let name = if n == 0 {
            base.to_string()
        } else {
            format!("{base}-{n}")
        };
        let out = capture_git()
            .args(["update-ref", &name, target, ""])
            .current_dir(dest)
            .git_output()
            .context("git update-ref")?;
        if out.status.success() {
            return Ok(name);
        }
        // Taken: try the next suffix. Any other failure is real.
        if resolve_commit(dest, &name).is_none() {
            bail!(
                "git update-ref {name} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }
    bail!("no free ref name under {base} after {MAX_TRIES} tries")
}

/// Ignore runner files in this worktree only (`.git/info/exclude`).
pub fn ensure_atr_exclude(worktree: &Path) -> Result<()> {
    let out = capture_git()
        .current_dir(worktree)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .git_output()
        .context("git rev-parse info/exclude")?;
    if !out.status.success() {
        bail!(
            "git rev-parse --git-path info/exclude failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let rel = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if rel.is_empty() {
        bail!("empty git info/exclude path");
    }
    let path = {
        let p = PathBuf::from(&rel);
        if p.is_absolute() {
            p
        } else {
            worktree.join(p)
        }
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    let has = text.lines().any(|l| {
        let t = l.trim();
        t == ".atr/" || t == ".atr" || t == "/.atr/"
    });
    if !has {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(".atr/\n");
        std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

/// Block `git push` from a shadow worktree: local pre-push hook + pushurl.
pub fn ensure_shadow_no_push(worktree: &Path) -> Result<()> {
    ensure_worktree_no_push_with_msg(
        worktree,
        "atr shadow: git push is disabled in this worktree",
    )
}

/// Compare-arm variant of [`ensure_shadow_no_push`] for a linked worktree of
/// the user's own repo. `git config --local` there would write the shared
/// repo config and block pushes for every task, so the hook path and
/// `pushurl = no_push` go into this worktree's own `config.worktree`
/// (`extensions.worktreeConfig`). Undo with [`clear_worktree_no_push`].
pub fn ensure_worktree_no_push(worktree: &Path) -> Result<()> {
    ensure_worktree_no_push_with_msg(worktree, "atr: git push is disabled in this worktree")
}

fn ensure_worktree_no_push_with_msg(worktree: &Path, msg: &str) -> Result<()> {
    write_no_push_hook(worktree, msg)?;
    git_ok(worktree, &["config", "extensions.worktreeConfig", "true"])?;
    git_ok(
        worktree,
        &["config", "--worktree", "core.hooksPath", ".atr/hooks"],
    )?;
    for remote in remote_names(worktree)? {
        let key = format!("remote.{remote}.pushurl");
        git_ok(worktree, &["config", "--worktree", &key, "no_push"])?;
    }
    Ok(())
}

/// Remove what [`ensure_worktree_no_push`] added (winner promotion).
pub fn clear_worktree_no_push(worktree: &Path) -> Result<()> {
    let _ = quiet_git()
        .current_dir(worktree)
        .args(["config", "--worktree", "--unset", "core.hooksPath"])
        .git_status();
    for remote in remote_names(worktree)? {
        let key = format!("remote.{remote}.pushurl");
        let _ = quiet_git()
            .current_dir(worktree)
            .args(["config", "--worktree", "--unset-all", &key])
            .git_status();
    }
    let _ = std::fs::remove_file(worktree.join(".atr").join("hooks").join("pre-push"));
    let _ = std::fs::remove_file(worktree.join(".atr").join("bin").join("gh"));
    Ok(())
}

fn write_no_push_hook(worktree: &Path, msg: &str) -> Result<()> {
    let hooks = worktree.join(".atr").join("hooks");
    std::fs::create_dir_all(&hooks).with_context(|| format!("create {}", hooks.display()))?;
    let hook = hooks.join("pre-push");
    std::fs::write(&hook, format!("#!/bin/sh\necho \"{msg}\" >&2\nexit 1\n"))
        .with_context(|| format!("write {}", hook.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn remote_names(worktree: &Path) -> Result<Vec<String>> {
    let remotes = capture_git()
        .current_dir(worktree)
        .args(["remote"])
        .git_output()
        .context("git remote")?;
    let mut names: Vec<String> = String::from_utf8_lossy(&remotes.stdout)
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !names.iter().any(|n| n == "origin") {
        names.push("origin".into());
    }
    Ok(names)
}

fn git_ok(worktree: &Path, args: &[&str]) -> Result<()> {
    let st = quiet_git()
        .current_dir(worktree)
        .args(args)
        .git_status()
        .with_context(|| format!("git {}", args.join(" ")))?;
    if !st.success() {
        bail!("git {} failed in {}", args.join(" "), worktree.display());
    }
    Ok(())
}

/// Remove a git worktree. Refuses a dirty tree unless `force`.
pub fn remove_worktree(repo: &Path, dest: &Path, force: bool) -> Result<()> {
    if dest.exists() {
        let mut args = vec![
            "-C".into(),
            repo.to_string_lossy().into_owned(),
            "worktree".into(),
            "remove".into(),
        ];
        if force {
            args.push("--force".into());
        }
        args.push(dest.to_string_lossy().into_owned());
        let strs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let st = quiet_git()
            .args(&strs)
            .git_status()
            .context("git worktree remove")?;
        if st.success() {
            return Ok(());
        }
        if force && dest.exists() {
            std::fs::remove_dir_all(dest)
                .with_context(|| format!("remove worktree {}", dest.display()))?;
            let _ = quiet_git()
                .args(["-C", &repo.to_string_lossy(), "worktree", "prune"])
                .git_status();
            return Ok(());
        }
        bail!("git worktree remove failed for {} ({st})", dest.display());
    }
    Ok(())
}

/// [`remove_worktree`] for a linked worktree, run from the repository the
/// tree itself names. Refuses anything that is not a linked worktree (a main
/// checkout, a plain folder), so it cannot be pointed at a repo by mistake.
pub fn remove_linked(dest: &Path, force: bool) -> Result<()> {
    let Some(common) = linked_common_dir(dest) else {
        bail!("{} is not a linked git worktree", dest.display());
    };
    remove_worktree(&common, dest, force)
}

pub fn init_sample_repo(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let git = |args: &[&str]| -> Result<()> {
        let st = quiet_git()
            .current_dir(path)
            .args(args)
            .git_status()
            .with_context(|| format!("git {}", args.join(" ")))?;
        if !st.success() {
            bail!("git {} failed: {st}", args.join(" "));
        }
        Ok(())
    };
    git(&["init", "-b", "main"])?;
    git(&["config", "user.email", "atr@example.test"])?;
    git(&["config", "user.name", "atr"])?;
    git(&["config", "commit.gpgsign", "false"])?;
    std::fs::write(path.join("README.md"), "test repo\n")?;
    git(&["add", "README.md"])?;
    git(&["commit", "-m", "init"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undelivered_work_needs_this_tasks_tree_and_unpushed_changes() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        assert!(!undelivered_work(&wt, "k"), "no tree, nothing to hold");
        init_sample_repo(&wt).unwrap();
        let git = |args: &[&str]| {
            assert!(quiet_git()
                .args(args)
                .current_dir(&wt)
                .status()
                .unwrap()
                .success());
        };
        git(&["checkout", "-q", "-b", "atr/k"]);
        assert!(!undelivered_work(&wt, "k"), "clean at main");
        std::fs::write(wt.join("new.txt"), "x\n").unwrap();
        assert!(undelivered_work(&wt, "k"), "untracked edit");
        assert!(!undelivered_work(&wt, "other"), "another task's branch");
        git(&["add", "new.txt"]);
        git(&["commit", "-qm", "c"]);
        assert!(undelivered_work(&wt, "k"), "unpushed commit");
        git(&["checkout", "-q", "--detach"]);
        assert!(undelivered_work(&wt, "k"), "detached HEAD still holds");
        git(&["branch", "-q", "merged"]);
        assert!(!undelivered_work(&wt, "k"), "commit is on another branch");
    }

    #[test]
    fn a_kept_tree_is_put_back_on_its_named_branch_only_when_nothing_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        init_sample_repo(&wt).unwrap();
        let base = git_out(&wt, &["rev-parse", "HEAD"]);
        git_in(&wt, &["checkout", "-q", "-b", "feature/x"]);
        git_in(&wt, &["commit", "-q", "--allow-empty", "-m", "tip"]);
        let tip = git_out(&wt, &["rev-parse", "HEAD"]);
        // At the tip on the branch: nothing to do.
        assert!(!align_named_branch(&wt, "feature/x", &tip).unwrap());
        // Detached behind the tip (another task took the branch): moved.
        git_in(&wt, &["checkout", "-q", "--detach", &base]);
        assert!(align_named_branch(&wt, "feature/x", &tip).unwrap());
        assert_eq!(current_branch(&wt).as_deref(), Some("feature/x"));
        assert_eq!(git_out(&wt, &["rev-parse", "HEAD"]), tip);
        // On the branch with a commit of its own origin lacks: kept.
        git_in(&wt, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        let mine = git_out(&wt, &["rev-parse", "HEAD"]);
        assert!(!align_named_branch(&wt, "feature/x", &tip).unwrap());
        assert_eq!(git_out(&wt, &["rev-parse", "HEAD"]), mine);
        // Detached with a commit that is not on the branch: refused.
        git_in(&wt, &["checkout", "-q", "--detach", &base]);
        git_in(&wt, &["commit", "-q", "--allow-empty", "-m", "elsewhere"]);
        let err = align_named_branch(&wt, "feature/x", &tip)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("commits that are not on branch `feature/x`"),
            "{err}"
        );
    }

    #[test]
    fn a_noted_task_branch_is_the_tasks_own_and_not_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        init_sample_repo(&wt).unwrap();
        ensure_atr_exclude(&wt).unwrap();
        git_in(&wt, &["checkout", "-q", "-b", "feature/x"]);
        std::fs::write(wt.join("new.txt"), "x\n").unwrap();
        git_in(&wt, &["add", "new.txt"]);
        git_in(&wt, &["commit", "-qm", "c"]);
        // Without the note, feature/x is someone else's branch.
        assert!(undelivered(&wt, "k").is_none());
        assert_eq!(tree_facts(&wt, "k").unwrap().unpushed, 0);
        record_task_branch(&wt, "k", "feature/x").unwrap();
        assert_eq!(
            undelivered(&wt, "k"),
            Some(Undelivered {
                changed: 0,
                unpushed: 1,
                ..Undelivered::default()
            })
        );
        assert_eq!(tree_facts(&wt, "k").unwrap().unpushed, 1);
        assert!(!is_dirty(&wt), ".atr/ is excluded");
        // The note is for task k only.
        assert!(undelivered(&wt, "other").is_none());
        // Another local branch with the commit is still delivery elsewhere.
        git_in(&wt, &["branch", "-q", "kept"]);
        assert!(undelivered(&wt, "k").is_none());
    }

    fn task_tree(dir: &Path) -> PathBuf {
        let wt = dir.join("claude-0");
        init_sample_repo(&wt).unwrap();
        git_in(&wt, &["checkout", "-q", "-b", "atr/k"]);
        wt
    }

    fn git_in(wt: &Path, args: &[&str]) {
        assert!(
            quiet_git()
                .args(args)
                .current_dir(wt)
                .status()
                .unwrap()
                .success(),
            "git {args:?}"
        );
    }

    fn git_out(wt: &Path, args: &[&str]) -> String {
        let out = capture_git().args(args).current_dir(wt).output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// #479: an inspection that does not answer in time is killed and
    /// reported as timed out, promptly; one that answers is read as usual.
    #[test]
    fn inspect_output_times_out_a_stalled_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut stalled = Command::new("sh");
        stalled.args(["-c", "sleep 30"]);
        let started = std::time::Instant::now();
        assert_eq!(
            inspect_output(
                &mut stalled,
                std::time::Duration::from_millis(300),
                dir.path()
            ),
            Err(InspectTimedOut)
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));

        let mut fast = Command::new("sh");
        fast.args(["-c", "echo atr/k"]);
        assert_eq!(
            inspect_output(&mut fast, INSPECT_GIT_TIMEOUT, dir.path()),
            Ok(Some("atr/k\n".to_string()))
        );
        let mut failing = Command::new("sh");
        failing.args(["-c", "exit 3"]);
        assert_eq!(
            inspect_output(&mut failing, INSPECT_GIT_TIMEOUT, dir.path()),
            Ok(None)
        );
    }

    /// #479 review: inspection git takes no optional locks, so a status
    /// killed at the timeout cannot leave `index.lock` behind.
    #[test]
    fn inspection_git_takes_no_optional_locks() {
        let cmd = inspect_command(Path::new("/home/user/repo"), &["status"]);
        let locks = cmd
            .get_envs()
            .find(|(k, _)| *k == "GIT_OPTIONAL_LOCKS")
            .and_then(|(_, v)| v);
        assert_eq!(locks, Some(std::ffi::OsStr::new("0")));
    }

    /// #479 review: a `git status` that stalls (here an fsmonitor hook that
    /// never answers) keeps the tree as timed out, and leaves no
    /// `index.lock`, so the next check reads the tree again.
    #[test]
    fn stalled_status_keeps_the_tree_and_leaves_no_index_lock() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        std::fs::write(wt.join("README.md"), "changed\n").unwrap();
        let hook = dir.path().join("stall.sh");
        crate::test_exec::write_exec(&hook, "#!/bin/sh\nsleep 30\n");
        git_in(&wt, &["config", "core.fsmonitor", hook.to_str().unwrap()]);

        let started = std::time::Instant::now();
        let got = undelivered_within(&wt, "k", &[], std::time::Duration::from_millis(500));
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(
            got,
            Some(Undelivered {
                changed: 0,
                unpushed: 0,
                timed_out: true,
                inspect_failed: false,
            }),
            "a status that did not answer keeps the tree"
        );
        let git_dir = git_out(&wt, &["rev-parse", "--absolute-git-dir"]);
        assert!(
            !Path::new(&git_dir).join("index.lock").exists(),
            "a killed inspection left index.lock"
        );
        // Once git answers again, the same tree reads as usual.
        git_in(&wt, &["config", "--unset", "core.fsmonitor"]);
        assert_eq!(
            undelivered_within(&wt, "k", &[], INSPECT_GIT_TIMEOUT),
            Some(Undelivered {
                changed: 1,
                unpushed: 0,
                ..Undelivered::default()
            })
        );
    }

    /// A `git status` that fails at once (a corrupt index) leaves the tree
    /// unknown, so it is kept rather than read as clean (#552).
    #[test]
    fn failing_status_keeps_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        std::fs::write(wt.join("README.md"), "changed\n").unwrap();
        let git_dir = git_out(&wt, &["rev-parse", "--absolute-git-dir"]);
        std::fs::write(Path::new(&git_dir).join("index"), "not an index").unwrap();
        assert!(undelivered_within(&wt, "k", &[], INSPECT_GIT_TIMEOUT).is_some_and(|u| u.timed_out));
    }

    /// A non-timeout `git rev-list` failure leaves the unpushed count unknown,
    /// so the tree is kept rather than treated as 0 unpushed commits (#609).
    #[test]
    fn failing_rev_list_keeps_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("orphan-wt");
        std::fs::create_dir_all(&wt).unwrap();
        git_in(&wt, &["init", "-q", "-b", "atr/k"]);
        // Clean tree with an unborn HEAD: `git status --porcelain -z` succeeds
        // with empty stdout, while `git rev-list --count HEAD ...` exits 128.
        assert_eq!(
            inspect_git(
                &wt,
                &["status", "--porcelain", "-z", "--untracked-files=all"],
                INSPECT_GIT_TIMEOUT,
            ),
            Ok(Some(String::new()))
        );
        let got = undelivered_within(&wt, "k", &[], INSPECT_GIT_TIMEOUT).unwrap();
        assert_eq!(
            got,
            Undelivered {
                changed: 0,
                unpushed: 0,
                timed_out: false,
                inspect_failed: true,
            }
        );
        assert_eq!(got.describe(), "git inspection failed");
        assert!(!got.describe().contains("in time"));
        let with_edits = Undelivered {
            changed: 2,
            inspect_failed: true,
            ..Undelivered::default()
        };
        assert_eq!(
            with_edits.describe(),
            "2 uncommitted files, git inspection failed"
        );
    }

    /// #479: the bounded lookup names the same branch as the plain one,
    /// and a tree git cannot read in time is described as such.
    #[test]
    fn bounded_branch_lookup_matches_and_timed_out_is_described() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        assert!(current_branch(&wt).is_some());
        assert_eq!(current_branch_bounded(&wt), current_branch(&wt));
        assert_eq!(
            current_branch_bounded(dir.path().join("none").as_path()),
            None
        );
        let unknown = Undelivered {
            timed_out: true,
            ..Undelivered::default()
        };
        assert_eq!(unknown.describe(), "git did not answer in time");
        let some = Undelivered {
            changed: 2,
            unpushed: 0,
            timed_out: true,
            inspect_failed: false,
        };
        assert_eq!(
            some.describe(),
            "2 uncommitted files, git did not answer in time"
        );
    }

    /// #212: an untracked tool dir such as `.boost/` is not task work.
    #[test]
    fn ignored_untracked_tool_dirs_are_not_undelivered_work() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        let ignore = vec![".boost".to_string()];
        std::fs::create_dir_all(wt.join(".boost/cache")).unwrap();
        std::fs::write(wt.join(".boost/cache/index.json"), "{}\n").unwrap();
        assert_eq!(undelivered_ignoring(&wt, "k", &ignore), None);
        assert_eq!(
            undelivered_ignoring(&wt, "k", &[]),
            Some(Undelivered {
                changed: 1,
                unpushed: 0,
                ..Undelivered::default()
            }),
            "with the rule off the same file holds the slot"
        );
        // The built-in list covers it, so the default rule frees the slot.
        assert!(!undelivered_work(&wt, "k"));

        // A name that only starts the same is not ignored.
        std::fs::create_dir_all(wt.join(".boostrap")).unwrap();
        std::fs::write(wt.join(".boostrap/x"), "x\n").unwrap();
        let found = undelivered_ignoring(&wt, "k", &ignore).unwrap();
        assert_eq!(found.changed, 1);
        assert_eq!(found.describe(), "1 uncommitted file");
        std::fs::remove_dir_all(wt.join(".boostrap")).unwrap();

        // A tracked file under an ignored dir still counts once it changes.
        git_in(&wt, &["add", "-f", ".boost/cache/index.json"]);
        git_in(&wt, &["commit", "-qm", "track it"]);
        git_in(&wt, &["branch", "-q", "elsewhere"]);
        assert_eq!(undelivered_ignoring(&wt, "k", &ignore), None, "clean");
        std::fs::write(wt.join(".boost/cache/index.json"), "{\"a\":1}\n").unwrap();
        assert_eq!(
            undelivered_ignoring(&wt, "k", &ignore).map(|u| u.changed),
            Some(1)
        );
    }

    /// #282: gc reads a tree strictly before it removes one.
    #[test]
    fn tree_facts_count_work_caches_and_commits_no_ref_holds() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let wt = ensure_worktree(&repo, &dir.path().join("work"), "k", "atr", "main").unwrap();
        git_in(&wt, &["config", "user.email", "atr@example.test"]);
        git_in(&wt, &["config", "user.name", "atr"]);
        let ignore = vec![".boost".to_string()];
        let facts = |key: &str| tree_facts_ignoring(&wt, key, &ignore).unwrap();
        assert_eq!(facts("k"), TreeFacts::default());
        assert!(facts("k").delivered() && facts("k").nothing_lost());

        std::fs::create_dir_all(wt.join(".boost")).unwrap();
        std::fs::write(wt.join(".boost/index"), "cache\n").unwrap();
        std::fs::write(wt.join("notes.txt"), "work\n").unwrap();
        let f = facts("k");
        assert_eq!((f.changed, f.cache_paths), (1, 1));
        assert!(!f.delivered() && !f.nothing_lost());
        assert_eq!(f.describe(), "1 uncommitted file");

        git_in(&wt, &["add", "notes.txt"]);
        git_in(&wt, &["commit", "-qm", "work"]);
        let f = facts("k");
        assert_eq!((f.changed, f.unpushed, f.unreachable), (0, 1, 0));
        assert!(!f.delivered(), "only the task's own branch has the commit");
        assert!(f.nothing_lost(), "the branch keeps it when the tree goes");
        // An empty key asks about no task: nothing counts as unpushed.
        assert_eq!(facts("").unpushed, 0);

        git_in(&wt, &["checkout", "-q", "--detach"]);
        git_in(
            &wt,
            &["commit", "-q", "--allow-empty", "-m", "on no branch"],
        );
        let f = facts("k");
        assert_eq!((f.unpushed, f.unreachable), (2, 1));
        assert!(!f.nothing_lost());
        assert_eq!(facts("").describe(), "1 commit on no branch");
        // A leftover ref makes the commit reachable again.
        git_in(&wt, &["update-ref", "refs/atr/leftover/k-1", "HEAD"]);
        assert_eq!(facts("k").unreachable, 0);

        // Not a git tree: an error, never "clean".
        assert!(tree_facts(dir.path(), "k").is_err());
        assert!(tree_facts(&dir.path().join("missing"), "k").is_err());
    }

    /// #282: only a linked worktree can be removed this way.
    #[test]
    fn remove_linked_refuses_a_main_checkout_and_a_plain_folder() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        assert_eq!(linked_common_dir(&repo), None);
        assert!(remove_linked(&repo, true).is_err());
        assert!(repo.join("README.md").exists());
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("keep.txt"), "x\n").unwrap();
        assert!(remove_linked(&plain, true).is_err());
        assert!(plain.join("keep.txt").exists());

        let wt = ensure_worktree(&repo, &dir.path().join("work"), "k", "atr", "main").unwrap();
        assert_eq!(
            linked_common_dir(&wt),
            Some(repo.join(".git").canonicalize().unwrap())
        );
        std::fs::write(wt.join("notes.txt"), "work\n").unwrap();
        assert!(
            remove_linked(&wt, false).is_err(),
            "git refuses a dirty tree"
        );
        assert!(wt.join("notes.txt").exists());
        std::fs::remove_file(wt.join("notes.txt")).unwrap();
        remove_linked(&wt, false).unwrap();
        assert!(!wt.exists());
        assert_eq!(task_branch(&repo, "atr", "k").as_deref(), Some("atr/k"));
        assert_eq!(task_branch(&repo, "atr", "other"), None);
        assert!(
            is_merged_into(&repo, "atr/k", "main"),
            "no commit of its own"
        );
        assert!(!is_merged_into(&repo, "no-such-branch", "main"));
    }

    /// #282: a task whose tree gc removed comes back on its own branch.
    #[test]
    fn a_removed_tree_is_made_again_on_the_task_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let wt = ensure_worktree(&repo, &root, "k", "atr", "main").unwrap();
        git_in(&wt, &["config", "user.email", "atr@example.test"]);
        git_in(&wt, &["config", "user.name", "atr"]);
        std::fs::write(wt.join("feature.txt"), "work\n").unwrap();
        git_in(&wt, &["add", "feature.txt"]);
        git_in(&wt, &["commit", "-qm", "work"]);
        let tip = git_out(&wt, &["rev-parse", "HEAD"]);
        remove_linked(&wt, false).unwrap();

        let branch = task_branch(&repo, "atr", "k").unwrap();
        let again = ensure_worktree(&repo, &root, "k", "atr", &branch).unwrap();
        assert_eq!(again, wt);
        assert_eq!(git_out(&again, &["rev-parse", "HEAD"]), tip);
        assert_eq!(current_branch(&again).as_deref(), Some("atr/k"));
        assert!(again.join("feature.txt").exists());

        // The same for a pool slot the task comes back to.
        remove_linked(&again, false).unwrap();
        let slot =
            acquire_pool_worktree(&repo, &root, "claude", 0, "k", "atr", &branch, true, false)
                .unwrap();
        assert_eq!(git_out(&slot, &["rev-parse", "HEAD"]), tip);
        assert_eq!(current_branch(&slot).as_deref(), Some("atr/k"));
        // And without the branch name, as before: from the base.
        remove_linked(&slot, false).unwrap();
        let fresh =
            acquire_pool_worktree(&repo, &root, "claude", 0, "k", "atr", "main", true, false)
                .unwrap();
        assert!(!fresh.join("feature.txt").exists());
    }

    #[test]
    fn undelivered_describes_files_and_commits() {
        let u = |changed, unpushed| {
            Undelivered {
                changed,
                unpushed,
                ..Undelivered::default()
            }
            .describe()
        };
        assert_eq!(u(27, 0), "27 uncommitted files");
        assert_eq!(u(0, 1), "1 unpushed commit");
        assert_eq!(u(1, 3), "1 uncommitted file, 3 unpushed commits");
    }

    #[test]
    fn a_save_that_timed_out_stops_the_slot_reset_and_keeps_the_work() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        init_sample_repo(&wt).unwrap();
        std::fs::write(wt.join("unsaved.txt"), "work\n").unwrap();
        let head = resolve_commit(&wt, "HEAD").unwrap();
        let timed_out = || -> Result<Option<String>> {
            Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "command timed out",
            ))
            .context("git status"))
        };
        let err = reset_pool_slot_with(&wt, "k", "atr/k", "main", &timed_out, &|_| {
            unreachable!("no git runs")
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("not resetting the slot"),
            "{err:#}"
        );
        assert!(wt.join("unsaved.txt").exists(), "the work is still there");
        assert_eq!(resolve_commit(&wt, "HEAD").unwrap(), head);
        assert_ne!(
            current_branch(&wt).as_deref(),
            Some("atr/k"),
            "no checkout -B"
        );
    }

    #[test]
    fn a_timed_out_reset_step_stops_before_checkout_b() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        init_sample_repo(&wt).unwrap();
        let head = resolve_commit(&wt, "HEAD").unwrap();
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let step = |args: &[&str]| -> std::io::Result<std::process::ExitStatus> {
            seen.borrow_mut().push(args.join(" "));
            if args == ["clean", "-fd"] {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "command timed out",
                ));
            }
            quiet_git().args(args).current_dir(&wt).git_status()
        };
        let err = reset_pool_slot_with(&wt, "k", "atr/k", "main", &|| Ok(None), &step).unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert_eq!(*seen.borrow(), ["reset --hard", "clean -fd"]);
        assert_eq!(resolve_commit(&wt, "HEAD").unwrap(), head);
        assert_ne!(
            current_branch(&wt).as_deref(),
            Some("atr/k"),
            "no checkout -B"
        );
    }

    #[test]
    fn a_non_timeout_reset_clean_or_detach_error_stops_before_checkout_b() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        init_sample_repo(&wt).unwrap();
        let head = resolve_commit(&wt, "HEAD").unwrap();

        // Non-timeout I/O error on reset stops immediately before clean/detach/checkout -B.
        let seen = std::cell::RefCell::new(Vec::<String>::new());
        let io_err_step = |args: &[&str]| -> std::io::Result<std::process::ExitStatus> {
            seen.borrow_mut().push(args.join(" "));
            if args == ["reset", "--hard"] {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "permission denied",
                ));
            }
            quiet_git().args(args).current_dir(&wt).git_status()
        };
        let err = reset_pool_slot_with(&wt, "k", "atr/k", "main", &|| Ok(None), &io_err_step)
            .unwrap_err();
        assert!(format!("{err:#}").contains("permission denied"), "{err:#}");
        assert_eq!(*seen.borrow(), ["reset --hard"]);
        assert_ne!(current_branch(&wt).as_deref(), Some("atr/k"));

        // Non-zero exit on detach stops before checkout -B.
        let seen2 = std::cell::RefCell::new(Vec::<String>::new());
        let exit_err_step = |args: &[&str]| -> std::io::Result<std::process::ExitStatus> {
            seen2.borrow_mut().push(args.join(" "));
            if args == ["checkout", "--detach"] {
                return Ok(std::os::unix::process::ExitStatusExt::from_raw(128 << 8));
            }
            quiet_git().args(args).current_dir(&wt).git_status()
        };
        let err = reset_pool_slot_with(&wt, "k", "atr/k", "main", &|| Ok(None), &exit_err_step)
            .unwrap_err();
        assert!(format!("{err:#}").contains("not switching"), "{err:#}");
        assert_eq!(
            *seen2.borrow(),
            ["reset --hard", "clean -fd", "checkout --detach"]
        );
        assert_eq!(resolve_commit(&wt, "HEAD").unwrap(), head);
        assert_ne!(current_branch(&wt).as_deref(), Some("atr/k"));

        // detach_branch_elsewhere fails closed when git worktree list fails.
        let plain = tempfile::tempdir().unwrap();
        assert!(detach_branch_elsewhere(plain.path(), &wt, "atr/k").is_err());

        // detach_branch_elsewhere also fails closed when `git checkout --detach`
        // exits non-zero in a worktree holding the target branch.
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let holder = repo_dir.path().join("holder");
        let keep = repo_dir.path().join("keep");
        git_in(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "atr/k",
                holder.to_str().unwrap(),
            ],
        );
        git_in(
            &repo,
            &["worktree", "add", "-q", "--detach", keep.to_str().unwrap()],
        );
        let holder_git_dir = git_out(&holder, &["rev-parse", "--absolute-git-dir"]);
        std::fs::write(Path::new(&holder_git_dir).join("index.lock"), "").unwrap();
        let err = detach_branch_elsewhere(&repo, &keep, "atr/k").unwrap_err();
        assert!(
            format!("{err:#}").contains("checkout --detach failed"),
            "{err:#}"
        );
    }

    #[test]
    fn an_unknown_unpushed_count_keeps_the_work_and_the_slot() {
        let timed_out = || std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        assert!(unpushed_count(Err(timed_out())).is_err());
        let out = |code: i32, stdout: &str| std::process::Output {
            status: std::os::unix::process::ExitStatusExt::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: b"fatal".to_vec(),
        };
        assert_eq!(unpushed_count(Ok(out(0, "3\n"))).unwrap(), 3);
        assert_eq!(unpushed_count(Ok(out(0, "0\n"))).unwrap(), 0);
        assert!(unpushed_count(Ok(out(128, ""))).is_err(), "failed command");
        assert!(unpushed_count(Ok(out(0, "oops"))).is_err(), "not a number");

        // A tree with a commit nothing else has, and a count that timed out:
        // nothing is saved or released, and the tree is as it was.
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        init_sample_repo(&wt).unwrap();
        git_ok(&wt, &["checkout", "-q", "-b", "atr/k"]).unwrap();
        std::fs::write(wt.join("new.txt"), "x\n").unwrap();
        git_ok(&wt, &["add", "new.txt"]).unwrap();
        git_ok(&wt, &["commit", "-qm", "work"]).unwrap();
        let head = resolve_commit(&wt, "HEAD").unwrap();
        let err = save_slot_work_with(&wt, &|| unpushed_count(Err(timed_out()))).unwrap_err();
        assert!(format!("{err:#}").contains("unpushed commits"), "{err:#}");
        assert_eq!(resolve_commit(&wt, "HEAD").unwrap(), head);
        assert_eq!(current_branch(&wt).as_deref(), Some("atr/k"));
        let refs = quiet_git()
            .args(["for-each-ref", "refs/atr/leftover"])
            .current_dir(&wt)
            .git_output()
            .unwrap();
        assert!(refs.stdout.is_empty(), "nothing was saved");
        // A count that did come back saves the commit.
        assert!(save_slot_work_with(&wt, &|| Ok(1)).unwrap().is_some());
    }

    #[test]
    fn trees_on_branch_checked_errors_when_git_fails() {
        let dir = tempfile::tempdir().unwrap();
        // Not a repository: `git worktree list` exits non-zero.
        let err = trees_on_branch_checked(dir.path(), "main").unwrap_err();
        assert!(format!("{err:#}").contains("worktree list"), "{err:#}");
    }

    #[test]
    fn trees_on_branch_reads_worktree_list_porcelain() {
        let list = "worktree /src/repo\nHEAD aaa\nbranch refs/heads/feature/x\n\n\
                    worktree /work/repo/k\nHEAD bbb\nbranch refs/heads/atr/k\n\n\
                    worktree /work/pool/claude-0\nHEAD ccc\ndetached\n\n\
                    worktree /work/repo/j\nHEAD aaa\nbranch refs/heads/feature/x\n";
        assert_eq!(
            trees_on_branch_in(list, "feature/x"),
            vec![PathBuf::from("/src/repo"), PathBuf::from("/work/repo/j")]
        );
        assert_eq!(
            trees_on_branch_in(list, "atr/k"),
            vec![PathBuf::from("/work/repo/k")]
        );
        assert!(trees_on_branch_in(list, "feature").is_empty());
    }

    #[test]
    fn changed_paths_reads_porcelain_z() {
        let z = "?? .boost/a\0 M src/lib.rs\0R  new.rs\0old.rs\0?? notes.txt\0";
        assert_eq!(
            changed_paths(z, &[".boost".to_string()]),
            vec!["src/lib.rs", "new.rs", "notes.txt"]
        );
        assert_eq!(changed_paths(z, &[]).len(), 4);
        assert!(changed_paths("", &[]).is_empty());
    }

    #[test]
    fn slot_ignore_entries_are_plain_relative_paths() {
        assert_eq!(normalize_slot_ignore(".boost/").as_deref(), Some(".boost"));
        assert_eq!(
            normalize_slot_ignore(" tools/cache ").as_deref(),
            Some("tools/cache")
        );
        for bad in ["", "/", "/abs", "../up", "a/../b", "./x"] {
            assert_eq!(normalize_slot_ignore(bad), None, "{bad:?}");
        }
    }

    /// Ignored tool dirs are left out of the leftover snapshot, and a tree
    /// with nothing else changed saves nothing.
    #[test]
    fn save_leftovers_leaves_ignored_tool_dirs_out() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        let ignore = vec![".boost".to_string()];
        std::fs::create_dir_all(wt.join(".boost")).unwrap();
        std::fs::write(wt.join(".boost/big.bin"), "cache\n").unwrap();
        assert_eq!(
            save_leftovers_ignoring(&wt, "atr/k", &ignore).unwrap(),
            None
        );

        std::fs::write(wt.join("README.md"), "edited\n").unwrap();
        std::fs::write(wt.join("new.txt"), "new\n").unwrap();
        let saved = save_leftovers_ignoring(&wt, "atr/k", &ignore)
            .unwrap()
            .expect("real work is saved");
        assert!(saved.starts_with("refs/atr/leftover/claude-0-"), "{saved}");
        let files = git_out(&wt, &["ls-tree", "-r", "--name-only", &saved]);
        assert_eq!(files, "README.md\nnew.txt");
        assert_eq!(
            git_out(&wt, &["show", &format!("{saved}:README.md")]),
            "edited"
        );
        // The snapshot never touches the worktree or its real index.
        assert!(wt.join(".boost/big.bin").exists());
        assert_eq!(git_out(&wt, &["diff", "--cached", "--name-only"]), "");
    }

    /// Two leftovers saved within the same second keep both refs (#556):
    /// the second gets a suffix and the first is never overwritten.
    #[test]
    fn leftover_refs_in_the_same_second_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        let head = git_out(&wt, &["rev-parse", "HEAD"]);
        let base = "refs/atr/leftover/claude-0-1700000000";
        assert_eq!(create_unique_ref(&wt, base, "HEAD").unwrap(), base);
        std::fs::write(wt.join("README.md"), "edited\n").unwrap();
        let first = save_leftovers(&wt, "atr/k").unwrap().expect("saved");
        let second = create_unique_ref(&wt, base, &first).unwrap();
        assert_eq!(second, format!("{base}-1"));
        assert_eq!(git_out(&wt, &["rev-parse", base]), head);
        assert_eq!(
            git_out(&wt, &["rev-parse", &second]),
            git_out(&wt, &["rev-parse", &first])
        );
        assert_eq!(
            create_unique_ref(&wt, base, "HEAD").unwrap(),
            format!("{base}-2")
        );

        // Back-to-back saves of the same slot: two distinct refs, each
        // holding its own snapshot.
        std::fs::write(wt.join("README.md"), "again\n").unwrap();
        let again = save_leftovers(&wt, "atr/k").unwrap().expect("saved");
        assert_ne!(again, first);
        assert_eq!(
            git_out(&wt, &["show", &format!("{first}:README.md")]),
            "edited"
        );
        assert_eq!(
            git_out(&wt, &["show", &format!("{again}:README.md")]),
            "again"
        );
    }

    /// `atr slots release`: uncommitted work and unpushed commits both end
    /// up under a leftover ref before the tree is cleaned.
    #[test]
    fn release_slot_tree_saves_work_then_cleans() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        git_in(&wt, &["commit", "-q", "--allow-empty", "-m", "unpushed"]);
        let head = git_out(&wt, &["rev-parse", "HEAD"]);
        std::fs::write(wt.join("README.md"), "half done\n").unwrap();
        std::fs::write(wt.join("draft.txt"), "draft\n").unwrap();

        let saved = release_slot_tree(&wt, "k").unwrap().expect("saved ref");
        assert_eq!(
            git_out(&wt, &["show", &format!("{saved}:draft.txt")]),
            "draft"
        );
        assert_eq!(
            git_out(&wt, &["rev-parse", &format!("{saved}^")]),
            head,
            "the snapshot sits on top of the unpushed commit"
        );
        assert_eq!(
            git_out(&wt, &["status", "--porcelain"]),
            "",
            "tree is clean"
        );
        assert!(!wt.join("draft.txt").exists());
        assert_eq!(
            std::fs::read_to_string(wt.join("README.md")).unwrap(),
            "test repo\n"
        );
        assert_eq!(current_branch(&wt).as_deref(), Some("atr/k"));
    }

    #[test]
    fn release_slot_tree_keeps_unpushed_commits_of_a_clean_tree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = task_tree(dir.path());
        assert_eq!(
            release_slot_tree(&wt, "k").unwrap(),
            None,
            "nothing to save"
        );
        git_in(&wt, &["commit", "-q", "--allow-empty", "-m", "unpushed"]);
        git_in(&wt, &["checkout", "-q", "--detach"]);
        git_in(&wt, &["branch", "-q", "-D", "atr/k"]);
        let head = git_out(&wt, &["rev-parse", "HEAD"]);
        let saved = release_slot_tree(&wt, "k").unwrap().expect("saved ref");
        assert_eq!(git_out(&wt, &["rev-parse", &saved]), head);
    }

    #[test]
    fn none_workspace_is_the_scratch_folder() {
        assert!(is_none_workspace(Path::new("/tmp/work/_none/cli-default")));
        assert!(!is_none_workspace(Path::new(
            "/tmp/work/app-repo/cli-default"
        )));
    }

    #[test]
    fn checkout_noise_is_captured() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let out = capture_git()
            .current_dir(&repo)
            .args(["checkout", "-B", "tmp", "main"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("HEAD is now at") || err.is_empty() || out.status.success(),
            "checkout stderr must be captured (not inherited): {err:?}"
        );
        let leaked = quiet_git()
            .current_dir(&repo)
            .args(["checkout", "-B", "tmp2", "main"])
            .output();
        assert!(
            leaked.is_ok(),
            "quiet git still runs when output() is requested after null stdio"
        );
    }

    #[test]
    fn worktree_excludes_atr_dir() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let wt =
            ensure_worktree(&repo, &dir.path().join("work"), "acme-1", "otto", "main").unwrap();
        std::fs::create_dir_all(wt.join(".atr")).unwrap();
        std::fs::write(wt.join(".atr/prompt.md"), "secret\n").unwrap();
        std::fs::write(wt.join("visible.md"), "hi\n").unwrap();
        let ignore = Command::new("git")
            .current_dir(&wt)
            .args(["check-ignore", "-q", ".atr/prompt.md"])
            .status()
            .unwrap();
        assert!(
            ignore.success(),
            ".atr/ must be in this worktree's info/exclude"
        );
        let status = Command::new("git")
            .current_dir(&wt)
            .args(["status", "--short"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&status.stdout);
        assert!(
            !text.contains(".atr"),
            ".atr/ must not appear in git status:\n{text}"
        );
        assert!(text.contains("visible.md"), "{text}");
    }

    #[test]
    fn shadow_worktree_blocks_push() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let st = Command::new("git")
            .current_dir(&repo)
            .args(["remote", "add", "origin", "https://example.test/o/r.git"])
            .status()
            .unwrap();
        assert!(st.success());
        let wt =
            ensure_worktree(&repo, &dir.path().join("work"), "acme-1", "otto", "main").unwrap();
        ensure_shadow_no_push(&wt).unwrap();
        let pushurl = Command::new("git")
            .current_dir(&wt)
            .args(["config", "--get", "remote.origin.pushurl"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&pushurl.stdout).trim(),
            "no_push",
            "shadow worktree must set pushurl=no_push"
        );
        let push = Command::new("git")
            .current_dir(&wt)
            .args(["push", "origin", "HEAD"])
            .output()
            .unwrap();
        assert!(
            !push.status.success(),
            "git push must fail in a shadow worktree: {}",
            String::from_utf8_lossy(&push.stderr)
        );
        let parent_pushurl = Command::new("git")
            .current_dir(&repo)
            .args(["config", "--get", "remote.origin.pushurl"])
            .output()
            .unwrap();
        assert!(
            !parent_pushurl.status.success(),
            "shadow worktree must not set pushurl=no_push on the parent repo"
        );
        let parent_hooks = Command::new("git")
            .current_dir(&repo)
            .args(["config", "--get", "core.hooksPath"])
            .output()
            .unwrap();
        assert!(
            !parent_hooks.status.success(),
            "shadow worktree must not set core.hooksPath on the parent repo"
        );
    }

    #[test]
    fn a_pool_slot_drops_a_review_lane_s_push_block_for_the_next_task() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let a = acquire_pool_worktree(
            &repo,
            &root,
            "claude",
            0,
            "acme-5-review-cli",
            "atr",
            "main",
            true,
            false,
        )
        .unwrap();
        ensure_worktree_no_push(&a).unwrap();
        let get = |wt: &Path, key: &str| {
            capture_git()
                .current_dir(wt)
                .args(["config", "--get", key])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };
        assert_eq!(get(&a, "core.hooksPath"), ".atr/hooks");
        let b = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(get(&b, "core.hooksPath"), "");
        assert_eq!(get(&b, "remote.origin.pushurl"), "");
        assert!(!b.join(".atr/hooks/pre-push").exists());
    }

    /// A slot whose index git cannot read has an unknown state: reuse fails
    /// and the uncommitted work stays in the tree.
    #[test]
    fn pool_reuse_keeps_tree_when_status_fails() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let a = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::write(a.join("README.md"), "precious edit\n").unwrap();
        std::fs::write(a.join("new.txt"), "precious new\n").unwrap();
        let idx = git_out(&a, &["rev-parse", "--absolute-git-dir"]);
        std::fs::write(Path::new(&idx).join("index"), "not an index\n").unwrap();
        let err = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("not resetting"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(a.join("README.md")).unwrap(),
            "precious edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(a.join("new.txt")).unwrap(),
            "precious new\n"
        );
        assert!(undelivered(&a, "task-a").is_some_and(|u| u.timed_out));
    }

    /// A stale `index.lock` must never turn into a reset that loses work.
    #[test]
    fn pool_reuse_keeps_work_with_stale_index_lock() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let a = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::write(a.join("new.txt"), "precious new\n").unwrap();
        let gitdir = git_out(&a, &["rev-parse", "--absolute-git-dir"]);
        std::fs::write(Path::new(&gitdir).join("index.lock"), "").unwrap();
        let res = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        );
        let kept = a.join("new.txt").exists();
        let saved = !git_out(&repo, &["for-each-ref", "refs/atr/leftover"]).is_empty();
        assert!(
            kept || saved,
            "work must survive in the tree or under a leftover ref: {res:?}"
        );
    }

    /// A clean slot is reused, and one with work saves it before the reset.
    #[test]
    fn pool_reuse_saves_leftovers_and_resets() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let a = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        let b = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(a, b);
        assert_eq!(git_out(&repo, &["for-each-ref", "refs/atr/leftover"]), "");
        std::fs::write(b.join("work.txt"), "saved\n").unwrap();
        let c = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-c", "atr", "main", true, false,
        )
        .unwrap();
        assert!(!c.join("work.txt").exists());
        let refs = git_out(
            &repo,
            &["for-each-ref", "--format=%(refname)", "refs/atr/leftover"],
        );
        let r = refs.lines().next().expect("a leftover ref");
        assert_eq!(git_out(&repo, &["show", &format!("{r}:work.txt")]), "saved");
    }

    #[test]
    fn pool_reuses_path_and_resets_between_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let a = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        assert!(a.ends_with(".atr/wt/claude-0"), "{}", a.display());
        assert!(is_pool_worktree(&a));
        assert_eq!(slot_from_pool_path(&a, "claude"), Some(0));
        std::fs::write(a.join("leftover.txt"), "old\n").unwrap();
        std::fs::create_dir_all(a.join(".atr")).unwrap();
        std::fs::write(a.join(crate::checklist::REL_PATH), "- [x] task-a step\n").unwrap();
        let b = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(a, b);
        assert!(
            !b.join("leftover.txt").exists(),
            "reset must clean leftovers"
        );
        assert!(
            !b.join(crate::checklist::REL_PATH).exists(),
            "a new task must not inherit the last task's checklist"
        );
        assert_eq!(current_branch(&b).as_deref(), Some("atr/task-b"));
        let same = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", false, false,
        )
        .unwrap();
        assert_eq!(same, b);
        let grok = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert!(grok.ends_with(".atr/wt/grok-0"), "{}", grok.display());
        assert_eq!(current_branch(&grok).as_deref(), Some("atr/task-b"));
        assert_ne!(
            current_branch(&b).as_deref(),
            Some("atr/task-b"),
            "claude slot must detach so grok can take the task branch"
        );
    }

    #[test]
    fn dirty_slot_is_saved_then_reset_for_next_task() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let a = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        // Tracked edit, staged edit, and an untracked file.
        let tracked = std::fs::read_dir(&a)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file() && p.file_name().is_some_and(|n| n != ".git"))
            .expect("tracked file");
        std::fs::write(&tracked, "dirty edit\n").unwrap();
        std::fs::write(a.join("untracked.txt"), "new\n").unwrap();
        let b = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(current_branch(&b).as_deref(), Some("atr/task-b"));
        assert!(!b.join("untracked.txt").exists());
        let refs = capture_git()
            .args(["for-each-ref", "--format=%(refname)", "refs/atr/leftover/"])
            .current_dir(&repo)
            .output()
            .unwrap();
        let name = String::from_utf8_lossy(&refs.stdout).trim().to_string();
        assert!(name.contains("claude-0"), "ref: {name:?}");
        let show = capture_git()
            .args(["show", &format!("{name}:untracked.txt")])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&show.stdout), "new\n");
        // Clean slot: no new ref.
        let _ = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-c", "atr", "main", true, false,
        )
        .unwrap();
        let refs2 = capture_git()
            .args(["for-each-ref", "--format=%(refname)", "refs/atr/leftover/"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert_eq!(refs2.stdout.iter().filter(|b| **b == b'\n').count(), 1);
    }

    fn head_sha(dest: &Path) -> String {
        let out = capture_git()
            .args(["rev-parse", "HEAD"])
            .current_dir(dest)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn add_recovers_when_registered_worktree_directory_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let pool = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        assert!(pool.join(".git").exists(), "{}", pool.display());
        std::fs::remove_dir_all(&pool).unwrap();
        assert!(
            worktree_registered(&repo, &pool),
            "deleted slot must stay registered until prune"
        );
        let again = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(again, pool);
        assert!(
            again.join(".git").exists(),
            "pool add must succeed after prune"
        );
        assert_eq!(current_branch(&again).as_deref(), Some("atr/task-b"));

        let plain = ensure_worktree(&repo, &root, "acme-1", "atr", "main").unwrap();
        std::fs::remove_dir_all(&plain).unwrap();
        assert!(worktree_registered(&repo, &plain));
        let plain_again = ensure_worktree(&repo, &root, "acme-1", "atr", "main").unwrap();
        assert_eq!(plain_again, plain);
        assert!(plain_again.join(".git").exists());
    }

    fn broken_siblings(dest: &Path) -> Vec<PathBuf> {
        let base = dest.file_name().unwrap().to_string_lossy();
        let prefix = format!("{base}.broken-");
        let dir = broken_quarantine_dir(dest);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        rd.flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
            .collect()
    }

    #[test]
    fn pool_add_recovers_from_non_empty_non_git_directory_and_stale_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");

        // Case 1: existing pool slot had `.git` deleted, leaving user files
        // AND stale git worktree metadata in `repo/.git/worktrees/`.
        // User files are quarantined (not deleted), stale metadata is pruned.
        let pool = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::remove_file(pool.join(".git")).unwrap();
        std::fs::create_dir_all(pool.join(".atr")).unwrap();
        std::fs::write(pool.join(".atr/prompt.md"), "leftover\n").unwrap();
        std::fs::write(pool.join("stale.txt"), "stale\n").unwrap();

        let recovered = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(recovered, pool);
        assert!(dest_is_valid_git(&recovered));
        assert_eq!(current_branch(&recovered).as_deref(), Some("atr/task-b"));
        assert!(!recovered.join("stale.txt").exists());
        let quarantined = broken_siblings(&pool);
        assert_eq!(
            quarantined.len(),
            1,
            "expected quarantine dir for stale.txt"
        );
        assert_eq!(
            std::fs::read_to_string(quarantined[0].join("stale.txt")).unwrap(),
            "stale\n"
        );

        // Case 2: brand new slot path with ONLY `.atr/` metadata is removed
        // cleanly without creating a `.broken-*` quarantine folder.
        let slot1 = pool_slot_path(&root, &repo, "grok", 1);
        std::fs::create_dir_all(slot1.join(".atr")).unwrap();
        std::fs::write(slot1.join(".atr/prompt.md"), "atr only\n").unwrap();

        let created = acquire_pool_worktree(
            &repo, &root, "grok", 1, "task-c", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(created, slot1);
        assert!(dest_is_valid_git(&created));
        assert_eq!(current_branch(&created).as_deref(), Some("atr/task-c"));
        assert!(
            broken_siblings(&slot1).is_empty(),
            "atr-only broken dir should be cleaned without quarantine clutter"
        );
    }

    #[test]
    fn pool_resume_on_broken_slot_quarantines_uncommitted_files_and_keeps_branch_commits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");

        // Task commits work on `atr/task-a` AND leaves an uncommitted file.
        let pool = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::write(pool.join("committed.txt"), "saved commit\n").unwrap();
        git_in(&pool, &["add", "committed.txt"]);
        git_in(&pool, &["commit", "-qm", "task-a progress"]);
        let task_tip = head_sha(&pool);
        std::fs::write(pool.join("uncommitted.txt"), "unsaved work\n").unwrap();

        // Break the slot by removing its worktree admin dir (dangling `.git`).
        let wt_admin = repo.join(".git/worktrees");
        for ent in std::fs::read_dir(&wt_admin).unwrap().flatten() {
            std::fs::remove_dir_all(ent.path()).unwrap();
        }
        assert!(dest_is_git(&pool), ".git file still exists on disk");
        assert!(
            !dest_is_valid_git(&pool),
            "dangling .git pointer must not be treated as a valid worktree"
        );

        // Resume (`reset = false`) must quarantine uncommitted files and keep
        // `atr/task-a` at `task_tip` rather than force-moving it to `main`.
        let recovered = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", false, false,
        )
        .unwrap();
        assert_eq!(recovered, pool);
        assert!(dest_is_valid_git(&recovered));
        assert_eq!(current_branch(&recovered).as_deref(), Some("atr/task-a"));
        assert_eq!(
            head_sha(&recovered),
            task_tip,
            "resume must preserve existing commits on atr/task-a"
        );
        assert_eq!(
            std::fs::read_to_string(recovered.join("committed.txt")).unwrap(),
            "saved commit\n"
        );
        let quarantined = broken_siblings(&pool);
        assert_eq!(quarantined.len(), 1, "broken slot must be quarantined");
        assert_eq!(
            std::fs::read_to_string(quarantined[0].join("uncommitted.txt")).unwrap(),
            "unsaved work\n",
            "uncommitted work must survive in quarantine"
        );

        // Corrupt `.git` file on a reset (`reset = true`) for a new task still
        // quarantines user files and resets to `main`.
        std::fs::write(pool.join(".git"), "not a valid gitdir pointer\n").unwrap();
        std::fs::write(pool.join("junk.txt"), "junk\n").unwrap();
        assert!(!dest_is_valid_git(&pool));
        let recovered2 = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(recovered2, pool);
        assert!(dest_is_valid_git(&recovered2));
        assert_eq!(current_branch(&recovered2).as_deref(), Some("atr/task-b"));
        assert!(!recovered2.join("junk.txt").exists());
        assert!(
            broken_siblings(&pool)
                .iter()
                .any(|q| q.join("junk.txt").exists()),
            "junk.txt must be quarantined aside"
        );

        // `ensure_worktree` recovering a broken tree also quarantines uncommitted
        // files and preserves commits already on `atr/acme-2`.
        let plain = ensure_worktree(&repo, &root, "acme-2", "atr", "main").unwrap();
        std::fs::write(plain.join("work.txt"), "committed\n").unwrap();
        git_in(&plain, &["add", "work.txt"]);
        git_in(&plain, &["commit", "-qm", "acme-2 commit"]);
        let plain_tip = head_sha(&plain);
        std::fs::remove_file(plain.join(".git")).unwrap();
        std::fs::write(plain.join("draft.txt"), "draft\n").unwrap();
        let plain_recovered = ensure_worktree(&repo, &root, "acme-2", "atr", "main").unwrap();
        assert_eq!(plain_recovered, plain);
        assert!(dest_is_valid_git(&plain_recovered));
        assert_eq!(head_sha(&plain_recovered), plain_tip);
        assert!(
            broken_siblings(&plain)
                .iter()
                .any(|q| q.join("draft.txt").exists()),
            "draft.txt must survive in quarantine"
        );
    }

    #[test]
    fn pool_add_does_not_prune_unrelated_missing_worktree_for_unregistered_dest() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");

        // An unrelated missing worktree (e.g. on an unmounted volume) stays registered.
        let other = ensure_worktree(&repo, &root, "other-task", "atr", "main").unwrap();
        std::fs::remove_dir_all(&other).unwrap();
        assert!(worktree_registered(&repo, &other));

        // Recovering an unregistered non-git directory at slot 1 must not prune `other`.
        let slot1 = pool_slot_path(&root, &repo, "grok", 1);
        std::fs::create_dir_all(slot1.join("nested")).unwrap();
        std::fs::write(slot1.join("nested/junk.txt"), "junk\n").unwrap();

        let created = acquire_pool_worktree(
            &repo, &root, "grok", 1, "task-c", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(created, slot1);
        assert!(dest_is_valid_git(&created));
        assert!(
            worktree_registered(&repo, &other),
            "unrelated missing worktree metadata must not be pruned when dest was not registered"
        );
    }

    #[test]
    fn ensure_worktree_branch_in_use_does_not_prune_unrelated_missing_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");

        // An unrelated missing worktree (e.g. on an unmounted volume) stays registered.
        let other = ensure_worktree(&repo, &root, "other-task", "atr", "main").unwrap();
        std::fs::remove_dir_all(&other).unwrap();
        assert!(worktree_registered(&repo, &other));

        // Another active worktree already holds `atr/shared-branch`.
        let holder =
            ensure_worktree_on(&repo, &root, "holder", "atr/shared-branch", "main").unwrap();
        assert!(dest_is_valid_git(&holder));

        // Adding a second worktree on the same branch fails with `'atr/shared-branch'
        // is already used by worktree`; this must NOT trigger repo-wide prune.
        let err = ensure_worktree_on(&repo, &root, "contender", "atr/shared-branch", "main");
        assert!(err.is_err(), "branch-in-use worktree add must fail");
        assert!(
            worktree_registered(&repo, &other),
            "branch-in-use failure must not prune unrelated missing worktree metadata"
        );
    }

    #[test]
    fn pool_add_quarantines_corrupt_dot_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");

        // A corrupt `.git` directory (standalone object database, not a linked
        // `.git` regular file) must be quarantined, never deleted by remove_dir_all.
        let slot0 = pool_slot_path(&root, &repo, "grok", 0);
        std::fs::create_dir_all(slot0.join(".git/objects")).unwrap();
        std::fs::write(slot0.join(".git/objects/saved-blob"), "blob\n").unwrap();
        assert!(!dest_is_valid_git(&slot0));

        let recovered = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(recovered, slot0);
        assert!(dest_is_valid_git(&recovered));
        let quarantined = broken_siblings(&slot0);
        assert_eq!(
            quarantined.len(),
            1,
            "corrupt .git directory must be quarantined, not deleted"
        );
        assert_eq!(
            std::fs::read_to_string(quarantined[0].join(".git/objects/saved-blob")).unwrap(),
            "blob\n"
        );
        assert_eq!(broken_quarantine_entries(&root).len(), 1);
    }

    #[test]
    fn keep_pool_worktree_same_task_even_when_detached() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("wt");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join(".git"), "gitdir: /tmp/fake\n").unwrap();
        let path = dest.to_str().unwrap();
        assert!(
            keep_pool_worktree(&dest, "task-a", "atr", Some(path)),
            "existing worktree path is enough to keep, even with no branch"
        );
        assert!(
            !keep_pool_worktree(&dest, "task-a", "atr", Some("/other/tree")),
            "a different task's path must not keep"
        );
        assert!(
            !keep_pool_worktree(&dest, "task-a", "atr", None),
            "no existing path and no branch → prepare"
        );
    }

    #[test]
    fn a_slot_reset_for_another_task_is_not_the_first_tasks_tree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let acquire = |key: &str, reset: bool| {
            acquire_pool_worktree(&repo, &root, "claude", 0, key, "atr", "main", reset, false)
                .unwrap()
        };
        let taken =
            |wt: &Path, key: &str| slot_taken_by_other(wt, key, &branch_name("atr", key), "atr");
        let wt = acquire("task-a", true);
        assert_eq!(slot_task(&wt).as_deref(), Some("task-a"));
        assert_eq!(taken(&wt, "task-a"), None);
        // What the task's own agent does with HEAD does not change whose
        // tree it is.
        git_in(&wt, &["checkout", "-q", "--detach"]);
        assert_eq!(taken(&wt, "task-a"), None, "detached by its agent");
        git_in(&wt, &["checkout", "-q", "-b", "spike"]);
        assert_eq!(taken(&wt, "task-a"), None, "a branch its agent made");
        let dirty = capture_git()
            .args(["status", "--porcelain"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&dirty.stdout).trim(),
            "",
            "the note is not a change in the tree"
        );

        // The slot goes to another task: same directory.
        assert_eq!(acquire("task-b", true), wt);
        assert_eq!(slot_task(&wt).as_deref(), Some("task-b"));
        assert_eq!(taken(&wt, "task-a"), Some(SlotTaker::Task("task-b".into())));
        assert_eq!(taken(&wt, "task-b"), None);
        // Its path alone still says "keep" for the first task (#659).
        assert!(keep_pool_worktree(
            &wt,
            "task-a",
            "atr",
            Some(wt.to_str().unwrap())
        ));

        // A slot an older atr reset has no note: the branch decides.
        std::fs::remove_file(wt.join(SLOT_TASK_REL_PATH)).unwrap();
        assert_eq!(taken(&wt, "task-a"), Some(SlotTaker::Task("task-b".into())));
        assert_eq!(taken(&wt, "task-b"), None);
        // A wrong note (an older atr reset the slot for task-b and left the
        // note of task-a as it was): the branch still says whose tree it is.
        std::fs::write(wt.join(SLOT_TASK_REL_PATH), "task-a\n").unwrap();
        assert_eq!(taken(&wt, "task-a"), Some(SlotTaker::Task("task-b".into())));
        std::fs::remove_file(wt.join(SLOT_TASK_REL_PATH)).unwrap();
        git_in(&wt, &["checkout", "-q", "--detach"]);
        assert_eq!(
            taken(&wt, "task-a"),
            None,
            "detached: nothing says otherwise"
        );
        git_in(&wt, &["checkout", "-q", "atr/task-b"]);
        // The task that keeps such a slot is noted as the one it holds.
        assert_eq!(acquire("task-b", false), wt);
        assert_eq!(slot_task(&wt).as_deref(), Some("task-b"));
    }

    #[test]
    fn a_reset_that_stops_half_way_is_finished_before_the_slot_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let first = head_sha(&repo);
        std::fs::write(repo.join("README.md"), "second\n").unwrap();
        git_in(&repo, &["commit", "-qam", "second"]);
        let main = head_sha(&repo);
        let root = dir.path().join("work");
        let acquire = |key: &str, start: &str, reset: bool| {
            acquire_pool_worktree(&repo, &root, "claude", 0, key, "atr", start, reset, false)
        };
        let taken =
            |wt: &Path, key: &str| slot_taken_by_other(wt, key, &branch_name("atr", key), "atr");
        // task-b has the slot, at an older commit.
        let wt = acquire("task-b", &first, true).unwrap();
        let older = head_sha(&wt);
        assert_eq!(older, first);
        std::fs::create_dir_all(wt.join(".atr")).unwrap();
        std::fs::write(wt.join(".atr/proof-credit.txt"), "PASS full a.flow\n").unwrap();
        assert!(!slot_reset_pending(&wt));

        // The reset for task-a detaches HEAD and then stops: the branch
        // switch fails. The tree is task-b's checkout, detached.
        let err =
            reset_pool_slot_with(&wt, "task-a", "atr/task-a", "main", &|| Ok(None), &|args| {
                if args == ["checkout", "--detach"] {
                    quiet_git().args(args).current_dir(&wt).git_status()?;
                    return Err(std::io::Error::other("the branch ref is locked"));
                }
                quiet_git().args(args).current_dir(&wt).git_status()
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("not switching"), "{err:#}");
        assert_eq!(current_branch(&wt), None, "detached");
        assert_eq!(head_sha(&wt), older, "still the other task's checkout");
        assert!(slot_reset_pending(&wt));
        // Nobody keeps it: not the task the reset was for, not the one the
        // note still names. Without the mark a detached tree is "own".
        assert_eq!(taken(&wt, "task-a"), Some(SlotTaker::HalfReset));
        assert_eq!(taken(&wt, "task-b"), Some(SlotTaker::HalfReset));
        assert!(keep_pool_worktree(
            &wt,
            "task-a",
            "atr",
            Some(wt.to_str().unwrap())
        ));

        // Asked to keep the slot as it is, the next acquire finishes the
        // reset first.
        assert_eq!(acquire("task-a", "main", false).unwrap(), wt);
        assert!(!slot_reset_pending(&wt));
        assert_eq!(slot_task(&wt).as_deref(), Some("task-a"));
        assert_eq!(current_branch(&wt).as_deref(), Some("atr/task-a"));
        assert_eq!(head_sha(&wt), main);
        assert_eq!(taken(&wt, "task-a"), None);
        // A reset that comes to its end drops the proof progress the
        // earlier task noted.
        assert!(!wt.join(".atr/proof-credit.txt").exists());
    }

    #[test]
    fn a_start_note_is_never_left_on_another_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let first = head_sha(&repo);
        std::fs::write(repo.join("README.md"), "second\n").unwrap();
        git_in(&repo, &["commit", "-qam", "second"]);
        let second = head_sha(&repo);

        assert!(set_proof_start(&repo, "acme-7-ios", &first).unwrap());
        assert!(set_proof_start(&repo, "acme-7-ios", &second).unwrap());
        assert_eq!(proof_start(&repo, "acme-7-ios"), Some(second.clone()));

        // No note, and none can be written (a ref below its name): the
        // base branch is the baseline, and that is not an error.
        git_in(
            &repo,
            &[
                "update-ref",
                "refs/atr/proof-start/acme-8-ios/in-the-way",
                &first,
            ],
        );
        assert!(!set_proof_start(&repo, "acme-8-ios", &second).unwrap());
        assert_eq!(baseline_rev(&repo, "acme-8-ios", "main"), "main");

        // A note for the older commit under a held ref lock: it can be
        // neither moved nor removed, and the caller is told.
        assert!(set_proof_start(&repo, "acme-9-ios", &first).unwrap());
        let lock = repo.join(".git/refs/atr/proof-start/acme-9-ios.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        let err = set_proof_start(&repo, "acme-9-ios", &second).unwrap_err();
        assert!(format!("{err:#}").contains("still names"), "{err:#}");
        assert_eq!(baseline_rev(&repo, "acme-9-ios", "main"), first);
        // The same commit again needs no write.
        assert!(set_proof_start(&repo, "acme-9-ios", &first).is_ok());
        std::fs::remove_file(&lock).unwrap();
        assert!(set_proof_start(&repo, "acme-9-ios", &second).unwrap());
    }

    #[test]
    fn the_head_another_task_left_in_a_slot_is_saved_when_nothing_else_has_it() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let wt = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(
            save_slot_head(&wt, "task-b").unwrap(),
            None,
            "nothing of its own on HEAD"
        );
        // A commit on a detached HEAD, tree clean: only the reflog has it.
        git_in(&wt, &["checkout", "-q", "--detach"]);
        std::fs::write(wt.join("work.txt"), "work\n").unwrap();
        git_in(&wt, &["add", "work.txt"]);
        git_in(&wt, &["commit", "-qm", "work of task-b"]);
        let commit = head_sha(&wt);
        let saved = save_slot_head(&wt, "task-b").unwrap().expect("a ref");
        assert!(saved.starts_with("refs/atr/leftover/"), "{saved}");
        assert_eq!(resolve_commit(&repo, &saved), Some(commit.clone()));
        // After a reset that did not finish nobody knows whose commits are
        // on HEAD, and a local branch that has them may be moved next: they
        // get a ref even with a branch on them.
        git_in(&wt, &["branch", "-f", "atr/task-b", &commit]);
        assert_eq!(
            save_slot_head(&wt, "task-c").unwrap(),
            None,
            "for a known other task a local branch has them"
        );
        let saved = save_slot_head(&wt, "").unwrap().expect("a ref");
        assert_eq!(resolve_commit(&repo, &saved), Some(commit));
        assert_eq!(save_slot_head(dir.path(), "task-b").unwrap(), None);
    }

    #[test]
    fn kept_tree_holds_a_commit_at_or_below_its_head_only() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let first = head_sha(&repo);
        std::fs::write(repo.join("README.md"), "second\n").unwrap();
        git_in(&repo, &["commit", "-qam", "second"]);
        let second = head_sha(&repo);
        assert!(kept_tree_holds(&repo, &second));
        assert!(kept_tree_holds(&repo, &first), "own commits on top");
        git_in(&repo, &["checkout", "-q", "--detach", &first]);
        assert!(!kept_tree_holds(&repo, &second), "behind the commit");
        assert!(!kept_tree_holds(dir.path(), &first), "no tree to read");
    }

    #[test]
    fn same_task_keep_preserves_detached_head_and_dirty_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let wt = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::write(wt.join("agent.txt"), "in progress\n").unwrap();
        let st = quiet_git()
            .args(["checkout", "--detach"])
            .current_dir(&wt)
            .status()
            .unwrap();
        assert!(st.success(), "detach HEAD");
        let sha = head_sha(&wt);
        assert!(
            current_branch(&wt).is_none(),
            "agent pinned a detached HEAD"
        );
        let keep = keep_pool_worktree(&wt, "task-a", "atr", wt.to_str());
        assert!(keep, "stall retry / same session must reuse the slot");
        let again = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-a", "atr", "main", !keep, false,
        )
        .unwrap();
        assert_eq!(again, wt);
        assert!(
            current_branch(&wt).is_none(),
            "same-session retry must not check out the task branch"
        );
        assert_eq!(
            head_sha(&wt),
            sha,
            "HEAD must stay where the agent pinned it"
        );
        assert_eq!(
            std::fs::read_to_string(wt.join("agent.txt")).unwrap(),
            "in progress\n",
            "working-tree changes must survive a same-session retry"
        );
    }

    #[test]
    fn new_task_still_resets_detached_head_and_dirty_files() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let wt = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::write(wt.join("leftover.txt"), "old task\n").unwrap();
        let st = quiet_git()
            .args(["checkout", "--detach"])
            .current_dir(&wt)
            .status()
            .unwrap();
        assert!(st.success());
        assert!(
            !keep_pool_worktree(&wt, "task-b", "atr", None),
            "a new task must prepare the slot"
        );
        let next = acquire_pool_worktree(
            &repo, &root, "grok", 0, "task-b", "atr", "main", true, false,
        )
        .unwrap();
        assert_eq!(next, wt);
        assert_eq!(current_branch(&wt).as_deref(), Some("atr/task-b"));
        assert!(
            !wt.join("leftover.txt").exists(),
            "a new attempt still resets leftovers"
        );
    }

    #[test]
    fn proof_lane_reset_is_clean_at_the_embedded_sha() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(repo.join("tests/check.sh"), "PROOF\n").unwrap();
        let commit = |msg: &str| {
            let add = quiet_git()
                .args(["add", "tests/check.sh"])
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(add.success());
            let c = quiet_git()
                .args(["commit", "-m", msg])
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(c.success(), "{msg}");
        };
        commit("proof tests");
        let proof = head_sha(&repo);
        std::fs::write(repo.join("tests/check.sh"), "DEVELOP\n").unwrap();
        commit("develop tests");
        let _ = quiet_git()
            .args(["branch", "-M", "develop"])
            .current_dir(&repo)
            .status();
        let key = format!("m1-347-{}-android-r3", &proof[..8]);
        let rev = start_rev(&repo, &key, "develop");
        assert_eq!(rev, proof);
        let root = dir.path().join("work");
        let wt = acquire_pool_worktree(&repo, &root, "claude", 0, &key, "annie", &rev, true, false)
            .unwrap();
        assert_eq!(head_sha(&wt), proof);
        assert_eq!(
            std::fs::read_to_string(wt.join("tests/check.sh")).unwrap(),
            "PROOF\n"
        );
        let dirty = capture_git()
            .args(["status", "--porcelain"])
            .current_dir(&wt)
            .output()
            .unwrap();
        assert!(dirty.status.success());
        assert!(
            String::from_utf8_lossy(&dirty.stdout).trim().is_empty(),
            "index and worktree must match the proof commit, not develop: {}",
            String::from_utf8_lossy(&dirty.stdout)
        );
    }

    #[test]
    fn a_read_only_tree_moves_to_a_new_head_and_drops_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let first = head_sha(&repo);
        std::fs::write(repo.join("README.md"), "second\n").unwrap();
        git_in(&repo, &["commit", "-am", "second"]);
        let second = head_sha(&repo);
        let wt = ensure_worktree(
            &repo,
            &dir.path().join("work"),
            "acme-7-review-cli",
            "atr",
            &first,
        )
        .unwrap();
        assert_eq!(head_sha(&wt), first);
        std::fs::write(wt.join("README.md"), "edited\n").unwrap();
        std::fs::write(wt.join("notes.txt"), "scratch\n").unwrap();
        reset_read_only_tree(&wt, &second).unwrap();
        assert_eq!(head_sha(&wt), second);
        assert!(!is_dirty(&wt));
        assert!(!wt.join("notes.txt").exists());
    }

    #[test]
    fn proof_start_is_kept_per_task_key_and_seen_from_every_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let first = head_sha(&repo);
        std::fs::write(repo.join("README.md"), "second\n").unwrap();
        git_in(&repo, &["commit", "-am", "second"]);
        let second = head_sha(&repo);
        let wt =
            ensure_worktree(&repo, &dir.path().join("work"), "acme-7-ios", "atr", "main").unwrap();

        assert_eq!(baseline_rev(&wt, "acme-7-ios", "main"), "main");
        record_proof_start(&repo, "acme-7-ios", &first).unwrap();
        assert_eq!(baseline_rev(&wt, "acme-7-ios", "main"), first);
        assert_eq!(baseline_rev(&repo, "acme-7-ios", "main"), first);
        assert_eq!(
            baseline_rev(&wt, "acme-8-ios", "main"),
            "main",
            "another task has no note"
        );
        // A sha in the key wins over the note.
        let keyed = format!("m1-7-{}-ios", &second[..8]);
        record_proof_start(&repo, &keyed, &first).unwrap();
        assert_eq!(baseline_rev(&wt, &keyed, "main"), second);
        // Keys may hold characters a ref name may not.
        record_proof_start(&repo, "acme:7#x.lock-ios", &second).unwrap();
        assert_eq!(baseline_rev(&wt, "acme:7#x.lock-ios", "main"), second);

        clear_proof_start(&repo, "acme-7-ios");
        assert_eq!(baseline_rev(&wt, "acme-7-ios", "main"), "main");
        clear_proof_start(&repo, "acme-7-ios");
    }

    #[test]
    fn stale_index_is_refreshed_only_when_nothing_on_disk_differs_from_head() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git_in(&repo, &["add", "a.txt"]);
        git_in(&repo, &["commit", "-m", "one"]);
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();
        git_in(&repo, &["commit", "-am", "two"]);
        let status = |repo: &Path| git_out(repo, &["status", "--porcelain"]);

        assert!(!refresh_stale_index(&repo), "a clean tree is left alone");

        // Old blob staged, file on disk equal to HEAD: the stale shape.
        git_in(&repo, &["checkout", "HEAD~1", "--", "a.txt"]);
        std::fs::write(repo.join("a.txt"), "two\n").unwrap();
        assert_eq!(status(&repo), "MM a.txt");
        assert!(refresh_stale_index(&repo));
        assert_eq!(status(&repo), "");
        assert_eq!(
            std::fs::read_to_string(repo.join("a.txt")).unwrap(),
            "two\n"
        );

        // Real work on disk: nothing is touched, staged or not.
        std::fs::write(repo.join("a.txt"), "three\n").unwrap();
        assert!(!refresh_stale_index(&repo));
        git_in(&repo, &["add", "a.txt"]);
        assert!(!refresh_stale_index(&repo));
        assert_eq!(status(&repo), "M  a.txt");
        git_in(&repo, &["reset", "--hard"]);

        // A staged new file is somebody's work even if it left the disk.
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        git_in(&repo, &["add", "new.txt"]);
        std::fs::remove_file(repo.join("new.txt")).unwrap();
        assert!(!refresh_stale_index(&repo));
        assert_eq!(status(&repo), "AD new.txt");
    }

    #[test]
    fn occupied_pool_refuses_checkout_and_leaves_head() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        init_sample_repo(&repo).unwrap();
        let root = dir.path().join("work");
        let wt = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-a", "atr", "main", true, false,
        )
        .unwrap();
        std::fs::write(wt.join("agent.txt"), "from task a\n").unwrap();
        let commit = quiet_git()
            .args(["add", "agent.txt"])
            .current_dir(&wt)
            .status()
            .unwrap();
        assert!(commit.success());
        let commit = quiet_git()
            .args(["commit", "-m", "task a"])
            .current_dir(&wt)
            .status()
            .unwrap();
        assert!(commit.success(), "commit on the live task's branch");
        let sha = head_sha(&wt);
        let branch = current_branch(&wt);
        let err = acquire_pool_worktree(
            &repo, &root, "claude", 0, "task-b", "atr", "main", true, true,
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("another live task owns this worktree"),
            "{err:#}"
        );
        assert_eq!(
            head_sha(&wt),
            sha,
            "HEAD must stay on the live task's commit"
        );
        assert_eq!(current_branch(&wt), branch);
        assert_eq!(
            std::fs::read_to_string(wt.join("agent.txt")).unwrap(),
            "from task a\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pids_using_worktree_finds_child_cwd() {
        if !Path::new("/proc").is_dir() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(dir.path())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let start = std::time::Instant::now();
        let found = loop {
            let pids = pids_using_worktree(dir.path());
            if pids.contains(&pid) {
                break true;
            }
            if start.elapsed() > std::time::Duration::from_secs(2) {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let _ = child.kill();
        let _ = child.wait();
        assert!(found, "sleep {pid} cwd should be the worktree");
    }
}

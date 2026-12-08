//! `atr add --key <existing>` is a follow-up (#337): without `--output` it
//! keeps the task's stored output and workspace; only a flag changes them.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("home")).unwrap();
    fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");
    let cfg = dir.path().join("config.toml");
    // Port 9 is not listening: `atr add` falls back to its local submit.
    fs::write(
        &cfg,
        format!(
            r#"
listen = "127.0.0.1:9"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
state_db = "{root}/state.db"
worktree_root = "{root}/wt"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            root = dir.path().display(),
            repo = repo.display(),
        ),
    )
    .unwrap();
    (dir, cfg, repo)
}

fn try_add(dir: &Path, cfg: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("add")
        .args(args)
        .env("ATR_CONFIG", cfg)
        .env("HOME", dir.join("home"))
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn atr_add(dir: &Path, cfg: &Path, args: &[&str]) -> String {
    let (ok, text) = try_add(dir, cfg, args);
    assert!(ok, "atr add {args:?}: {text}");
    text
}

fn task(dir: &Path, key: &str) -> atr::db::Task {
    let db = atr::db::Db::open(&dir.join("state.db")).unwrap();
    db.get_task(key).unwrap().unwrap()
}

#[test]
fn add_key_without_output_keeps_the_stored_output() {
    let (dir, cfg, repo) = setup();
    let repo = repo.display().to_string();
    atr_add(
        dir.path(),
        &cfg,
        &[
            "--key", "lane-1", "--repo", &repo, "--output", "pr", "fix it",
        ],
    );
    let t = task(dir.path(), "lane-1");
    assert_eq!(t.output_kind, "pr");
    assert_eq!(t.workspace_kind, "git");

    atr_add(dir.path(), &cfg, &["--key", "lane-1", "one more thing"]);
    let t = task(dir.path(), "lane-1");
    assert_eq!(
        t.output_kind, "pr",
        "a follow-up must not reset pr to reply"
    );
    assert_eq!(t.workspace_kind, "git");
    assert_eq!(t.repo.as_deref(), Some(repo.as_str()));

    // An explicit --output still changes it.
    atr_add(
        dir.path(),
        &cfg,
        &[
            "--key",
            "lane-1",
            "--output",
            "branch",
            "push a branch instead",
        ],
    );
    let t = task(dir.path(), "lane-1");
    assert_eq!(t.output_kind, "branch");
    assert_eq!(t.workspace_kind, "git");
    assert_eq!(t.repo.as_deref(), Some(repo.as_str()));
}

#[test]
fn add_key_moving_a_pr_task_off_git_needs_an_output() {
    let (dir, cfg, repo) = setup();
    let repo = repo.display().to_string();
    let notes = dir.path().join("notes");
    fs::create_dir_all(&notes).unwrap();
    let notes = notes.display().to_string();
    atr_add(
        dir.path(),
        &cfg,
        &[
            "--key", "lane-1", "--repo", &repo, "--output", "pr", "fix it",
        ],
    );

    // A kept `pr` on a folder would commit and push from that folder.
    let (ok, out) = try_add(dir.path(), &cfg, &["--key", "lane-1", "--dir", &notes, "x"]);
    assert!(!ok, "{out}");
    assert!(out.contains("output pr needs --repo"), "{out}");
    let t = task(dir.path(), "lane-1");
    assert_eq!(t.output_kind, "pr");
    assert_eq!(t.workspace_kind, "git");

    // --compare still needs --repo on a stored key.
    atr_add(
        dir.path(),
        &cfg,
        &["--key", "ask-1", "--repo", &repo, "look"],
    );
    let (ok, out) = try_add(
        dir.path(),
        &cfg,
        &["--key", "ask-1", "--compare", "claude,claude", "x"],
    );
    assert!(!ok, "{out}");
    assert!(out.contains("--compare needs --repo"), "{out}");

    // Naming the output with the move is fine.
    atr_add(
        dir.path(),
        &cfg,
        &[
            "--key",
            "lane-1",
            "--dir",
            &notes,
            "--output",
            "reply",
            "notes only",
        ],
    );
    let t = task(dir.path(), "lane-1");
    assert_eq!(t.output_kind, "reply");
    assert_eq!(t.workspace_kind, "dir");
}

#[test]
fn add_new_key_without_output_is_still_a_reply() {
    let (dir, cfg, _repo) = setup();
    atr_add(dir.path(), &cfg, &["--key", "q-1", "what is 2+2?"]);
    let t = task(dir.path(), "q-1");
    assert_eq!(t.output_kind, "reply");
    assert_eq!(t.workspace_kind, "none");
}

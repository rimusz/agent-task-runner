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

fn atr_add(dir: &Path, cfg: &Path, args: &[&str]) -> String {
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
    assert!(out.status.success(), "atr add {args:?}: {text}");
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
    assert_eq!(task(dir.path(), "lane-1").output_kind, "branch");
}

#[test]
fn add_new_key_without_output_is_still_a_reply() {
    let (dir, cfg, _repo) = setup();
    atr_add(dir.path(), &cfg, &["--key", "q-1", "what is 2+2?"]);
    let t = task(dir.path(), "q-1");
    assert_eq!(t.output_kind, "reply");
    assert_eq!(t.workspace_kind, "none");
}

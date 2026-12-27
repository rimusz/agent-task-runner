//! `atr add --compare a,b --labels x` stores `x` on the compare parent and
//! on both arms (#669), so label-level settings such as the kill-switch
//! limits under `[labels.<name>]` apply to the arms.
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
    // The CLIs only need to exist: nothing runs them here.
    let cli = dir.path().join("cli");
    fs::write(&cli, "#!/bin/sh\n").unwrap();
    let cfg = dir.path().join("config.toml");
    // `--compare` writes the tasks to the state db itself (no daemon call);
    // port 9 only keeps the config from naming a live listener.
    fs::write(
        &cfg,
        format!(
            r#"
listen = "127.0.0.1:9"
repo_path = "{repo}"
system_prompt_file = "{root}/p.md"
state_db = "{root}/state.db"
worktree_root = "{root}/wt"
[verify]
enabled = true
commands = ["true"]
[labels.capped]
max_tokens = 2000
max_cost_usd = 2.5
[[provider]]
name = "claude"
kind = "claude"
cli = "{cli}"
max_turns_total = 30
[[provider]]
name = "codex"
kind = "codex"
cli = "{cli}"
"#,
            root = dir.path().display(),
            repo = repo.display(),
            cli = cli.display(),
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
fn compare_stores_labels_on_parent_and_arms_and_label_limits_apply() {
    let (dir, cfg_path, repo) = setup();
    let repo = repo.display().to_string();
    atr_add(
        dir.path(),
        &cfg_path,
        &[
            "--key",
            "cmp-1",
            "--repo",
            &repo,
            "--compare",
            "claude,codex",
            "--labels",
            "capped",
            "fix it",
        ],
    );
    let cfg = atr::config::parse_config_toml(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    for key in ["cmp-1", "cmp-1-a", "cmp-1-b"] {
        assert_eq!(task(dir.path(), key).labels, "capped", "{key}");
    }
    for (key, provider) in [("cmp-1-a", "claude"), ("cmp-1-b", "codex")] {
        let t = task(dir.path(), key);
        let limits = cfg.kill_switch(&t, cfg.provider(provider).unwrap());
        assert_eq!(limits.max_tokens, Some(2000), "{key}: label limit");
        assert_eq!(limits.max_cost_usd, Some(2.5), "{key}: label limit");
    }
    let a = task(dir.path(), "cmp-1-a");
    let limits = cfg.kill_switch(&a, cfg.provider("claude").unwrap());
    assert_eq!(
        limits.max_turns_total,
        Some(30),
        "unset on the label: provider"
    );
}

#[test]
fn compare_task_limits_override_label_limits_key_by_key() {
    let (dir, cfg_path, repo) = setup();
    let repo = repo.display().to_string();
    atr_add(
        dir.path(),
        &cfg_path,
        &[
            "--key",
            "cmp-2",
            "--repo",
            &repo,
            "--compare",
            "claude,codex",
            "--labels",
            "capped",
            "--max-tokens",
            "500",
            "fix it",
        ],
    );
    let cfg = atr::config::parse_config_toml(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    for (key, provider) in [("cmp-2-a", "claude"), ("cmp-2-b", "codex")] {
        let t = task(dir.path(), key);
        assert_eq!(t.labels, "capped", "{key}");
        let limits = cfg.kill_switch(&t, cfg.provider(provider).unwrap());
        assert_eq!(limits.max_tokens, Some(500), "{key}: task beats label");
        assert_eq!(limits.max_cost_usd, Some(2.5), "{key}: label still applies");
    }
}

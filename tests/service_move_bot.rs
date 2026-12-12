//! `atr service move-bot` (#447, part 4) through the real binary: a temp
//! `HOME` with a worker `config.toml` and a hub `hub.toml`, nothing loaded
//! and no service touched (the command restarts nothing).

use std::path::{Path, PathBuf};
use std::process::Command;

fn base(d: &Path, listen: &str, state: &str, extra: &str) -> String {
    format!(
        "listen = \"{listen}\"\nstate_db = \"{d}/{state}\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n{extra}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
        d = d.display()
    )
}

/// The bot on in the worker's file, off in the hub's. No allowed chat, so
/// no receiver is waited for.
fn host(home: &Path) -> (PathBuf, PathBuf) {
    let d = home.join(".config/atr");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("p.md"), "p\n").unwrap();
    let worker = d.join("config.toml");
    let hub = d.join("hub.toml");
    std::fs::write(
        &worker,
        base(
            &d,
            "127.0.0.1:47630",
            "data/state.db",
            "[telegram]\nenabled = true\nbot_token_env = \"ATR_TEST_MOVE_BIN_TG\"\n",
        ),
    )
    .unwrap();
    std::fs::write(
        &hub,
        base(
            &d,
            "127.0.0.1:47631",
            "data/hub/hub-state.db",
            "[telegram]\nenabled = false\nbot_token_env = \"ATR_TEST_MOVE_BIN_TG\"\n\n[hub]\nenabled = true\n\n[[worker]]\nname = \"host-a\"\nstatus_url = \"http://127.0.0.1:47630/status\"\n",
        ),
    )
    .unwrap();
    std::fs::write(d.join("shadow.env"), "ATR_TEST_MOVE_BIN_TG=1:fake\n").unwrap();
    (worker, hub)
}

fn atr(home: &Path, cfg: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("ATR_INIT_SKIP_LOAD", "1")
        .arg("--config")
        .arg(cfg)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn telegram_on(p: &Path) -> bool {
    atr::load_config(p).unwrap().telegram.enabled
}

#[test]
fn move_bot_to_the_hub_and_back() {
    let home = tempfile::tempdir().unwrap();
    let (worker, hub) = host(home.path());
    let before = std::fs::read_to_string(&worker).unwrap();

    let (ok, out) = atr(
        home.path(),
        &worker,
        &["service", "move-bot", "hub", "--dry-run"],
    );
    assert!(ok, "{out}");
    assert!(out.contains("dry run: would move telegram"), "{out}");
    assert_eq!(std::fs::read_to_string(&worker).unwrap(), before);

    let (ok, out) = atr(home.path(), &worker, &["service", "move-bot", "hub"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("config.toml: [telegram] enabled = false"),
        "{out}"
    );
    assert!(out.contains("hub.toml: [telegram] enabled = true"), "{out}");
    assert!(out.contains("undo: atr service move-bot worker"), "{out}");
    assert!(!telegram_on(&worker));
    assert!(telegram_on(&hub));
    let saved: Vec<_> = std::fs::read_dir(worker.with_file_name("move-bot-backup"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(saved.len(), 1);
    assert!(saved[0].join("config.toml").is_file());
    assert!(saved[0].join("hub.toml").is_file());

    // Again: nothing to move, and nothing changed.
    let (ok, out) = atr(home.path(), &worker, &["service", "move-bot", "hub"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains("telegram already runs in the hub service"),
        "{out}"
    );

    // The rollback, given the hub's file this time: the same pair.
    let (ok, out) = atr(home.path(), &hub, &["service", "move-bot", "worker"]);
    assert!(ok, "{out}");
    assert!(telegram_on(&worker));
    assert!(!telegram_on(&hub));
}

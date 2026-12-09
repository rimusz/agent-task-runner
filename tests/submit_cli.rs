//! `atr submit KEY "message"` (#371): the message can be the second argument
//! (`-` reads stdin), and two message sources are refused by name.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn setup() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("home")).unwrap();
    fs::write(dir.path().join("p.md"), "p\n").unwrap();
    let cfg = dir.path().join("config.toml");
    // Port 9 is not listening: `atr submit` falls back to its local submit.
    fs::write(
        &cfg,
        format!(
            r#"
listen = "127.0.0.1:9"
system_prompt_file = "{root}/p.md"
state_db = "{root}/state.db"
worktree_root = "{root}/wt"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            root = dir.path().display(),
        ),
    )
    .unwrap();
    (dir, cfg)
}

fn submit(dir: &Path, cfg: &Path, args: &[&str], stdin: &str) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("submit")
        .args(args)
        .env("ATR_CONFIG", cfg)
        .env("HOME", dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn messages(dir: &Path, key: &str) -> Vec<String> {
    let db = atr::db::Db::open(&dir.join("state.db")).unwrap();
    db.all_messages(key)
        .unwrap()
        .into_iter()
        .map(|m| m.body)
        .collect()
}

#[test]
fn positional_message_is_submitted() {
    let (dir, cfg) = setup();
    let (ok, text) = submit(dir.path(), &cfg, &["k-pos", "fix the footer"], "");
    assert!(ok, "{text}");
    assert_eq!(messages(dir.path(), "k-pos"), vec!["fix the footer"]);
}

#[test]
fn dash_reads_the_message_from_stdin() {
    let (dir, cfg) = setup();
    let (ok, text) = submit(dir.path(), &cfg, &["k-dash", "-"], "from stdin\n");
    assert!(ok, "{text}");
    assert_eq!(messages(dir.path(), "k-dash"), vec!["from stdin\n"]);

    let (ok, text) = submit(dir.path(), &cfg, &["k-empty", "-"], "  \n");
    assert!(!ok, "empty stdin must fail: {text}");
    assert!(text.contains("empty message"), "{text}");
}

#[test]
fn body_flag_still_works() {
    let (dir, cfg) = setup();
    let (ok, text) = submit(dir.path(), &cfg, &["k-body", "--body", "via flag"], "");
    assert!(ok, "{text}");
    assert_eq!(messages(dir.path(), "k-body"), vec!["via flag"]);
}

#[test]
fn two_message_sources_are_refused() {
    let (dir, cfg) = setup();
    let (ok, text) = submit(dir.path(), &cfg, &["k-two", "msg", "--body", "b"], "");
    assert!(!ok, "{text}");
    assert!(
        text.contains("--body") && text.contains("cannot be used with"),
        "{text}"
    );
    assert!(messages(dir.path(), "k-two").is_empty());
}

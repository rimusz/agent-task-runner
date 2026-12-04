//! `atr status` as its own process, beside a state db another process is
//! running a task from (#247).

use std::process::{Command, Stdio};

fn atr(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args(args)
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .stdin(Stdio::null())
        .output()
        .expect("run atr");
    assert!(out.status.success(), "atr {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// The service holds a run in its memory; `atr status` is another process
/// and only has the state db. Its `running:` line read the memory of its own
/// process, so it said `(none)` above a `running (1)` section.
#[test]
fn status_cli_names_the_task_another_process_is_running() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    std::fs::create_dir_all(d.join("home")).unwrap();
    std::fs::write(d.join("prompt.md"), "system\n").unwrap();
    std::fs::write(
        d.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/wt"
repo_path = "{d}"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            d = d.display(),
        ),
    )
    .unwrap();

    // This test process stands in for the service: it owns the open run and
    // stays alive while `atr status` reads the state db.
    let db = atr::db::Db::open(&d.join("state.db")).unwrap();
    db.upsert_task("reh-beta-22", "", None).unwrap();
    assert!(db.claim_task("reh-beta-22").unwrap());
    let run = db
        .start_run("reh-beta-22", "claude", "claude-sonnet-5-5")
        .unwrap();

    let text = atr(d, &["status"]);
    assert!(text.contains("running: reh-beta-22\n"), "{text}");
    assert!(!text.contains("running: (none)"), "{text}");
    assert!(text.contains("running (1)\n"), "{text}");
    let row = text
        .lines()
        .skip_while(|l| !l.starts_with("running (1)"))
        .nth(1)
        .unwrap_or("");
    assert!(
        row.contains("reh-beta-22") && row.contains("claude-sonnet-5-5"),
        "{text}"
    );

    let v: serde_json::Value = serde_json::from_str(&atr(d, &["status", "--json"])).unwrap();
    assert_eq!(v["running"], serde_json::json!(["reh-beta-22"]), "{v}");
    assert_eq!(v["groups"]["running"][0]["key"], "reh-beta-22", "{v}");
    assert_eq!(v["providers"][0]["inflight"], 1, "{v}");

    // The run ends: the line and the section drop it together.
    db.finish_run(run, "success", Some(0)).unwrap();
    db.set_status("reh-beta-22", "waiting").unwrap();
    let text = atr(d, &["status"]);
    assert!(text.contains("running: (none)\n"), "{text}");
    assert!(!text.contains("running ("), "{text}");
}

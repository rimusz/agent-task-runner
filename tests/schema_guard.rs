//! #283: the real `atr` beside a state db a newer atr wrote, and beside one
//! an older atr left. Every path is in the test's temp dir.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn atr(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args(args)
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE", "off")
        .env("NO_COLOR", "1")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .stdin(Stdio::null())
        .output()
        .expect("run atr")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn setup(d: &Path) {
    std::fs::create_dir_all(d.join("home")).unwrap();
    std::fs::write(d.join("prompt.md"), "system\n").unwrap();
    std::fs::write(
        d.join("config.toml"),
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/data/state.db"
worktree_root = "{d}/wt"
repo_path = "{d}"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[github]
enabled = false
[host]
enabled = false
[selfheal]
enabled = false
[log]
path = "{d}/atr.log"
[mcp]
token_file = "{d}/mcp-token"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            d = d.display(),
        ),
    )
    .unwrap();
}

fn user_version(db: &Path) -> i64 {
    atr::db::schema::schema_version_of(db).unwrap().unwrap()
}

fn set_user_version(db: &Path, version: i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .pragma_update(None, "user_version", version)
        .unwrap();
}

/// An atr that meets a db one schema ahead of it: every command that would
/// write refuses with the two versions and the way out, the service does
/// not start, and the flag opens the db for reading only.
#[test]
fn atr_refuses_a_state_db_from_a_newer_atr() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    setup(d);
    let db_path = d.join("data/state.db");
    {
        let db = atr::db::Db::open(&db_path).unwrap();
        db.upsert_task("gh-7", "", None).unwrap();
        db.set_status("gh-7", "done").unwrap();
    }
    let known = atr::db::CURRENT_SCHEMA_VERSION;
    let newer = known + 1;
    set_user_version(&db_path, newer);
    let before = std::fs::read(&db_path).unwrap();

    let refusal = format!(
        "needs state db schema {known}, but {} is schema {newer} (a newer atr wrote it): upgrade atr (`atr upgrade`), or restore the backup",
        db_path.display()
    );
    for args in [
        &["status"][..],
        &["tasks"],
        &["add", "--key", "gh-8", "do it"],
        &["cancel", "gh-7"],
        &["pause"],
        &["serve"],
        &["serve", "--role", "hub"],
    ] {
        let out = atr(d, args);
        let said = text(&out);
        assert!(!out.status.success(), "atr {args:?} must fail: {said}");
        assert!(said.contains(&refusal), "atr {args:?}: {said}");
        assert!(
            said.contains("atr --allow-newer-db doctor"),
            "atr {args:?}: {said}"
        );
    }
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
    assert_eq!(user_version(&db_path), newer);

    // Doctor says it as a failed check, without the flag.
    let out = atr(d, &["doctor"]);
    let said = text(&out);
    let line = said
        .lines()
        .find(|l| l.starts_with("FAIL") && l.contains("state db"))
        .unwrap_or_else(|| panic!("no state db line: {said}"));
    assert!(
        line.starts_with("FAIL")
            && line.contains(&format!("is schema {newer}"))
            && line.contains(&format!("needs schema {known}")),
        "{line}"
    );

    // The flag: read commands open the db read-only and show what is in it.
    let out = atr(d, &["--allow-newer-db", "status"]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("gh-7"), "{said}");
    assert!(said.contains("opened read-only"), "{said}");
    let out = atr(d, &["--allow-newer-db", "tasks", "gh-7"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("gh-7"));
    let out = atr(d, &["--allow-newer-db", "status", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["groups"]["done"][0]["key"], "gh-7", "{v}");

    for args in [
        &["--allow-newer-db", "usage"][..],
        &["--allow-newer-db", "slots", "--json"],
        &["--allow-newer-db", "hub", "cycles"],
        &["--allow-newer-db", "worker", "list", "--no-check"],
        &["--allow-newer-db", "doctor", "--live"],
    ] {
        let out = atr(d, args);
        assert!(out.status.success(), "atr {args:?}: {}", text(&out));
    }

    // It is not a way to run or change anything on such a db.
    for args in [
        &["--allow-newer-db", "serve"][..],
        &["--allow-newer-db", "pause"],
        &["--allow-newer-db", "cancel", "gh-7"],
        &["--allow-newer-db", "tasks", "rm", "gh-7"],
        &["--allow-newer-db", "add", "--key", "gh-8", "do it"],
        &["--allow-newer-db", "upgrade"],
    ] {
        let out = atr(d, args);
        let said = text(&out);
        assert!(!out.status.success(), "atr {args:?} must fail: {said}");
        assert!(
            said.contains(
                "--allow-newer-db is only for `atr doctor` and the commands that only read"
            ),
            "atr {args:?}: {said}"
        );
    }
    assert_eq!(std::fs::read(&db_path).unwrap(), before);
    assert_eq!(user_version(&db_path), newer);
}

/// The first command of a new atr on a db an older atr left: the db is
/// copied beside itself before it is migrated, and the command says where.
#[test]
fn atr_copies_an_older_state_db_before_it_migrates_it() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    setup(d);
    let db_path = d.join("data/state.db");
    {
        let db = atr::db::Db::open(&db_path).unwrap();
        db.upsert_task("gh-7", "", None).unwrap();
        db.set_status("gh-7", "done").unwrap();
    }
    // What the atr before schema 10 left: no `tasks.finished_at`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("ALTER TABLE tasks DROP COLUMN finished_at", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 9i64).unwrap();
    }

    let out = atr(d, &["status"]);
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(said.contains("gh-7"), "{said}");
    let bak = d.join("data/state.db.schema-9.bak");
    assert!(
        said.contains(&format!(
            "schema 9 -> {}. Copy from before the migration: {}",
            atr::db::CURRENT_SCHEMA_VERSION,
            bak.display()
        )),
        "{said}"
    );
    assert!(
        said.contains(&format!("cp '{}' '{}'", bak.display(), db_path.display())),
        "the restore command is printed: {said}"
    );
    assert_eq!(user_version(&bak), 9);
    assert_eq!(user_version(&db_path), atr::db::CURRENT_SCHEMA_VERSION);
    let cols = |p: &Path| -> Vec<String> {
        let conn = rusqlite::Connection::open(p).unwrap();
        let mut st = conn.prepare("PRAGMA table_info(tasks)").unwrap();
        let names = st
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        names
    };
    assert!(!cols(&bak).iter().any(|c| c == "finished_at"));
    assert!(cols(&db_path).iter().any(|c| c == "finished_at"));

    // The next command migrates nothing and says nothing about it.
    let out = atr(d, &["status"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(!text(&out).contains("Copy from before"), "{}", text(&out));
}

/// The service opens its state db before its log exists (the log path is in
/// the config it reads next). The line that names the copy and the command
/// that puts it back must still reach the log file: after an upgrade the
/// service is the first to open the db, and nobody watches its start.
#[test]
fn the_service_logs_the_copy_it_made_before_migrating() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    setup(d);
    let db_path = d.join("data/state.db");
    drop(atr::db::Db::open(&db_path).unwrap());
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("ALTER TABLE tasks DROP COLUMN finished_at", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 9i64).unwrap();
    }

    struct Stop(std::process::Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let err = d.join("serve.err");
    let mut serve = Stop(
        Command::new(env!("CARGO_BIN_EXE_atr"))
            .arg("--config")
            .arg(d.join("config.toml"))
            .arg("serve")
            .env("HOME", d.join("home"))
            .env("ATR_PLAN_USAGE", "off")
            .env("NO_COLOR", "1")
            .env_remove("ATR_CONFIG")
            .env_remove("ATR_ROLE")
            .env_remove("ATR_BOOT_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&err).unwrap())
            .spawn()
            .expect("start atr serve"),
    );
    let bak = d.join("data/state.db.schema-9.bak");
    let want = format!(
        "schema 9 -> {}. Copy from before the migration: {}",
        atr::db::CURRENT_SCHEMA_VERSION,
        bak.display()
    );
    let log = d.join("atr.log");
    let start = std::time::Instant::now();
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.contains(&want) {
            assert!(
                text.contains(&format!("cp '{}' '{}'", bak.display(), db_path.display())),
                "{text}"
            );
            break;
        }
        let said = std::fs::read_to_string(&err).unwrap_or_default();
        assert!(
            serve.0.try_wait().unwrap().is_none(),
            "atr serve ended: {said}\nlog: {text}"
        );
        assert!(
            start.elapsed() < std::time::Duration::from_secs(90),
            "no line about the copy in the log: {text}\nstderr: {said}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(user_version(&bak), 9);
    assert_eq!(user_version(&db_path), atr::db::CURRENT_SCHEMA_VERSION);
}

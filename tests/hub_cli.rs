use std::process::Command;

fn atr(cfg_path: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(cfg_path)
        .args(args)
        .output()
        .expect("run atr")
}

#[test]
fn hub_cycles_and_reset_cli_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let db_path = dir.path().join("state.db");
    let prompt_path = dir.path().join("prompt.md");
    std::fs::write(&prompt_path, "system\n").unwrap();
    std::fs::write(
        &cfg_path,
        format!(
            r#"
state_db = "{db}"
system_prompt_file = "{prompt}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "nixer-app"
path = "{repo}"
github = "NixerTechnologies/nixer-app"
"#,
            db = db_path.display(),
            prompt = prompt_path.display(),
            repo = dir.path().display(),
        ),
    )
    .unwrap();

    let db = atr::db::Db::open(&db_path).unwrap();
    db.hub_replace_issue(
        "NixerTechnologies/nixer-app",
        350,
        &[atr::db::HubLane {
            repo: "NixerTechnologies/nixer-app".into(),
            issue: 350,
            lane: "ios".into(),
            intake: "atr:test".into(),
            kind: "proof".into(),
            worker: "m1".into(),
            label: "atr:m1:ios".into(),
            state: "assigned".into(),
            ..atr::db::HubLane::default()
        }],
    )
    .unwrap();
    drop(db);

    let out = atr(&cfg_path, &["hub", "cycles", "--json"]);
    assert!(
        out.status.success(),
        "cycles --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["issue"], 350);

    let out = atr(
        &cfg_path,
        &["hub", "reset", "NixerTechnologies/nixer-app#350"],
    );
    assert!(
        out.status.success(),
        "reset failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("closed hub cycle NixerTechnologies/nixer-app#350"),
        "{stdout}"
    );

    let out = atr(&cfg_path, &["hub", "cycles"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "no open hub cycles\n");
}

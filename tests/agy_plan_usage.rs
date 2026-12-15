//! #519: `agy` plan usage via `agy usage --json`, flowing into `atr usage --plan`,
//! worker `/status`, the hub dashboard Usage box, and pre-limit provider skip.
//! Uses a fake `agy` binary only; never calls a real CLI.

use atr::clock::Clock;
use atr::config::parse_config_toml;
use atr::hub::dash::{self, Input, Snap};
use atr::hub::history::Range;
use jiff::Timestamp;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

fn install_fake_agy(dir: &Path) -> (PathBuf, PathBuf) {
    let bin_dir = dir.join("bin");
    let fake_dir = dir.join("fake");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&fake_dir).unwrap();
    let dst = bin_dir.join("agy");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-agent.sh");
    std::fs::copy(&src, &dst).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    (dst, fake_dir)
}

fn write_worker_config(dir: &Path, agy_bin: &Path, grok_bin: &Path) -> PathBuf {
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/wt"
repo_path = "{d}"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"

[[provider]]
name = "agy"
kind = "agy"
cli = "{agy}"
skip_at = 0.9

[[provider]]
name = "grok"
kind = "grok"
cli = "{grok}"
"#,
            d = dir.display(),
            agy = agy_bin.display(),
            grok = grok_bin.display(),
        ),
    )
    .unwrap();
    cfg_path
}

fn run_atr_usage_plan(dir: &Path, cfg_path: &Path) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_atr"))
        .arg("--config")
        .arg(cfg_path)
        .args(["usage", "--plan", "--json"])
        .env("HOME", dir.join("home"))
        .env("ATR_PLAN_USAGE_HOME", dir.join("home"))
        .env_remove("ATR_PLAN_USAGE")
        .env_remove("ATR_CONFIG")
        .env_remove("ATR_ROLE")
        .stdin(Stdio::null())
        .output()
        .expect("run atr usage --plan --json");
    assert!(
        out.status.success(),
        "atr usage --plan --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid plan_usage json")
}

#[test]
fn cli_usage_plan_reads_fake_agy_and_degrades_on_failure() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let (agy_bin, fake_dir) = install_fake_agy(dir.path());
    let cfg_path = write_worker_config(dir.path(), &agy_bin, &dir.path().join("missing-grok"));

    // 1) Healthy fake `agy usage --json`: all four windows returned with source `agy usage --json`.
    let v = run_atr_usage_plan(dir.path(), &cfg_path);
    let agy_rows: Vec<&Value> = v["plan_usage"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["provider"] == "agy")
        .collect();
    assert_eq!(agy_rows.len(), 4, "{agy_rows:?}");
    for r in &agy_rows {
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(r["source"], "agy usage --json", "{r}");
        assert!(r["resets_at"].is_string(), "{r}");
    }
    let pct = |m: &str| {
        agy_rows
            .iter()
            .find(|r| r["metric"] == m)
            .and_then(|r| r["pct"].as_f64())
    };
    assert_eq!(pct("gemini_7d"), Some(10.0));
    assert_eq!(pct("gemini_5h"), Some(27.0));
    assert_eq!(pct("claude_gpt_7d"), Some(2.0));
    assert_eq!(pct("claude_gpt_5h"), Some(3.0));

    // 2) Failing fake `agy usage`: degrades to `status: "unknown"`, never fails the command.
    std::fs::write(fake_dir.join("agy.usage.exit"), "1").unwrap();
    std::fs::write(fake_dir.join("agy.usage.stderr"), "boom\n").unwrap();
    std::fs::write(fake_dir.join("agy.usage.json"), "").unwrap();
    let v = run_atr_usage_plan(dir.path(), &cfg_path);
    let agy_rows: Vec<&Value> = v["plan_usage"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["provider"] == "agy")
        .collect();
    assert_eq!(agy_rows.len(), 1, "{agy_rows:?}");
    assert_eq!(agy_rows[0]["status"], "unknown", "{agy_rows:?}");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn agy_plan_usage_flows_to_dashboard_and_degrades_to_not_reported() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("ATR_PLAN_USAGE");
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("ATR_PLAN_USAGE_HOME", dir.path().join("home"));
    let (agy_bin, fake_dir) = install_fake_agy(dir.path());
    let cfg_path = write_worker_config(dir.path(), &agy_bin, &dir.path().join("missing-grok"));
    let cfg = atr::config::load_config(&cfg_path).unwrap();
    let shared = atr::app::Shared::from_config(cfg_path, cfg.clone()).unwrap();

    // 1) Refresh populates cache from fake `agy usage --json`; worker `/status`
    //    and hub dashboard Usage box show all four agy windows.
    atr::plan_usage::cache_clear();
    let _ = atr::plan_usage::refresh(&cfg.providers, &shared.db).await;
    let st = shared.status_json();
    let agy_prov = st["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "agy")
        .unwrap();
    let usage_str = agy_prov["usage"].as_str().unwrap();
    assert!(usage_str.contains("gemini 5h 27%"), "{usage_str}");
    assert!(usage_str.contains("7d 10%"), "{usage_str}");
    assert!(usage_str.contains("claude/gpt 5h 3%"), "{usage_str}");

    let hub_cfg = parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/hub.db"
worktree_root = "{d}/wt"
repo_path = "{d}"
system_prompt_file = "{d}/prompt.md"
display_timezone = "UTC"
[[provider]]
name = "agy"
kind = "agy"
cli = "{agy}"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
"#,
        d = dir.path().display(),
        agy = agy_bin.display(),
    ))
    .unwrap();
    let now: Timestamp = "2026-12-15T12:00:00Z".parse().unwrap();
    let mut snaps = HashMap::new();
    snaps.insert(
        "host-a".into(),
        Snap {
            status: Some(st),
            ok_at: Some(now),
            tried_at: Some(now),
            ..Default::default()
        },
    );
    let range = Range::from_query(None, now).unwrap();
    let dash_val = dash::build(&Input {
        cfg: &hub_cfg,
        now,
        snaps: &snaps,
        lanes: &[],
        events: &[],
        samples: &[],
        waiting: &[],
        heartbeats: &[],
        hub_host: None,
        same_host: &HashSet::new(),
        hub_version: "0.1.92",
        intake_paused: false,
        worker_samples: &HashMap::new(),
        range: &range,
        gh_ended: &HashMap::new(),
    });
    let no_nums = dash_val["usage"]["no_numbers"].as_array().unwrap();
    assert!(!no_nums.iter().any(|x| x == "agy"), "{dash_val}");
    let agy_row = dash_val["usage"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == "agy")
        .expect("agy row in hub dashboard usage");
    let bars = agy_row["bars"].as_array().unwrap();
    assert_eq!(bars.len(), 4, "{bars:?}");
    let bar_pct = |label: &str| {
        bars.iter()
            .find(|b| b["label"] == label)
            .and_then(|b| b["pct"].as_i64())
    };
    assert_eq!(bar_pct("Gemini, 5 hours"), Some(27));
    assert_eq!(bar_pct("Gemini, 7 days"), Some(10));
    assert_eq!(bar_pct("Claude and GPT, 5 hours"), Some(3));
    assert_eq!(bar_pct("Claude and GPT, 7 days"), Some(2));
    assert!(bars.iter().all(|b| b["resets"].is_string()), "{bars:?}");

    // 2) Failing fake `agy` degrades to "not reported" on both worker and hub dashboard.
    std::fs::write(
        fake_dir.join("agy.usage.stderr"),
        "not logged into Antigravity\n",
    )
    .unwrap();
    std::fs::write(fake_dir.join("agy.usage.json"), "").unwrap();
    std::fs::write(fake_dir.join("agy.usage.exit"), "1").unwrap();
    atr::plan_usage::cache_clear();
    let _ = atr::plan_usage::refresh(&cfg.providers, &shared.db).await;
    let st_fail = shared.status_json();
    let agy_prov = st_fail["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "agy")
        .unwrap();
    assert_eq!(agy_prov["usage"], "usage: not reported");
    snaps.get_mut("host-a").unwrap().status = Some(st_fail);
    let dash_fail = dash::build(&Input {
        cfg: &hub_cfg,
        now,
        snaps: &snaps,
        lanes: &[],
        events: &[],
        samples: &[],
        waiting: &[],
        heartbeats: &[],
        hub_host: None,
        same_host: &HashSet::new(),
        hub_version: "0.1.92",
        intake_paused: false,
        worker_samples: &HashMap::new(),
        range: &range,
        gh_ended: &HashMap::new(),
    });
    assert!(
        dash_fail["usage"]["no_numbers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x == "agy"),
        "{dash_fail}"
    );
    atr::plan_usage::cache_clear();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn agy_near_limit_skips_to_next_provider_before_quota_error() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("ATR_PLAN_USAGE");
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("ATR_PLAN_USAGE_HOME", dir.path().join("home"));
    let (agy_bin, fake_dir) = install_fake_agy(dir.path());
    // Install a fake grok binary so `grok.cli.exists()` is true (never invoked).
    let grok_bin = dir.path().join("bin/grok");
    std::fs::write(&grok_bin, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&grok_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Fake `agy usage --json` reporting 5% left (95% used) on both model groups.
    std::fs::write(
        fake_dir.join("agy.usage.json"),
        r#"{"status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t5%\t2099-12-21T14:43:20Z\nGemini Models\tFive Hour Limit Remaining\t5%\t2099-12-15T19:03:17Z\nClaude and GPT models\tWeekly Limit Remaining\t5%\t2099-12-18T09:40:13Z\nClaude and GPT models\tFive Hour Limit Remaining\t5%\t2099-12-15T21:18:24Z\n"}"#,
    )
    .unwrap();
    let cfg_path = write_worker_config(dir.path(), &agy_bin, &grok_bin);
    let cfg = atr::config::load_config(&cfg_path).unwrap();
    let shared = atr::app::Shared::from_config(cfg_path, cfg.clone()).unwrap();
    atr::plan_usage::cache_clear();
    let _ = atr::plan_usage::refresh(&cfg.providers, &shared.db).await;

    let clock = Clock::frozen("2026-12-15T12:00:00Z".parse().unwrap());
    let task = atr::db::Task {
        key: "t-agy-skip".into(),
        ..Default::default()
    };
    let picked =
        atr::scheduler::pick_provider(&cfg, &shared.db, &HashMap::new(), &task, &clock).unwrap();
    assert_eq!(
        picked.as_ref().map(|p| p.name.as_str()),
        Some("grok"),
        "agy near limit must fail over to grok before running"
    );
    atr::plan_usage::cache_clear();
}

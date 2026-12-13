use super::*;
use jiff::SignedDuration;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

/// A fake `xcrun` on a temp `PATH` dir. `booted` holds one `<udid> <name>`
/// line per booted device; `simctl shutdown` removes the line and appends
/// the UDID to `shutdowns`; every call is appended to `calls`. A
/// `fail_shutdown` (`fail_list`) file makes shutdown (list) fail.
const FAKE_XCRUN: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo "$*" >> "$dir/calls"
[ "$1" = simctl ] || exit 2
shift
case "$1" in
list)
  if [ -e "$dir/fail_list" ]; then
    echo "CoreSimulatorService connection became invalid" >&2
    exit 1
  fi
  printf '{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-18-0":['
  sep=
  while read -r udid name; do
    [ -n "$udid" ] || continue
    printf '%s{"udid":"%s","name":"%s","state":"Booted","isAvailable":true}' "$sep" "$udid" "$name"
    sep=,
  done < "$dir/booted"
  printf '],"com.apple.CoreSimulator.SimRuntime.iOS-17-5":[{"udid":"OFF-1","name":"Old","state":"Shutdown"}]}}\n'
  ;;
shutdown)
  if [ -e "$dir/fail_shutdown" ]; then
    echo "Unable to shutdown device" >&2
    exit 164
  fi
  grep -v "^$2 " "$dir/booted" > "$dir/booted.tmp"
  mv "$dir/booted.tmp" "$dir/booted"
  echo "$2" >> "$dir/shutdowns"
  ;;
*) exit 2 ;;
esac
"#;

struct Fake {
    dir: tempfile::TempDir,
    sim: Simctl,
    db: Db,
}

impl Fake {
    fn new() -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let xcrun = bin.join("xcrun");
        std::fs::write(&xcrun, FAKE_XCRUN).unwrap();
        std::fs::set_permissions(&xcrun, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(bin.join("booted"), "").unwrap();
        let path = std::env::join_paths([dir.path().join("empty"), bin.clone()]).unwrap();
        let sim = Simctl::from_path_env(&path).expect("fake xcrun on PATH");
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        Fake { dir, sim, db }
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    fn boot(&self, udid: &str, name: &str) {
        let p = self.bin().join("booted");
        let mut s = std::fs::read_to_string(&p).unwrap();
        s.push_str(&format!("{udid} {name}\n"));
        std::fs::write(p, s).unwrap();
    }

    fn halt(&self, udid: &str) {
        let p = self.bin().join("booted");
        let s: String = std::fs::read_to_string(&p)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with(&format!("{udid} ")))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(p, s).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.bin().join(name)).unwrap_or_default()
    }

    fn shutdowns(&self) -> Vec<String> {
        self.read("shutdowns").lines().map(String::from).collect()
    }

    fn calls(&self) -> usize {
        self.read("calls").lines().count()
    }

    fn queue(&self, key: &str, labels: &str) {
        self.db.upsert_task(key, "/tmp/app-repo", None).unwrap();
        self.db.set_task_labels(key, labels).unwrap();
        self.db.set_status(key, "queued").unwrap();
    }
}

fn cfg(minutes: u64) -> Config {
    crate::config::parse_config_toml(&format!(
        r#"
repo_path = "/tmp"
[[provider]]
name = "claude"
kind = "claude"
[proof]
simulator_idle_shutdown_minutes = {minutes}
"#
    ))
    .unwrap()
}

fn t(min: i64) -> Timestamp {
    crate::rfc3339::parse("2026-12-12T10:00:00Z").unwrap() + SignedDuration::from_mins(min)
}

fn names(d: &[Device]) -> Vec<&str> {
    d.iter().map(|d| d.id.as_str()).collect()
}

#[test]
fn default_is_twenty_minutes_and_zero_parses() {
    let plain = crate::config::parse_config_toml(
        "repo_path = \"/tmp\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
    )
    .unwrap();
    assert_eq!(plain.proof.simulator_idle_shutdown_minutes, 20);
    assert_eq!(cfg(0).proof.simulator_idle_shutdown_minutes, 0);
}

#[test]
fn parses_booted_and_booting_devices_only() {
    let text = r#"{"devices":{
      "rt-a":[{"udid":"B","name":"iPhone 16","state":"Booted"},
              {"udid":"S","name":"iPad","state":"Shutdown"}],
      "rt-b":[{"udid":"A","name":"iPhone SE","state":"Booting"},
              {"udid":"","name":"broken","state":"Booted"}],
      "rt-c":[]}}"#;
    let got = parse_booted(text).unwrap();
    assert_eq!(names(&got), vec!["A", "B"]);
    assert_eq!(got[1].name, "iPhone 16");
    assert!(parse_booted("not json").is_err());
    assert!(parse_booted("{}").is_err());
}

#[test]
fn finds_xcrun_on_path_and_skips_what_cannot_run() {
    let f = Fake::new();
    assert_eq!(f.sim.program, f.bin().join("xcrun"));
    let other = f.dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("xcrun"), "not executable").unwrap();
    assert!(Simctl::from_path_env(other.as_os_str()).is_none());
    assert!(Simctl::from_path_env(OsStr::new("")).is_none());
    let both = std::env::join_paths([other, f.bin()]).unwrap();
    assert_eq!(
        Simctl::from_path_env(&both).unwrap().program,
        f.bin().join("xcrun")
    );
}

#[test]
fn ios_lane_is_every_proof_lane_but_android() {
    let cfg = cfg(20);
    let task = |key: &str, labels: &str| Task {
        key: key.into(),
        labels: labels.into(),
        ..Task::default()
    };
    assert!(is_ios_lane(&cfg, &task("app-repo-11-ios", "")));
    assert!(is_ios_lane(&cfg, &task("host-a-347-3ea14be3-ios-r2", "")));
    assert!(!is_ios_lane(&cfg, &task("app-repo-11-android", "")));
    // A proof label without a lane: atr cannot tell, so it counts.
    assert!(is_ios_lane(&cfg, &task("t1", "atr:test")));
    assert!(is_ios_lane(&cfg, &task("t2", "atr:test,atr:host-a:ios")));
    assert!(!is_ios_lane(
        &cfg,
        &task("t3", "atr:test,atr:host-a:android")
    ));
    // Not a proof lane at all.
    assert!(!is_ios_lane(&cfg, &task("code-1", "atr:code")));
    assert!(!is_ios_lane(&cfg, &task("app-repo-5-review-cli", "")));
}

/// The whole cycle: the operator's simulator stays up, the one the lane
/// booted goes down after the idle time, and not before.
#[test]
fn shuts_down_only_what_the_lane_booted_after_the_idle_time() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    f.boot("OP-1", "Operator Phone");
    tr.lane_started(&f.db, &f.sim, "app-repo-11-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    // Mid-lane pass claims the new device.
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(5)).is_empty());
    assert!(State::load(&KIND, &f.db).owned.contains_key("ATR-1"));
    f.boot("ATR-2", "iPad");
    tr.lane_ended(&f.db, &f.sim, "app-repo-11-ios", t(10));
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.owned.keys().collect::<Vec<_>>(), vec!["ATR-1", "ATR-2"]);
    assert!(st.operator.contains("OP-1"));

    assert!(tr.tick(&cfg, &f.db, &f.sim, t(29)).is_empty());
    assert!(f.shutdowns().is_empty());
    let done = tr.tick(&cfg, &f.db, &f.sim, t(30));
    assert_eq!(names(&done), vec!["ATR-1", "ATR-2"]);
    assert_eq!(f.shutdowns(), vec!["ATR-1", "ATR-2"]);
    assert_eq!(f.read("booted"), "OP-1 Operator Phone\n");
    let st = State::load(&KIND, &f.db);
    assert!(st.owned.is_empty());
    let last = st.last_shutdown.unwrap();
    assert_eq!(last.at, t(30).to_string());
    assert_eq!(last.devices.len(), 2);
    // Nothing owned any more: later passes leave the operator's alone.
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(300)).is_empty());
    assert_eq!(f.shutdowns().len(), 2);
}

#[test]
fn never_shuts_down_while_an_ios_lane_is_queued_or_running() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "app-repo-11-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "app-repo-11-ios", t(1));

    f.queue("app-repo-12-ios", "");
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(60)).is_empty());
    f.db.set_status("app-repo-12-ios", "running").unwrap();
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(90)).is_empty());
    assert!(f.shutdowns().is_empty());
    // The queued/running lane counts as activity: the clock starts again.
    f.db.set_status("app-repo-12-ios", "done").unwrap();
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(109)).is_empty());
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(110))), vec!["ATR-1"]);
}

#[test]
fn an_android_lane_does_not_hold_the_shutdown() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "app-repo-11-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "app-repo-11-ios", t(1));
    f.queue("app-repo-11-android", "");
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(21))), vec!["ATR-1"]);
}

#[test]
fn a_lane_running_in_this_process_holds_the_shutdown() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(1));
    // A second lane runs (no queued row needed): the pass waits.
    tr.lane_started(&f.db, &f.sim, "a-2-ios", t(30));
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(60)).is_empty());
    // The device it found up was atr's already, not the operator's.
    assert!(!State::load(&KIND, &f.db).operator.contains("ATR-1"));
    tr.lane_ended(&f.db, &f.sim, "a-2-ios", t(61));
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(81))), vec!["ATR-1"]);
}

#[test]
fn a_second_lane_claims_what_the_first_lane_boots_meanwhile() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    // The first lane's device is up when the second starts: still atr's.
    tr.lane_started(&f.db, &f.sim, "a-2-ios", t(1));
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(2));
    tr.lane_ended(&f.db, &f.sim, "a-2-ios", t(3));
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(23))), vec!["ATR-1"]);
}

#[test]
fn a_simulator_booted_while_no_lane_runs_is_the_operators() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(1));
    f.boot("OP-2", "Operator iPad");
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(5)).is_empty());
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(21))), vec!["ATR-1"]);
    assert_eq!(f.read("booted"), "OP-2 Operator iPad\n");
    // A later lane finds it up: still the operator's.
    tr.lane_started(&f.db, &f.sim, "a-2-ios", t(30));
    tr.lane_ended(&f.db, &f.sim, "a-2-ios", t(31));
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(200)).is_empty());
    assert!(State::load(&KIND, &f.db).owned.is_empty());
}

#[test]
fn a_device_shut_down_by_hand_is_forgotten_and_judged_again() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("DEV-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(1));
    // The operator shuts it down and boots it again while no lane runs.
    f.halt("DEV-1");
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(2)).is_empty());
    assert!(State::load(&KIND, &f.db).owned.is_empty());
    f.boot("DEV-1", "iPhone 16");
    tr.lane_started(&f.db, &f.sim, "a-2-ios", t(3));
    tr.lane_ended(&f.db, &f.sim, "a-2-ios", t(4));
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(100)).is_empty());
    assert!(f.shutdowns().is_empty());
}

#[test]
fn an_operator_device_a_lane_boots_again_after_it_went_down_is_atrs() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    f.boot("DEV-1", "iPhone 16");
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    // The lane shuts it down and boots it again (a clean device).
    f.halt("DEV-1");
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(1)).is_empty());
    f.boot("DEV-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(2));
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(22))), vec!["DEV-1"]);
}

#[test]
fn zero_minutes_never_shuts_down() {
    let f = Fake::new();
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(1));
    let calls = f.calls();
    assert!(tr.tick(&cfg(0), &f.db, &f.sim, t(10_000)).is_empty());
    assert_eq!(f.calls(), calls, "off: no simctl call at all");
    assert!(f.shutdowns().is_empty());
}

#[test]
fn no_simctl_call_when_there_is_nothing_to_watch() {
    let f = Fake::new();
    let tr = Tracker::new(&KIND);
    f.boot("OP-1", "Operator Phone");
    for m in 0..5 {
        assert!(tr.tick(&cfg(20), &f.db, &f.sim, t(m * 30)).is_empty());
    }
    assert_eq!(f.calls(), 0);
}

#[test]
fn a_failed_shutdown_is_logged_once_and_not_retried() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(1));
    std::fs::write(f.bin().join("fail_shutdown"), "").unwrap();
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(21)).is_empty());
    let st = State::load(&KIND, &f.db);
    assert!(st.owned.is_empty());
    let last = st.last_shutdown.unwrap();
    assert!(last.devices.is_empty());
    assert_eq!(names(&last.failed), vec!["ATR-1"]);
    let calls = f.calls();
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(50)).is_empty());
    assert_eq!(f.calls(), calls);
}

#[test]
fn a_restart_does_not_shut_down_at_once_without_a_recorded_lane() {
    let f = Fake::new();
    let cfg = cfg(20);
    f.boot("ATR-1", "iPhone 16");
    let mut st = State::default();
    st.owned.insert("ATR-1".into(), "iPhone 16".into());
    st.save(&KIND, &f.db);
    let tr = Tracker::new(&KIND);
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(0)).is_empty());
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(19)).is_empty());
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(20))), vec!["ATR-1"]);
}

#[test]
fn status_shows_what_atr_booted_and_the_next_and_last_shutdown() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tz = &cfg.display_timezone;
    let tr = Tracker::new(&KIND);
    let v = json!({"simulators": status_json(&cfg, &f.db, t(0))});
    assert_eq!(v["simulators"]["idle_shutdown_minutes"], 20);
    assert!(
        status_line(&v, tz).is_none(),
        "nothing booted, nothing shut down"
    );

    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    f.boot("ATR-1", "iPhone 16");
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(1));
    let v = json!({"simulators": status_json(&cfg, &f.db, t(2))});
    assert_eq!(v["simulators"]["next_shutdown"], t(21).to_string());
    assert_eq!(v["simulators"]["booted_by_atr"][0]["name"], "iPhone 16");
    let line = status_line(&v, tz).unwrap();
    assert!(line.starts_with("simulators: 1 booted by atr (iPhone 16); shutdown planned "));
    assert!(line.contains(&tz.format(t(21))), "{line}");

    // A queued iOS lane: no planned time, the line says what it waits for.
    f.queue("a-2-ios", "");
    let v = json!({"simulators": status_json(&cfg, &f.db, t(2))});
    assert!(v["simulators"]["next_shutdown"].is_null());
    assert_eq!(v["simulators"]["ios_lanes_busy"], 1);
    assert!(status_line(&v, tz)
        .unwrap()
        .contains("shutdown 20 min after the last iOS lane ends"));
    f.db.set_status("a-2-ios", "done").unwrap();

    tr.tick(&cfg, &f.db, &f.sim, t(21));
    let v = json!({"simulators": status_json(&cfg, &f.db, t(22))});
    assert!(v["simulators"]["next_shutdown"].is_null());
    let line = status_line(&v, tz).unwrap();
    assert_eq!(
        line,
        format!(
            "simulators: last shutdown {}: 1 simulator",
            tz.format(t(21))
        )
    );
    // Off: said plainly while atr still owns one.
    let off = self::cfg(0);
    let mut st = State::load(&KIND, &f.db);
    st.owned.insert("ATR-9".into(), "iPad".into());
    st.save(&KIND, &f.db);
    let v = json!({"simulators": status_json(&off, &f.db, t(22))});
    assert!(status_line(&v, tz).unwrap().contains("idle shutdown off"));
}

#[test]
fn a_failed_start_snapshot_claims_nothing_for_that_lane() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    f.boot("OP-1", "Operator Phone");
    std::fs::write(f.bin().join("fail_list"), "").unwrap();
    tr.lane_started(&f.db, &f.sim, "a-1-ios", t(0));
    std::fs::remove_file(f.bin().join("fail_list")).unwrap();
    f.boot("ATR-1", "iPhone 16");
    // atr does not know OP-1 was up before the lane: it claims nothing.
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(1)).is_empty());
    tr.lane_ended(&f.db, &f.sim, "a-1-ios", t(2));
    assert!(State::load(&KIND, &f.db).owned.is_empty());
    assert!(tr.tick(&cfg, &f.db, &f.sim, t(100)).is_empty());
    assert!(f.shutdowns().is_empty());
    // The next lane with a good snapshot works again.
    tr.lane_started(&f.db, &f.sim, "a-2-ios", t(200));
    f.boot("ATR-2", "iPad");
    tr.lane_ended(&f.db, &f.sim, "a-2-ios", t(201));
    assert_eq!(names(&tr.tick(&cfg, &f.db, &f.sim, t(221))), vec!["ATR-2"]);
    assert_eq!(f.read("booted"), "OP-1 Operator Phone\nATR-1 iPhone 16\n");
}

/// A state saved before the shared core (`udid`, `last_ios_lane`) still
/// loads, and `/status` still names a simulator by `udid`.
#[test]
fn an_older_saved_state_loads_and_status_keeps_its_keys() {
    let f = Fake::new();
    let old = r#"{"owned":{"ATR-1":"iPhone 16"},"operator":["OP-1"],
      "last_ios_lane":"2026-12-12T10:00:00Z",
      "last_shutdown":{"at":"2026-12-12T09:00:00Z",
        "devices":[{"udid":"ATR-0","name":"iPad"}],"failed":[]}}"#;
    f.db.meta_set(META_KEY, old).unwrap();
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.last_lane.as_deref(), Some("2026-12-12T10:00:00Z"));
    assert_eq!(names(&st.last_shutdown.unwrap().devices), vec!["ATR-0"]);
    let v = status_json(&cfg(20), &f.db, t(1));
    assert_eq!(v["last_ios_lane"], "2026-12-12T10:00:00Z");
    assert_eq!(v["booted_by_atr"][0]["udid"], "ATR-1");
    assert_eq!(v["last_shutdown"]["devices"][0]["udid"], "ATR-0");
}

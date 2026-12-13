use super::*;
use crate::devidle::State;
use jiff::SignedDuration;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

/// A fake `adb` in a temp dir. `devices` holds one `<serial> <state>
/// [model [avd]]` line per attached device; `-s <serial> emu avd name`
/// prints the avd (fails like a console that does not answer without one,
/// or with `-`); `-s <serial> emu kill` removes the line and appends the
/// serial to `kills`; every call is appended to `calls`. A `fail_kill`
/// (`fail_list`) file makes kill (list) fail.
const FAKE_ADB: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo "$*" >> "$dir/calls"
case "$1" in
devices)
  if [ -e "$dir/fail_list" ]; then
    echo "adb: cannot connect to daemon" >&2
    exit 1
  fi
  echo "List of devices attached"
  while read -r serial state model avd; do
    [ -n "$serial" ] || continue
    if [ -n "$model" ]; then
      echo "$serial	$state product:sdk model:$model device:emu64a transport_id:1"
    else
      echo "$serial	$state transport_id:2"
    fi
  done < "$dir/devices"
  echo
  ;;
-s)
  serial=$2
  if [ "$3 $4 $5" = "emu avd name" ]; then
    avd=$(grep "^$serial " "$dir/devices" | awk '{print $4}')
    if [ -z "$avd" ] || [ "$avd" = "-" ]; then
      echo "error: could not connect to TCP port" >&2
      exit 1
    fi
    printf '%s\r\nOK\r\n' "$avd"
    exit 0
  fi
  [ "$3 $4" = "emu kill" ] || exit 2
  if [ -e "$dir/fail_kill" ]; then
    echo "error: could not connect to TCP port" >&2
    exit 1
  fi
  if ! grep -q "^$serial " "$dir/devices"; then
    echo "error: device '$serial' not found" >&2
    exit 1
  fi
  grep -v "^$serial " "$dir/devices" > "$dir/devices.tmp"
  mv "$dir/devices.tmp" "$dir/devices"
  echo "$serial" >> "$dir/kills"
  echo "OK: killing emulator, bye bye"
  ;;
*) exit 2 ;;
esac
"#;

struct Fake {
    dir: tempfile::TempDir,
    adb: Adb,
    db: Db,
}

impl Fake {
    fn new() -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let adb = bin.join("adb");
        std::fs::write(&adb, FAKE_ADB).unwrap();
        std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(bin.join("devices"), "").unwrap();
        let probe = crate::hostcaps::android_probe_in(
            bin.as_os_str(),
            [None, None],
            &dir.path().join("home"),
            false,
        );
        let adb = Adb::from_probe(&probe).expect("fake adb on PATH");
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        Fake { dir, adb, db }
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    fn attach(&self, serial: &str, model: &str) {
        let p = self.bin().join("devices");
        let mut s = std::fs::read_to_string(&p).unwrap();
        s.push_str(&format!("{serial} device {model}\n"));
        std::fs::write(p, s).unwrap();
    }

    /// An emulator whose console answers `emu avd name` with `avd` (`-`:
    /// does not answer yet).
    fn attach_avd(&self, serial: &str, model: &str, avd: &str) {
        let p = self.bin().join("devices");
        let mut s = std::fs::read_to_string(&p).unwrap();
        s.push_str(&format!("{serial} device {model} {avd}\n"));
        std::fs::write(p, s).unwrap();
    }

    fn detach(&self, serial: &str) {
        let p = self.bin().join("devices");
        let s: String = std::fs::read_to_string(&p)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with(&format!("{serial} ")))
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(p, s).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.bin().join(name)).unwrap_or_default()
    }

    fn kills(&self) -> Vec<String> {
        self.read("kills").lines().map(String::from).collect()
    }

    fn calls(&self) -> usize {
        self.read("calls").lines().count()
    }

    fn queue(&self, key: &str) {
        self.db.upsert_task(key, "/tmp/app-repo", None).unwrap();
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
emulator_idle_shutdown_minutes = {minutes}
"#
    ))
    .unwrap()
}

fn t(min: i64) -> Timestamp {
    crate::rfc3339::parse("2026-12-12T10:00:00Z").unwrap() + SignedDuration::from_mins(min)
}

fn ids(d: &[Device]) -> Vec<&str> {
    d.iter().map(|d| d.id.as_str()).collect()
}

#[test]
fn default_is_twenty_minutes_and_independent_of_the_simulator_setting() {
    let plain = crate::config::parse_config_toml(
        "repo_path = \"/tmp\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\n",
    )
    .unwrap();
    assert_eq!(plain.proof.emulator_idle_shutdown_minutes, 20);
    let off = cfg(0);
    assert_eq!(off.proof.emulator_idle_shutdown_minutes, 0);
    assert_eq!(off.proof.simulator_idle_shutdown_minutes, 20);
}

#[test]
fn parses_emulators_only_in_any_state() {
    let text = "* daemon not running; starting now at tcp:5037\n\
                * daemon started successfully\n\
                List of devices attached\n\
                emulator-5556\toffline transport_id:3\n\
                R5CT1234567    device usb:1-1 product:phone model:Phone_X device:x transport_id:4\n\
                192.168.0.20:5555 device product:tv model:TV_Box transport_id:5\n\
                emulator-5554          device product:sdk_gphone64 model:sdk_gphone64_arm64 device:emu64a transport_id:1\n\
                emulator-x device\n\
                \n";
    let got = parse_devices(text);
    assert_eq!(ids(&got), vec!["emulator-5554", "emulator-5556"]);
    assert_eq!(got[0].name, "sdk_gphone64_arm64");
    assert_eq!(got[1].name, "");
    assert!(parse_devices("List of devices attached\n\n").is_empty());
    assert!(is_emulator_serial("emulator-5554"));
    for s in [
        "emulator-",
        "emulator-55a4",
        "R5CT1234567",
        "localhost:5555",
        "",
    ] {
        assert!(!is_emulator_serial(s), "{s}");
    }
}

#[test]
fn android_lane_is_an_android_proof_lane_only() {
    let cfg = cfg(20);
    let task = |key: &str, labels: &str| Task {
        key: key.into(),
        labels: labels.into(),
        ..Task::default()
    };
    assert!(is_android_lane(&cfg, &task("app-repo-11-android", "")));
    assert!(is_android_lane(
        &cfg,
        &task("t3", "atr:test,atr:host-a:android")
    ));
    assert!(!is_android_lane(&cfg, &task("app-repo-11-ios", "")));
    // A proof label without a lane: atr cannot tell, so it is not one.
    assert!(!is_android_lane(&cfg, &task("t1", "atr:test")));
    assert!(!is_android_lane(&cfg, &task("code-1", "atr:code")));
}

/// The whole cycle: the operator's emulator and a physical device stay up,
/// the emulator the lane started goes down after the idle time, and not
/// before.
#[test]
fn stops_only_the_emulators_the_lane_started_after_the_idle_time() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    f.attach("emulator-5554", "sdk_gphone64_arm64");
    f.attach("R5CT1234567", "Phone_X");
    tr.lane_started(&f.db, &f.adb, "app-repo-11-android", t(0));
    f.attach("emulator-5556", "sdk_gphone64_arm64");
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(5)).is_empty());
    f.attach("R5CT7654321", "Phone_Y");
    tr.lane_ended(&f.db, &f.adb, "app-repo-11-android", t(10));
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.owned.keys().collect::<Vec<_>>(), vec!["emulator-5556"]);
    assert_eq!(
        st.operator.iter().collect::<Vec<_>>(),
        vec!["emulator-5554"]
    );

    assert!(tr.tick(&cfg, &f.db, &f.adb, t(29)).is_empty());
    assert!(f.kills().is_empty());
    let done = tr.tick(&cfg, &f.db, &f.adb, t(30));
    assert_eq!(ids(&done), vec!["emulator-5556"]);
    assert_eq!(f.kills(), vec!["emulator-5556"]);
    assert!(f.read("calls").contains("-s emulator-5556 emu kill"));
    assert_eq!(
        f.read("devices"),
        "emulator-5554 device sdk_gphone64_arm64\n\
         R5CT1234567 device Phone_X\n\
         R5CT7654321 device Phone_Y\n"
    );
    let st = State::load(&KIND, &f.db);
    assert!(st.owned.is_empty());
    assert_eq!(st.last_shutdown.unwrap().at, t(30).to_string());
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(300)).is_empty());
    assert_eq!(f.kills().len(), 1);
}

#[test]
fn never_kills_a_physical_device_even_if_the_state_names_one() {
    let f = Fake::new();
    let cfg = cfg(20);
    f.attach("R5CT1234567", "Phone_X");
    // A state db edited by hand, or from a build that had a bug.
    let mut st = State::default();
    st.owned.insert("R5CT1234567".into(), "Phone_X".into());
    st.last_lane = Some(t(0).to_string());
    st.save(&KIND, &f.db);
    let tr = Tracker::new(&KIND);
    // adb does not list it as an emulator: atr forgets it.
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(100)).is_empty());
    assert!(f.kills().is_empty());
    assert!(State::load(&KIND, &f.db).owned.is_empty());
    assert!(f.adb.kill("R5CT1234567").is_err());
    assert!(!f.read("calls").contains("emu kill"));
}

#[test]
fn a_restart_keeps_the_lists() {
    let f = Fake::new();
    let cfg = cfg(20);
    f.attach("emulator-5554", "Operator");
    let before = Tracker::new(&KIND);
    before.lane_started(&f.db, &f.adb, "app-repo-11-android", t(0));
    f.attach("emulator-5556", "Lane");
    before.lane_ended(&f.db, &f.adb, "app-repo-11-android", t(1));
    drop(before);
    // A new process: the lists and the idle clock come from the state db.
    let after = Tracker::new(&KIND);
    assert!(after.tick(&cfg, &f.db, &f.adb, t(20)).is_empty());
    assert_eq!(
        ids(&after.tick(&cfg, &f.db, &f.adb, t(21))),
        vec!["emulator-5556"]
    );
    assert_eq!(f.kills(), vec!["emulator-5556"]);
    assert!(State::load(&KIND, &f.db).operator.contains("emulator-5554"));
}

#[test]
fn a_restart_without_a_recorded_lane_waits_the_whole_window() {
    let f = Fake::new();
    let cfg = cfg(20);
    f.attach("emulator-5556", "Lane");
    let mut st = State::default();
    st.owned.insert("emulator-5556".into(), "Lane".into());
    st.save(&KIND, &f.db);
    let tr = Tracker::new(&KIND);
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(0)).is_empty());
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(19)).is_empty());
    assert_eq!(
        ids(&tr.tick(&cfg, &f.db, &f.adb, t(20))),
        vec!["emulator-5556"]
    );
}

#[test]
fn an_android_lane_queued_holds_the_shutdown_and_an_ios_lane_does_not() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach("emulator-5554", "Lane");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    f.queue("a-2-android");
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(60)).is_empty());
    f.db.set_status("a-2-android", "done").unwrap();
    f.queue("a-2-ios");
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(79)).is_empty());
    assert_eq!(
        ids(&tr.tick(&cfg, &f.db, &f.adb, t(80))),
        vec!["emulator-5554"]
    );
}

#[test]
fn ios_lanes_do_not_touch_the_emulator_state() {
    let f = Fake::new();
    let sim_cfg = cfg(20);
    // An emulator up during an iOS lane is nothing to the emulator tracker.
    f.attach("emulator-5554", "Operator");
    f.queue("a-1-ios");
    let tr = Tracker::new(&KIND);
    for m in 0..5 {
        assert!(tr.tick(&sim_cfg, &f.db, &f.adb, t(m * 30)).is_empty());
    }
    assert_eq!(f.calls(), 0, "no adb call without Android work");
    assert_eq!(State::load(&KIND, &f.db), State::default());
}

#[test]
fn zero_minutes_never_stops_anything() {
    let f = Fake::new();
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach("emulator-5554", "Lane");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    let calls = f.calls();
    assert!(tr.tick(&cfg(0), &f.db, &f.adb, t(10_000)).is_empty());
    assert_eq!(f.calls(), calls);
    assert!(f.kills().is_empty());
}

#[test]
fn no_adb_means_no_backend_and_a_failing_adb_stops_nothing() {
    // No adb on PATH or in the SDK: nothing to detect.
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let probe =
        crate::hostcaps::android_probe_in(empty.as_os_str(), [None, None], dir.path(), false);
    assert!(Adb::from_probe(&probe).is_none());
    // An adb that is there but not runnable is no backend either.
    std::fs::write(empty.join("adb"), "not executable").unwrap();
    let probe =
        crate::hostcaps::android_probe_in(empty.as_os_str(), [None, None], dir.path(), false);
    assert!(probe.adb.is_some());
    assert!(Adb::from_probe(&probe).is_none());

    // adb that cannot list: the lane claims nothing and nothing is stopped.
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    f.attach("emulator-5554", "Operator");
    std::fs::write(f.bin().join("fail_list"), "").unwrap();
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    std::fs::remove_file(f.bin().join("fail_list")).unwrap();
    f.attach("emulator-5556", "Lane");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(100)).is_empty());
    assert!(f.kills().is_empty());
}

#[test]
fn a_failed_kill_is_logged_once_and_not_retried() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach("emulator-5554", "Lane");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    std::fs::write(f.bin().join("fail_kill"), "").unwrap();
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(21)).is_empty());
    let last = State::load(&KIND, &f.db).last_shutdown.unwrap();
    assert_eq!(ids(&last.failed), vec!["emulator-5554"]);
    let calls = f.calls();
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(50)).is_empty());
    assert_eq!(f.calls(), calls);
}

#[test]
fn status_shows_what_atr_started_and_the_next_and_last_shutdown() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tz = &cfg.display_timezone;
    let tr = Tracker::new(&KIND);
    let v = json!({"emulators": status_json(&cfg, &f.db, t(0))});
    assert_eq!(v["emulators"]["idle_shutdown_minutes"], 20);
    assert!(status_line(&v, tz).is_none());

    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach("emulator-5554", "sdk_gphone64_arm64");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    let v = json!({"emulators": status_json(&cfg, &f.db, t(2))});
    assert_eq!(v["emulators"]["next_shutdown"], t(21).to_string());
    assert_eq!(
        v["emulators"]["started_by_atr"][0],
        json!({"serial": "emulator-5554", "name": "sdk_gphone64_arm64"})
    );
    assert_eq!(v["emulators"]["last_android_lane"], t(1).to_string());
    let line = status_line(&v, tz).unwrap();
    assert!(
        line.starts_with("emulators: 1 started by atr (emulator-5554); shutdown planned "),
        "{line}"
    );
    assert!(line.contains(&tz.format(t(21))), "{line}");

    f.queue("a-2-android");
    let v = json!({"emulators": status_json(&cfg, &f.db, t(2))});
    assert!(v["emulators"]["next_shutdown"].is_null());
    assert_eq!(v["emulators"]["android_lanes_busy"], 1);
    assert!(status_line(&v, tz)
        .unwrap()
        .contains("shutdown 20 min after the last Android lane ends"));
    f.db.set_status("a-2-android", "done").unwrap();

    tr.tick(&cfg, &f.db, &f.adb, t(21));
    let v = json!({"emulators": status_json(&cfg, &f.db, t(22))});
    assert_eq!(
        v["emulators"]["last_shutdown"]["devices"][0]["serial"],
        "emulator-5554"
    );
    assert_eq!(
        status_line(&v, tz).unwrap(),
        format!("emulators: last shutdown {}: 1 emulator", tz.format(t(21)))
    );
}

#[test]
fn parses_the_avd_name() {
    assert_eq!(
        parse_avd_name("Pixel_8_API_35\r\nOK\r\n").as_deref(),
        Some("Pixel_8_API_35")
    );
    assert_eq!(
        parse_avd_name("\r\nLane AVD\r\nOK\r\n").as_deref(),
        Some("Lane AVD")
    );
    for bad in [
        "",
        "OK\r\n",
        "KO: unknown command\r\n",
        "error: device offline\n",
    ] {
        assert_eq!(parse_avd_name(bad), None, "{bad:?}");
    }
    let f = Fake::new();
    f.attach_avd("emulator-5554", "sdk_gphone64_arm64", "Pixel_8_API_35");
    f.attach_avd("emulator-5556", "sdk_gphone64_arm64", "-");
    let got = f.adb.emulators().unwrap();
    assert_eq!(got[0].name, "Pixel_8_API_35");
    assert_eq!(got[0].ident.as_deref(), Some("Pixel_8_API_35"));
    // The console does not answer yet: the model, no identity.
    assert_eq!(got[1].name, "sdk_gphone64_arm64");
    assert_eq!(got[1].ident, None);
    assert_eq!(f.adb.avd_name("R5CT1234567"), None);
    assert!(!f.read("calls").contains("-s R5CT1234567"));
}

/// atr's emulator exits and the operator's takes the same serial before
/// the next snapshot: another AVD, so it is not atr's any more.
#[test]
fn a_serial_reused_by_another_avd_is_not_atrs() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach_avd("emulator-5554", "sdk", "Lane_AVD");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.owned["emulator-5554"], "Lane_AVD");
    assert_eq!(st.owned_ident["emulator-5554"], "Lane_AVD");

    f.detach("emulator-5554");
    f.attach_avd("emulator-5554", "sdk", "Operator_AVD");
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(30)).is_empty());
    assert!(f.kills().is_empty());
    let st = State::load(&KIND, &f.db);
    assert!(st.owned.is_empty() && st.owned_ident.is_empty());
    assert!(st.operator.contains("emulator-5554"));
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(300)).is_empty());
    assert!(f.kills().is_empty());
}

/// The documented limit: the same AVD started again on the same serial
/// between two snapshots looks like the emulator atr started.
#[test]
fn the_same_avd_on_the_same_serial_is_still_taken_for_atrs() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach_avd("emulator-5554", "sdk", "Lane_AVD");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    f.detach("emulator-5554");
    f.attach_avd("emulator-5554", "sdk", "Lane_AVD");
    assert_eq!(
        ids(&tr.tick(&cfg, &f.db, &f.adb, t(21))),
        vec!["emulator-5554"]
    );
}

/// Claimed while its console did not answer yet: the name and identity are
/// filled in once it does, and a later change of AVD is still caught.
#[test]
fn an_emulator_claimed_while_starting_gets_its_name_and_identity_later() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    std::fs::write(f.bin().join("devices"), "emulator-5554 offline\n").unwrap();
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(1)).is_empty());
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.owned["emulator-5554"], "");
    assert!(st.owned_ident.is_empty());

    f.detach("emulator-5554");
    f.attach_avd("emulator-5554", "sdk_gphone64_arm64", "Lane_AVD");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(2));
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.owned["emulator-5554"], "Lane_AVD");
    assert_eq!(st.owned_ident["emulator-5554"], "Lane_AVD");
    let v = status_json(&cfg, &f.db, t(3));
    assert_eq!(v["started_by_atr"][0]["name"], "Lane_AVD");

    // One pass where the console does not answer: name and owner stay.
    f.detach("emulator-5554");
    f.attach_avd("emulator-5554", "sdk_gphone64_arm64", "-");
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(3)).is_empty());
    let st = State::load(&KIND, &f.db);
    assert_eq!(st.owned["emulator-5554"], "Lane_AVD");
    assert_eq!(st.owned_ident["emulator-5554"], "Lane_AVD");

    f.detach("emulator-5554");
    f.attach_avd("emulator-5554", "sdk_gphone64_arm64", "Other_AVD");
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(30)).is_empty());
    assert!(f.kills().is_empty());
}

/// An adb that queues an Android lane while it answers `running()`: the
/// lane turns up between the first busy check and the kill.
struct QueuesALane<'a> {
    f: &'a Fake,
}

impl Devices for QueuesALane<'_> {
    fn running(&self) -> anyhow::Result<Vec<Device>> {
        self.f.queue("a-2-android");
        self.f.adb.running()
    }

    fn stop(&self, id: &str) -> anyhow::Result<()> {
        self.f.adb.stop(id)
    }
}

#[test]
fn a_lane_queued_during_the_pass_keeps_the_emulators() {
    let f = Fake::new();
    let cfg = cfg(20);
    let tr = Tracker::new(&KIND);
    tr.lane_started(&f.db, &f.adb, "a-1-android", t(0));
    f.attach_avd("emulator-5554", "sdk", "Lane_AVD");
    tr.lane_ended(&f.db, &f.adb, "a-1-android", t(1));
    assert!(tr
        .tick(&cfg, &f.db, &QueuesALane { f: &f }, t(30))
        .is_empty());
    assert!(f.kills().is_empty());
    let st = State::load(&KIND, &f.db);
    assert!(st.owned.contains_key("emulator-5554"));
    assert_eq!(st.last_lane, Some(t(30).to_string()));
    assert!(st.last_shutdown.is_none());
    // The lane ran and ended: the clock starts from there.
    f.db.set_status("a-2-android", "done").unwrap();
    assert!(tr.tick(&cfg, &f.db, &f.adb, t(49)).is_empty());
    assert_eq!(
        ids(&tr.tick(&cfg, &f.db, &f.adb, t(50))),
        vec!["emulator-5554"]
    );
}

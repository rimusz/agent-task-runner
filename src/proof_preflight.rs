//! Host preflight for a proof lane (#504).
//!
//! A proof lane that starts on a host without a booted simulator or
//! emulator, without the env file the app needs, or without the Dev Client
//! installed burns its slot for nothing: the agent finds out minutes later
//! and the lane ends as a failure about the host, not about the pull
//! request. With `[proof.repo.<name>] preflight = true` atr checks those
//! things before the lane starts and, when one is missing, does not start
//! it: the task goes to `needs_attention` with one reason that names the
//! check and the host.
//!
//! The same probe gives the Dev Client build identity that credit
//! carry-over (`crate::proof_credit`) compares between runs.

use crate::config::ProofRepo;
use std::path::{Path, PathBuf};

/// What a host can be asked. The real one is [`HostProbe`]; tests use a
/// fake.
pub trait Probe {
    /// UDIDs of the booted simulators. `Err` when simctl cannot be used.
    fn booted_simulators(&self) -> Result<Vec<String>, String>;
    /// Serials of the Android devices that are up. `Err` without adb.
    fn online_android(&self) -> Result<Vec<String>, String>;
    /// The build identity of `bundle` on simulator `udid`, `None` when it is
    /// not installed there.
    fn ios_build(&self, udid: &str, bundle: &str) -> Option<String>;
    /// The build identity of `pkg` on device `serial`, `None` when it is not
    /// installed there.
    fn android_build(&self, serial: &str, pkg: &str) -> Option<String>;
    fn file_exists(&self, path: &Path) -> bool;
}

/// One failed check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// `simulator`, `emulator`, `env file` or `dev client`.
    pub check: &'static str,
    pub detail: String,
}

impl Failure {
    /// The task's result: which check, on which host.
    pub fn reason(&self, key: &str, host: &str) -> String {
        format!(
            "PREFLIGHT FAILED {key} on {host}: {}: {}. The lane was not started.",
            self.check, self.detail
        )
    }
}

/// What a preflight checks for one lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// `ios` or `android`.
    pub lane: &'static str,
    /// The env file, already resolved against the checkout; `None` = no check.
    pub env_file: Option<PathBuf>,
    /// The Dev Client bundle id or package; `None` = no check.
    pub dev_client: Option<String>,
}

/// The lane a preflight checks for: `android` for an Android lane, else
/// `ios` (a proof lane atr cannot place counts as iOS, the same rule as the
/// simulator idle shutdown).
pub fn lane_for(task: &crate::db::Task) -> &'static str {
    match crate::devidle::lane_of(task) {
        Some("android") => "android",
        _ => "ios",
    }
}

/// `env_file` as a path: absolute as it is, else under `checkout`.
pub fn env_path(env_file: &str, checkout: &Path) -> Option<PathBuf> {
    let raw = env_file.trim();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    Some(if p.is_absolute() { p } else { checkout.join(p) })
}

/// The plan for `settings` on `lane`, checked out at `checkout`.
pub fn plan(settings: &ProofRepo, lane: &'static str, checkout: &Path) -> Plan {
    Plan {
        lane,
        env_file: env_path(&settings.env_file, checkout),
        dev_client: settings.dev_client_for(lane).map(str::to_string),
    }
}

/// Run the checks in order (device, env file, Dev Client) and stop at the
/// first that fails. `Ok` carries the Dev Client build identity when the
/// plan names a Dev Client.
pub fn run(probe: &impl Probe, plan: &Plan) -> Result<Option<String>, Failure> {
    let devices = devices(probe, plan.lane)?;
    if let Some(path) = &plan.env_file {
        if !probe.file_exists(path) {
            return Err(Failure {
                check: "env file",
                detail: format!("{} is missing", path.display()),
            });
        }
    }
    let Some(id) = plan.dev_client.as_deref() else {
        return Ok(None);
    };
    match first_build(probe, plan.lane, &devices, id) {
        Some(build) => Ok(Some(build)),
        None => Err(Failure {
            check: "dev client",
            detail: format!(
                "{id} is not installed on the booted {}",
                device_word(plan.lane)
            ),
        }),
    }
}

/// The Dev Client build identity on this host for `lane`, `None` when
/// there is no device, or the app is not installed. Used by credit
/// carry-over whether or not preflight is on.
pub fn build(probe: &impl Probe, lane: &'static str, id: &str) -> Option<String> {
    let devices = devices(probe, lane).ok()?;
    first_build(probe, lane, &devices, id)
}

fn device_word(lane: &str) -> &'static str {
    if lane == "android" {
        "emulator or device"
    } else {
        "simulator"
    }
}

fn devices(probe: &impl Probe, lane: &'static str) -> Result<Vec<String>, Failure> {
    let (check, listed) = if lane == "android" {
        ("emulator", probe.online_android())
    } else {
        ("simulator", probe.booted_simulators())
    };
    match listed {
        Err(why) => Err(Failure { check, detail: why }),
        Ok(list) if list.is_empty() => Err(Failure {
            check,
            detail: if lane == "android" {
                "no Android emulator or device is up".into()
            } else {
                "no iOS simulator is booted".into()
            },
        }),
        Ok(list) => Ok(list),
    }
}

fn first_build(probe: &impl Probe, lane: &str, devices: &[String], id: &str) -> Option<String> {
    devices.iter().find_map(|d| {
        if lane == "android" {
            probe.android_build(d, id)
        } else {
            probe.ios_build(d, id)
        }
    })
}

/// `dumpsys package <pkg>` output -> `versionCode=…;lastUpdateTime=…` of
/// the installed package, `None` when the output names neither (the
/// package is not installed).
pub fn parse_dumpsys_build(text: &str) -> Option<String> {
    let mut code = None;
    let mut updated = None;
    for line in text.lines() {
        for word in line.split_whitespace() {
            if code.is_none() {
                if let Some(v) = word.strip_prefix("versionCode=") {
                    code = Some(v.to_string());
                }
            }
        }
        let t = line.trim();
        if updated.is_none() {
            if let Some(v) = t.strip_prefix("lastUpdateTime=") {
                updated = Some(v.trim().to_string());
            }
        }
    }
    if code.is_none() && updated.is_none() {
        return None;
    }
    Some(format!(
        "versionCode={};lastUpdateTime={}",
        code.unwrap_or_default(),
        updated.unwrap_or_default()
    ))
}

/// A short, neutral identity of `parts` (no paths or serials in the stored
/// value or the prompt).
pub fn short_id(prefix: &str, parts: &[&str]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for p in parts {
        ctx.update(p.as_bytes());
        ctx.update(b"\n");
    }
    let hex: String = ctx
        .finish()
        .as_ref()
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{prefix}-{hex}")
}

/// This host: `xcrun simctl` and `adb`, found the way the idle shutdowns
/// find them (`ATR_SIMCTL=off` / `ATR_ADB=off` turn them off).
pub struct HostProbe;

/// A fake host for scheduler tests: [`HostProbe`] answers from it while it
/// is set, so no test reaches a real simulator or emulator.
#[cfg(test)]
pub(crate) mod test_host {
    use std::sync::Mutex;

    #[derive(Debug, Clone, Default)]
    pub struct Host {
        pub sims: Option<Vec<String>>,
        pub androids: Option<Vec<String>>,
        /// `(device, app id, build)`.
        pub builds: Vec<(String, String, String)>,
    }

    pub static HOST: Mutex<Option<Host>> = Mutex::new(None);

    pub fn get() -> Option<Host> {
        HOST.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set(h: Option<Host>) {
        *HOST.lock().unwrap_or_else(|e| e.into_inner()) = h;
    }

    pub fn build(h: &Host, device: &str, id: &str) -> Option<String> {
        h.builds
            .iter()
            .find(|(d, i, _)| d == device && i == id)
            .map(|(_, _, b)| b.clone())
    }
}

impl Probe for HostProbe {
    fn booted_simulators(&self) -> Result<Vec<String>, String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return h
                .sims
                .ok_or_else(|| "xcrun simctl is not available on this host".into());
        }
        let simctl = crate::simidle::Simctl::detect()
            .ok_or_else(|| "xcrun simctl is not available on this host".to_string())?;
        simctl
            .booted()
            .map(|d| d.into_iter().map(|d| d.id).collect())
            .map_err(|e| format!("{e:#}"))
    }

    fn online_android(&self) -> Result<Vec<String>, String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return h
                .androids
                .ok_or_else(|| "adb is not available on this host".into());
        }
        let adb = crate::emuidle::Adb::detect()
            .ok_or_else(|| "adb is not available on this host".to_string())?;
        adb.online().map_err(|e| format!("{e:#}"))
    }

    fn ios_build(&self, udid: &str, bundle: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return test_host::build(&h, udid, bundle);
        }
        let simctl = crate::simidle::Simctl::detect()?;
        let app = simctl.app_container(udid, bundle).ok()??;
        // A new install gets a new bundle path; the plist's time catches a
        // reinstall into the same one.
        let modified = std::fs::metadata(app.join("Info.plist"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs().to_string())
            .unwrap_or_default();
        Some(short_id(
            "ios",
            &[udid, &app.display().to_string(), &modified],
        ))
    }

    fn android_build(&self, serial: &str, pkg: &str) -> Option<String> {
        #[cfg(test)]
        if let Some(h) = test_host::get() {
            return test_host::build(&h, serial, pkg);
        }
        let adb = crate::emuidle::Adb::detect()?;
        let text = adb.dumpsys_package(serial, pkg).ok()??;
        let build = parse_dumpsys_build(&text)?;
        Some(short_id("android", &[serial, &build]))
    }

    fn file_exists(&self, path: &Path) -> bool {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Fake {
        sims: Option<Vec<String>>,
        androids: Option<Vec<String>>,
        apps: HashMap<(String, String), String>,
        files: Vec<PathBuf>,
    }

    impl Probe for Fake {
        fn booted_simulators(&self) -> Result<Vec<String>, String> {
            self.sims
                .clone()
                .ok_or_else(|| "xcrun simctl is not available on this host".into())
        }
        fn online_android(&self) -> Result<Vec<String>, String> {
            self.androids
                .clone()
                .ok_or_else(|| "adb is not available on this host".into())
        }
        fn ios_build(&self, udid: &str, bundle: &str) -> Option<String> {
            self.apps.get(&(udid.into(), bundle.into())).cloned()
        }
        fn android_build(&self, serial: &str, pkg: &str) -> Option<String> {
            self.apps.get(&(serial.into(), pkg.into())).cloned()
        }
        fn file_exists(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
    }

    fn ios_plan() -> Plan {
        Plan {
            lane: "ios",
            env_file: Some(PathBuf::from("/home/user/app-repo/mobile/.env")),
            dev_client: Some("com.example.app".into()),
        }
    }

    #[test]
    fn every_check_passes_and_gives_the_build() {
        let mut f = Fake {
            sims: Some(vec!["SIM-A".into(), "SIM-B".into()]),
            files: vec![PathBuf::from("/home/user/app-repo/mobile/.env")],
            ..Fake::default()
        };
        f.apps
            .insert(("SIM-B".into(), "com.example.app".into()), "ios-1".into());
        assert_eq!(run(&f, &ios_plan()), Ok(Some("ios-1".into())));
        assert_eq!(build(&f, "ios", "com.example.app"), Some("ios-1".into()));
    }

    #[test]
    fn each_reason_names_its_check() {
        // No simctl at all.
        let f = Fake::default();
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "simulator");
        assert!(e.detail.contains("not available"), "{}", e.detail);
        // Nothing booted.
        let f = Fake {
            sims: Some(vec![]),
            ..Fake::default()
        };
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "simulator");
        assert_eq!(e.detail, "no iOS simulator is booted");
        // Booted, but no env file.
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            ..Fake::default()
        };
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "env file");
        assert!(e.detail.ends_with("mobile/.env is missing"), "{}", e.detail);
        // Env file there, Dev Client missing.
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            files: vec![PathBuf::from("/home/user/app-repo/mobile/.env")],
            ..Fake::default()
        };
        let e = run(&f, &ios_plan()).unwrap_err();
        assert_eq!(e.check, "dev client");
        assert_eq!(
            e.detail,
            "com.example.app is not installed on the booted simulator"
        );
        assert_eq!(
            e.reason("app-repo-12-ios", "host-a"),
            "PREFLIGHT FAILED app-repo-12-ios on host-a: dev client: com.example.app is not installed on the booted simulator. The lane was not started."
        );
    }

    #[test]
    fn android_checks_the_emulators_and_the_package() {
        let plan = Plan {
            lane: "android",
            env_file: None,
            dev_client: Some("com.example.app".into()),
        };
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            androids: Some(vec![]),
            ..Fake::default()
        };
        let e = run(&f, &plan).unwrap_err();
        assert_eq!(e.check, "emulator");
        assert_eq!(e.detail, "no Android emulator or device is up");
        let mut f = Fake {
            androids: Some(vec!["emulator-5554".into()]),
            ..Fake::default()
        };
        assert_eq!(run(&f, &plan).unwrap_err().check, "dev client");
        f.apps.insert(
            ("emulator-5554".into(), "com.example.app".into()),
            "android-1".into(),
        );
        assert_eq!(run(&f, &plan), Ok(Some("android-1".into())));
    }

    #[test]
    fn unset_checks_are_skipped() {
        let plan = Plan {
            lane: "ios",
            env_file: None,
            dev_client: None,
        };
        let f = Fake {
            sims: Some(vec!["SIM-A".into()]),
            ..Fake::default()
        };
        assert_eq!(run(&f, &plan), Ok(None));
    }

    #[test]
    fn env_file_is_absolute_or_under_the_checkout() {
        let co = Path::new("/home/user/app-repo");
        assert_eq!(env_path("", co), None);
        assert_eq!(
            env_path("mobile/.env", co),
            Some(PathBuf::from("/home/user/app-repo/mobile/.env"))
        );
        assert_eq!(
            env_path("/etc/app.env", co),
            Some(PathBuf::from("/etc/app.env"))
        );
        let settings = ProofRepo {
            name: "app-repo".into(),
            preflight: true,
            env_file: "mobile/.env".into(),
            ios_bundle_id: "com.example.ios".into(),
            android_package: "com.example.android".into(),
            ..ProofRepo::default()
        };
        let p = plan(&settings, "android", co);
        assert_eq!(p.dev_client.as_deref(), Some("com.example.android"));
        assert_eq!(
            plan(&settings, "ios", co).dev_client.as_deref(),
            Some("com.example.ios")
        );
    }

    #[test]
    fn dumpsys_gives_version_and_install_time() {
        let text = "Packages:\n  Package [com.example.app] (abc):\n    versionCode=42 minSdk=24 targetSdk=34\n    versionName=1.0\n    lastUpdateTime=2026-12-01 10:00:00\n";
        assert_eq!(
            parse_dumpsys_build(text).as_deref(),
            Some("versionCode=42;lastUpdateTime=2026-12-01 10:00:00")
        );
        assert_eq!(parse_dumpsys_build("Unable to find package: x\n"), None);
        assert_eq!(parse_dumpsys_build(""), None);
    }

    #[test]
    fn short_id_is_stable_and_hides_its_parts() {
        let a = short_id("ios", &["SIM-A", "/home/user/x.app", "1"]);
        assert_eq!(a, short_id("ios", &["SIM-A", "/home/user/x.app", "1"]));
        assert_ne!(a, short_id("ios", &["SIM-A", "/home/user/x.app", "2"]));
        assert!(a.starts_with("ios-") && a.len() == 4 + 12, "{a}");
        assert!(!a.contains("home"));
    }

    #[test]
    fn a_lane_without_a_platform_counts_as_ios() {
        let t = |key: &str| crate::db::Task {
            key: key.into(),
            ..crate::db::Task::default()
        };
        assert_eq!(lane_for(&t("app-repo-12-android")), "android");
        assert_eq!(lane_for(&t("app-repo-12-ios")), "ios");
        assert_eq!(lane_for(&t("prove-it")), "ios");
    }
}

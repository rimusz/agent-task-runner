use crate::config::{load_config, Config};
use crate::util::{
    backup_dir, copy_file, current_bin, host_asset, parse_sha256_line, retry_exec_busy, sha256_file,
};
use anyhow::{bail, Context, Result};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Where `upgrade`/`rollback` read and write. Tests point this at a mock
/// release server and temp dirs.
pub(crate) struct TempUpgradeDir(PathBuf);

impl TempUpgradeDir {
    fn new() -> Result<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        let rng = SystemRandom::new();
        let base = std::env::temp_dir();
        for _ in 0..16 {
            let mut rnd = [0u8; 8];
            let _ = rng.fill(&mut rnd);
            let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
            let cand = base.join(format!("atr-upgrade-{}-{hex}", std::process::id()));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&cand) {
                Ok(()) => return Ok(Self(cand)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("create upgrade temp dir"),
            }
        }
        bail!("could not allocate unique upgrade temp dir")
    }
}

impl Drop for TempUpgradeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct Env {
    /// `https://github.com` in production.
    pub base: String,
    pub bin: PathBuf,
    pub backup: PathBuf,
    pub tmp: PathBuf,
    pub _tmp_guard: Option<TempUpgradeDir>,
    /// Version of the running binary (`CARGO_PKG_VERSION` in production).
    pub current: String,
    /// Override for `<bin> skills install`. `None` execs `bin`.
    pub skills_install: Option<fn(&Path) -> Result<String>>,
    /// Asked once a new version is going to be installed, before anything is
    /// downloaded or replaced. An error stops the upgrade with nothing
    /// changed: the worker has work in flight and must not be restarted.
    pub gate: Option<Box<dyn Fn() -> Result<()>>>,
}

/// Result of an upgrade attempt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// A new binary was installed; the service should be restarted.
    Upgraded(String),
    /// Already on the latest release; nothing was downloaded or replaced.
    UpToDate(String),
}

/// True when `latest` is not newer than `current` (semver). Unparseable
/// versions are treated as "not up to date" so the upgrade proceeds.
fn is_up_to_date(current: &str, latest: &str) -> bool {
    match (
        semver::Version::parse(current.trim().trim_start_matches('v')),
        semver::Version::parse(latest.trim().trim_start_matches('v')),
    ) {
        (Ok(c), Ok(l)) => l <= c,
        _ => false,
    }
}

impl Env {
    fn real() -> Result<Self> {
        let td = TempUpgradeDir::new()?;
        let tmp = td.0.clone();
        Ok(Env {
            base: "https://github.com".into(),
            bin: current_bin(),
            backup: backup_dir(),
            tmp,
            _tmp_guard: Some(td),
            current: env!("ATR_VERSION").to_string(),
            skills_install: None,
            gate: None,
        })
    }
}

const SKILL_RESYNC_SKIP: &str =
    "skill resync skipped (non-default config dir; set ATR_SKILL_HOME to install)";

/// Printed when the binary was swapped and the services were left alone.
pub const NO_RESTART_NOTE: &str =
    "services not restarted (--no-restart): they run the old version until `atr service restart`";

/// `atr upgrade`. Restarts the worker and then the hub, so it refuses up
/// front while the worker has running, queued or open-session work (#231).
/// `no_restart` swaps the binary only.
pub fn upgrade(
    version: Option<&str>,
    force: bool,
    no_restart: bool,
    config_path: &Path,
) -> Result<String> {
    let mut env = Env::real()?;
    if !no_restart {
        let path = config_path.to_path_buf();
        env.gate = Some(Box::new(move || {
            crate::service::restart_gate(
                &path,
                "upgrading",
                "or run `atr upgrade --no-restart` to swap the binary and restart later",
            )
        }));
    }
    let msg = match upgrade_with_resync(version, force, config_path, &env)? {
        Outcome::UpToDate(msg) => return Ok(msg),
        Outcome::Upgraded(msg) => msg,
    };
    if no_restart {
        return Ok(format!("{msg}\n{NO_RESTART_NOTE}"));
    }
    Ok(restart_after(
        msg,
        crate::service::restart_for(config_path),
        "upgrade",
    ))
}

/// Report the restart of the services after the binary changed; a restart
/// that is held back (the worker picked up work meanwhile) is said, not
/// hidden.
fn restart_after(msg: String, restarted: Result<String>, what: &str) -> String {
    match restarted {
        Ok(note) if note == crate::service::RESTART_SKIPPED_NOTE => {
            eprintln!("{note}");
            msg
        }
        Ok(note) => format!("{msg}\n{note}"),
        Err(e) => {
            eprintln!("restart after {what}: {e:#}");
            format!(
                "{msg}\nservices NOT restarted ({e:#}); run `atr service restart` when the worker is idle"
            )
        }
    }
}

/// Like [`upgrade_with`], then execs the newly installed binary's
/// `skills install` (skipped on [`Outcome::UpToDate`]). A resync failure
/// becomes a warning; the upgrade itself still succeeds.
pub(crate) fn upgrade_with_resync(
    version: Option<&str>,
    force: bool,
    config_path: &Path,
    env: &Env,
) -> Result<Outcome> {
    match upgrade_with(version, force, config_path, env)? {
        Outcome::UpToDate(msg) => Ok(Outcome::UpToDate(msg)),
        Outcome::Upgraded(msg) => Ok(Outcome::Upgraded(append_skill_resync(
            msg,
            &env.bin,
            config_path,
            env.skills_install,
        ))),
    }
}

fn append_skill_resync(
    msg: String,
    bin: &Path,
    config_path: &Path,
    runner: Option<fn(&Path) -> Result<String>>,
) -> String {
    let extra = resync_installed_skill(bin, config_path, runner);
    if extra.is_empty() {
        msg
    } else {
        format!("{msg}\n{extra}")
    }
}

fn resync_installed_skill(
    bin: &Path,
    config_path: &Path,
    runner: Option<fn(&Path) -> Result<String>>,
) -> String {
    if !crate::skill::should_install_skills(config_path) {
        return SKILL_RESYNC_SKIP.to_string();
    }
    let result = match runner {
        Some(f) => f(bin),
        None => exec_skills_install(bin),
    };
    match result {
        Ok(text) => first_nonempty_line(&text),
        Err(e) => {
            let warn = format!("warning: skill resync failed ({e:#}); run `atr skills install`");
            eprintln!("{warn}");
            warn
        }
    }
}

fn first_nonempty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("skill resync ok")
        .to_string()
}

fn exec_skills_install(bin: &Path) -> Result<String> {
    let out = retry_exec_busy(|| {
        std::process::Command::new(bin)
            .args(["skills", "install"])
            .output()
    })
    .with_context(|| format!("run {} skills install", bin.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = [err.trim(), stdout.trim()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("skills install failed");
        bail!("{detail}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

const MAX_TARBALL_BYTES: u64 = 200 * 1024 * 1024;
const MAX_SHA256_BYTES: u64 = 64 * 1024;

pub(crate) fn validate_repo_slug(repo: &str) -> Result<()> {
    let Some((owner, name)) = repo.split_once('/') else {
        bail!("invalid github_repo {repo:?}: expected owner/repo");
    };
    let ok_seg = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && !s.contains('/')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !ok_seg(owner) || !ok_seg(name) {
        bail!("invalid github_repo {repo:?}: expected owner/repo");
    }
    Ok(())
}

pub(crate) fn validate_release_version(ver: &str) -> Result<()> {
    if ver.is_empty()
        || ver.contains('/')
        || ver.contains('\\')
        || ver.contains("..")
        || semver::Version::parse(ver).is_err()
    {
        bail!("invalid release version {ver:?}");
    }
    Ok(())
}

/// Downloads and installs a release. Without an explicit `version` and
/// without `force`, it does nothing when the latest release is not newer
/// than the running version. An explicit `version` always installs.
pub(crate) fn upgrade_with(
    version: Option<&str>,
    force: bool,
    config_path: &Path,
    env: &Env,
) -> Result<Outcome> {
    let cfg = load_config(config_path).ok();
    let repo = cfg
        .as_ref()
        .map(|c| c.update.github_repo.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rimusz/agent-task-runner".into());
    validate_repo_slug(&repo)?;
    let asset = host_asset();
    if asset == "unknown" {
        bail!("unsupported platform for atr upgrade");
    }
    let ver = match version {
        Some(v) => v.trim().trim_start_matches('v').to_string(),
        None => {
            let latest = latest_version(&env.base, &repo)?;
            if !force && is_up_to_date(&env.current, &latest) {
                return Ok(Outcome::UpToDate(format!(
                    "atr is already up to date (v{})",
                    env.current
                )));
            }
            latest
        }
    };
    validate_release_version(&ver)?;
    if let Some(gate) = &env.gate {
        gate()?;
    }
    let tag = format!("v{ver}");
    let tmp = &env.tmp;
    fs::create_dir_all(tmp)?;
    let name = format!("atr-{ver}-{asset}.tar.gz");
    let url = format!("{}/{repo}/releases/download/{tag}/{name}", env.base);
    let tgz = tmp.join(&name);
    download(&url, &tgz, MAX_TARBALL_BYTES)?;
    let sha_url = format!("{url}.sha256");
    let sha_file = tmp.join(format!("{name}.sha256"));
    download(&sha_url, &sha_file, MAX_SHA256_BYTES)?;
    let expected = parse_sha256_line(&fs::read_to_string(&sha_file)?)
        .ok_or_else(|| anyhow::anyhow!("could not parse sha256 file"))?;
    let got = sha256_file(&tgz)?;
    if got != expected {
        bail!("sha256 mismatch: got {got}, expected {expected}");
    }
    let extracted = tmp.join("atr");
    extract_atr(&tgz, &extracted)?;
    // Before the binary changes: the new one migrates every state db it opens.
    let saved = backup_current(cfg.as_ref(), config_path, &env.bin, &env.backup)?;
    replace_binary(&extracted, &env.bin)?;
    let mut msg = format!("upgraded to {tag} ({asset}) -> {}", env.bin.display());
    let backup = saved.text(&env.backup);
    if !backup.is_empty() {
        msg.push('\n');
        msg.push_str(&backup);
    }
    Ok(Outcome::Upgraded(msg))
}

/// The swap of `atr upgrade <version> --follow-hub` (#418): download, check
/// and install `version` with the backup `atr rollback` reads, while the
/// worker is idle. Restarts nothing: `follow_hub::run_upgrade` restarts and
/// checks health itself.
pub(crate) fn swap_for_follow(version: &str, config_path: &Path) -> Result<String> {
    let mut env = Env::real()?;
    let path = config_path.to_path_buf();
    env.gate = Some(Box::new(move || {
        crate::service::restart_gate(
            &path,
            "upgrading",
            "the follow-hub upgrade tries again later",
        )
    }));
    // `skills install` of the new binary, with a time limit: the follow-hub
    // watchdog measures each step, and this one must not hang it.
    env.skills_install = Some(skills_install_bounded);
    match upgrade_with_resync(Some(version), false, config_path, &env)? {
        Outcome::Upgraded(msg) | Outcome::UpToDate(msg) => Ok(msg),
    }
}

/// How long the follow-hub upgrade lets `<bin> skills install` run.
const SKILLS_INSTALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

fn skills_install_bounded(bin: &Path) -> Result<String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["skills", "install"]);
    let out = crate::util::output_with_timeout(&mut cmd, SKILLS_INSTALL_LIMIT)
        .with_context(|| format!("run {} skills install", bin.display()))?;
    if !out.status.success() {
        bail!(
            "skills install failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Put the saved binary back and nothing else (#418): the swap of a
/// follow-hub upgrade whose restart was refused (work arrived). The running
/// service is still the old binary and its state dbs were never opened by
/// the new one, so no db is restored and nothing restarts; only the file on
/// disk goes back to the version that runs.
pub(crate) fn restore_binary_only() -> Result<String> {
    restore_binary_with(&current_bin(), &backup_dir())
}

pub(crate) fn restore_binary_with(bin: &Path, dir: &Path) -> Result<String> {
    let bin_bak = dir.join("atr");
    if !bin_bak.exists() {
        bail!("no backup at {}", bin_bak.display());
    }
    replace_binary(&bin_bak, bin)?;
    Ok(format!("restored the binary from {}", dir.display()))
}

pub fn rollback(config_path: &Path) -> Result<String> {
    crate::service::restart_gate(
        config_path,
        "rolling back",
        "or stop the task first (`atr cancel <key>`)",
    )?;
    let msg = rollback_and_resync(config_path, &current_bin(), &backup_dir(), None)?;
    // Not `restart_for`: its idle check would open the restored dbs with
    // this binary and migrate them again.
    Ok(restart_after(
        msg,
        crate::service::restart_after_rollback(config_path),
        "rollback",
    ))
}

/// The rollback of a failed follow-the-hub upgrade (#418): the binary,
/// configs and state dbs from the backup the upgrade just made, then a
/// forced restart. No idle check: a build that failed its health check must
/// not stay installed because a task arrived meanwhile (that task is
/// interrupted and queued again by the restart; a task created on the new
/// binary's db is gone with that db, and an issue label brings it back).
pub(crate) fn rollback_failed_follow(config_path: &Path) -> Result<String> {
    rollback_forced_with(config_path, &current_bin(), &backup_dir(), &|| {
        crate::service::restart_after_rollback(config_path)
    })
}

pub(crate) fn rollback_forced_with(
    config_path: &Path,
    bin: &Path,
    dir: &Path,
    restart: &dyn Fn() -> Result<String>,
) -> Result<String> {
    let msg = rollback_and_resync(config_path, bin, dir, None)?;
    Ok(restart_after(msg, restart(), "rollback"))
}

pub(crate) fn rollback_and_resync(
    config_path: &Path,
    bin: &Path,
    dir: &Path,
    runner: Option<fn(&Path) -> Result<String>>,
) -> Result<String> {
    let msg = rollback_with(config_path, bin, dir)?;
    Ok(append_skill_resync(msg, bin, config_path, runner))
}

pub(crate) fn rollback_with(config_path: &Path, bin: &Path, dir: &Path) -> Result<String> {
    let bin_bak = dir.join("atr");
    if !bin_bak.exists() {
        bail!("no backup at {}", bin_bak.display());
    }
    replace_binary(&bin_bak, bin)?;
    let mut out = vec![format!("restored backup from {}", dir.display())];
    let Some(manifest) = Manifest::read(dir) else {
        // A backup from before #283: one config and its state db.
        let cfg_bak = dir.join("config.toml");
        if cfg_bak.exists() && config_path.exists() {
            copy_file(&cfg_bak, config_path)?;
        }
        if let Ok(cfg) = load_config(config_path) {
            let db_bak = dir.join("state.db");
            if db_bak.exists() {
                restore_db(&db_bak, &cfg.state_db)?;
            }
        }
        return Ok(out.join("\n"));
    };
    for saved in &manifest.configs {
        if let Some(cfg_bak) = backup_file(dir, &saved.file) {
            if cfg_bak.exists() && saved.path.exists() {
                copy_file(&cfg_bak, &saved.path)?;
            }
        }
    }
    for saved in &manifest.dbs {
        let Some(db_bak) = backup_file(dir, &saved.file) else {
            continue;
        };
        if db_bak.exists() {
            restore_db(&db_bak, &saved.db)?;
            out.push(format!(
                "  {} -> {}{}",
                db_bak.display(),
                saved.db.display(),
                saved
                    .schema
                    .map(|n| format!(" (schema {n})"))
                    .unwrap_or_default()
            ));
        }
    }
    Ok(out.join("\n"))
}

fn beside(base: &Path, suffix: &str) -> PathBuf {
    let mut p = base.as_os_str().to_os_string();
    p.push(suffix);
    PathBuf::from(p)
}

/// Put a saved state db back. The copy is written beside the live db and
/// renamed over it, never written into it: a service that still has the old
/// db open (the hub runs until its restart) keeps its own file, so what it
/// writes or checkpoints after this lands in a file nobody reads, not in the
/// restored one. The live `-wal` and `-shm` belong to the db that is
/// replaced and go with it.
fn restore_db(backup: &Path, dest: &Path) -> Result<()> {
    let tmp = beside(dest, ".restore.tmp");
    let drop_sides = || {
        for suf in ["-wal", "-shm"] {
            let _ = fs::remove_file(beside(dest, suf));
        }
    };
    copy_file(backup, &tmp)?;
    drop_sides();
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {}", dest.display()));
    }
    drop_sides();
    for suf in ["-wal", "-shm"] {
        let src = beside(backup, suf);
        if src.exists() {
            copy_file(&src, &beside(dest, suf))?;
        }
    }
    Ok(())
}

fn is_sqlite_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr).is_ok() && &hdr == b"SQLite format 3\0"
}

/// A consistent copy of a state db: `VACUUM INTO` for SQLite (safe while the
/// service has it open), a plain copy otherwise.
pub(crate) fn snapshot_state_db(src: &Path, dest: &Path) -> Result<()> {
    if is_sqlite_file(src) && crate::db::schema::vacuum_into(src, dest).is_ok() {
        return Ok(());
    }
    copy_file(src, dest)
}

/// What `atr upgrade` leaves in the backup dir beside the files (#283):
/// every state db it saved and where each belongs, so `atr rollback` puts
/// back the hub's db as well as the worker's.
const MANIFEST_NAME: &str = "backup.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedConfig {
    /// The live config file.
    pub path: PathBuf,
    /// Its copy, relative to the backup dir.
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SavedDb {
    /// The config that names this state db.
    pub config: PathBuf,
    /// The live state db.
    pub db: PathBuf,
    /// Its copy, relative to the backup dir.
    pub file: String,
    /// `PRAGMA user_version` of the copy; `None` when it is not SQLite.
    #[serde(default)]
    pub schema: Option<i64>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct Manifest {
    /// The atr version that made the backup (the one being replaced).
    #[serde(default)]
    pub atr: String,
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub configs: Vec<SavedConfig>,
    #[serde(default)]
    pub dbs: Vec<SavedDb>,
}

impl Manifest {
    fn read(dir: &Path) -> Option<Self> {
        serde_json::from_str(&fs::read_to_string(dir.join(MANIFEST_NAME)).ok()?).ok()
    }
}

/// A file of the backup named in the manifest: a relative path that stays
/// inside the backup dir.
fn backup_file(dir: &Path, rel: &str) -> Option<PathBuf> {
    let p = Path::new(rel);
    let inside = !rel.is_empty()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    inside.then(|| dir.join(p))
}

/// What [`backup_current`] saved.
#[derive(Debug, Default)]
pub(crate) struct Saved {
    pub configs: Vec<SavedConfig>,
    pub dbs: Vec<SavedDb>,
    /// A state db that could not be saved, and why.
    pub notes: Vec<String>,
}

impl Saved {
    /// The lines `atr upgrade` prints: each backup file by name and the
    /// command that restores them. Empty when no state db was saved.
    pub(crate) fn text(&self, dir: &Path) -> String {
        let mut out = Vec::new();
        if !self.dbs.is_empty() {
            out.push(format!(
                "state dbs saved before the upgrade ({}):",
                dir.display()
            ));
            for d in &self.dbs {
                let schema = d
                    .schema
                    .map(|n| format!("schema {n}, "))
                    .unwrap_or_default();
                out.push(format!(
                    "  {} ({schema}{}) -> {}",
                    d.db.display(),
                    d.config
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    dir.join(&d.file).display()
                ));
            }
            out.push(
                "restore: `atr rollback` (the previous binary, the configs and these state dbs; tasks since the upgrade are lost)"
                    .to_string(),
            );
        }
        out.extend(self.notes.iter().cloned());
        out.join("\n")
    }

    /// The lines `atr service upgrade` prints (#289): each saved state db by
    /// file, then for each the commands that put it back. `restore` gives
    /// those commands for a db and its copy; no atr command restores from
    /// this folder, so the operator runs them by hand.
    pub(crate) fn service_upgrade_lines(
        &self,
        dir: &Path,
        restore: impl Fn(&Path, &Path) -> Vec<String>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        if !self.dbs.is_empty() {
            out.push(format!(
                "state dbs saved before the reload ({}):",
                dir.display()
            ));
            for d in &self.dbs {
                let schema = d
                    .schema
                    .map(|n| format!("schema {n}, "))
                    .unwrap_or_default();
                out.push(format!(
                    "  {} ({schema}{}) -> {}",
                    d.db.display(),
                    d.config
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    dir.join(&d.file).display()
                ));
            }
            out.push(
                "`atr rollback` does not read this folder. To put a state db back, paste the lines under it as one block (tasks since the copy are lost):"
                    .to_string(),
            );
            for d in &self.dbs {
                out.push(format!("  {}:", d.db.display()));
                for cmd in restore(&d.db, &dir.join(&d.file)) {
                    out.push(format!("    {cmd}"));
                }
            }
        }
        out.extend(self.notes.iter().cloned());
        out
    }
}

/// Copy one state db into the backup dir as `rel`.
fn save_db(db: &Path, dir: &Path, rel: &str) -> Result<Option<i64>> {
    let dest = dir.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    for suf in ["-wal", "-shm"] {
        let _ = fs::remove_file(beside(&dest, suf));
    }
    if is_sqlite_file(db) && crate::db::schema::vacuum_into(db, &dest).is_ok() {
        return Ok(crate::db::schema::schema_version_of(&dest).ok().flatten());
    }
    copy_file(db, &dest)?;
    for suf in ["-wal", "-shm"] {
        let src = beside(db, suf);
        if src.exists() {
            copy_file(&src, &beside(&dest, suf))?;
        }
    }
    Ok(None)
}

/// Save the binary, the config the command was run with and its state db
/// (`atr`, `config.toml`, `state.db`, as every version did), and the other
/// config of the host's pair with its state db under `hub/` or `worker/`
/// (#283): the hub's `hub.toml` and `hub-state.db` on a host with two
/// services. An error stops the upgrade before the binary is replaced.
fn backup_current(
    cfg: Option<&Config>,
    config_path: &Path,
    bin: &Path,
    dir: &Path,
) -> Result<Saved> {
    fs::create_dir_all(dir)?;
    // Nothing of an earlier backup may be taken for a part of this one.
    let _ = fs::remove_file(dir.join(MANIFEST_NAME));
    for sub in ["hub", "worker"] {
        let _ = fs::remove_dir_all(dir.join(sub));
    }
    if bin.exists() {
        copy_file(bin, &dir.join("atr"))?;
    }
    let mut saved = Saved::default();
    if config_path.exists() {
        copy_file(config_path, &dir.join("config.toml"))?;
        saved.configs.push(SavedConfig {
            path: config_path.to_path_buf(),
            file: "config.toml".to_string(),
        });
    }
    if cfg.is_none() && config_path.exists() {
        saved.notes.push(format!(
            "state db of {} NOT saved: the config does not load (`atr doctor`)",
            config_path.display()
        ));
    }
    if let Some(cfg) = cfg {
        if cfg.state_db.exists() {
            let schema = save_db(&cfg.state_db, dir, "state.db")?;
            saved.dbs.push(SavedDb {
                config: config_path.to_path_buf(),
                db: cfg.state_db.clone(),
                file: "state.db".to_string(),
                schema,
            });
        }
    }
    let pair = crate::service::Pair::for_config(config_path);
    let (other, sub) = if crate::service::is_hub_config_path(config_path) {
        (&pair.worker_cfg, "worker")
    } else {
        (&pair.hub_cfg, "hub")
    };
    if other.exists() {
        match load_config(other) {
            Ok(other_cfg) => {
                let name = |p: &Path, fallback: &str| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| format!("{sub}/{n}"))
                        .unwrap_or_else(|| format!("{sub}/{fallback}"))
                };
                let other_config_file = name(other, "config.toml");
                copy_file(other, &dir.join(&other_config_file))?;
                saved.configs.push(SavedConfig {
                    path: other.clone(),
                    file: other_config_file,
                });
                let same_db = saved
                    .dbs
                    .iter()
                    .any(|d| crate::config::paths_eq(&d.db, &other_cfg.state_db));
                if other_cfg.state_db.exists() && !same_db {
                    let file = name(&other_cfg.state_db, "state.db");
                    let schema = save_db(&other_cfg.state_db, dir, &file)?;
                    saved.dbs.push(SavedDb {
                        config: other.clone(),
                        db: other_cfg.state_db.clone(),
                        file,
                        schema,
                    });
                }
            }
            Err(e) => saved.notes.push(format!(
                "state db of {} NOT saved: the config does not load ({e:#})",
                other.display()
            )),
        }
    }
    let manifest = Manifest {
        atr: env!("ATR_VERSION").to_string(),
        at: crate::db::now_rfc3339(),
        configs: saved.configs.clone(),
        dbs: saved.dbs.clone(),
    };
    fs::write(
        dir.join(MANIFEST_NAME),
        serde_json::to_string_pretty(&manifest)?,
    )
    .with_context(|| format!("write {}", dir.join(MANIFEST_NAME).display()))?;
    Ok(saved)
}

/// The state dbs of both services of the host, saved by `atr service
/// upgrade` (#289) before it reloads one: `worker/<state db>` and
/// `hub/<state db>`, each with the config it belongs to, and a `backup.json`
/// like the one of [`backup_current`]. The same consistent copy (`VACUUM
/// INTO` on a read-only connection), so a db a service has open is saved
/// whole and nothing is migrated by the copy.
///
/// `dir` is that command's own folder and must not be [`backup_dir`]: the
/// backup of `atr upgrade` holds the previous binary with the dbs of the
/// schema it reads, and a copy taken after the new binary migrated them
/// would be put back under the old binary by `atr rollback`.
pub(crate) fn backup_state_dbs(pair: &crate::service::Pair, dir: &Path) -> Result<Saved> {
    use crate::service::Kind;
    drop_state_db_backup(dir);
    fs::create_dir_all(dir)?;
    let mut saved = Saved::default();
    for (kind, sub) in [(Kind::Worker, "worker"), (Kind::Hub, "hub")] {
        // The config the installed service really runs on.
        let cfg_path = pair.live_config(kind);
        if !cfg_path.exists() {
            continue;
        }
        let name = |p: &Path, fallback: &str| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| format!("{sub}/{n}"))
                .unwrap_or_else(|| format!("{sub}/{fallback}"))
        };
        let cfg_file = name(&cfg_path, "config.toml");
        copy_file(&cfg_path, &dir.join(&cfg_file))?;
        saved.configs.push(SavedConfig {
            path: cfg_path.clone(),
            file: cfg_file,
        });
        match load_config(&cfg_path) {
            Ok(cfg) => {
                let same_db = saved
                    .dbs
                    .iter()
                    .any(|d| crate::config::paths_eq(&d.db, &cfg.state_db));
                if cfg.state_db.exists() && !same_db {
                    let file = name(&cfg.state_db, "state.db");
                    let schema = save_db(&cfg.state_db, dir, &file)?;
                    saved.dbs.push(SavedDb {
                        config: cfg_path,
                        db: cfg.state_db,
                        file,
                        schema,
                    });
                }
            }
            Err(e) => saved.notes.push(format!(
                "state db of {} NOT saved: the config does not load ({e:#})",
                cfg_path.display()
            )),
        }
    }
    let manifest = Manifest {
        atr: env!("ATR_VERSION").to_string(),
        at: crate::db::now_rfc3339(),
        configs: saved.configs.clone(),
        dbs: saved.dbs.clone(),
    };
    fs::write(
        dir.join(MANIFEST_NAME),
        serde_json::to_string_pretty(&manifest)?,
    )
    .with_context(|| format!("write {}", dir.join(MANIFEST_NAME).display()))?;
    Ok(saved)
}

/// Remove what [`backup_state_dbs`] wrote into `dir`, and `dir` itself when
/// nothing else is in it.
pub(crate) fn drop_state_db_backup(dir: &Path) {
    let _ = fs::remove_file(dir.join(MANIFEST_NAME));
    for sub in ["hub", "worker"] {
        let _ = fs::remove_dir_all(dir.join(sub));
    }
    let _ = fs::remove_dir(dir);
}

fn latest_version(base: &str, repo: &str) -> Result<String> {
    let url = format!("{base}/{repo}/releases/latest");
    let resp = ureq::get(&url)
        .timeout(std::time::Duration::from_secs(20))
        .call()
        .with_context(|| format!("GET {url}"))?;
    let loc = resp.get_url().to_string();
    loc.rsplit('/')
        .next()
        .map(|s| s.trim().trim_start_matches('v').to_string())
        .filter(|s| !s.is_empty() && s != "latest")
        .ok_or_else(|| anyhow::anyhow!("could not parse latest tag from {loc}"))
}

fn download(url: &str, dest: &Path, max_bytes: u64) -> Result<()> {
    let https_origin = url.starts_with("https://");
    let resp = ureq::get(url)
        .timeout(std::time::Duration::from_secs(120))
        .call()
        .with_context(|| format!("GET {url}"))?;
    if https_origin && !resp.get_url().starts_with("https://") {
        bail!("refusing non-HTTPS redirect from {url}");
    }
    let mut reader = resp.into_reader().take(max_bytes.saturating_add(1));
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        bail!("download from {url} exceeded {max_bytes} bytes");
    }
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(dest, buf).with_context(|| format!("write {}", dest.display()))
}

fn validate_tar_entries(tgz: &Path) -> Result<()> {
    let out = std::process::Command::new("tar")
        .args(["-tzf", &tgz.display().to_string()])
        .output()
        .with_context(|| "tar -tzf")?;
    if !out.status.success() {
        bail!("tar list failed");
    }
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let p = Path::new(line);
        if p.is_absolute()
            || p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            bail!("tarball contains unsafe path entry: {line}");
        }
    }
    Ok(())
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
}

fn extract_atr(tgz: &Path, dest: &Path) -> Result<()> {
    validate_tar_entries(tgz)?;
    let tmp = tgz.parent().unwrap_or(Path::new(".")).join("extract");
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }
    fs::create_dir_all(&tmp)?;
    let st = std::process::Command::new("tar")
        .args([
            "-xzf",
            &tgz.display().to_string(),
            "-C",
            &tmp.display().to_string(),
        ])
        .status()
        .with_context(|| "tar")?;
    if !st.success() {
        bail!("tar extract failed");
    }
    let cand = tmp.join("atr");
    if cand.exists() {
        if !is_regular_non_symlink(&cand) {
            bail!("tarball atr entry is not a regular file");
        }
        fs::copy(&cand, dest)?;
        return Ok(());
    }
    for entry in fs::read_dir(&tmp)? {
        let p = entry?.path();
        if p.file_name().and_then(|n| n.to_str()) == Some("atr") {
            if !is_regular_non_symlink(&p) {
                bail!("tarball atr entry is not a regular file");
            }
            fs::copy(&p, dest)?;
            return Ok(());
        }
    }
    bail!("tarball did not contain atr")
}

fn replace_binary(src: &Path, dest: &Path) -> Result<()> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = dest.with_extension("new");
    fs::copy(src, &tmp).with_context(|| format!("copy {}", src.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    }
    fs::rename(&tmp, dest).with_context(|| format!("replace {}", dest.display()))?;
    Ok(())
}

pub fn follow_logs(cfg: &Config, follow: bool, task: Option<&str>) -> Result<()> {
    if cfg.log.path.as_os_str().is_empty() {
        bail!("[log] path is empty; set it in config.toml");
    }
    if !cfg.log.path.exists() {
        bail!("log file {} does not exist yet", cfg.log.path.display());
    }
    if follow {
        let mut cmd = std::process::Command::new("tail");
        cmd.arg("-n").arg("50").arg("-f").arg(&cfg.log.path);
        if let Some(key) = task {
            // tail then grep -F --line-buffered
            let mut tail = cmd
                .stdout(std::process::Stdio::piped())
                .spawn()
                .context("tail")?;
            let grep = std::process::Command::new("grep")
                .arg("-F")
                .arg("--line-buffered")
                .arg(key)
                .stdin(tail.stdout.take().unwrap())
                .status()
                .context("grep")?;
            let _ = tail.kill();
            if !grep.success() && grep.code() != Some(1) {
                bail!("grep failed");
            }
            return Ok(());
        }
        let st = cmd.status().context("tail")?;
        if !st.success() {
            bail!("tail failed");
        }
        return Ok(());
    }
    let text = fs::read_to_string(&cfg.log.path)?;
    if let Some(key) = task {
        for line in text.lines() {
            if line.contains(key) {
                println!("{line}");
            }
        }
    } else {
        print!("{text}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    type Routes = HashMap<String, (u16, Vec<(String, String)>, Vec<u8>)>;

    /// Tiny HTTP/1.1 server: path -> (status, extra headers, body).
    fn serve(routes: Routes) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in l.incoming() {
                let Ok(mut s) = stream else { break };
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                if r.read_line(&mut first).is_err() {
                    continue;
                }
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                }
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (code, hdrs, body) =
                    routes
                        .get(&path)
                        .cloned()
                        .unwrap_or((404, vec![], b"nope".to_vec()));
                let mut head = format!(
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in hdrs {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        format!("http://{addr}")
    }

    fn tarball(dir: &Path, content: &[u8]) -> Vec<u8> {
        let stage = dir.join("stage");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("atr"), content).unwrap();
        let out = dir.join("pkg.tar.gz");
        let st = std::process::Command::new("tar")
            .args([
                "-czf",
                &out.display().to_string(),
                "-C",
                &stage.display().to_string(),
                "atr",
            ])
            .status()
            .unwrap();
        assert!(st.success());
        fs::read(out).unwrap()
    }

    fn sha_hex(data: &[u8]) -> String {
        crate::util::sha256_hex(data)
    }

    fn release(dir: &Path, ver: &str, content: &[u8], sha_override: Option<&str>) -> Routes {
        let tgz = tarball(dir, content);
        let sha = sha_override
            .map(str::to_string)
            .unwrap_or_else(|| sha_hex(&tgz));
        let repo = "rimusz/agent-task-runner";
        let name = format!("atr-{ver}-{}.tar.gz", host_asset());
        let mut m = HashMap::new();
        m.insert(
            format!("/{repo}/releases/latest"),
            (
                302,
                vec![("Location".into(), format!("/{repo}/releases/tag/v{ver}"))],
                vec![],
            ),
        );
        m.insert(
            format!("/{repo}/releases/tag/v{ver}"),
            (200, vec![], b"ok".to_vec()),
        );
        m.insert(
            format!("/{repo}/releases/download/v{ver}/{name}"),
            (200, vec![], tgz),
        );
        m.insert(
            format!("/{repo}/releases/download/v{ver}/{name}.sha256"),
            (200, vec![], format!("{sha}  {name}\n").into_bytes()),
        );
        m
    }

    fn env_in(dir: &Path, base: String) -> Env {
        let bin = dir.join("bin").join("atr");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"OLD-BINARY").unwrap();
        Env {
            base,
            bin,
            backup: dir.join("backup"),
            tmp: dir.join("tmp"),
            _tmp_guard: None,
            current: "0.1.13".into(),
            skills_install: None,
            gate: None,
        }
    }

    fn write_cfg(dir: &Path) -> PathBuf {
        let cfg = dir.join("config.toml");
        fs::write(dir.join("p.md"), "p\n").unwrap();
        fs::write(
            &cfg,
            format!(
                "listen = \"127.0.0.1:0\"\nstate_db = \"{d}/state.db\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
                d = dir.display()
            ),
        )
        .unwrap();
        fs::write(dir.join("state.db"), b"DB-V1").unwrap();
        cfg
    }

    #[test]
    fn upgrade_latest_from_mock_release_then_rollback() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "9.9.9", b"NEW-BINARY", None));
        let env = env_in(dir.path(), base);
        let cfg = write_cfg(dir.path());
        let msg = match upgrade_with(None, false, &cfg, &env).unwrap() {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert!(msg.contains("v9.9.9"), "{msg}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"NEW-BINARY");
        assert_eq!(fs::read(env.backup.join("atr")).unwrap(), b"OLD-BINARY");
        assert_eq!(fs::read(env.backup.join("state.db")).unwrap(), b"DB-V1");
        assert!(env.backup.join("config.toml").exists());

        // State changes after the upgrade; rollback restores binary + db + config.
        fs::write(dir.path().join("state.db"), b"DB-V2").unwrap();
        let orig_cfg = fs::read_to_string(&cfg).unwrap();
        fs::write(&cfg, format!("{orig_cfg}\n# edited\n")).unwrap();
        let msg = rollback_with(&cfg, &env.bin, &env.backup).unwrap();
        assert!(msg.contains("restored"), "{msg}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
        assert_eq!(fs::read(dir.path().join("state.db")).unwrap(), b"DB-V1");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), orig_cfg);
    }

    #[test]
    fn upgrade_explicit_version_strips_v() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "1.2.3", b"V123", None));
        let env = env_in(dir.path(), base);
        let msg = match upgrade_with(
            Some("v1.2.3"),
            false,
            &dir.path().join("missing.toml"),
            &env,
        )
        .unwrap()
        {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert!(msg.contains("v1.2.3"), "{msg}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"V123");
    }

    #[test]
    fn upgrade_refuses_sha_mismatch_and_keeps_binary() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let bad = "0".repeat(64);
        let base = serve(release(dir.path(), "9.9.9", b"EVIL", Some(&bad)));
        let env = env_in(dir.path(), base);
        let err = upgrade_with(None, false, &dir.path().join("missing.toml"), &env).unwrap_err();
        assert!(format!("{err:#}").contains("sha256 mismatch"), "{err:#}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
        assert!(!env.backup.join("atr").exists());
    }

    #[test]
    fn upgrade_garbled_sha_file_errors() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "9.9.9", b"X", Some("not-a-hash")));
        let env = env_in(dir.path(), base);
        let err = upgrade_with(None, false, &dir.path().join("missing.toml"), &env).unwrap_err();
        assert!(format!("{err:#}").contains("sha256"), "{err:#}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
    }

    #[test]
    fn upgrade_missing_release_errors_and_keeps_binary() {
        let dir = tempfile::tempdir().unwrap();
        let base = serve(HashMap::new());
        let env = env_in(dir.path(), base);
        assert!(
            upgrade_with(Some("7.7.7"), false, &dir.path().join("missing.toml"), &env).is_err()
        );
        assert!(upgrade_with(None, false, &dir.path().join("missing.toml"), &env).is_err());
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
    }

    /// Review of #423: the rollback after a failed follow-the-hub upgrade
    /// restores the backup without an idle check (a task that arrived
    /// during the upgrade must not keep a build that failed its health
    /// check installed), then restarts.
    #[test]
    fn a_failed_follow_upgrade_rolls_back_without_the_idle_check() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("atr"), b"old build").unwrap();
        let bin = dir.path().join("atr");
        fs::write(&bin, b"new build that failed /health").unwrap();
        // No gate on this path: nothing asks whether the worker is idle.
        let cfg = dir.path().join("config.toml");
        let restarted = std::cell::Cell::new(false);
        let msg = rollback_forced_with(&cfg, &bin, &backup, &|| {
            restarted.set(true);
            Ok("restarted".into())
        })
        .unwrap();
        assert_eq!(fs::read(&bin).unwrap(), b"old build");
        assert!(restarted.get());
        assert!(msg.contains("restored backup"), "{msg}");
    }

    /// Review of #423: a follow-hub swap whose restart was refused puts back
    /// the binary only: the state dbs and configs are left as they are.
    #[test]
    fn restoring_the_binary_only_leaves_the_dbs_alone() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("atr"), b"old build").unwrap();
        fs::write(backup.join("state.db"), b"saved db").unwrap();
        let bin = dir.path().join("atr");
        fs::write(&bin, b"new build").unwrap();
        let live_db = dir.path().join("state.db");
        fs::write(&live_db, b"live db").unwrap();
        restore_binary_with(&bin, &backup).unwrap();
        assert_eq!(fs::read(&bin).unwrap(), b"old build");
        assert_eq!(fs::read(&live_db).unwrap(), b"live db");
        assert!(restore_binary_with(&bin, &dir.path().join("none")).is_err());
    }

    #[test]
    fn rollback_without_backup_errors() {
        let dir = tempfile::tempdir().unwrap();
        let err = rollback_with(
            &dir.path().join("c.toml"),
            &dir.path().join("atr"),
            &dir.path().join("nobackup"),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("no backup"), "{err:#}");
    }

    #[test]
    fn tarball_without_atr_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("s");
        fs::create_dir_all(&stage).unwrap();
        fs::write(stage.join("other"), b"x").unwrap();
        let tgz = dir.path().join("t.tar.gz");
        std::process::Command::new("tar")
            .args([
                "-czf",
                &tgz.display().to_string(),
                "-C",
                &stage.display().to_string(),
                "other",
            ])
            .status()
            .unwrap();
        let err = extract_atr(&tgz, &dir.path().join("out")).unwrap_err();
        assert!(format!("{err:#}").contains("did not contain atr"));
    }

    #[test]
    fn backup_and_restore_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("atr");
        fs::write(&src, b"new").unwrap();
        let dest = dir.path().join("bin").join("atr");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"old").unwrap();
        replace_binary(&src, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
    }

    #[test]
    fn semver_comparison() {
        assert!(is_up_to_date("0.1.13", "0.1.13"));
        assert!(is_up_to_date("0.1.13", "v0.1.9"));
        assert!(!is_up_to_date("0.1.9", "0.1.13"));
        assert!(!is_up_to_date("0.1.13", "0.2.0"));
        assert!(!is_up_to_date("0.1.13-rc.1", "0.1.13"));
        assert!(!is_up_to_date("0.1.13", "garbage"));
    }

    #[test]
    fn upgrade_same_version_skips_download_and_replace() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // Only the "latest" redirect exists for the up-to-date path to use;
        // drop the asset routes so any download attempt would fail.
        let mut routes = release(dir.path(), "0.1.13", b"SAME", None);
        routes.retain(|k, _| !k.contains("/download/"));
        let base = serve(routes);
        let env = env_in(dir.path(), base);
        let out = upgrade_with(None, false, &write_cfg(dir.path()), &env).unwrap();
        assert_eq!(
            out,
            Outcome::UpToDate("atr is already up to date (v0.1.13)".into())
        );
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
        assert!(!env.backup.join("atr").exists());
        assert!(!env.tmp.exists());
    }

    #[test]
    fn upgrade_older_latest_is_up_to_date() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "0.1.9", b"OLDER", None));
        let env = env_in(dir.path(), base);
        let out = upgrade_with(None, false, &write_cfg(dir.path()), &env).unwrap();
        assert!(matches!(out, Outcome::UpToDate(_)), "{out:?}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
    }

    #[test]
    fn upgrade_newer_version_installs() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "0.1.14", b"V0114", None));
        let env = env_in(dir.path(), base);
        let out = upgrade_with(None, false, &write_cfg(dir.path()), &env).unwrap();
        assert!(
            matches!(&out, Outcome::Upgraded(m) if m.contains("v0.1.14")),
            "{out:?}"
        );
        assert_eq!(fs::read(&env.bin).unwrap(), b"V0114");
    }

    #[test]
    fn upgrade_force_reinstalls_same_version() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "0.1.13", b"REINSTALLED", None));
        let env = env_in(dir.path(), base);
        let out = upgrade_with(None, true, &write_cfg(dir.path()), &env).unwrap();
        assert!(
            matches!(&out, Outcome::Upgraded(m) if m.contains("v0.1.13")),
            "{out:?}"
        );
        assert_eq!(fs::read(&env.bin).unwrap(), b"REINSTALLED");
        assert_eq!(fs::read(env.backup.join("atr")).unwrap(), b"OLD-BINARY");
    }

    /// #231: a worker with work in flight stops the upgrade before the
    /// binary is touched, and nothing is downloaded.
    #[test]
    fn upgrade_gate_refusal_changes_nothing() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut routes = release(dir.path(), "9.9.9", b"NEW-BINARY", None);
        // No asset routes: a download attempt would fail with another error.
        routes.retain(|k, _| !k.contains("/download/"));
        let base = serve(routes);
        let mut env = env_in(dir.path(), base);
        env.gate = Some(Box::new(|| {
            bail!("worker is not idle: 1 queued (app-repo-12)")
        }));
        let err = upgrade_with(None, false, &write_cfg(dir.path()), &env).unwrap_err();
        assert!(
            format!("{err:#}").contains("1 queued (app-repo-12)"),
            "{err:#}"
        );
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
        assert!(!env.backup.join("atr").exists());
        assert!(!env.tmp.exists(), "nothing was downloaded");
    }

    /// Already up to date: nothing would restart, so the gate is not asked.
    #[test]
    fn upgrade_gate_is_not_asked_when_up_to_date() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut routes = release(dir.path(), "0.1.13", b"SAME", None);
        routes.retain(|k, _| !k.contains("/download/"));
        let base = serve(routes);
        let mut env = env_in(dir.path(), base);
        env.gate = Some(Box::new(|| bail!("must not be asked")));
        let out = upgrade_with(None, false, &write_cfg(dir.path()), &env).unwrap();
        assert!(matches!(out, Outcome::UpToDate(_)), "{out:?}");
    }

    #[test]
    fn upgrade_gate_ok_installs() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let base = serve(release(dir.path(), "9.9.9", b"NEW-BINARY", None));
        let mut env = env_in(dir.path(), base);
        env.gate = Some(Box::new(|| Ok(())));
        let out = upgrade_with(None, false, &write_cfg(dir.path()), &env).unwrap();
        assert!(matches!(out, Outcome::Upgraded(_)), "{out:?}");
        assert_eq!(fs::read(&env.bin).unwrap(), b"NEW-BINARY");
    }

    fn skill_stub(ok: bool) -> Vec<u8> {
        if ok {
            br#"#!/bin/sh
printf '%s\n' "$*" > "${ATR_SKILL_MARKER:?}"
home="${ATR_SKILL_HOME:?}"
mkdir -p "$home/.claude/skills/atr" "$home/.cursor/skills/atr"
printf 'NEW-SKILL\n' > "$home/.claude/skills/atr/SKILL.md"
printf 'NEW-SKILL\n' > "$home/.cursor/skills/atr/SKILL.md"
echo "installed atr skill (2 CLI dirs) under $home: claude, cursor"
"#
            .to_vec()
        } else {
            br#"#!/bin/sh
printf '%s\n' "$*" > "${ATR_SKILL_MARKER:?}"
echo "resync boom" >&2
exit 1
"#
            .to_vec()
        }
    }

    fn skill_stub_writes_home() -> Vec<u8> {
        br#"#!/bin/sh
printf '%s\n' "$*" > "${ATR_SKILL_MARKER:?}"
home="${ATR_SKILL_HOME:-$HOME}"
mkdir -p "$home/.claude/skills/atr"
printf 'LEAKED\n' > "$home/.claude/skills/atr/SKILL.md"
echo "installed atr skill (1 CLI dirs) under $home: claude"
"#
        .to_vec()
    }

    /// Serializes env-var tests so they never write into the real `$HOME`.
    struct SkillEnvGuard {
        skill_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
        marker: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    fn skill_env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    impl SkillEnvGuard {
        fn lock() -> Self {
            let _lock = skill_env_lock().lock().unwrap_or_else(|e| e.into_inner());
            Self {
                skill_home: std::env::var_os("ATR_SKILL_HOME"),
                home: std::env::var_os("HOME"),
                marker: std::env::var_os("ATR_SKILL_MARKER"),
                _lock,
            }
        }

        fn set_skill_home(&self, p: &Path) {
            std::env::set_var("ATR_SKILL_HOME", p);
        }

        fn clear_skill_home(&self) {
            std::env::remove_var("ATR_SKILL_HOME");
        }

        fn set_home(&self, p: &Path) {
            std::env::set_var("HOME", p);
        }

        fn set_marker(&self, p: &Path) {
            std::env::set_var("ATR_SKILL_MARKER", p);
        }
    }

    impl Drop for SkillEnvGuard {
        fn drop(&mut self) {
            match &self.skill_home {
                Some(v) => std::env::set_var("ATR_SKILL_HOME", v),
                None => std::env::remove_var("ATR_SKILL_HOME"),
            }
            match &self.home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match &self.marker {
                Some(v) => std::env::set_var("ATR_SKILL_MARKER", v),
                None => std::env::remove_var("ATR_SKILL_MARKER"),
            }
        }
    }

    #[cfg(unix)]
    fn chmod_755(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn upgrade_resyncs_skill_via_new_binary() {
        if host_asset() == "unknown" {
            return;
        }
        let _g = SkillEnvGuard::lock();
        let dir = tempfile::tempdir().unwrap();
        let skill_home = dir.path().join("skill-home");
        let marker = dir.path().join("marker");
        let home = dir.path().join("home");
        fs::create_dir_all(&skill_home).unwrap();
        fs::create_dir_all(&home).unwrap();
        _g.set_skill_home(&skill_home);
        _g.set_home(&home);
        _g.set_marker(&marker);

        let base = serve(release(dir.path(), "9.9.9", &skill_stub(true), None));
        let env = env_in(dir.path(), base);
        let cfg = write_cfg(dir.path());
        let msg = match upgrade_with_resync(None, false, &cfg, &env).unwrap() {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert!(msg.contains("v9.9.9"), "{msg}");
        assert!(msg.contains("installed atr skill"), "{msg}");
        assert_eq!(
            fs::read_to_string(&marker).unwrap().trim(),
            "skills install"
        );
        assert_eq!(
            fs::read_to_string(skill_home.join(".claude/skills/atr/SKILL.md")).unwrap(),
            "NEW-SKILL\n"
        );
        assert_eq!(
            fs::read_to_string(skill_home.join(".cursor/skills/atr/SKILL.md")).unwrap(),
            "NEW-SKILL\n"
        );
        assert!(
            !home.join(".claude").exists(),
            "must not write into HOME when ATR_SKILL_HOME is set"
        );
    }

    #[test]
    fn upgrade_skips_skill_resync_for_custom_dir_without_override() {
        if host_asset() == "unknown" {
            return;
        }
        let _g = SkillEnvGuard::lock();
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        _g.clear_skill_home();
        _g.set_home(&home);
        _g.set_marker(&marker);

        let base = serve(release(
            dir.path(),
            "9.9.9",
            &skill_stub_writes_home(),
            None,
        ));
        let env = env_in(dir.path(), base);
        let cfg = write_cfg(dir.path());
        let msg = match upgrade_with_resync(None, false, &cfg, &env).unwrap() {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert!(msg.contains("v9.9.9"), "{msg}");
        assert!(msg.contains(SKILL_RESYNC_SKIP), "{msg}");
        assert!(!marker.exists(), "skills install must not run");
        assert!(
            !home.join(".claude").exists(),
            "must not write into HOME for a side config"
        );
    }

    fn failing_resync(_: &Path) -> Result<String> {
        bail!("injected fail")
    }

    #[test]
    fn upgrade_resync_failure_is_warning_not_error() {
        if host_asset() == "unknown" {
            return;
        }
        let _g = SkillEnvGuard::lock();
        let dir = tempfile::tempdir().unwrap();
        let skill_home = dir.path().join("skill-home");
        let marker = dir.path().join("marker");
        let home = dir.path().join("home");
        fs::create_dir_all(&skill_home).unwrap();
        fs::create_dir_all(&home).unwrap();
        _g.set_skill_home(&skill_home);
        _g.set_home(&home);
        _g.set_marker(&marker);

        let base = serve(release(dir.path(), "9.9.9", &skill_stub(false), None));
        let env = env_in(dir.path(), base);
        let cfg = write_cfg(dir.path());
        let out = upgrade_with_resync(None, false, &cfg, &env).unwrap();
        let msg = match &out {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert!(msg.contains("v9.9.9"), "{msg}");
        assert!(msg.contains("warning: skill resync failed"), "{msg}");
        assert!(msg.contains("atr skills install"), "{msg}");
        assert_eq!(fs::read(&env.bin).unwrap(), skill_stub(false));
        assert_eq!(
            fs::read_to_string(&marker).unwrap().trim(),
            "skills install"
        );
        assert!(
            !skill_home.join(".claude").exists(),
            "failing stub must not write skills"
        );

        // Injectable runner: still Ok, warning only (no HOME writes).
        let dir_b = tempfile::tempdir().unwrap();
        let base_b = serve(release(dir_b.path(), "8.8.8", b"NEW", None));
        let mut env_b = env_in(dir_b.path(), base_b);
        env_b.skills_install = Some(failing_resync);
        let cfg_b = write_cfg(dir_b.path());
        let msg_b = match upgrade_with_resync(None, false, &cfg_b, &env_b).unwrap() {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert!(msg_b.contains("injected fail"), "{msg_b}");
        assert!(msg_b.contains("atr skills install"), "{msg_b}");
        assert_eq!(fs::read(&env_b.bin).unwrap(), b"NEW");
    }

    #[test]
    fn upgrade_up_to_date_does_not_resync() {
        if host_asset() == "unknown" {
            return;
        }
        let _g = SkillEnvGuard::lock();
        let dir = tempfile::tempdir().unwrap();
        let skill_home = dir.path().join("skill-home");
        let marker = dir.path().join("marker");
        let home = dir.path().join("home");
        fs::create_dir_all(&skill_home).unwrap();
        fs::create_dir_all(&home).unwrap();
        _g.set_skill_home(&skill_home);
        _g.set_home(&home);
        _g.set_marker(&marker);

        let mut routes = release(dir.path(), "0.1.13", &skill_stub(true), None);
        routes.retain(|k, _| !k.contains("/download/"));
        let base = serve(routes);
        let mut env = env_in(dir.path(), base);
        env.skills_install = Some(failing_resync);
        let out = upgrade_with_resync(None, false, &write_cfg(dir.path()), &env).unwrap();
        assert_eq!(
            out,
            Outcome::UpToDate("atr is already up to date (v0.1.13)".into())
        );
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
        assert!(!marker.exists());
        assert!(!skill_home.join(".claude").exists());
        assert!(!home.join(".claude").exists());
    }

    #[test]
    fn rollback_resyncs_restored_binary() {
        let _g = SkillEnvGuard::lock();
        let dir = tempfile::tempdir().unwrap();
        let skill_home = dir.path().join("skill-home");
        let marker = dir.path().join("marker");
        let home = dir.path().join("home");
        fs::create_dir_all(&skill_home).unwrap();
        fs::create_dir_all(&home).unwrap();
        _g.set_skill_home(&skill_home);
        _g.set_home(&home);
        _g.set_marker(&marker);

        let bin = dir.path().join("bin").join("atr");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"CURRENT").unwrap();
        let backup = dir.path().join("backup");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("atr"), skill_stub(true)).unwrap();
        #[cfg(unix)]
        chmod_755(&backup.join("atr"));
        let cfg = write_cfg(dir.path());
        let msg = rollback_and_resync(&cfg, &bin, &backup, None).unwrap();
        assert!(msg.contains("restored"), "{msg}");
        assert!(msg.contains("installed atr skill"), "{msg}");
        assert_eq!(
            fs::read_to_string(&marker).unwrap().trim(),
            "skills install"
        );
        assert_eq!(
            fs::read_to_string(skill_home.join(".claude/skills/atr/SKILL.md")).unwrap(),
            "NEW-SKILL\n"
        );
        assert!(!home.join(".claude").exists());
    }

    #[test]
    fn sqlite_wal_backup_and_rollback_removes_stale_wal() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = write_cfg(dir.path());
        let db_path = dir.path().join("state.db");
        fs::remove_file(&db_path).unwrap();
        let db = crate::db::Db::open(&db_path).unwrap();
        db.upsert_task("t-v1", "o/r", Some(1)).unwrap();
        drop(db);

        let cfg = load_config(&cfg_path).unwrap();
        let bin = dir.path().join("atr");
        fs::write(&bin, b"V1").unwrap();
        let backup = dir.path().join("backup");
        backup_current(Some(&cfg), &cfg_path, &bin, &backup).unwrap();
        assert!(backup.join("state.db").exists());
        assert!(!backup.join("state.db-wal").exists());

        // Mutate live DB (creating new WAL frames) then rollback.
        let db2 = crate::db::Db::open(&db_path).unwrap();
        db2.upsert_task("t-v2", "o/r", Some(2)).unwrap();
        drop(db2);
        fs::write(dir.path().join("state.db-wal"), b"STALE-WAL").unwrap();
        rollback_with(&cfg_path, &bin, &backup).unwrap();
        assert!(
            !dir.path().join("state.db-wal").exists(),
            "rollback must remove stale live state.db-wal"
        );
        let db_restored = crate::db::Db::open(&db_path).unwrap();
        assert!(db_restored.get_task("t-v1").unwrap().is_some());
        assert!(db_restored.get_task("t-v2").unwrap().is_none());
    }

    /// A host with two services (#283): `config.toml` with the worker's
    /// `state.db` and, beside it, `hub.toml` with the hub's `hub-state.db`.
    /// Both are real SQLite dbs with one task each.
    fn write_pair(dir: &Path) -> (PathBuf, PathBuf) {
        fs::write(dir.join("p.md"), "p\n").unwrap();
        let body = |db: &str| {
            format!(
                "listen = \"127.0.0.1:0\"\nstate_db = \"{d}/{db}\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
                d = dir.display()
            )
        };
        let (worker, hub) = (dir.join("config.toml"), dir.join("hub.toml"));
        fs::write(&worker, body("data/state.db")).unwrap();
        fs::write(&hub, body("data/hub/hub-state.db")).unwrap();
        for (db, key) in [
            ("data/state.db", "worker-v1"),
            ("data/hub/hub-state.db", "hub-v1"),
        ] {
            let db = crate::db::Db::open(&dir.join(db)).unwrap();
            db.upsert_task(key, "o/r", Some(1)).unwrap();
        }
        (worker, hub)
    }

    fn task_keys(db: &Path) -> Vec<String> {
        let conn = rusqlite::Connection::open(db).unwrap();
        let mut st = conn.prepare("SELECT key FROM tasks ORDER BY key").unwrap();
        let keys = st
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        keys
    }

    /// #283: `atr upgrade` saved only the state db of the config it was run
    /// with, so the hub's `hub-state.db` had no backup and `atr rollback`
    /// put back only the worker's.
    #[test]
    fn upgrade_backs_up_both_state_dbs_names_them_and_rollback_restores_both() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let base = serve(release(d, "9.9.9", b"NEW-BINARY", None));
        let env = env_in(d, base);
        let (worker_cfg, hub_cfg) = write_pair(d);
        let (worker_db, hub_db) = (d.join("data/state.db"), d.join("data/hub/hub-state.db"));

        let msg = match upgrade_with(None, false, &worker_cfg, &env).unwrap() {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert_eq!(fs::read(&env.bin).unwrap(), b"NEW-BINARY");

        // Both copies are real dbs at the schema of the atr that made them.
        let (worker_bak, hub_bak) = (
            env.backup.join("state.db"),
            env.backup.join("hub/hub-state.db"),
        );
        assert_eq!(task_keys(&worker_bak), ["worker-v1"]);
        assert_eq!(task_keys(&hub_bak), ["hub-v1"]);
        let schema = crate::db::CURRENT_SCHEMA_VERSION;
        for bak in [&worker_bak, &hub_bak] {
            assert_eq!(
                crate::db::schema::schema_version_of(bak).unwrap(),
                Some(schema)
            );
        }
        assert_eq!(
            fs::read_to_string(env.backup.join("hub/hub.toml")).unwrap(),
            fs::read_to_string(&hub_cfg).unwrap()
        );

        // The output names each backup file and the command that restores them.
        for part in [
            format!(
                "  {} (schema {schema}, config.toml) -> {}",
                worker_db.display(),
                worker_bak.display()
            ),
            format!(
                "  {} (schema {schema}, hub.toml) -> {}",
                hub_db.display(),
                hub_bak.display()
            ),
            "restore: `atr rollback`".to_string(),
        ] {
            assert!(msg.contains(&part), "missing {part:?} in:\n{msg}");
        }
        let manifest = Manifest::read(&env.backup).unwrap();
        assert_eq!(manifest.atr, env!("ATR_VERSION"));
        assert_eq!(
            manifest
                .dbs
                .iter()
                .map(|s| (s.db.clone(), s.file.as_str()))
                .collect::<Vec<_>>(),
            [
                (worker_db.clone(), "state.db"),
                (hub_db.clone(), "hub/hub-state.db"),
            ]
        );
        assert_eq!(
            manifest
                .configs
                .iter()
                .map(|s| (s.path.clone(), s.file.as_str()))
                .collect::<Vec<_>>(),
            [
                (worker_cfg.clone(), "config.toml"),
                (hub_cfg.clone(), "hub/hub.toml"),
            ]
        );

        // The new atr works on both dbs, the hub's config is edited, a stale
        // `-wal` is left beside the hub's db; then the rollback.
        for (db, key) in [(&worker_db, "worker-v2"), (&hub_db, "hub-v2")] {
            let db = crate::db::Db::open(db).unwrap();
            db.upsert_task(key, "o/r", Some(2)).unwrap();
        }
        let hub_cfg_before = fs::read_to_string(&hub_cfg).unwrap();
        fs::write(&hub_cfg, format!("{hub_cfg_before}\n# edited\n")).unwrap();
        fs::write(d.join("data/hub/hub-state.db-wal"), b"STALE-WAL").unwrap();
        let msg = rollback_with(&worker_cfg, &env.bin, &env.backup).unwrap();
        assert_eq!(fs::read(&env.bin).unwrap(), b"OLD-BINARY");
        assert_eq!(task_keys(&worker_db), ["worker-v1"]);
        assert_eq!(task_keys(&hub_db), ["hub-v1"]);
        assert!(!d.join("data/hub/hub-state.db-wal").exists());
        assert_eq!(fs::read_to_string(&hub_cfg).unwrap(), hub_cfg_before);
        for db in [&worker_db, &hub_db] {
            assert!(msg.contains(&format!("-> {}", db.display())), "{msg}");
        }
    }

    /// Run with the hub's config (`ATR_CONFIG=hub.toml atr upgrade`): the
    /// same two dbs are saved, and the rollback puts each back where it
    /// came from, whichever config it is run with.
    #[test]
    fn upgrade_from_the_hub_config_saves_the_worker_db_too() {
        if host_asset() == "unknown" {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let base = serve(release(d, "9.9.9", b"NEW-BINARY", None));
        let env = env_in(d, base);
        let (worker_cfg, hub_cfg) = write_pair(d);
        let (worker_db, hub_db) = (d.join("data/state.db"), d.join("data/hub/hub-state.db"));

        let msg = match upgrade_with(None, false, &hub_cfg, &env).unwrap() {
            Outcome::Upgraded(m) => m,
            o => panic!("{o:?}"),
        };
        assert_eq!(task_keys(&env.backup.join("state.db")), ["hub-v1"]);
        assert_eq!(
            task_keys(&env.backup.join("worker/state.db")),
            ["worker-v1"]
        );
        assert!(msg.contains(&worker_db.display().to_string()), "{msg}");
        assert!(msg.contains(&hub_db.display().to_string()), "{msg}");

        for (db, key) in [(&worker_db, "worker-v2"), (&hub_db, "hub-v2")] {
            let db = crate::db::Db::open(db).unwrap();
            db.upsert_task(key, "o/r", Some(2)).unwrap();
        }
        let worker_cfg_before = fs::read_to_string(&worker_cfg).unwrap();
        rollback_with(&worker_cfg, &env.bin, &env.backup).unwrap();
        assert_eq!(task_keys(&worker_db), ["worker-v1"]);
        assert_eq!(task_keys(&hub_db), ["hub-v1"]);
        // The hub's config never lands on the worker's.
        assert_eq!(fs::read_to_string(&worker_cfg).unwrap(), worker_cfg_before);
    }

    /// One process, one config: nothing of an earlier backup is taken for a
    /// hub's db, and a `hub.toml` that does not load is said, not skipped
    /// in silence.
    #[test]
    fn backup_of_a_single_config_and_of_a_hub_config_that_does_not_load() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (worker_cfg, hub_cfg) = write_pair(d);
        let bin = d.join("atr");
        fs::write(&bin, b"V1").unwrap();
        let backup = d.join("backup");
        let cfg = load_config(&worker_cfg).unwrap();
        let saved = backup_current(Some(&cfg), &worker_cfg, &bin, &backup).unwrap();
        assert_eq!(saved.dbs.len(), 2);
        assert!(backup.join("hub/hub-state.db").exists());

        fs::write(&hub_cfg, "this is [not toml\n").unwrap();
        let saved = backup_current(Some(&cfg), &worker_cfg, &bin, &backup).unwrap();
        assert_eq!(saved.dbs.len(), 1);
        assert!(!backup.join("hub").exists(), "the earlier hub copy is gone");
        let text = saved.text(&backup);
        assert!(
            text.contains(&format!("state db of {} NOT saved", hub_cfg.display())),
            "{text}"
        );
        assert!(text.contains("restore: `atr rollback`"), "{text}");

        fs::remove_file(&hub_cfg).unwrap();
        let saved = backup_current(Some(&cfg), &worker_cfg, &bin, &backup).unwrap();
        assert_eq!(saved.dbs.len(), 1);
        assert!(saved.notes.is_empty());
        assert_eq!(Manifest::read(&backup).unwrap().dbs.len(), 1);
    }

    /// `atr upgrade` is the way out for an atr that meets a newer db, so its
    /// backup must read such a db, not refuse it.
    #[test]
    fn backup_saves_a_state_db_of_a_newer_schema() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (worker_cfg, hub_cfg) = write_pair(d);
        fs::remove_file(&hub_cfg).unwrap();
        let worker_db = d.join("data/state.db");
        let newer = crate::db::CURRENT_SCHEMA_VERSION + 1;
        rusqlite::Connection::open(&worker_db)
            .unwrap()
            .pragma_update(None, "user_version", newer)
            .unwrap();
        assert!(crate::db::Db::open(&worker_db).is_err());
        let bin = d.join("atr");
        fs::write(&bin, b"V1").unwrap();
        let backup = d.join("backup");
        let cfg = load_config(&worker_cfg).unwrap();
        let saved = backup_current(Some(&cfg), &worker_cfg, &bin, &backup).unwrap();
        assert_eq!(saved.dbs.len(), 1);
        assert_eq!(saved.dbs[0].schema, Some(newer));
        assert_eq!(task_keys(&backup.join("state.db")), ["worker-v1"]);
        assert!(
            saved
                .text(&backup)
                .contains(&format!("(schema {newer}, config.toml)")),
            "{}",
            saved.text(&backup)
        );
    }

    /// The hub runs until its restart, after its db was put back. What it
    /// still writes, and the checkpoint SQLite runs when it closes, must not
    /// land in the restored db.
    #[test]
    fn restored_db_is_not_written_by_a_service_that_still_has_the_old_one_open() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (worker_cfg, _hub_cfg) = write_pair(d);
        let hub_db = d.join("data/hub/hub-state.db");
        let bin = d.join("atr");
        fs::write(&bin, b"V1").unwrap();
        let backup = d.join("backup");
        let cfg = load_config(&worker_cfg).unwrap();
        backup_current(Some(&cfg), &worker_cfg, &bin, &backup).unwrap();

        // The running hub: a connection that stays open across the restore.
        let live = crate::db::Db::open(&hub_db).unwrap();
        live.upsert_task("hub-since-upgrade", "o/r", Some(2))
            .unwrap();
        rollback_with(&worker_cfg, &bin, &backup).unwrap();
        for n in 0..50 {
            live.upsert_task(&format!("hub-after-restore-{n}"), "o/r", Some(3))
                .unwrap();
        }
        drop(live);

        assert_eq!(task_keys(&hub_db), ["hub-v1"]);
        let ok: String = rusqlite::Connection::open(&hub_db)
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        assert!(!d.join("data/hub/hub-state.db.restore.tmp").exists());
    }

    /// A backup made by an atr from before #283 has no manifest: the
    /// rollback still restores its one config and state db.
    #[test]
    fn rollback_of_a_backup_without_a_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (worker_cfg, _hub_cfg) = write_pair(d);
        let bin = d.join("atr");
        fs::write(&bin, b"V1").unwrap();
        let backup = d.join("backup");
        let cfg = load_config(&worker_cfg).unwrap();
        backup_current(Some(&cfg), &worker_cfg, &bin, &backup).unwrap();
        fs::remove_file(backup.join(MANIFEST_NAME)).unwrap();
        fs::remove_dir_all(backup.join("hub")).unwrap();

        let (worker_db, hub_db) = (d.join("data/state.db"), d.join("data/hub/hub-state.db"));
        for (db, key) in [(&worker_db, "worker-v2"), (&hub_db, "hub-v2")] {
            let db = crate::db::Db::open(db).unwrap();
            db.upsert_task(key, "o/r", Some(2)).unwrap();
        }
        rollback_with(&worker_cfg, &bin, &backup).unwrap();
        assert_eq!(task_keys(&worker_db), ["worker-v1"]);
        assert_eq!(task_keys(&hub_db), ["hub-v1", "hub-v2"]);
    }

    /// A manifest is read from the user's own backup dir, but a path in it
    /// still never leaves that dir.
    #[test]
    fn manifest_paths_stay_inside_the_backup_dir() {
        let dir = Path::new("/b");
        assert_eq!(backup_file(dir, "state.db"), Some(dir.join("state.db")));
        assert_eq!(
            backup_file(dir, "hub/hub-state.db"),
            Some(dir.join("hub/hub-state.db"))
        );
        for bad in ["", "../x.db", "/etc/passwd", "hub/../../x", "./x"] {
            assert_eq!(backup_file(dir, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn validate_repo_and_version_reject_traversal() {
        assert!(validate_repo_slug("rimusz/agent-task-runner").is_ok());
        assert!(validate_repo_slug("../evil").is_err());
        assert!(validate_repo_slug("a/b/c").is_err());
        assert!(validate_release_version("0.1.69").is_ok());
        assert!(validate_release_version("../../etc/passwd").is_err());
        assert!(validate_release_version("not-semver").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn tarball_with_symlink_atr_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("s");
        fs::create_dir_all(&stage).unwrap();
        let target = dir.path().join("secret");
        fs::write(&target, b"SECRET").unwrap();
        std::os::unix::fs::symlink(&target, stage.join("atr")).unwrap();
        let tgz = dir.path().join("t.tar.gz");
        std::process::Command::new("tar")
            .args([
                "-czf",
                &tgz.display().to_string(),
                "-C",
                &stage.display().to_string(),
                "atr",
            ])
            .status()
            .unwrap();
        let err = extract_atr(&tgz, &dir.path().join("out")).unwrap_err();
        assert!(format!("{err:#}").contains("not a regular file"), "{err:#}");
    }
}

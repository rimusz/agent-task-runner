use super::*;

#[derive(Debug, Clone)]
pub struct VersionCheck {
    pub name: String,
    pub cli: PathBuf,
    pub ok_path: bool,
    pub version_text: Option<String>,
    pub error: Option<String>,
    pub keychain_locked: bool,
}

pub async fn check_version(p: &Provider) -> VersionCheck {
    let ok_path = p.cli.exists();
    if !ok_path {
        return VersionCheck {
            name: p.name.clone(),
            cli: p.cli.clone(),
            ok_path: false,
            version_text: None,
            error: Some("cli path does not exist".into()),
            keychain_locked: false,
        };
    }
    let mut cmd = Command::new(&p.cli);
    cmd.args(&p.version_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let result = crate::util::output_retry_busy_timeout(&mut cmd, Duration::from_secs(10)).await;
    match result {
        Ok(out) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let keychain_locked = looks_like_keychain_lock(&text);
            VersionCheck {
                name: p.name.clone(),
                cli: p.cli.clone(),
                ok_path: true,
                version_text: Some(text.trim().to_string()),
                error: keychain_locked
                    .then(|| "keychain locked (SSH session), run inside the GUI session".into()),
                keychain_locked,
            }
        }
        Err(e) if e.downcast_ref::<crate::util::TimedOut>().is_some() => VersionCheck {
            name: p.name.clone(),
            cli: p.cli.clone(),
            ok_path: true,
            version_text: None,
            error: Some("version check timed out".into()),
            keychain_locked: false,
        },
        Err(e) => {
            let keychain_locked = looks_like_keychain_lock(&e.to_string());
            VersionCheck {
                name: p.name.clone(),
                cli: p.cli.clone(),
                ok_path: true,
                version_text: None,
                error: Some(if keychain_locked {
                    "keychain locked (SSH session), run inside the GUI session".into()
                } else {
                    e.to_string()
                }),
                keychain_locked,
            }
        }
    }
}

/// `cli-versions.json` next to config: CLI versions seen by `atr serve` (which
/// runs in the session that can read the keychain) so `atr doctor` over SSH
/// can show them.
pub fn versions_path(config_path: &std::path::Path) -> PathBuf {
    config_path
        .parent()
        .map(|d| d.join("cli-versions.json"))
        .unwrap_or_else(|| PathBuf::from("cli-versions.json"))
}

/// Pre-rename file name, still read for compatibility.
pub(super) fn legacy_versions_path(config_path: &std::path::Path) -> PathBuf {
    versions_path(config_path).with_file_name("cli-pins.json")
}

/// Service-seen version for `name`: `(version, checked_at)`.
pub fn recorded_version(config_path: &std::path::Path, name: &str) -> Option<(String, String)> {
    for path in [
        versions_path(config_path),
        legacy_versions_path(config_path),
    ] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(e) = v.get(name) {
            let s = |k: &str| e.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            return Some((s("version"), s("checked_at")));
        }
    }
    None
}

pub async fn warn_versions(providers: &[Provider]) {
    warn_versions_recorded(providers, None).await
}

pub async fn warn_versions_recorded(providers: &[Provider], config_path: Option<&std::path::Path>) {
    let mut rec = serde_json::Map::new();
    let now = crate::rfc3339::auto(jiff::Timestamp::now());
    for p in providers {
        if !p.enabled {
            continue;
        }
        let v = check_version(p).await;
        if v.ok_path && !v.keychain_locked {
            rec.insert(
                p.name.clone(),
                serde_json::json!({
                    "version": v.version_text.clone().unwrap_or_default(),
                    "checked_at": now,
                }),
            );
        }
        if !v.ok_path {
            tracing::warn!(
                provider = %p.name,
                cli = %p.cli.display(),
                "CLI missing; will skip until the path exists"
            );
            continue;
        }
        if v.keychain_locked {
            tracing::warn!(
                provider = %p.name,
                "CLI version unreadable (keychain locked over SSH); continuing"
            );
            continue;
        }
        if let Some(err) = &v.error {
            tracing::warn!(provider = %p.name, %err, "could not read CLI version");
            continue;
        }
        tracing::info!(provider = %p.name, version = ?v.version_text, "CLI version");
    }
    if let Some(cp) = config_path {
        if !rec.is_empty() {
            let path = versions_path(cp);
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, serde_json::Value::Object(rec).to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

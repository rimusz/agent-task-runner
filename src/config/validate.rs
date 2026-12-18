use super::*;

pub fn load_config(path: &Path) -> Result<Config> {
    if !path.exists() {
        bail!("config not found at {}; run atr init", path.display());
    }
    let text =
        std::fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let mut cfg = parse_config_toml(&text)?;
    // A worker that follows a hub: lay the hub's last pulled lists over this
    // file's own (no-op everywhere else).
    crate::shared_config::apply_cached(&mut cfg);
    Ok(cfg)
}

/// Parse config text. Unknown keys are ignored with an info line (and listed
/// in `Config::unknown_keys` for `atr doctor`), so a config written for a newer
/// atr still loads on an older binary. Secret-looking unknown keys are still a
/// hard error: secrets belong in `shadow.env`, never in config.toml.
pub fn parse_config_toml(text: &str) -> Result<Config> {
    let (raw, unknown) = parse_raw(text)?;
    reject_secret_keys(&unknown)?;
    for k in &unknown {
        tracing::info!(key = %k.path, nearest = k.nearest.as_deref().unwrap_or(""), "ignoring unknown config key");
    }
    let mut cfg = Config::from_raw(raw)?;
    cfg.unknown_keys = unknown;
    let repo_slugs: Vec<(String, String)> = cfg
        .effective_repos()
        .into_iter()
        .map(|r| (r.name, r.github))
        .collect();
    cfg.hub.resolve_allowed_repo_names(&repo_slugs);
    validate_provider_names(
        &cfg,
        "telegram.assistant.providers",
        &cfg.telegram.assistant.providers,
    )?;
    validate_provider_names(&cfg, "tui.providers", &cfg.tui.providers)?;
    for (name, policy) in &cfg.labels {
        if let Some(list) = &policy.providers {
            validate_provider_names(&cfg, &format!("[labels.{name}] providers"), list)?;
        }
    }
    Ok(cfg)
}

/// Every entry in `names` must be a configured `[[provider]]`.
pub(super) fn validate_provider_names(cfg: &Config, field: &str, names: &[String]) -> Result<()> {
    for n in names {
        if cfg.provider(n).is_none() {
            let known: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
            bail!(
                "{field}: {n:?} is not a [[provider]] (known: {})",
                known.join(", ")
            );
        }
    }
    Ok(())
}

/// Unknown keys in `text` (empty if it does not parse).
pub fn unknown_keys(text: &str) -> Vec<UnknownKey> {
    parse_raw(text).map(|(_, u)| u).unwrap_or_default()
}

pub(super) fn parse_raw(text: &str) -> Result<(RawConfig, Vec<UnknownKey>)> {
    let mut paths = Vec::new();
    let de = toml::Deserializer::parse(text).context("parse config toml")?;
    let raw: RawConfig = serde_ignored::deserialize(de, |path| paths.push(path.to_string()))
        .context("parse config toml")?;
    let known = known_field_names();
    let unknown = paths
        .into_iter()
        .map(|path| {
            let leaf = path.rsplit('.').next().unwrap_or(&path).to_string();
            let nearest = nearest_key(&leaf, &known).filter(|n| *n != leaf);
            UnknownKey { path, nearest }
        })
        .collect();
    Ok((raw, unknown))
}

pub(super) fn reject_secret_keys(unknown: &[UnknownKey]) -> Result<()> {
    for k in unknown {
        let leaf = k
            .path
            .rsplit('.')
            .next()
            .unwrap_or(&k.path)
            .to_ascii_lowercase();
        let secretish = ["api_key", "apikey", "secret", "password", "passwd"]
            .iter()
            .any(|s| leaf.contains(s))
            || leaf == "token"
            || leaf.ends_with("_token");
        if secretish {
            bail!(
                "config key `{}` looks like a secret; secrets never go in config.toml (put the value in ~/.config/atr/shadow.env and reference the env var name)",
                k.path
            );
        }
    }
    Ok(())
}

/// The keys of every table an operator writes for a hub and its workers, as
/// `(table, keys)`. `config/example.toml` and `docs/CONFIG.md` are checked
/// against this list (`tests/readme.rs`, #259), so a new key here needs a
/// line in both. A key that is itself a table (`[hub.router]`,
/// `[hub.allowed_workers]`) is listed like any other.
#[doc(hidden)]
pub fn hub_table_fields() -> Vec<(&'static str, &'static [&'static str])> {
    vec![
        ("hub", introspect::fields::<crate::hub_config::RawHub>()),
        (
            "hub.router",
            introspect::fields::<crate::hub_config::RawHubRouter>(),
        ),
        (
            "hub.cost",
            introspect::fields::<crate::hub_config::RawCost>(),
        ),
        (
            "worker",
            introspect::fields::<crate::hub_config::RawWorker>(),
        ),
        (
            "hub_report",
            introspect::fields::<crate::hub_report::RawHubReport>(),
        ),
        (
            "prompt_alert",
            introspect::fields::<crate::prompt_alert::RawPromptAlert>(),
        ),
        (
            "shared_config",
            introspect::fields::<crate::shared_config::RawSharedConfig>(),
        ),
        ("dashboard", introspect::fields::<RawDashboard>()),
    ]
}

/// Every field name any config table accepts (for "did you mean" hints).
pub(super) fn known_field_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for fields in [
        introspect::fields::<RawConfig>(),
        introspect::fields::<RawCache>(),
        introspect::fields::<RawWorktree>(),
        introspect::fields::<RawTui>(),
        introspect::fields::<RawUi>(),
        introspect::fields::<RawMcp>(),
        introspect::fields::<RawPlanner>(),
        introspect::fields::<RawReview>(),
        introspect::fields::<RawPlugin>(),
        introspect::fields::<RawSource>(),
        introspect::fields::<RawRepo>(),
        introspect::fields::<RawPreset>(),
        introspect::fields::<RawUpdate>(),
        introspect::fields::<RawUpgrade>(),
        introspect::fields::<RawNotify>(),
        introspect::fields::<RawTincan>(),
        introspect::fields::<RawRetry>(),
        introspect::fields::<RawRestart>(),
        introspect::fields::<RawSelfheal>(),
        introspect::fields::<RawHost>(),
        introspect::fields::<crate::hub_config::RawHub>(),
        introspect::fields::<crate::hub_report::RawHubReport>(),
        introspect::fields::<crate::prompt_alert::RawPromptAlert>(),
        introspect::fields::<crate::hub_config::RawWorker>(),
        introspect::fields::<crate::hub_config::RawCost>(),
        introspect::fields::<RawLabelPolicy>(),
        introspect::fields::<RawHandoff>(),
        introspect::fields::<RawShadow>(),
        introspect::fields::<GithubConfig>(),
        introspect::fields::<RawTelegram>(),
        introspect::fields::<RawSlack>(),
        introspect::fields::<RawSlackAlerts>(),
        introspect::fields::<RawTelegramAssistant>(),
        introspect::fields::<RawTelegramDeny>(),
        introspect::fields::<RawTelegramAgent>(),
        introspect::fields::<RawTelegramAgentMemory>(),
        introspect::fields::<RawProvider>(),
        introspect::fields::<RawHealth>(),
        introspect::fields::<RawQuota>(),
        introspect::fields::<RawDashboard>(),
        introspect::fields::<RawLog>(),
        introspect::fields::<RawGc>(),
        introspect::fields::<RawVerify>(),
        introspect::fields::<RawVerifyRepo>(),
        introspect::fields::<RawChecklist>(),
        introspect::fields::<RawProof>(),
        introspect::fields::<RawProofRepo>(),
        introspect::fields::<RawLessons>(),
        introspect::fields::<RawSwarmAwareness>(),
        introspect::fields::<crate::shared_config::RawSharedConfig>(),
    ] {
        for f in fields {
            if !out.iter().any(|o| o == f) {
                out.push((*f).to_string());
            }
        }
    }
    out
}

/// Reads the field list serde derives for a struct, without any input.
pub(super) mod introspect {
    use serde::de::{self, Deserialize, Deserializer, Visitor};

    #[derive(Debug)]
    struct Done;
    impl std::fmt::Display for Done {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("introspect")
        }
    }
    impl std::error::Error for Done {}
    impl de::Error for Done {
        fn custom<T: std::fmt::Display>(_: T) -> Self {
            Done
        }
    }

    struct Capture<'a>(&'a mut &'static [&'static str]);

    impl<'de> Deserializer<'de> for Capture<'_> {
        type Error = Done;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Done> {
            Err(Done)
        }
        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Done> {
            *self.0 = fields;
            Err(Done)
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    pub fn fields<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
        let mut out: &'static [&'static str] = &[];
        let _ = T::deserialize(Capture(&mut out));
        out
    }
}

pub(super) fn nearest_key(got: &str, known: &[String]) -> Option<String> {
    known
        .iter()
        .map(|k| (levenshtein(got, k), k.clone()))
        .min_by_key(|(d, _)| *d)
        .filter(|(d, k)| *d <= 3 || *d * 2 <= k.len().max(got.len()))
        .map(|(_, k)| k)
}

pub(super) fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost));
        }
        prev = cur;
    }
    prev[b.len()]
}
impl Config {
    pub fn listen_is_loopback(&self) -> bool {
        self.listen.starts_with("127.0.0.1:")
            || self.listen.starts_with("localhost:")
            || self.listen.starts_with("[::1]:")
    }

    /// Required settings that `atr serve` will not start without.
    pub fn missing_required(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.listen.trim().is_empty() {
            missing.push("listen");
        }
        if self.worktree_root.as_os_str().is_empty() {
            missing.push("worktree_root");
        }
        if self.intake_allows(crate::task::SourceKind::Github) {
            if self.repos.is_empty() {
                if self.repo_path.as_os_str().is_empty() {
                    missing.push("repo_path");
                }
            } else if !self.repos.iter().any(|r| !r.path.as_os_str().is_empty()) {
                missing.push("[[repo]].path");
            }
        } else if !self.repos.is_empty()
            && !self.repos.iter().any(|r| !r.path.as_os_str().is_empty())
        {
            missing.push("[[repo]].path");
        }
        if self.system_prompt_file.as_os_str().is_empty() {
            missing.push("system_prompt_file");
        }
        if self.providers.is_empty() {
            missing.push("[[provider]]");
        }
        if self.intake_allows(crate::task::SourceKind::Github) {
            let watch = self.effective_repos();
            let any = watch
                .iter()
                .any(|r| r.enabled && !r.github.trim().is_empty() && !r.label.trim().is_empty());
            if !any {
                if self.repos.is_empty() {
                    if self.github.repo.trim().is_empty() {
                        missing.push("github.repo");
                    }
                    if self.github.label.trim().is_empty() {
                        missing.push("github.label");
                    }
                } else {
                    missing.push("[[repo]].github");
                }
            }
        }
        if self.telegram.enabled && self.telegram.allowed_chat_ids.is_empty() {
            missing.push("telegram.allowed_chat_ids");
        }
        missing
    }

    pub fn validate_for_serve(&self) -> Result<()> {
        let missing = self.missing_required();
        if missing.is_empty() {
            return Ok(());
        }
        bail!(
            "cannot start atr serve; set these required settings: {}",
            missing.join(", ")
        )
    }
}

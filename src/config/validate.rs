use super::raw::{
    RawAutomations, RawItems, RawOwner, RawSharedBrain, RawSkills, RawSuggestions, RawWatch,
};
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

/// One config table as serde sees it.
#[doc(hidden)]
pub struct SerdeTable {
    /// `""` = top level; `<name>` stands for a user-chosen name.
    pub table: &'static str,
    /// An array of tables (`[[repo]]`).
    pub array: bool,
    /// The fields serde accepts (a field that is itself a table is included).
    pub fields: &'static [&'static str],
    /// Keys the table cannot be read without (`name`, `kind`), as TOML text;
    /// put before any text given to `parse`.
    pub seed: &'static str,
    /// Parses TOML text as this table and returns its `{:#?}` text, `None`
    /// when it does not parse. `""` gives the table with every default.
    pub parse: fn(&str) -> Option<String>,
}

fn dbg_of<T: serde::de::DeserializeOwned + std::fmt::Debug>(text: &str) -> Option<String> {
    toml::from_str::<T>(text).ok().map(|v| format!("{v:#?}"))
}

fn st<T: serde::de::DeserializeOwned + std::fmt::Debug>(
    table: &'static str,
    array: bool,
) -> SerdeTable {
    SerdeTable {
        table,
        array,
        fields: introspect::fields::<T>(),
        seed: "",
        parse: dbg_of::<T>,
    }
}

fn st_seed<T: serde::de::DeserializeOwned + std::fmt::Debug>(
    table: &'static str,
    array: bool,
    seed: &'static str,
) -> SerdeTable {
    SerdeTable {
        seed,
        ..st::<T>(table, array)
    }
}

/// Every config table the schema reads, with the fields serde accepts. The
/// schema table (`config::schema::KEYS`) is checked against this list.
#[doc(hidden)]
pub fn serde_tables() -> Vec<SerdeTable> {
    use crate::hub_config::{RawCost, RawHub, RawHubRouter, RawTierTable, RawWorker};
    vec![
        st::<RawConfig>("", false),
        st::<RawCache>("cache", false),
        st::<RawWorktree>("worktree", false),
        st::<RawTui>("tui", false),
        st::<RawUi>("ui", false),
        st::<RawMcp>("mcp", false),
        st::<RawPlanner>("planner", false),
        st::<RawReview>("review", false),
        st::<RawPlugin>("plugin", false),
        st_seed::<RawSource>("source", true, "kind = \"inbox\"\n"),
        st_seed::<RawRepo>(
            "repo",
            true,
            "name = \"x\"\npath = \"x\"\ngithub = \"o/r\"\n",
        ),
        st_seed::<RawPreset>("preset", true, "name = \"x\"\nkind = \"claude\"\n"),
        st::<RawUpdate>("update", false),
        st::<RawUpgrade>("upgrade", false),
        st::<RawNotify>("notify", false),
        st::<RawTincan>("notify.tincan", false),
        st::<RawRetry>("retry", false),
        st::<RawRestart>("restart", false),
        st::<RawSelfheal>("selfheal", false),
        st::<RawSelfcheck>("selfcheck", false),
        st::<RawHost>("host", false),
        st::<RawHub>("hub", false),
        st::<RawHubRouter>("hub.router", false),
        st::<RawTierTable>("hub.router.tiers", false),
        st::<RawCost>("hub.cost.coding", false),
        st::<RawCost>("hub.cost.proof", false),
        st::<RawCost>("hub.cost.research", false),
        st_seed::<RawWorker>("worker", true, "name = \"x\"\n"),
        st::<crate::hub_report::RawHubReport>("hub_report", false),
        st::<crate::prompt_alert::RawPromptAlert>("prompt_alert", false),
        st::<crate::shared_config::RawSharedConfig>("shared_config", false),
        st::<RawLabelPolicy>("labels.<name>", false),
        st::<RawHandoff>("handoff", false),
        st::<RawShadow>("shadow", false),
        st::<GithubConfig>("github", false),
        st::<RawTelegram>("telegram", false),
        st::<RawTelegramAssistant>("telegram.assistant", false),
        st::<RawTelegramDeny>("telegram.deny", false),
        st::<RawWatch>("telegram.watch", false),
        st::<RawItems>("telegram.items", false),
        st::<RawAutomations>("telegram.automations", false),
        st::<super::raw::RawBotMessages>("telegram.bot_messages", false),
        st::<RawSkills>("telegram.skills", false),
        st::<RawSuggestions>("telegram.suggestions", false),
        st::<RawTelegramAgent>("telegram.agent", false),
        st::<RawTelegramAgentMemory>("telegram.agent.memory", false),
        st::<RawSharedBrain>("telegram.agent.shared_brain", false),
        st::<RawOwner>("telegram.agent.owner", true),
        st::<super::raw::RawAssistantBot>("telegram.bot", true),
        st::<RawSlack>("slack", false),
        st::<RawSlackAlerts>("slack.alerts", false),
        st_seed::<RawProvider>("provider", true, "name = \"x\"\nkind = \"claude\"\n"),
        st::<RawHealth>("provider.health", false),
        st_seed::<RawQuota>("provider.quota", true, "window = \"5h\"\nbudget = 1\n"),
        st::<RawDashboard>("dashboard", false),
        st::<RawLog>("log", false),
        st::<RawGc>("gc", false),
        st::<RawScratch>("scratch", false),
        st::<RawVerify>("verify", false),
        st::<RawVerifyRepo>("verify.repo", true),
        st::<RawChecklist>("checklist", false),
        st::<RawProof>("proof", false),
        st::<RawProofRepo>("proof.repo.<name>", false),
        st::<RawLessons>("lessons", false),
        st::<RawSwarmAwareness>("swarm_awareness", false),
    ]
}

/// Every field name any config table accepts (for "did you mean" hints):
/// the names of the schema table.
pub(super) fn known_field_names() -> Vec<String> {
    super::schema::known_names()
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

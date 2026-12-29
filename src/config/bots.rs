//! The assistant roster (#673, part 1): `[[telegram.bot]]` entries, each a
//! named assistant with its own persona, memory folder and chats, in the
//! same atr process. The config file is the only list of bots; the state db
//! only records which bot a chat session, item or automation belongs to
//! (`bot` column, empty = the default assistant).
//!
//! Off by default: with no `[[telegram.bot]]` every chat resolves to the
//! default assistant ([`DEFAULT_BOT`]) and [`Config::for_bot`] is never
//! asked to change anything, so behaviour is exactly as before.
//!
//! Routing: a Telegram chat id or a Slack channel / thread resolves to at
//! most one bot ([`Config::bot_for_telegram_chat`],
//! [`Config::bot_for_slack`], [`Config::bot_for_key`]). A chat that matches
//! no bot keeps the single-assistant behaviour. Bots start tasks only through
//! the existing create path; with two or more of them they may message each
//! other inside this process ([`Config::bot_messages_on`], `crate::bot_mail`).

use super::raw::RawAssistantBot;
use super::*;

/// The bot name of the default (single) assistant: what the state db's
/// `bot` column holds for rows written before the roster, and for chats
/// that match no `[[telegram.bot]]`.
pub const DEFAULT_BOT: &str = "";

/// One `[[telegram.bot]]` entry, parsed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssistantBot {
    /// Unique, `[a-z0-9_-]`, 1..=32 characters.
    pub name: String,
    /// Persona file; empty = `SOUL.md` in [`Self::memory_dir`], else the
    /// built-in persona with this bot's name.
    pub persona_file: PathBuf,
    /// Memory folder (`MEMORY.md`, the turn log, `SOUL.md`). Empty in config =
    /// `<worktree_root>/_src/assistant-bots/assistant-<name>/memory`; never
    /// shared with the default assistant.
    pub memory_dir: PathBuf,
    /// Telegram chat ids this bot answers.
    pub telegram_chats: Vec<i64>,
    /// Slack channel ids (`D…`, `C…`) or single threads (`C…/<thread ts>`).
    pub slack_channels: Vec<String>,
    /// Env var holding this bot's own Telegram token; empty = the shared bot.
    pub token_env: String,
    /// File holding this bot's own Telegram token; empty = none.
    pub token_file: String,
    /// The assistant provider for this bot; empty = `[telegram.assistant]`.
    /// When set it comes first and `[telegram.assistant] providers` still
    /// follows as the fallback list.
    pub provider: String,
    /// What this bot may do on its own, what needs the owner's approval and
    /// what it must never do (#676). Empty = today's behaviour.
    pub escalation: super::escalation::Escalation,
    /// Daily budget (#675): what this bot may use per day, 0 = no limit.
    /// See `telegram::budget`.
    pub budget: BotBudget,
}

/// A roster bot's daily budget (#675). Every limit is optional: 0 = no
/// limit, and a bot with none set ([`BotBudget::is_unlimited`]) behaves as
/// before the budgets existed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BotBudget {
    /// Chat turns (assistant runs) a day.
    pub turns: u64,
    /// Input + output tokens a day, of the bot's chat turns and of the tasks
    /// started from its chats, where the provider reports them.
    pub tokens: u64,
    /// Tasks started from the bot's chats a day.
    pub tasks: u64,
}

impl BotBudget {
    /// True when no limit is set.
    pub fn is_unlimited(&self) -> bool {
        self.turns == 0 && self.tokens == 0 && self.tasks == 0
    }
}

impl AssistantBot {
    /// True when this bot has a Telegram token of its own (a separate
    /// poller; its chats never go through the shared token).
    pub fn has_own_token(&self) -> bool {
        !self.token_env.is_empty() || !self.token_file.is_empty()
    }

    /// The bot's own Telegram token, read from its env var or file. `None`
    /// for a bot on the shared token, or when the secret is missing.
    pub fn own_token(&self) -> Option<String> {
        if !self.token_env.is_empty() {
            if let Some(t) = std::env::var(&self.token_env)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                return Some(t);
            }
        }
        if self.token_file.is_empty() {
            return None;
        }
        std::fs::read_to_string(expand_path(&self.token_file))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// The bot's assistant workspace (a scratch git repo, like
    /// `<worktree_root>/_src/assistant` for the default assistant). Under
    /// its own `assistant-bots` folder, so no bot name can land on another
    /// `_src` folder (such as the shared brain's `assistant-brain`).
    pub fn workspace(&self, worktree_root: &Path) -> PathBuf {
        workspace_of(worktree_root, &self.name)
    }
}

/// `<worktree_root>/_src/assistant-bots/assistant-<name>`: a roster bot's
/// workspace. Its own parent keeps it apart from every other `_src` folder
/// (such as the shared brain's), and its folder name differs from the
/// default assistant's `assistant` (worktrees are named after it), whatever
/// the bot is called.
fn workspace_of(worktree_root: &Path, name: &str) -> PathBuf {
    worktree_root
        .join("_src")
        .join("assistant-bots")
        .join(format!("assistant-{name}"))
}

/// A token file path as one spelling of that file: `~` expanded and `.` /
/// `..` folded, so `/a/./t` and `/a/t` are the same source. Empty stays empty.
fn token_file_id(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let p = expand_path(raw);
    if let Ok(real) = p.canonicalize() {
        return real.display().to_string();
    }
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.display().to_string()
}

/// A bot name is short and safe in a path and a log line.
pub fn valid_bot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Parse and validate `[[telegram.bot]]`. A duplicate name, a chat (Telegram
/// chat id or Slack channel / thread) listed under more than one bot, or a
/// Telegram token source shared by two bots (or with the shared bot) fails
/// the load with a clear error.
pub(super) fn parse_bots(
    raw: Vec<RawAssistantBot>,
    worktree_root: &Path,
    shared_token_env: &str,
    shared_token_file: &str,
    shared_chats: &[i64],
    shared_chat_id_file: &str,
) -> Result<Vec<AssistantBot>> {
    // `[telegram] chat_id_file` adds one shared recipient (see
    // `telegram::allowed_chats`); it counts for the overlap check too.
    let mut shared_chats = shared_chats.to_vec();
    if !shared_chat_id_file.trim().is_empty() {
        if let Some(id) = std::fs::read_to_string(expand_path(shared_chat_id_file.trim()))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
        {
            shared_chats.push(id);
        }
    }
    let mut out: Vec<AssistantBot> = Vec::with_capacity(raw.len());
    for r in raw {
        let name = r.name.trim().to_string();
        if !valid_bot_name(&name) {
            bail!("[[telegram.bot]] name {name:?} is not valid: use 1-32 of a-z, 0-9, '_' and '-'");
        }
        if out.iter().any(|b| b.name == name) {
            bail!("[[telegram.bot]] name {name:?} is listed twice; bot names must be unique");
        }
        let mut telegram_chats: Vec<i64> = Vec::new();
        for id in r.telegram_chats {
            if id == 0 {
                bail!("[[telegram.bot]] {name:?}: telegram_chats has 0, which is not a chat id");
            }
            if !telegram_chats.contains(&id) {
                telegram_chats.push(id);
            }
        }
        let mut slack_channels: Vec<String> = Vec::new();
        for c in r.slack_channels {
            let c = normalize_slack_entry(&c)
                .with_context(|| format!("[[telegram.bot]] {name:?}: slack_channels"))?;
            if !slack_channels.contains(&c) {
                slack_channels.push(c);
            }
        }
        for other in &out {
            if let Some(id) = telegram_chats
                .iter()
                .find(|id| other.telegram_chats.contains(id))
            {
                bail!(
                    "[[telegram.bot]] Telegram chat {id} is mapped to both {:?} and {name:?}; a chat belongs to one bot",
                    other.name
                );
            }
            if let Some(c) = slack_channels
                .iter()
                .find(|c| other.slack_channels.contains(c))
            {
                bail!(
                    "[[telegram.bot]] Slack channel {c:?} is mapped to both {:?} and {name:?}; a chat belongs to one bot",
                    other.name
                );
            }
        }
        let token_env = r.token_env.trim().to_string();
        let token_file = r.token_file.trim().to_string();
        let file_id = token_file_id(&token_file);
        if !token_env.is_empty() && token_env == shared_token_env.trim() {
            bail!(
                "[[telegram.bot]] {name:?}: token_env {token_env:?} is the shared [telegram] bot_token_env; leave it empty to use the shared bot"
            );
        }
        if !file_id.is_empty() && file_id == token_file_id(shared_token_file) {
            bail!(
                "[[telegram.bot]] {name:?}: token_file is the shared [telegram] token_file; leave it empty to use the shared bot"
            );
        }
        for other in &out {
            if (!token_env.is_empty() && token_env == other.token_env)
                || (!file_id.is_empty() && file_id == token_file_id(&other.token_file))
            {
                bail!(
                    "[[telegram.bot]] {:?} and {name:?} use the same Telegram token source; each own token belongs to one bot",
                    other.name
                );
            }
        }
        if !token_env.is_empty() || !token_file.is_empty() {
            if let Some(id) = telegram_chats.iter().find(|c| shared_chats.contains(c)) {
                bail!(
                    "[[telegram.bot]] {name:?} has its own Telegram token, but chat {id} is also a shared [telegram] recipient (allowed_chat_ids or chat_id_file); that chat would get the shared bot's alerts from {name:?}. List it in one place"
                );
            }
        }
        let escalation = super::escalation::parse_escalation(&name, r.escalation)?;
        let memory_dir = match r.memory_dir.trim() {
            "" => workspace_of(worktree_root, &name).join("memory"),
            d => expand_path(d),
        };
        out.push(AssistantBot {
            persona_file: match r.persona_file.trim() {
                "" => PathBuf::new(),
                p => expand_path(p),
            },
            memory_dir,
            telegram_chats,
            slack_channels,
            token_env,
            token_file,
            provider: r.provider.trim().to_string(),
            escalation,
            budget: BotBudget {
                turns: r.daily_turns,
                tokens: r.daily_tokens,
                tasks: r.daily_tasks,
            },
            name,
        });
    }
    reject_shared_token_values(&out, shared_token_env, shared_token_file)?;
    Ok(out)
}

/// Two token sources that hold the same secret are one Telegram bot: only
/// one poller can hold its lock, and that poller skips the other's chats,
/// so their updates would be lost. Fail the load when both secrets can be
/// read. The error names the bots, never the secret.
fn reject_shared_token_values(
    bots: &[AssistantBot],
    shared_token_env: &str,
    shared_token_file: &str,
) -> Result<()> {
    let read_file = |p: &str| {
        let p = p.trim();
        if p.is_empty() {
            return None;
        }
        std::fs::read_to_string(expand_path(p))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let shared = std::env::var(shared_token_env.trim())
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| read_file(shared_token_file));
    let mut seen: Vec<(&str, String)> = Vec::new();
    for b in bots.iter().filter(|b| b.has_own_token()) {
        let Some(token) = b.own_token() else {
            continue;
        };
        if shared.as_deref() == Some(token.as_str()) {
            bail!(
                "[[telegram.bot]] {:?}: its own token is the same Telegram bot as the shared [telegram] token; give it a different bot token, or leave token_env and token_file empty to use the shared bot",
                b.name
            );
        }
        if let Some((other, _)) = seen.iter().find(|(_, t)| *t == token) {
            bail!(
                "[[telegram.bot]] {other:?} and {:?} hold the same Telegram token; each own token belongs to one bot",
                b.name
            );
        }
        seen.push((&b.name, token));
    }
    Ok(())
}

/// Parse `[telegram.bot_messages]`. The limits are the loop guard, so neither
/// can be switched off: 0 or a very large number fails the load.
pub(super) fn parse_bot_messages(raw: &super::raw::RawBotMessages) -> Result<BotMessagesConfig> {
    if !(1..=50).contains(&raw.max_hops) {
        bail!(
            "[telegram.bot_messages] max_hops = {} is not valid: use 1 to 50",
            raw.max_hops
        );
    }
    if !(2..=50).contains(&raw.max_messages) {
        bail!(
            "[telegram.bot_messages] max_messages = {} is not valid: use 2 to 50 (a question and its answer are two)",
            raw.max_messages
        );
    }
    Ok(BotMessagesConfig {
        enabled: raw.enabled,
        max_hops: raw.max_hops,
        max_messages: raw.max_messages,
    })
}

/// A bot's provider comes first; `[telegram.assistant] providers` stays the
/// fallback list behind it. Idempotent.
fn apply_bot_provider(ast: &mut TelegramAssistant, provider: &str) {
    let fallback = std::mem::take(&mut ast.providers);
    ast.provider = provider.to_string();
    if !fallback.is_empty() {
        let mut list = vec![provider.to_string()];
        list.extend(fallback.into_iter().filter(|n| n != provider));
        ast.providers = list;
    }
}

/// `C0123` or `C0123/1700000000.000100` (a single thread). Letters and
/// digits for the channel, digits and one `.` for the thread ts.
fn normalize_slack_entry(raw: &str) -> Result<String> {
    let s = raw.trim();
    let (channel, thread) = match s.split_once('/') {
        Some((c, t)) => (c.trim(), Some(t.trim())),
        None => (s, None),
    };
    if channel.is_empty() || !channel.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("{s:?} is not a Slack channel id (C…, D…, G…) or channel/thread_ts");
    }
    match thread {
        None => Ok(channel.to_string()),
        Some(t)
            if !t.is_empty()
                && t.chars().all(|c| c.is_ascii_digit() || c == '.')
                && t.matches('.').count() <= 1 =>
        {
            Ok(format!("{channel}/{t}"))
        }
        Some(_) => bail!("{s:?}: the thread part must be a Slack ts such as 1700000000.000100"),
    }
}

impl Config {
    /// True when at least one `[[telegram.bot]]` is configured.
    pub fn has_bots(&self) -> bool {
        !self.telegram.bots.is_empty()
    }

    /// True when the roster's bots may message each other (#673): two or more
    /// bots, and `[telegram.bot_messages] enabled` not set to false. With no
    /// roster or one bot nothing of it exists.
    pub fn bot_messages_on(&self) -> bool {
        self.telegram.bot_messages.enabled && self.telegram.bots.len() >= 2
    }

    /// The bot named `name` (`None` for [`DEFAULT_BOT`] or an unknown name).
    pub fn bot(&self, name: &str) -> Option<&AssistantBot> {
        if name == DEFAULT_BOT {
            return None;
        }
        self.telegram.bots.iter().find(|b| b.name == name)
    }

    /// The bot that owns Telegram chat `chat`, if any.
    pub fn bot_for_telegram_chat(&self, chat: i64) -> Option<&AssistantBot> {
        self.telegram
            .bots
            .iter()
            .find(|b| b.telegram_chats.contains(&chat))
    }

    /// The bot that owns a Slack channel or thread. A `channel/thread_ts`
    /// entry is more specific than a plain `channel` entry and wins.
    pub fn bot_for_slack(&self, channel: &str, thread: Option<&str>) -> Option<&AssistantBot> {
        if let Some(t) = thread.filter(|t| !t.is_empty()) {
            let entry = format!("{channel}/{t}");
            if let Some(b) = self
                .telegram
                .bots
                .iter()
                .find(|b| b.slack_channels.contains(&entry))
            {
                return Some(b);
            }
        }
        self.telegram
            .bots
            .iter()
            .find(|b| b.slack_channels.iter().any(|c| c == channel))
    }

    /// The bot an assistant session key (`tg<chat>[_t<topic>]` or
    /// `sl_<channel>[_t<ts>]`) belongs to. `None` = the default assistant
    /// (no roster, not an assistant key, or a chat that matches no bot).
    pub fn bot_for_key(&self, key: &str) -> Option<&AssistantBot> {
        if !self.has_bots() {
            return None;
        }
        if let Some(chat) = crate::telegram::chat_from_assistant_key(key) {
            return self.bot_for_telegram_chat(chat);
        }
        let channel = crate::slack::channel_from_assistant_key(key)?;
        let thread = crate::slack::thread_from_assistant_key(key);
        self.bot_for_slack(&channel, thread.as_deref())
    }

    /// The bot name for `key` ([`DEFAULT_BOT`] when none).
    pub fn bot_name_for_key(&self, key: &str) -> String {
        self.bot_for_key(key)
            .map(|b| b.name.clone())
            .unwrap_or_default()
    }

    /// The bot with its own Telegram token that owns `chat`, if any: sends
    /// to that chat go through that bot's token, never the shared one.
    pub fn own_token_bot_for_chat(&self, chat: i64) -> Option<&AssistantBot> {
        self.bot_for_telegram_chat(chat)
            .filter(|b| b.has_own_token())
    }

    /// This config as `bot` sees it: its name, persona, memory folder,
    /// provider and (when it has one) Telegram token, over the shared
    /// assistant settings. Skills, the shared brain, owners and every other
    /// setting stay shared. `None` returns the config unchanged.
    pub fn for_bot(&self, bot: Option<&AssistantBot>) -> Config {
        let mut cfg = self.clone();
        if let Some(bot) = bot {
            cfg.apply_bot(bot);
        }
        cfg
    }

    /// [`Self::for_bot`] for the bot of an assistant session key.
    pub fn for_key(&self, key: &str) -> Config {
        self.for_bot(self.bot_for_key(key))
    }

    /// [`Self::for_key`] on an owned config (no second copy). Unchanged
    /// when `key` belongs to the default assistant.
    pub fn with_bot_for_key(mut self, key: &str) -> Config {
        if let Some(bot) = self.bot_for_key(key).cloned() {
            self.apply_bot(&bot);
        }
        self
    }

    /// [`Self::assistant_order`] as the bot of `key` sees it (its provider
    /// first, then the shared fallback list), without copying the config.
    pub fn assistant_order_for(&self, key: &str) -> Vec<String> {
        match self.bot_for_key(key).filter(|b| !b.provider.is_empty()) {
            Some(bot) => {
                let mut ast = self.telegram.assistant.clone();
                apply_bot_provider(&mut ast, &bot.provider);
                self.order_of(&ast)
            }
            None => self.assistant_order(),
        }
    }

    /// The list the scheduler picks an assistant turn's provider from: the
    /// [`Self::assistant_order_for`] list, or, for a roster bot whose own
    /// `provider` is its only choice (no shared fallback list), that one
    /// provider. So a turn no typed message pinned (watch, suggestions) still
    /// starts on the bot's provider. The default assistant is unchanged.
    pub fn assistant_pick_order(&self, key: &str) -> Vec<String> {
        let order = self.assistant_order_for(key);
        if !order.is_empty() {
            return order;
        }
        match self.bot_for_key(key).filter(|b| !b.provider.is_empty()) {
            Some(bot) => vec![bot.provider.clone()],
            None => order,
        }
    }

    fn apply_bot(&mut self, bot: &AssistantBot) {
        let t = &mut self.telegram;
        t.active_bot = bot.name.clone();
        t.agent.name = bot.name.clone();
        // The inline personality belongs to the default assistant.
        t.agent.personality = String::new();
        t.agent.persona_file = bot.persona_file.clone();
        t.agent.memory.dir = bot.memory_dir.clone();
        if !bot.provider.is_empty() {
            apply_bot_provider(&mut t.assistant, &bot.provider);
        }
        if bot.has_own_token() {
            t.bot_token_env = bot.token_env.clone();
            t.token_file = bot.token_file.clone();
            t.allowed_chat_ids = bot.telegram_chats.clone();
            t.chat_id_file = String::new();
        }
    }

    /// Which bot (by name, [`DEFAULT_BOT`] = the shared token) polls the
    /// Telegram updates of `chat`. A chat of a bot with its own token is
    /// polled only by that bot; every other chat by the shared token.
    pub fn telegram_poller_for_chat(&self, chat: i64) -> &str {
        self.own_token_bot_for_chat(chat)
            .map(|b| b.name.as_str())
            .unwrap_or(DEFAULT_BOT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDERS: &str = "\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n\n[[provider]]\nname = \"grok\"\nkind = \"grok\"\ncli = \"/bin/true\"\n";

    fn load(extra: &str) -> Result<Config> {
        parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\nallowed_chat_ids = [42]\n{extra}\n{PROVIDERS}"
        ))
    }

    const ROSTER: &str = r#"
[telegram.assistant]
enabled = true
providers = ["grok", "claude"]

[[telegram.bot]]
name = "alpha"
persona_file = "/home/user/bots/alpha/SOUL.md"
memory_dir = "/home/user/bots/alpha/memory"
telegram_chats = [101, 101]
slack_channels = ["D0ALPHA01"]

[[telegram.bot]]
name = "beta"
telegram_chats = [202]
slack_channels = ["C0TEAM001/1700000000.000100"]
token_env = "ATR_TELEGRAM_TOKEN_BETA"
provider = "claude"
"#;

    #[test]
    fn daily_budgets_parse_and_default_to_no_limit() {
        let cfg = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\ndaily_turns = 50\ndaily_tokens = 2000000\ndaily_tasks = 5\n\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\n",
        )
        .unwrap();
        assert_eq!(
            cfg.bot("alpha").unwrap().budget,
            BotBudget {
                turns: 50,
                tokens: 2_000_000,
                tasks: 5
            }
        );
        assert!(cfg.bot("beta").unwrap().budget.is_unlimited());
    }

    #[test]
    fn no_roster_changes_nothing() {
        let cfg = load("[telegram.assistant]\nenabled = true\n").unwrap();
        assert!(!cfg.has_bots());
        assert!(cfg.telegram.active_bot.is_empty());
        for key in ["tg42", "tg101", "tg42_t5", "sl_D0ALPHA01", "issue-1"] {
            assert!(cfg.bot_for_key(key).is_none(), "{key}");
            assert_eq!(cfg.bot_name_for_key(key), DEFAULT_BOT);
            assert_eq!(cfg.assistant_order_for(key), cfg.assistant_order());
            let same = cfg.clone().with_bot_for_key(key);
            assert_eq!(
                format!("{:?}", same.telegram),
                format!("{:?}", cfg.telegram)
            );
        }
        assert_eq!(cfg.telegram_poller_for_chat(42), DEFAULT_BOT);
        assert!(cfg.own_token_bot_for_chat(42).is_none());
    }

    #[test]
    fn parses_the_roster() {
        let cfg = load(ROSTER).unwrap();
        assert_eq!(cfg.telegram.bots.len(), 2);
        let alpha = &cfg.telegram.bots[0];
        assert_eq!(alpha.name, "alpha");
        assert_eq!(
            alpha.telegram_chats,
            vec![101],
            "duplicates in one bot fold"
        );
        assert_eq!(
            alpha.memory_dir,
            PathBuf::from("/home/user/bots/alpha/memory")
        );
        assert!(!alpha.has_own_token());
        let beta = &cfg.telegram.bots[1];
        assert_eq!(
            beta.memory_dir,
            PathBuf::from("/home/user/atr/_src/assistant-bots/assistant-beta/memory"),
            "an unset memory folder is the bot's own, never the default assistant's"
        );
        assert!(beta.persona_file.as_os_str().is_empty());
        assert!(beta.has_own_token());
        assert_eq!(beta.provider, "claude");
        assert_eq!(
            beta.workspace(&cfg.worktree_root),
            PathBuf::from("/home/user/atr/_src/assistant-bots/assistant-beta")
        );
    }

    #[test]
    fn a_duplicate_bot_name_fails() {
        let err = load("[[telegram.bot]]\nname = \"alpha\"\n[[telegram.bot]]\nname = \"alpha\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"alpha\" is listed twice"), "{err}");
    }

    #[test]
    fn a_bad_bot_name_fails() {
        for bad in ["", "Alpha", "al pha", "a/b"] {
            let err = load(&format!("[[telegram.bot]]\nname = \"{bad}\"\n"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("is not valid"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_telegram_chat_on_two_bots_fails() {
        let err = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8, 7]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("Telegram chat 7 is mapped to both \"alpha\" and \"beta\""),
            "{err}"
        );
    }

    #[test]
    fn a_slack_channel_on_two_bots_fails() {
        let err = load(
            "[[telegram.bot]]\nname = \"alpha\"\nslack_channels = [\"C0TEAM001\"]\n[[telegram.bot]]\nname = \"beta\"\nslack_channels = [\" C0TEAM001 \"]\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("Slack channel \"C0TEAM001\" is mapped to both \"alpha\" and \"beta\""),
            "{err}"
        );
        let err =
            load("[[telegram.bot]]\nname = \"alpha\"\nslack_channels = [\"C0TEAM001/abc\"]\n")
                .unwrap_err();
        assert!(format!("{err:#}").contains("thread part"), "{err:#}");
    }

    #[test]
    fn a_shared_token_source_fails() {
        let err = load("[[telegram.bot]]\nname = \"alpha\"\ntoken_env = \"ATR_TELEGRAM_TOKEN\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("shared [telegram] bot_token_env"), "{err}");
        let err = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntoken_env = \"T_A\"\n[[telegram.bot]]\nname = \"beta\"\ntoken_env = \"T_A\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("same Telegram token source"), "{err}");
        // The shared env name is kept trimmed: the poller reads the same
        // variable the roster checks compared against.
        let cfg = parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\nbot_token_env = \" ATR_TG_PADDED \"\n{PROVIDERS}"
        ))
        .unwrap();
        assert_eq!(cfg.telegram.bot_token_env, "ATR_TG_PADDED");
    }

    #[test]
    fn chats_resolve_to_exactly_one_bot() {
        let cfg = load(ROSTER).unwrap();
        let name = |key: &str| cfg.bot_name_for_key(key);
        assert_eq!(name("tg101"), "alpha");
        assert_eq!(name("tg101_t9"), "alpha", "a topic is the same chat");
        assert_eq!(name("tg202"), "beta");
        assert_eq!(name("tg42"), DEFAULT_BOT, "no bot: the single assistant");
        assert_eq!(name("sl_D0ALPHA01"), "alpha");
        assert_eq!(name("sl_C0TEAM001_t1700000000-000100"), "beta");
        assert_eq!(
            name("sl_C0TEAM001_t1700000001-000100"),
            DEFAULT_BOT,
            "another thread of that channel is not beta's"
        );
        assert_eq!(name("sl_C0TEAM001"), DEFAULT_BOT);
        assert_eq!(name("issue-7"), DEFAULT_BOT);
        assert_eq!(cfg.bot("beta").map(|b| b.name.as_str()), Some("beta"));
        assert!(cfg.bot(DEFAULT_BOT).is_none());
        // Only beta has its own token: its chat is polled there, the rest on
        // the shared token.
        assert_eq!(cfg.telegram_poller_for_chat(202), "beta");
        assert_eq!(cfg.telegram_poller_for_chat(101), DEFAULT_BOT);
        assert_eq!(cfg.telegram_poller_for_chat(42), DEFAULT_BOT);
    }

    #[test]
    fn a_thread_entry_wins_over_its_channel() {
        let cfg = load(
            "[[telegram.bot]]\nname = \"alpha\"\nslack_channels = [\"C0TEAM001\"]\n[[telegram.bot]]\nname = \"beta\"\nslack_channels = [\"C0TEAM001/1700000000.000100\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.bot_name_for_key("sl_C0TEAM001"), "alpha");
        assert_eq!(
            cfg.bot_name_for_key("sl_C0TEAM001_t1700000000-000100"),
            "beta"
        );
        assert_eq!(
            cfg.bot_name_for_key("sl_C0TEAM001_t1700000009-000100"),
            "alpha"
        );
    }

    #[test]
    fn a_bot_config_has_its_own_persona_memory_and_provider() {
        let cfg = load(ROSTER).unwrap();
        let alpha = cfg.for_key("tg101");
        assert_eq!(alpha.telegram.active_bot, "alpha");
        assert_eq!(alpha.telegram.agent.name, "alpha");
        assert_eq!(
            alpha.telegram.agent.persona_file,
            PathBuf::from("/home/user/bots/alpha/SOUL.md")
        );
        assert_eq!(
            alpha.telegram.agent.memory.dir,
            PathBuf::from("/home/user/bots/alpha/memory")
        );
        // No provider of its own: the assistant default and list.
        assert_eq!(alpha.assistant_order(), vec!["grok", "claude"]);
        assert_eq!(alpha.telegram.bot_token_env, cfg.telegram.bot_token_env);
        // Skills stay one shared folder.
        assert_eq!(alpha.telegram.skills.dir, cfg.telegram.skills.dir);

        let beta = cfg.for_key("tg202");
        assert_eq!(beta.telegram.active_bot, "beta");
        assert_eq!(beta.assistant_order(), vec!["claude", "grok"]);
        assert_eq!(cfg.assistant_order_for("tg202"), vec!["claude", "grok"]);
        assert_eq!(beta.telegram.assistant.provider, "claude");
        assert_eq!(beta.telegram.bot_token_env, "ATR_TELEGRAM_TOKEN_BETA");
        assert_eq!(beta.telegram.allowed_chat_ids, vec![202]);
        // Applying twice is the same as once.
        let twice = beta.clone().with_bot_for_key("tg202");
        assert_eq!(twice.assistant_order(), vec!["claude", "grok"]);

        // A bot provider with no fallback list is a single pin.
        let solo = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [5]\nprovider = \"claude\"\n",
        )
        .unwrap()
        .for_key("tg5");
        assert_eq!(solo.telegram.assistant.provider, "claude");
        assert!(solo.assistant_order().is_empty());
    }

    #[test]
    fn a_bot_provider_that_is_not_configured_is_caught_at_turn_time_like_the_default() {
        // The load keeps working (like `[telegram.assistant] provider`); the
        // turn refuses it with the same message.
        let cfg =
            load("[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [5]\nprovider = \"nope\"\n")
                .unwrap();
        assert_eq!(cfg.for_key("tg5").telegram.assistant.provider, "nope");
    }

    #[test]
    fn the_same_token_file_spelled_twice_fails() {
        let err = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntoken_file = \"/home/user/t\"\n[[telegram.bot]]\nname = \"beta\"\ntoken_file = \"/home/user/./x/../t\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("same Telegram token source"), "{err}");
        let cfg = parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\ntoken_file = \"/home/user/tg-token\"\n[[telegram.bot]]\nname = \"alpha\"\ntoken_file = \"/home/user/./tg-token\"\n{PROVIDERS}"
        ));
        let err = cfg.unwrap_err().to_string();
        assert!(err.contains("shared [telegram] token_file"), "{err}");
    }

    #[test]
    fn two_token_sources_with_the_same_secret_fail() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            p.display().to_string()
        };
        let shared = file("shared", "111:same\n");
        let copy = file("copy", "111:same");
        let other = file("other", "222:own\n");
        let other_copy = file("other-copy", " 222:own ");
        // A bot's own token that is the shared bot under another file.
        let err = parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\nbot_token_env = \"ATR_TEST_UNSET_TOKEN_673\"\ntoken_file = \"{shared}\"\n[[telegram.bot]]\nname = \"alpha\"\ntoken_file = \"{copy}\"\n{PROVIDERS}"
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("same Telegram bot as the shared"), "{err}");
        assert!(!err.contains("111:same"), "never the secret: {err}");
        // Two bots holding one token under different files.
        let err = parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\nbot_token_env = \"ATR_TEST_UNSET_TOKEN_673\"\ntoken_file = \"{shared}\"\n[[telegram.bot]]\nname = \"alpha\"\ntoken_file = \"{other}\"\n[[telegram.bot]]\nname = \"beta\"\ntoken_file = \"{other_copy}\"\n{PROVIDERS}"
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("\"alpha\" and \"beta\" hold the same"),
            "{err}"
        );
        assert!(!err.contains("222:own"), "never the secret: {err}");
        // Different secrets load.
        parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\nbot_token_env = \"ATR_TEST_UNSET_TOKEN_673\"\ntoken_file = \"{shared}\"\n[[telegram.bot]]\nname = \"alpha\"\ntoken_file = \"{other}\"\n{PROVIDERS}"
        ))
        .unwrap();
    }

    #[test]
    fn no_bot_name_lands_on_another_src_folder() {
        let cfg = load("[[telegram.bot]]\nname = \"brain\"\n").unwrap();
        let brain = &cfg.telegram.bots[0];
        assert_ne!(
            brain.workspace(&cfg.worktree_root),
            cfg.telegram.agent.shared_brain.dir
        );
        assert!(!brain
            .memory_dir
            .starts_with(&cfg.telegram.agent.shared_brain.dir));
    }

    #[test]
    fn a_bot_with_only_its_own_provider_is_picked_on_it() {
        let cfg = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [5]\nprovider = \"claude\"\n",
        )
        .unwrap();
        assert_eq!(cfg.assistant_pick_order("tg5"), vec!["claude"]);
        // The default assistant keeps its own order.
        assert_eq!(cfg.assistant_pick_order("tg42"), cfg.assistant_order());
        let listed = load(ROSTER).unwrap();
        assert_eq!(listed.assistant_pick_order("tg202"), vec!["claude", "grok"]);
        assert_eq!(listed.assistant_pick_order("tg101"), vec!["grok", "claude"]);
    }

    #[test]
    fn an_own_token_chat_in_allowed_chat_ids_fails() {
        let err = load(
            "[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [42]\ntoken_env = \"T_BETA\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("chat 42 is also a shared [telegram] recipient"),
            "{err}"
        );
        // A bot on the shared token may list an allowed chat: it answers it.
        assert!(load("[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [42]\n").is_ok());
    }

    #[test]
    fn a_bot_workspace_is_never_named_like_the_default_one() {
        let cfg = load("[[telegram.bot]]\nname = \"assistant\"\n").unwrap();
        let ws = cfg.telegram.bots[0].workspace(&cfg.worktree_root);
        assert_ne!(ws.file_name().unwrap(), "assistant");
        assert_ne!(ws, cfg.worktree_root.join("_src").join("assistant"));
    }

    #[test]
    fn an_own_token_chat_in_the_chat_id_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("chat_id");
        std::fs::write(&file, "77\n").unwrap();
        let err = parse_config_toml(&format!(
            "[telegram]\nchat_id_file = \"{}\"\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [77]\ntoken_env = \"T_BETA\"\n{PROVIDERS}",
            file.display()
        ))
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("chat 77 is also a shared [telegram] recipient"),
            "{err}"
        );
    }

    /// Part 4: messages between bots need two bots, and the loop limits
    /// cannot be switched off.
    #[test]
    fn bot_messages_need_two_bots_and_keep_their_limits() {
        const ONE: &str = "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\n";
        const TWO: &str = "[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\n";
        assert!(!load("").unwrap().bot_messages_on());
        assert!(!load(ONE).unwrap().bot_messages_on());
        let cfg = load(&format!("{ONE}{TWO}")).unwrap();
        assert!(cfg.bot_messages_on());
        assert_eq!(cfg.telegram.bot_messages, BotMessagesConfig::default());
        let with = |t: &str| load(&format!("[telegram.bot_messages]\n{t}\n{ONE}{TWO}"));
        assert!(!with("enabled = false").unwrap().bot_messages_on());
        let cfg = with("max_hops = 2\nmax_messages = 3").unwrap();
        assert!(cfg.bot_messages_on());
        assert_eq!(cfg.telegram.bot_messages.max_hops, 2);
        assert_eq!(cfg.telegram.bot_messages.max_messages, 3);
        for bad in [
            "max_hops = 0",
            "max_messages = 0",
            "max_messages = 1",
            "max_hops = 51",
        ] {
            let e = format!("{:#}", with(bad).unwrap_err());
            assert!(e.contains("[telegram.bot_messages]"), "{bad}: {e}");
        }
    }
}

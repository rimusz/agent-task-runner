//! One table of chat commands (Telegram and Slack). The Telegram `/` menu
//! (`setMyCommands`), the `/help` text, the command list in
//! `docs/USAGE.md` and Slack's plain-word commands are all generated from
//! [`TABLE`], so they cannot drift (tests compare them).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Watch,
    Work,
    Control,
    Chat,
    /// Only with `[telegram.agent] enabled = true`.
    Agent,
    /// Only with `[telegram.items] enabled = true`.
    Items,
    /// Only with `[telegram.automations] enabled = true`.
    Automations,
    /// Only with `[telegram.skills] enabled = true`.
    Skills,
    /// Only with `[telegram.suggestions] enabled = true`.
    Suggestions,
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
            Group::Watch => "Watch",
            Group::Work => "Work",
            Group::Control => "Control",
            Group::Chat => "Chat",
            Group::Agent => "Agent (with [telegram.agent] on)",
            Group::Items => "Items (with [telegram.items] on)",
            Group::Automations => "Automations (with [telegram.automations] on)",
            Group::Skills => "Skills (with [telegram.skills] on)",
            Group::Suggestions => "Suggestions (with [telegram.suggestions] on)",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Cmd {
    /// Without the slash.
    pub name: &'static str,
    /// Other names that run the same command.
    pub aliases: &'static [&'static str],
    /// Argument hint for /help and the docs.
    pub args: &'static str,
    /// One line, at most 38 characters (fits the Telegram menu).
    pub desc: &'static str,
    pub group: Group,
}

const fn c(
    name: &'static str,
    aliases: &'static [&'static str],
    args: &'static str,
    desc: &'static str,
    group: Group,
) -> Cmd {
    Cmd {
        name,
        aliases,
        args,
        desc,
        group,
    }
}

use Group::*;

pub const TABLE: &[Cmd] = &[
    c("dashboard", &["ui"], "", "Dashboard link", Watch),
    c(
        "status",
        &[],
        "[done|failed|running|waiting|idle|all]",
        "Last 24 hours & live tasks",
        Watch,
    ),
    c("tasks", &[], "", "Tasks: 24 hours, 7 days, 30 days", Watch),
    c("task", &[], "<id>", "Inspect a task", Watch),
    c("diff", &[], "<id>", "View a task's diff", Watch),
    c(
        "usage",
        &[],
        "[24h|7d|30d|from to] [repo]",
        "Spend, cache & plan quotas",
        Watch,
    ),
    c("doctor", &[], "", "Health checks (problems only)", Watch),
    c("tokens", &[], "", "GitHub token health", Watch),
    c(
        "diag",
        &[],
        "<command>",
        "Read-only atr command output",
        Watch,
    ),
    c(
        "hosts",
        &["hub", "swarm"],
        "",
        "Workers, hub queue & host load",
        Watch,
    ),
    c(
        "watch",
        &[],
        "[on|off|status]",
        "Task supervision by the assistant",
        Watch,
    ),
    c(
        "add",
        &[],
        "[repo|host] [flags] <prompt>",
        "Queue a task (Confirm)",
        Work,
    ),
    c(
        "code",
        &[],
        "<repo> [--pr] <prompt>",
        "Code on a repo (diff & PR)",
        Work,
    ),
    c(
        "test",
        &[],
        "<repo> #<n>|<prompt>",
        "Run or trigger a proof",
        Work,
    ),
    c(
        "steer",
        &[],
        "<id> <message>",
        "Message a running task",
        Work,
    ),
    c(
        "cancel",
        &[],
        "<id> [force]",
        "Cancel a task (Confirm)",
        Work,
    ),
    c("retry", &[], "<id>", "Retry a task (Confirm)", Work),
    c(
        "approve",
        &[],
        "<id>",
        "Keep test edits, re-run (Confirm)",
        Work,
    ),
    c("pr", &[], "<id>", "Open a PR for a task (Confirm)", Work),
    c("pause", &[], "", "Pause intake (Confirm)", Control),
    c("resume", &[], "", "Resume intake (Confirm)", Control),
    c(
        "providers",
        &[],
        "[enable|disable|move|model …]",
        "Config providers, order & defaults",
        Control,
    ),
    c(
        "enable",
        &[],
        "<provider>",
        "Enable a provider until restart",
        Control,
    ),
    c(
        "disable",
        &[],
        "<provider>",
        "Disable a provider until restart",
        Control,
    ),
    c("repos", &[], "", "Watched repos", Control),
    c(
        "config",
        &[],
        "get|set <key> [value]",
        "Read or change config",
        Control,
    ),
    c(
        "drain",
        &[],
        "<worker> [--cancel]",
        "Hold a hub worker (instant)",
        Control,
    ),
    c(
        "undrain",
        &[],
        "<worker>",
        "Release a hub worker (instant)",
        Control,
    ),
    c(
        "worker",
        &[],
        "add|drain|undrain|remove …",
        "Edit hub workers in config",
        Control,
    ),
    c("shadow", &[], "", "Shadow mode summary", Control),
    c("new", &[], "", "Start a fresh chat session", Chat),
    c(
        "model",
        &["chat_model"],
        "[provider [model]|reset]",
        "This chat's provider & model",
        Chat,
    ),
    c(
        "task_model",
        &[],
        "[provider [model]|reset]",
        "Default provider/model for new tasks",
        Chat,
    ),
    c(
        "assistant",
        &[],
        "[provider|auto]",
        "Chat provider only (see /model)",
        Chat,
    ),
    c("help", &["start"], "", "Full command guide", Chat),
    c("whoami", &[], "", "Agent name, providers, memory", Agent),
    c("memory", &[], "", "Remembered facts", Agent),
    c("remember", &[], "<fact>", "Remember a fact", Agent),
    c("forget", &[], "<n>", "Forget fact n (Confirm)", Agent),
    c("note", &[], "<topic> <text>", "Note on a topic", Agent),
    c(
        "soul",
        &[],
        "[add <line>|set <text>]",
        "Show or change the persona",
        Agent,
    ),
    c(
        "brain",
        &[],
        "[pull|note <file.md> <text>]",
        "Shared brain",
        Agent,
    ),
    c(
        "label",
        &[],
        "<repo> <issue> <label>",
        "Hub intake label (Confirm)",
        Agent,
    ),
    c("items", &[], "[all]", "What the assistant took on", Items),
    c(
        "item",
        &[],
        "<n> [note <text>]|new <title>",
        "Show, note or add an item",
        Items,
    ),
    c("done", &[], "<n>", "Mark an item done", Items),
    c(
        "needs_you",
        &[],
        "<n> [question [| option …]]",
        "Mark an item as needing you",
        Items,
    ),
    c(
        "remind",
        &[],
        "<when> <text>",
        "Remind me at a time",
        Automations,
    ),
    c(
        "every",
        &[],
        "<day 09:00|weekday 09:00|monday 10:00|2h> <text>",
        "Repeat a reminder",
        Automations,
    ),
    c(
        "when",
        &[],
        "task <key>|pr <ref> [note]",
        "Tell me when a task or PR ends",
        Automations,
    ),
    c(
        "automations",
        &[],
        "[all]",
        "Reminders and automations",
        Automations,
    ),
    c(
        "automation",
        &[],
        "<n> [cancel]",
        "Show or cancel an automation",
        Automations,
    ),
    c("skills", &[], "", "The assistant's local skills", Skills),
    c("skill", &[], "<name>", "Show one local skill", Skills),
    c(
        "suggestions",
        &[],
        "[on|off|now|status]",
        "Read-only next-step suggestions",
        Suggestions,
    ),
];

/// Which optional command groups are shown (menu and `/help`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shown {
    pub agent: bool,
    pub items: bool,
    pub automations: bool,
    pub skills: bool,
    pub suggestions: bool,
}

impl Shown {
    pub fn of(cfg: &crate::config::TelegramConfig) -> Self {
        Shown {
            agent: cfg.agent.enabled,
            items: cfg.items.enabled,
            automations: cfg.automations.enabled,
            skills: cfg.skills.enabled,
            suggestions: cfg.suggestions.enabled,
        }
    }

    pub fn has(self, g: Group) -> bool {
        match g {
            Agent => self.agent,
            Items => self.items,
            Automations => self.automations,
            Skills => self.skills,
            Suggestions => self.suggestions,
            _ => true,
        }
    }
}

/// The command a name or alias runs (without the slash), or `None`.
/// `needs-you` is `needs_you` (a Telegram command name has no hyphen); no
/// other hyphen is read as an underscore.
pub fn lookup(word: &str) -> Option<&'static Cmd> {
    let mut w = word.trim_start_matches('/').to_ascii_lowercase();
    if w == "needs-you" {
        w = "needs_you".into();
    }
    TABLE
        .iter()
        .find(|c| c.name == w || c.aliases.contains(&w.as_str()))
}

/// Closest visible command name for an unknown `/command`, or `None` when
/// nothing in [`TABLE`] is close enough. Only considers groups enabled in
/// `shown`.
pub fn suggest(word: &str, shown: Shown) -> Option<&'static str> {
    let raw = word.trim().trim_start_matches('/').to_ascii_lowercase();
    if raw.len() < 3 || raw.len() > 32 {
        return None;
    }
    let norm = raw.replace('-', "_");
    // Exact hyphen-to-underscore match (e.g. `/task-model` -> `task_model`).
    for c in TABLE.iter().filter(|c| shown.has(c.group)) {
        if c.name == norm || c.aliases.contains(&norm.as_str()) {
            return Some(c.name);
        }
    }
    let max_dist = if norm.chars().count() <= 4 { 1 } else { 2 };
    let mut best: Option<(usize, &'static str)> = None;
    for c in TABLE.iter().filter(|c| shown.has(c.group)) {
        for cand in std::iter::once(c.name).chain(c.aliases.iter().copied()) {
            let d = damerau_levenshtein(&norm, cand);
            if d <= max_dist && best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, c.name));
            }
        }
    }
    if let Some((_, name)) = best {
        return Some(name);
    }
    // Unambiguous prefix fallback for 4+ char abbreviations (e.g. `/dash`).
    if norm.chars().count() >= 4 {
        let mut hits: Vec<&'static str> = TABLE
            .iter()
            .filter(|c| shown.has(c.group))
            .filter(|c| c.name.starts_with(&norm) || c.aliases.iter().any(|a| a.starts_with(&norm)))
            .map(|c| c.name)
            .collect();
        hits.dedup();
        if hits.len() == 1 {
            return Some(hits[0]);
        }
    }
    None
}

fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (n, m) = (a.len(), b.len());
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate().take(n + 1) {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate().take(m + 1) {
        *cell = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut val = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                val = val.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = val;
        }
    }
    dp[n][m]
}

/// `setMyCommands` entries: every command, the agent and items ones only
/// when that feature is on.
pub fn menu(shown: Shown) -> Vec<(&'static str, &'static str)> {
    TABLE
        .iter()
        .filter(|c| shown.has(c.group))
        .map(|c| (c.name, c.desc))
        .collect()
}

fn usage_line(c: &Cmd) -> String {
    let mut s = format!("/{}", c.name);
    if !c.args.is_empty() {
        s.push(' ');
        s.push_str(c.args);
    }
    s
}

fn alias_note(c: &Cmd) -> String {
    if c.aliases.is_empty() {
        String::new()
    } else {
        let a: Vec<String> = c.aliases.iter().map(|a| format!("/{a}")).collect();
        format!(" (also {})", a.join(", "))
    }
}

const GROUPS: [Group; 9] = [
    Watch,
    Work,
    Control,
    Chat,
    Agent,
    Items,
    Automations,
    Skills,
    Suggestions,
];

/// `/help` text (plain, HTML-escaped by the caller).
pub fn help_text(shown: Shown) -> String {
    let mut out = String::from("atr · all commands\n");
    for g in GROUPS {
        if !shown.has(g) {
            continue;
        }
        out.push('\n');
        out.push_str(g.title());
        out.push('\n');
        for c in TABLE.iter().filter(|c| c.group == g) {
            out.push_str(&format!(
                "• {} — {}{}\n",
                usage_line(c),
                c.desc,
                alias_note(c)
            ));
        }
    }
    out.push_str(
        "\nPlain text or @provider talks to the assistant; reply to a task card to steer. \
Queued tasks and changes need Confirm. In Slack the same commands work as /atr <command>, \
as /<command> in a DM, and (with [slack] word_commands on) as a plain word (\"dashboard\").",
    );
    out
}

/// The command list in `docs/USAGE.md` (between the marker lines).
pub fn docs_markdown() -> String {
    let mut out = String::from("| Command | What it does | Group |\n|---|---|---|\n");
    for c in TABLE {
        let aliases = if c.aliases.is_empty() {
            String::new()
        } else {
            let a: Vec<String> = c.aliases.iter().map(|a| format!("`/{a}`")).collect();
            format!(" (also {})", a.join(", "))
        };
        out.push_str(&format!(
            "| `{}`{aliases} | {} | {} |\n",
            usage_line(c).replace('|', "\\|"),
            c.desc,
            c.group.title()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_menu_safe() {
        let mut seen = std::collections::HashSet::new();
        for c in TABLE {
            for n in std::iter::once(&c.name).chain(c.aliases.iter()) {
                assert!(seen.insert(*n), "duplicate command {n}");
                assert!(
                    n.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'),
                    "{n}"
                );
            }
            assert!(c.desc.chars().count() <= 38, "{}", c.desc);
            assert!(!c.desc.is_empty());
        }
        assert!(TABLE.len() <= 100, "Telegram allows 100 menu commands");
    }

    #[test]
    fn lookup_finds_names_and_aliases() {
        assert_eq!(lookup("dashboard").unwrap().name, "dashboard");
        assert_eq!(lookup("/ui").unwrap().name, "dashboard");
        assert_eq!(lookup("Dashboard").unwrap().name, "dashboard");
        assert_eq!(lookup("swarm").unwrap().name, "hosts");
        assert_eq!(lookup("/needs-you").unwrap().name, "needs_you");
        assert_eq!(lookup("needs_you").unwrap().name, "needs_you");
        assert!(
            lookup("task-model").is_none(),
            "only needs-you takes a hyphen"
        );
        assert_eq!(lookup("/chat_model").unwrap().name, "model");
        assert!(lookup("sh").is_none());
    }

    #[test]
    fn suggest_finds_closest_visible_command() {
        let base = Shown::default();
        assert_eq!(suggest("/statu", base), Some("status"));
        assert_eq!(suggest("/stauts", base), Some("status"));
        assert_eq!(suggest("/task-model", base), Some("task_model"));
        assert_eq!(suggest("/taskmodel", base), Some("task_model"));
        assert_eq!(suggest("/rety", base), Some("retry"));
        assert_eq!(suggest("/cancle", base), Some("cancel"));
        assert_eq!(suggest("/hlep", base), Some("help"));
        assert_eq!(suggest("/dash", base), Some("dashboard"));
        assert_eq!(suggest("/typo", base), None);
        assert_eq!(suggest("/x", base), None);
        assert_eq!(suggest("/completelywrongcommand", base), None);
        // Optional groups are only suggested when enabled.
        assert_eq!(suggest("/remnd", base), None);
        assert_eq!(
            suggest(
                "/remnd",
                Shown {
                    automations: true,
                    ..base
                }
            ),
            Some("remind")
        );
    }

    #[test]
    fn help_lists_every_command() {
        let off = help_text(Shown::default());
        let on = help_text(Shown {
            agent: true,
            items: true,
            automations: true,
            skills: true,
            suggestions: true,
        });
        for c in TABLE {
            assert!(on.contains(&format!("/{}", c.name)), "{}", c.name);
            assert_eq!(
                off.contains(&format!("• /{} ", c.name))
                    || off.contains(&format!("• /{} —", c.name)),
                !matches!(c.group, Agent | Items | Automations | Skills | Suggestions),
                "{}",
                c.name
            );
        }
        let items_only = help_text(Shown {
            items: true,
            ..Shown::default()
        });
        assert!(items_only.contains("• /done <n>"), "{items_only}");
        assert!(!items_only.contains("• /remind"), "{items_only}");
        let reminders = help_text(Shown {
            automations: true,
            ..Shown::default()
        });
        assert!(reminders.contains("• /remind <when> <text>"), "{reminders}");
        assert!(!items_only.contains("• /whoami"), "{items_only}");
        assert_eq!(
            menu(Shown::default())
                .iter()
                .filter(|(n, _)| *n == "items")
                .count(),
            0
        );
        assert_eq!(
            menu(Shown {
                items: true,
                ..Shown::default()
            })
            .iter()
            .filter(|(n, _)| *n == "items")
            .count(),
            1
        );
        assert!(
            on.contains("/dashboard — Dashboard link (also /ui)"),
            "{on}"
        );
    }
}

#[cfg(test)]
mod docs_tests {
    /// docs/USAGE.md carries the generated table between these markers.
    const START: &str =
        "<!-- chat-commands:start (generated from src/telegram/command_table.rs) -->\n";
    const END: &str = "<!-- chat-commands:end -->";

    #[test]
    fn usage_doc_lists_the_command_table() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/USAGE.md");
        let doc = std::fs::read_to_string(path).unwrap();
        let start = doc
            .find(START)
            .expect("chat-commands start marker in docs/USAGE.md")
            + START.len();
        let end = doc[start..].find(END).expect("end marker") + start;
        let want = super::docs_markdown();
        assert_eq!(
            &doc[start..end],
            want,
            "docs/USAGE.md is out of date; put this between the markers:\n{want}"
        );
    }
}

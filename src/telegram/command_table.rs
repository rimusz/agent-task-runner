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
}

impl Group {
    pub fn title(self) -> &'static str {
        match self {
            Group::Watch => "Watch",
            Group::Work => "Work",
            Group::Control => "Control",
            Group::Chat => "Chat",
            Group::Agent => "Agent (with [telegram.agent] on)",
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
    c("workers", &[], "", "Hub workers", Watch),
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
        "Providers & their order",
        Control,
    ),
    c(
        "enable",
        &[],
        "<provider>",
        "Turn a provider on (temporary)",
        Control,
    ),
    c(
        "disable",
        &[],
        "<provider>",
        "Turn a provider off (temporary)",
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
        "Hold a hub worker (hub)",
        Control,
    ),
    c(
        "undrain",
        &[],
        "<worker>",
        "Release a hub worker (hub)",
        Control,
    ),
    c(
        "worker",
        &[],
        "add|drain|undrain|remove …",
        "Change a hub worker",
        Control,
    ),
    c("shadow", &[], "", "Shadow mode summary", Control),
    c("new", &[], "", "Start a fresh chat session", Chat),
    c(
        "model",
        &[],
        "[provider [model]|reset]",
        "Chat provider & model",
        Chat,
    ),
    c(
        "task_model",
        &[],
        "[provider [model]|reset]",
        "Provider & model for new tasks",
        Chat,
    ),
    c(
        "assistant",
        &[],
        "[provider|auto]",
        "Switch chat provider",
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
];

/// The command a name or alias runs (without the slash), or `None`.
pub fn lookup(word: &str) -> Option<&'static Cmd> {
    let w = word.trim_start_matches('/').to_ascii_lowercase();
    TABLE
        .iter()
        .find(|c| c.name == w || c.aliases.contains(&w.as_str()))
}

/// `setMyCommands` entries: every command, the agent ones only when the
/// agent is on.
pub fn menu(agent_on: bool) -> Vec<(&'static str, &'static str)> {
    TABLE
        .iter()
        .filter(|c| agent_on || c.group != Agent)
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

const GROUPS: [Group; 5] = [Watch, Work, Control, Chat, Agent];

/// `/help` text (plain, HTML-escaped by the caller).
pub fn help_text(agent_on: bool) -> String {
    let mut out = String::from("atr · all commands\n");
    for g in GROUPS {
        if g == Agent && !agent_on {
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
        assert!(lookup("sh").is_none());
    }

    #[test]
    fn help_lists_every_command() {
        let off = help_text(false);
        let on = help_text(true);
        for c in TABLE {
            assert!(on.contains(&format!("/{}", c.name)), "{}", c.name);
            assert_eq!(
                off.contains(&format!("• /{} ", c.name))
                    || off.contains(&format!("• /{} —", c.name)),
                c.group != Agent,
                "{}",
                c.name
            );
        }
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

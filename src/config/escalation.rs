//! Per-bot escalation rules (#676, companion to the assistant roster #673):
//! `escalation = { start_task = "allow", open_pr = "approve", push = "deny" }`
//! on a `[[telegram.bot]]` entry says what that bot may do on its own, what
//! needs the owner's approval and what it must never do.
//!
//! The rules are checked where a bot's proposed `ATR:` command is handled
//! (`telegram::escalation`), the same path that builds today's Confirm cards;
//! there is no second queue. A class with no rule, and a bot with no rules,
//! keep today's behaviour exactly.

use super::*;
use std::collections::BTreeMap;

/// A kind of action a bot can propose. Read-only commands (`/status`,
/// `/tasks`, `/diag` …) have no class and are always allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ActionClass {
    /// Start or restart work: `/add`, `/code`, `/test`, `/retry`, `/steer`
    /// (a follow-up restarts a finished task), and `/label` (an intake label
    /// on a hub issue starts a task).
    StartTask,
    /// Push a task branch and open a pull request: `/pr`.
    OpenPr,
    /// Commit and push to a shared repo: `/brain note`.
    Push,
    /// Cancel a task: `/cancel`.
    Cancel,
    /// Change how atr runs: `/config` edits and `/config pull`, `/providers`
    /// edits, `/assistant <provider>`, `/enable`, `/disable`, `/pause`,
    /// `/resume`, `/drain`, `/undrain`.
    Settings,
}

impl ActionClass {
    pub const ALL: [ActionClass; 5] = [
        ActionClass::StartTask,
        ActionClass::OpenPr,
        ActionClass::Push,
        ActionClass::Cancel,
        ActionClass::Settings,
    ];

    /// The config name (`start_task`, `open_pr` …).
    pub fn name(self) -> &'static str {
        match self {
            ActionClass::StartTask => "start_task",
            ActionClass::OpenPr => "open_pr",
            ActionClass::Push => "push",
            ActionClass::Cancel => "cancel",
            ActionClass::Settings => "settings",
        }
    }

    /// A short phrase for chat text ("start a task").
    pub fn phrase(self) -> &'static str {
        match self {
            ActionClass::StartTask => "start a task",
            ActionClass::OpenPr => "open a pull request",
            ActionClass::Push => "push to a shared repo",
            ActionClass::Cancel => "cancel a task",
            ActionClass::Settings => "change atr settings",
        }
    }

    pub fn from_name(name: &str) -> Option<ActionClass> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }

    /// The class of a chat command (`/code repo fix it`), `None` for a
    /// read-only command or one no rule covers.
    pub fn of_command(cmd: &str) -> Option<ActionClass> {
        let mut words = cmd.split_whitespace();
        let name = words.next().unwrap_or("");
        // `/cmd@botname` in a group.
        let name = name.split('@').next().unwrap_or(name);
        let sub = words.next().unwrap_or("");
        match name {
            "/add" | "/code" | "/test" | "/retry" | "/steer" | "/label" => {
                Some(ActionClass::StartTask)
            }
            "/pr" => Some(ActionClass::OpenPr),
            "/brain" if sub == "note" => Some(ActionClass::Push),
            "/cancel" => Some(ActionClass::Cancel),
            // `get`, `shared` and `lists` only show.
            "/config" if !matches!(sub, "" | "get" | "shared" | "lists") => {
                Some(ActionClass::Settings)
            }
            "/providers" | "/assistant" if !sub.is_empty() => Some(ActionClass::Settings),
            "/enable" | "/disable" | "/pause" | "/resume" | "/drain" | "/undrain" => {
                Some(ActionClass::Settings)
            }
            _ => None,
        }
    }
}

/// What a rule says about a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The bot may do it without asking: atr applies it at once.
    Allow,
    /// The owner confirms first (a Confirm card in the bot's chat).
    Approve,
    /// Never: atr refuses with a reason the bot can relay.
    Deny,
}

impl Decision {
    pub fn name(self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::Approve => "approve",
            Decision::Deny => "deny",
        }
    }

    fn parse(raw: &str) -> Option<Decision> {
        match raw.trim() {
            "allow" => Some(Decision::Allow),
            "approve" => Some(Decision::Approve),
            "deny" => Some(Decision::Deny),
            _ => None,
        }
    }
}

/// One bot's rules. Empty = no rules (today's behaviour).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Escalation {
    rules: BTreeMap<ActionClass, Decision>,
}

impl Escalation {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// The rule for `class`; `None` = no rule (today's behaviour).
    pub fn decision(&self, class: ActionClass) -> Option<Decision> {
        self.rules.get(&class).copied()
    }

    /// `(class, decision)` in a stable order, for `/whoami` and docs.
    pub fn rules(&self) -> impl Iterator<Item = (ActionClass, Decision)> + '_ {
        self.rules.iter().map(|(c, d)| (*c, *d))
    }
}

fn class_names() -> String {
    ActionClass::ALL
        .iter()
        .map(|c| c.name())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Parse a bot's `escalation` table. An unknown class or decision fails the
/// load and names the bot, the key and the accepted values.
pub(super) fn parse_escalation(bot: &str, raw: BTreeMap<String, String>) -> Result<Escalation> {
    let mut rules = BTreeMap::new();
    for (key, value) in raw {
        let Some(class) = ActionClass::from_name(key.trim()) else {
            bail!(
                "[[telegram.bot]] {bot:?}: escalation has unknown action {key:?}; use one of {}",
                class_names()
            );
        };
        let Some(decision) = Decision::parse(&value) else {
            bail!(
                "[[telegram.bot]] {bot:?}: escalation.{key} = {value:?} is not valid; use \"allow\", \"approve\" or \"deny\""
            );
        };
        rules.insert(class, decision);
    }
    Ok(Escalation { rules })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parses_each_class_and_decision() {
        let e = parse_escalation(
            "alpha",
            map(&[
                ("start_task", "allow"),
                ("open_pr", "approve"),
                ("push", "deny"),
                ("cancel", "allow"),
                ("settings", "deny"),
            ]),
        )
        .unwrap();
        assert_eq!(e.decision(ActionClass::StartTask), Some(Decision::Allow));
        assert_eq!(e.decision(ActionClass::OpenPr), Some(Decision::Approve));
        assert_eq!(e.decision(ActionClass::Push), Some(Decision::Deny));
        assert_eq!(e.decision(ActionClass::Cancel), Some(Decision::Allow));
        assert_eq!(e.decision(ActionClass::Settings), Some(Decision::Deny));
    }

    #[test]
    fn empty_table_has_no_rules() {
        let e = parse_escalation("alpha", BTreeMap::new()).unwrap();
        assert!(e.is_empty());
        for c in ActionClass::ALL {
            assert_eq!(e.decision(c), None);
        }
    }

    #[test]
    fn unknown_class_names_the_bot_and_the_choices() {
        let err = parse_escalation("alpha", map(&[("merge", "deny")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"alpha\""), "{err}");
        assert!(err.contains("\"merge\""), "{err}");
        assert!(
            err.contains("start_task, open_pr, push, cancel, settings"),
            "{err}"
        );
    }

    #[test]
    fn unknown_decision_is_an_error() {
        let err = parse_escalation("beta", map(&[("push", "ask")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"beta\""), "{err}");
        assert!(err.contains("escalation.push"), "{err}");
        assert!(err.contains("\"allow\", \"approve\" or \"deny\""), "{err}");
    }

    #[test]
    fn commands_map_to_classes() {
        use ActionClass::*;
        for (cmd, want) in [
            ("/add fix the build", Some(StartTask)),
            ("/code example/app-repo fix login", Some(StartTask)),
            ("/test example/app-repo #3", Some(StartTask)),
            ("/retry demo-1", Some(StartTask)),
            ("/label example/app-repo 4 atr", Some(StartTask)),
            ("/pr demo-1", Some(OpenPr)),
            ("/brain note rules.md be kind", Some(Push)),
            ("/brain", None),
            ("/brain pull", None),
            ("/cancel demo-1", Some(Cancel)),
            ("/config set listen 127.0.0.1:9", Some(Settings)),
            ("/config get listen", None),
            ("/config", None),
            ("/providers", None),
            ("/providers enable kimi", Some(Settings)),
            ("/pause", Some(Settings)),
            ("/resume", Some(Settings)),
            ("/enable kimi", Some(Settings)),
            ("/disable kimi", Some(Settings)),
            ("/drain host-a", Some(Settings)),
            ("/undrain host-a", Some(Settings)),
            ("/status", None),
            ("/tasks", None),
            ("/diag status", None),
            ("/steer demo-1 also do x", Some(StartTask)),
            ("/config pull", Some(Settings)),
            ("/config shared", None),
            ("/config lists", None),
            ("/assistant", None),
            ("/assistant claude", Some(Settings)),
            ("/assistant auto", Some(Settings)),
            ("/code@alpha_bot example/app-repo x", Some(StartTask)),
        ] {
            assert_eq!(ActionClass::of_command(cmd), want, "{cmd}");
        }
    }
}

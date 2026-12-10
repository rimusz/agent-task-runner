//! Who a `needs_attention` task goes to.
//!
//! A task that ends in `needs_attention` goes back to the repo's owner (a
//! Tincan agent, `[[repo]] owner`), not to a person. Only the classes listed
//! in `[notify] human_classes` (empty by default) address a person.

use crate::config::Config;

/// Where one needs-attention task goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Back to this agent, which can retry, cancel or discard it.
    Owner(String),
    /// A class that needs a person (or no owner is configured, the old path).
    Human,
}

/// `Spend`, `gated merge`, `gated-merge` -> `spend`, `gated_merge`.
pub fn norm_class(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == ' ' || c == '-' { '_' } else { c })
        .collect()
}

/// The built-in class of a reason, for the `human_classes` list and the
/// words of the notice. Never empty.
pub fn class_of(why: &str) -> &'static str {
    let w = why.to_ascii_lowercase();
    if w.contains("tests_modified") || w.contains("existing tests") || w.contains("tests edited") {
        "tests_modified"
    } else if w.contains("verify failed") || w.contains("verify_failed") {
        "verify_failed"
    } else if w.contains("(review)") || w.contains("review round") {
        "review_limit"
    } else if w.contains("check-only") {
        "check_only_modified"
    } else if w.starts_with("no-op") || w.contains("no changes") {
        "no_op"
    } else if w.contains("wall-clock cap") {
        "cap_exhausted"
    } else if w.contains("unpushed") || w.contains("nothing delivered") {
        "nothing_delivered"
    } else if w.contains("needs input") || w.contains("needs_input") {
        "needs_input"
    } else {
        "other"
    }
}

/// True when `why` is in a class `[notify] human_classes` names. A name
/// matches the built-in class, or a word of the reason (`spend`, `device`).
pub fn is_human(cfg: &Config, why: &str) -> bool {
    if cfg.notify.human_classes.is_empty() {
        return false;
    }
    let class = class_of(why);
    let text = norm_class(why);
    cfg.notify
        .human_classes
        .iter()
        .any(|c| c == class || text.contains(c.as_str()))
}

/// The repo's owner agent: `[[repo]] owner`, else `[notify.tincan]
/// default_agent`. `repo` is a `[[repo]]` name or GitHub slug. Empty = none.
pub fn owner_of(cfg: &Config, repo: &str) -> String {
    let repo = repo.trim();
    let own = cfg
        .effective_repos()
        .into_iter()
        .find(|r| !repo.is_empty() && (r.github == repo || r.name == repo))
        .map(|r| r.owner)
        .unwrap_or_default();
    if !own.is_empty() {
        return own;
    }
    crate::tincan::normalize_agent(&cfg.notify.tincan.default_agent)
}

pub fn route(cfg: &Config, repo: &str, why: &str) -> Route {
    if is_human(cfg, why) {
        return Route::Human;
    }
    match owner_of(cfg, repo) {
        o if o.is_empty() => Route::Human,
        o => Route::Owner(o),
    }
}

/// `sent back to nixer` / `waiting on a person`.
pub fn lead(cfg: &Config, repo: &str, why: &str) -> String {
    match route(cfg, repo, why) {
        Route::Owner(o) => format!("sent back to {o}"),
        Route::Human => "waiting on a person".to_string(),
    }
}

/// Plain words for who has it: `sent back to nixer: 1 unpushed commit`.
pub fn sent_back_text(cfg: &Config, repo: &str, why: &str) -> String {
    let why = why.trim();
    let lead = lead(cfg, repo, why);
    if why.is_empty() {
        lead
    } else {
        format!("{lead}: {why}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(extra: &str) -> Config {
        crate::config::parse_config_toml(&format!(
            r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app"
path = "/tmp"
github = "acme/app"
owner = "Nixer"
[[repo]]
name = "tool"
path = "/tmp"
github = "acme/tool"
{extra}
"#
        ))
        .unwrap()
    }

    #[test]
    fn repo_owner_wins_and_default_agent_is_the_fallback() {
        let c = cfg("[notify.tincan]\nenabled = true\ndefault_agent = \"orcy\"\n");
        assert_eq!(owner_of(&c, "acme/app"), "nixer");
        assert_eq!(owner_of(&c, "app"), "nixer");
        assert_eq!(owner_of(&c, "acme/tool"), "orcy");
        assert_eq!(owner_of(&cfg(""), "acme/tool"), "");
    }

    #[test]
    fn human_classes_are_empty_by_default_and_match_class_or_word() {
        let why = "passed with nothing delivered: 1 unpushed commit and no pull request";
        assert_eq!(
            route(&cfg(""), "acme/app", why),
            Route::Owner("nixer".into())
        );
        let c = cfg("[notify]\nhuman_classes = [\"Needs Input\", \"spend\"]\n");
        assert_eq!(route(&c, "acme/app", why), Route::Owner("nixer".into()));
        assert_eq!(route(&c, "acme/app", "needs input: pick one"), Route::Human);
        assert_eq!(route(&c, "acme/app", "over the spend limit"), Route::Human);
    }

    #[test]
    fn no_owner_keeps_the_person_route() {
        assert_eq!(route(&cfg(""), "acme/tool", "x"), Route::Human);
    }

    #[test]
    fn text_says_who_has_it_and_never_needs_you() {
        let why = "1 unpushed commit, no PR";
        assert_eq!(
            sent_back_text(&cfg(""), "acme/app", why),
            "sent back to nixer: 1 unpushed commit, no PR"
        );
        assert_eq!(
            sent_back_text(&cfg(""), "acme/tool", why),
            "waiting on a person: 1 unpushed commit, no PR"
        );
    }
}

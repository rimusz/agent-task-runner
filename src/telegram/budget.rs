//! Per-bot daily budgets for the assistant roster (#675).
//!
//! A `[[telegram.bot]]` may set `daily_turns`, `daily_tokens` and
//! `daily_tasks`. Each is optional (0 = no limit); a bot with none set, the
//! default assistant and a config without a roster are never read or
//! stopped here, so single-assistant setups behave exactly as before.
//!
//! - **What counts** ([`Db::bot_usage_since`]): chat turns = assistant runs
//!   that ran as the bot (`runs.bot`, a provider failover counts each try);
//!   tokens = input + output of those turns and of every run of the tasks
//!   started from its chats (`tasks.bot`), where the provider reports usage;
//!   tasks = tasks created from its chats (`/add`, `/code`, `/test`, a
//!   confirmed proposal). The same `runs` / `usage` rows as the per-task
//!   kill-switch (#665); no second counter.
//! - **The day** starts at midnight in the config's display time zone
//!   (`[ui] timezone`, else `display_timezone`, else the host's zone), the
//!   same day as `/usage` and the dashboard. The counters "reset" because
//!   only rows from today are summed.
//! - **At ~80%** of a limit the owner gets one alert per bot, limit and day
//!   (one more if the limit is changed that day), sent to the shared
//!   `[telegram]` recipients the way the GitHub auth alerts go, and to the
//!   Slack alert channel. **At 100%** one more
//!   alert, and the bot refuses what that limit covers with a clear line in
//!   its own chat: `daily_turns` new chat turns, `daily_tasks` new tasks,
//!   `daily_tokens` both. A turn or task already running is not stopped (the
//!   per-task kill-switch covers that), so tokens can end a little over.

use crate::app::Shared;
use crate::config::{AssistantBot, BotBudget, Config};
use crate::db::Db;
use crate::util::ResultLogExt;
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};

/// What a bot used in one day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub turns: u64,
    pub tokens: u64,
    pub tasks: u64,
}

/// One budget limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Turns,
    Tokens,
    Tasks,
}

impl Limit {
    pub const ALL: [Limit; 3] = [Limit::Turns, Limit::Tokens, Limit::Tasks];

    /// The key in JSON and in the alert marker.
    pub fn word(self) -> &'static str {
        match self {
            Limit::Turns => "turns",
            Limit::Tokens => "tokens",
            Limit::Tasks => "tasks",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Limit::Turns => "chat turns",
            Limit::Tokens => "tokens",
            Limit::Tasks => "tasks started",
        }
    }

    fn max(self, b: &BotBudget) -> u64 {
        match self {
            Limit::Turns => b.turns,
            Limit::Tokens => b.tokens,
            Limit::Tasks => b.tasks,
        }
    }

    fn used(self, u: &Usage) -> u64 {
        match self {
            Limit::Turns => u.turns,
            Limit::Tokens => u.tokens,
            Limit::Tasks => u.tasks,
        }
    }

    /// What this limit refuses once it is used up.
    fn stops(self) -> &'static str {
        match self {
            Limit::Turns => "new chat turns",
            Limit::Tokens => "new chat turns and tasks",
            Limit::Tasks => "new tasks",
        }
    }

    /// True when a used-up limit blocks `gate`.
    fn blocks(self, gate: Gate) -> bool {
        matches!(
            (self, gate),
            (Limit::Tokens, _) | (Limit::Turns, Gate::Turn) | (Limit::Tasks, Gate::Task)
        )
    }
}

/// What a bot is about to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// A chat turn (a message, a watch incident, a suggestions pass, a
    /// `/diag` follow-up).
    Turn,
    /// A new task from the bot's chat.
    Task,
}

/// Percent at which the owner gets the early alert.
pub const WARN_PERCENT: u64 = 80;

/// Where a limit stands today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Under,
    Warn,
    Full,
}

fn level(used: u64, max: u64) -> Level {
    if max == 0 {
        Level::Under
    } else if used >= max {
        Level::Full
    } else if used.saturating_mul(100) >= max.saturating_mul(WARN_PERCENT) {
        Level::Warn
    } else {
        Level::Under
    }
}

/// Midnight today in the display zone, as the RFC 3339 the db stores.
fn day_start(cfg: &Config, now: Timestamp) -> Timestamp {
    cfg.display_timezone.start_of_day(now)
}

/// The next midnight in the display zone (a day is 23 to 25 hours long, so
/// 26 hours after today's midnight is always inside tomorrow).
fn next_reset(cfg: &Config, now: Timestamp) -> Timestamp {
    let start = day_start(cfg, now);
    cfg.display_timezone
        .start_of_day(start + SignedDuration::from_hours(26))
}

/// The roster bot `name` when it has at least one limit set.
fn budgeted<'a>(cfg: &'a Config, name: &str) -> Option<&'a AssistantBot> {
    cfg.bot(name).filter(|b| !b.budget.is_unlimited())
}

/// What bot `name` used since today's midnight.
pub fn usage_today(cfg: &Config, db: &Db, name: &str, now: Timestamp) -> anyhow::Result<Usage> {
    let since = crate::rfc3339::millis(day_start(cfg, now));
    db.bot_usage_since(name, &since)
}

/// Why bot `name` may not do `gate` now, as the line for its chat; `None`
/// when it may (no roster, no budget, or every limit that covers `gate` is
/// under 100%). Sends the owner alerts that are due on the way. `cfg` is the
/// base config (not a bot overlay: the alert goes to the shared recipients).
/// A usage read error refuses, like the per-task kill-switch.
pub fn refusal(cfg: &Config, db: &Db, name: &str, gate: Gate) -> Option<String> {
    refusal_with(cfg, db, name, gate, Timestamp::now(), &mut |t| {
        alert_owner(cfg, t)
    })
}

/// [`refusal`] for the bot of assistant session `key` (or of the chat a
/// task is started from). Reads nothing and copies no config when that bot
/// has no budget.
pub fn refusal_for_key(shared: &Shared, key: &str, gate: Gate) -> Option<String> {
    let name = {
        let cfg = shared.config.read();
        let bot = cfg.bot_for_key(key)?;
        if bot.budget.is_unlimited() {
            return None;
        }
        bot.name.clone()
    };
    refusal(&shared.config.snapshot(), &shared.db, &name, gate)
}

pub(crate) fn refusal_with(
    cfg: &Config,
    db: &Db,
    name: &str,
    gate: Gate,
    now: Timestamp,
    send: &mut dyn FnMut(&str),
) -> Option<String> {
    let bot = budgeted(cfg, name)?;
    let usage = match usage_today(cfg, db, name, now) {
        Ok(u) => u,
        Err(e) => {
            tracing::warn!(bot = name, "daily budget: cannot read today's usage: {e:#}");
            return Some(format!(
                "{name} cannot check its daily budget right now ({e:#}); try again in a moment"
            ));
        }
    };
    alerts_with(cfg, db, bot, &usage, now, send);
    let tz = &cfg.display_timezone.label;
    Limit::ALL
        .into_iter()
        .filter(|l| l.blocks(gate))
        .find(|l| level(l.used(&usage), l.max(&bot.budget)) == Level::Full)
        .map(|l| {
            format!(
                "⛔ {name} has used its daily budget: {} of {} {} today. It takes {} again after midnight ({tz}).",
                l.used(&usage),
                l.max(&bot.budget),
                l.noun(),
                l.stops(),
            )
        })
}

/// Send the owner alerts due for bot `name` (after a run of its chat or of a
/// task it started ended, or a task was started). Nothing without a budget.
pub fn check_alerts(cfg: &Config, db: &Db, name: &str) {
    let Some(bot) = budgeted(cfg, name) else {
        return;
    };
    let now = Timestamp::now();
    match usage_today(cfg, db, name, now) {
        Ok(usage) => alerts_with(cfg, db, bot, &usage, now, &mut |t| alert_owner(cfg, t)),
        Err(e) => tracing::warn!(bot = name, "daily budget: cannot read today's usage: {e:#}"),
    }
}

/// After a run of task `key` ended: the alerts of the bot it counts for (a
/// chat session's bot, or the bot whose chat started the task).
pub fn after_run(shared: &Shared, key: &str) {
    let cfg = shared.config.snapshot();
    if !cfg.has_bots() {
        return;
    }
    let bot = shared.db.task_bot(key).ok().flatten().unwrap_or_default();
    if !bot.is_empty() {
        check_alerts(&cfg, &shared.db, &bot);
    }
}

/// One alert per bot, limit, level and day: true the first time today. The
/// marker holds the day and the limit it was sent for, so a limit changed
/// later the same day can alert again for its new value.
fn first_today(db: &Db, bot: &str, limit: Limit, lvl: u64, day: &str, max: u64) -> bool {
    let key = format!("bot_budget_alert:{bot}:{}:{lvl}", limit.word());
    let mark = format!("{day}/{max}");
    let mut first = false;
    db.meta_update(&key, |old| {
        if old == Some(mark.as_str()) {
            None
        } else {
            first = true;
            Some(mark.clone())
        }
    })
    .or_log("db.meta_update bot_budget_alert");
    first
}

fn alerts_with(
    cfg: &Config,
    db: &Db,
    bot: &AssistantBot,
    usage: &Usage,
    now: Timestamp,
    send: &mut dyn FnMut(&str),
) {
    let day = cfg.display_timezone.day(now);
    let tz = &cfg.display_timezone.label;
    let name = &bot.name;
    for l in Limit::ALL {
        let (used, max) = (l.used(usage), l.max(&bot.budget));
        match level(used, max) {
            Level::Under => {}
            Level::Warn => {
                if first_today(db, name, l, WARN_PERCENT, &day, max) {
                    send(&format!(
                        "{name} has used {}% of its daily budget of {max} {} ({used} so far today). At 100% it refuses {} until midnight ({tz}).",
                        used.saturating_mul(100) / max,
                        l.noun(),
                        l.stops(),
                    ));
                }
            }
            Level::Full => {
                // Past the early mark in one step: only the 100% alert.
                first_today(db, name, l, WARN_PERCENT, &day, max);
                if first_today(db, name, l, 100, &day, max) {
                    send(&format!(
                        "{name} reached its daily budget of {max} {} ({used} today). It refuses {} until midnight ({tz}).",
                        l.noun(),
                        l.stops(),
                    ));
                }
            }
        }
    }
}

/// The owner's alert, sent like the GitHub auth alerts (`gh_token`): the
/// shared Telegram recipients and the Slack alert channel.
fn alert_owner(cfg: &Config, text: &str) {
    tracing::warn!("daily budget: {text}");
    #[cfg(test)]
    {
        crate::util::lock_or_recover(&SENT).push(text.to_string());
    }
    #[cfg(not(test))]
    {
        if (cfg.telegram.enabled || crate::notify::configured(&cfg.telegram))
            && !crate::telegram::send_alert(&cfg.telegram, text, false)
        {
            crate::notify::notify(&cfg.telegram, text);
        }
        crate::slack::send_unfiltered_alert(cfg, text);
    }
    #[cfg(test)]
    let _ = cfg;
}

#[cfg(test)]
pub(crate) static SENT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Per-bot usage against its budget for the dashboard (`dashboard.json`
/// `roster_budgets`, read by the roster page). `None` without a roster.
/// Every roster bot is listed; a limit of `null` means no limit.
pub fn dashboard_view(cfg: &Config, db: &Db) -> Option<Value> {
    if !cfg.has_bots() {
        return None;
    }
    let now = Timestamp::now();
    let tz = &cfg.display_timezone;
    let bots: Vec<Value> = cfg
        .telegram
        .bots
        .iter()
        .map(|b| {
            let usage = usage_today(cfg, db, &b.name, now);
            let mut row = json!({ "name": b.name });
            match usage {
                Ok(u) => {
                    let mut stopped = Vec::new();
                    for l in Limit::ALL {
                        let (used, max) = (l.used(&u), l.max(&b.budget));
                        let lvl = level(used, max);
                        if lvl == Level::Full {
                            stopped.push(l.word());
                        }
                        row[l.word()] = json!({
                            "used": used,
                            "limit": (max > 0).then_some(max),
                            "percent": (max > 0).then(|| used.saturating_mul(100) / max),
                            "warn": lvl != Level::Under,
                        });
                    }
                    row["stopped"] = json!(stopped);
                }
                Err(e) => row["error"] = json!(format!("{e:#}")),
            }
            row
        })
        .collect();
    let reset = next_reset(cfg, now);
    Some(json!({
        "day": tz.day(now),
        "timezone": tz.label,
        "resets_at": crate::rfc3339::millis(reset),
        "resets_at_local": tz.format(reset),
        "warn_percent": WARN_PERCENT,
        "bots": bots,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDERS: &str =
        "\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";

    fn load(bots: &str) -> Config {
        let mut cfg = crate::config::parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\ndisplay_timezone = \"UTC\"\n[telegram]\nallowed_chat_ids = [42]\n{bots}\n{PROVIDERS}"
        ))
        .unwrap();
        cfg.display_timezone = crate::tz::DisplayTz::parse("UTC").unwrap();
        cfg
    }

    fn db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        (dir, db)
    }

    fn turn(db: &Db, chat: i64, bot: &str, tokens: u64) {
        let key = format!("tg{chat}");
        if db.get_task(&key).unwrap().is_none() {
            db.upsert_task(&key, "/r", None).unwrap();
            db.set_task_bot(&key, bot).unwrap();
        }
        let run = db
            .try_start_run_as(&key, "claude", "", 8, bot)
            .unwrap()
            .unwrap();
        if tokens > 0 {
            db.insert_usage(
                run,
                None,
                "claude",
                tokens / 2,
                tokens - tokens / 2,
                7,
                0,
                None,
                None,
                "{}",
            )
            .unwrap();
        }
    }

    fn task(db: &Db, key: &str, bot: &str, tokens: u64) {
        db.upsert_task(key, "/r", None).unwrap();
        db.set_task_bot(key, bot).unwrap();
        if tokens > 0 {
            let run = db.start_run(key, "claude", "").unwrap();
            db.insert_usage(run, None, "claude", tokens, 0, 0, 0, None, None, "{}")
                .unwrap();
        }
    }

    fn sent_for(name: &str) -> Vec<String> {
        crate::util::lock_or_recover(&SENT)
            .iter()
            .filter(|t| t.starts_with(&format!("{name} ")))
            .cloned()
            .collect()
    }

    #[test]
    fn usage_counts_turns_tokens_and_tasks_of_one_bot() {
        let (_d, db) = db();
        turn(&db, 7, "alpha", 100);
        turn(&db, 7, "alpha", 0);
        turn(&db, 8, "beta", 1_000);
        task(&db, "demo-1", "alpha", 40);
        task(&db, "demo-2", "", 5_000);
        let u = db.bot_usage_since("alpha", "2000-01-01T00:00:00Z").unwrap();
        assert_eq!(
            u,
            Usage {
                turns: 2,
                tokens: 140,
                tasks: 1
            },
            "cache reads are left out, like the kill-switch"
        );
        let later = db.bot_usage_since("alpha", "2999-01-01T00:00:00Z").unwrap();
        assert_eq!(later, Usage::default(), "only rows of the day count");
    }

    #[test]
    fn a_chat_turn_stays_with_the_bot_it_ran_as() {
        let (_d, db) = db();
        turn(&db, 7, "alpha", 10);
        // The chat moved to beta later.
        db.set_task_bot("tg7", "beta").unwrap();
        let since = "2000-01-01T00:00:00Z";
        assert_eq!(db.bot_usage_since("alpha", since).unwrap().turns, 1);
        assert_eq!(db.bot_usage_since("beta", since).unwrap().turns, 0);
    }

    #[test]
    fn no_budget_never_reads_or_refuses() {
        // No roster at all, a roster bot without limits, and the default bot.
        let (_d, db) = db();
        for cfg in [
            load(""),
            load("[[telegram.bot]]\nname = \"nolimit\"\ntelegram_chats = [7]\n"),
        ] {
            for _ in 0..5 {
                turn(&db, 7, "nolimit", 1_000_000);
            }
            for name in ["", "nolimit"] {
                let mut sent = Vec::new();
                for gate in [Gate::Turn, Gate::Task] {
                    assert_eq!(
                        refusal_with(&cfg, &db, name, gate, Timestamp::now(), &mut |t| sent
                            .push(t.to_string())),
                        None
                    );
                }
                assert!(sent.is_empty());
            }
            assert!(dashboard_view(&cfg, &db).is_none() || cfg.has_bots());
        }
        assert!(dashboard_view(&load(""), &db).is_none());
    }

    #[test]
    fn eighty_percent_alerts_once_and_full_refuses_with_a_clear_line() {
        let cfg =
            load("[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\ndaily_turns = 5\n");
        let (_d, db) = db();
        let mut sent: Vec<String> = Vec::new();
        let now = Timestamp::now();
        for _ in 0..3 {
            turn(&db, 7, "alpha", 0);
        }
        let ask = |db: &Db, gate, sent: &mut Vec<String>| {
            refusal_with(&cfg, db, "alpha", gate, now, &mut |t| {
                sent.push(t.to_string())
            })
        };
        assert_eq!(ask(&db, Gate::Turn, &mut sent), None);
        assert!(sent.is_empty(), "60% says nothing");
        turn(&db, 7, "alpha", 0);
        assert_eq!(ask(&db, Gate::Turn, &mut sent), None);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].contains("80% of its daily budget of 5 chat turns"),
            "{}",
            sent[0]
        );
        assert_eq!(ask(&db, Gate::Turn, &mut sent), None);
        assert_eq!(sent.len(), 1, "once a day");

        turn(&db, 7, "alpha", 0);
        let why = ask(&db, Gate::Turn, &mut sent).expect("refused at 100%");
        assert_eq!(
            why,
            "⛔ alpha has used its daily budget: 5 of 5 chat turns today. It takes new chat turns again after midnight (UTC)."
        );
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(
            sent[1].contains("reached its daily budget of 5 chat turns"),
            "{}",
            sent[1]
        );
        assert!(ask(&db, Gate::Turn, &mut sent).is_some());
        assert_eq!(sent.len(), 2, "the 100% alert is once a day too");
        // The turn limit does not stop tasks.
        assert_eq!(ask(&db, Gate::Task, &mut sent), None);

        // Tomorrow: nothing of today counts, and the alerts may come again.
        let tomorrow = now + SignedDuration::from_hours(24);
        assert_eq!(
            refusal_with(&cfg, &db, "alpha", Gate::Turn, tomorrow, &mut |t| sent
                .push(t.to_string())),
            None
        );
    }

    #[test]
    fn tokens_stop_turns_and_tasks_and_tasks_stop_only_tasks() {
        let cfg = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\ndaily_tokens = 1000\n\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\ndaily_tasks = 2\n",
        );
        let (_d, db) = db();
        let now = Timestamp::now();
        let mut sent = Vec::new();
        turn(&db, 7, "alpha", 300);
        task(&db, "demo-a", "alpha", 800);
        for gate in [Gate::Turn, Gate::Task] {
            let why = refusal_with(&cfg, &db, "alpha", gate, now, &mut |t| {
                sent.push(t.to_string())
            })
            .unwrap();
            assert!(why.contains("1100 of 1000 tokens"), "{why}");
            assert!(why.contains("new chat turns and tasks"), "{why}");
        }
        assert_eq!(
            sent.len(),
            1,
            "straight past 80%: only the 100% alert: {sent:?}"
        );

        task(&db, "demo-b1", "beta", 0);
        task(&db, "demo-b2", "beta", 0);
        assert_eq!(
            refusal_with(&cfg, &db, "beta", Gate::Turn, now, &mut |t| sent
                .push(t.to_string())),
            None
        );
        let why = refusal_with(&cfg, &db, "beta", Gate::Task, now, &mut |t| {
            sent.push(t.to_string())
        })
        .unwrap();
        assert!(why.contains("2 of 2 tasks started"), "{why}");
    }

    #[test]
    fn a_limit_changed_the_same_day_alerts_again() {
        let (_d, db) = db();
        let now = Timestamp::now();
        let mut sent = Vec::new();
        for _ in 0..4 {
            turn(&db, 7, "alpha", 0);
        }
        let at = |max: u64| {
            load(&format!(
                "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\ndaily_turns = {max}\n"
            ))
        };
        // Straight to 100% of 4: only the 100% alert.
        assert!(
            refusal_with(&at(4), &db, "alpha", Gate::Turn, now, &mut |t| sent
                .push(t.to_string()))
            .is_some()
        );
        assert_eq!(sent.len(), 1, "{sent:?}");
        // Raised to 5 the same day: 4 of 5 is 80% of the new limit.
        assert!(
            refusal_with(&at(5), &db, "alpha", Gate::Turn, now, &mut |t| sent
                .push(t.to_string()))
            .is_none()
        );
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(
            sent[1].contains("80% of its daily budget of 5 chat turns"),
            "{}",
            sent[1]
        );
    }

    #[test]
    fn check_alerts_goes_to_the_owner() {
        let cfg = load(
            "[[telegram.bot]]\nname = \"gamma-alerts\"\ntelegram_chats = [7]\ndaily_tasks = 1\n",
        );
        let (_d, db) = db();
        task(&db, "demo-g", "gamma-alerts", 0);
        check_alerts(&cfg, &db, "gamma-alerts");
        check_alerts(&cfg, &db, "gamma-alerts");
        let sent = sent_for("gamma-alerts");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].contains("reached its daily budget of 1 tasks started"),
            "{}",
            sent[0]
        );
    }

    #[test]
    fn the_dashboard_shows_each_bot_against_its_budget() {
        let cfg = load(
            "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\ndaily_turns = 4\ndaily_tokens = 1000\n\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\n",
        );
        let (_d, db) = db();
        for _ in 0..4 {
            turn(&db, 7, "alpha", 100);
        }
        let v = dashboard_view(&cfg, &db).unwrap();
        assert_eq!(v["timezone"], "UTC");
        assert_eq!(v["warn_percent"], 80);
        assert!(
            v["resets_at"].as_str().unwrap().ends_with("T00:00:00.000Z"),
            "{v}"
        );
        let alpha = &v["bots"][0];
        assert_eq!(alpha["name"], "alpha");
        assert_eq!(
            alpha["turns"],
            json!({"used": 4, "limit": 4, "percent": 100, "warn": true})
        );
        assert_eq!(
            alpha["tokens"],
            json!({"used": 400, "limit": 1000, "percent": 40, "warn": false})
        );
        assert_eq!(alpha["tasks"]["limit"], Value::Null);
        assert_eq!(alpha["stopped"], json!(["turns"]));
        let beta = &v["bots"][1];
        assert_eq!(beta["name"], "beta");
        assert_eq!(beta["turns"]["limit"], Value::Null);
        assert_eq!(beta["stopped"], json!([]));
    }

    #[test]
    fn the_day_starts_at_midnight_in_the_display_zone() {
        let mut cfg = load("");
        cfg.display_timezone = crate::tz::DisplayTz::parse("Asia/Dubai").unwrap();
        let now: Timestamp = "2026-12-28T21:30:00Z".parse().unwrap();
        // 01:30 on Dec 29 in Dubai (UTC+4): the day began at 20:00 UTC.
        assert_eq!(day_start(&cfg, now).to_string(), "2026-12-28T20:00:00Z");
        assert_eq!(next_reset(&cfg, now).to_string(), "2026-12-29T20:00:00Z");
    }
}

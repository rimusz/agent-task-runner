//! `atr slack test`: one live round trip per Slack path, run by the operator
//! before or after go-live. Posts one test message to `[slack.alerts]
//! channel` and, when chat is configured, checks the app-level token.
//! Never prints a token.

use super::{alert, app_token_from, bot_token_from, client, redact};
use anyhow::{bail, Result};
use std::path::Path;

/// Plain-words fix for a Slack Web API error name.
fn fix_for(err: &str, bot_env: &str, app_env: &str) -> Option<String> {
    let has = |name: &str| err.contains(name);
    if has("not_in_channel") {
        Some("invite the bot to the alerts channel (in that channel: /invite @<bot name>)".into())
    } else if has("channel_not_found") {
        Some(
            "[slack.alerts] channel must be a channel ID such as C01234567 that the bot can see; invite the bot first if the channel is private"
                .into(),
        )
    } else if has("is_archived") {
        Some("the alerts channel is archived; set [slack.alerts] channel to a live channel".into())
    } else if has("missing_scope") {
        Some("add the chat:write bot scope (connections:write on the app-level token) and reinstall the app".into())
    } else if has("not_allowed_token_type") {
        Some(format!(
            "{bot_env} needs the bot token (xoxb-) and {app_env} the app-level token (xapp-); the two may be swapped"
        ))
    } else if has("invalid_auth")
        || has("not_authed")
        || has("token_revoked")
        || has("token_expired")
        || has("account_inactive")
    {
        Some("the token is wrong, revoked, or for another workspace; replace it in ~/.config/atr/shadow.env".into())
    } else {
        None
    }
}

/// Run the checks. Returns the report and whether every step passed.
pub fn test(config_path: &Path) -> Result<(String, bool)> {
    let cfg = crate::config::load_config(config_path)?;
    let sc = &cfg.slack;
    let chat_on = !sc.allowed_user_ids.is_empty();
    let channel = sc.alerts.channel.trim().to_string();
    if !chat_on && channel.is_empty() {
        bail!("nothing to test: set [slack.alerts] channel and/or [slack] allowed_user_ids");
    }
    let Some(bot) = bot_token_from(sc, Some(config_path)) else {
        bail!(
            "no bot token: put {} in ~/.config/atr/shadow.env (mode 0600)",
            sc.bot_token_env
        );
    };
    let app = app_token_from(sc, Some(config_path));
    let mut secrets: Vec<&str> = vec![bot.as_str()];
    if let Some(a) = app.as_deref() {
        secrets.push(a);
    }
    let mut report = Report {
        out: String::new(),
        ok: true,
        secrets: secrets.iter().map(|s| s.to_string()).collect(),
        bot_env: sc.bot_token_env.clone(),
        app_env: sc.app_token_env.clone(),
    };

    report.step(
        "bot token",
        client::auth_test(sc, &bot).map(|info| {
            match (info.team.is_empty(), info.user.is_empty()) {
                (false, false) => format!("accepted ({}/{})", info.team, info.user),
                (false, true) => format!("accepted ({})", info.team),
                (true, false) => format!("accepted ({})", info.user),
                (true, true) => "accepted".into(),
            }
        }),
    );
    if channel.is_empty() {
        report.note("-     alerts: not set ([slack.alerts] channel is empty)");
    } else {
        let body = format!(
            "test alert from `atr slack test` on {}. Alerts can reach this channel.",
            crate::selfheal::hostname()
        );
        let text = alert::format_alert_body(sc, &body);
        report.step(
            "alerts",
            client::post_message(sc, &bot, &channel, &text, None, None)
                .map(|_| format!("posted one test message to {channel}")),
        );
    }
    if chat_on {
        report.step(
            "socket mode",
            match app.as_deref() {
                Some(a) => client::apps_connections_open(sc, a)
                    .map(|_| "app-level token accepted".to_string()),
                None => Err(format!(
                    "{} unset; put the app-level token (xapp-) in ~/.config/atr/shadow.env",
                    sc.app_token_env
                )),
            },
        );
    } else {
        report.note("-     socket mode: not used (allowed_user_ids is empty, alerts-only)");
    }
    if !sc.enabled {
        report.note(
            "note: [slack] enabled = false, so atr serve does not use Slack yet (atr config set slack.enabled true)",
        );
    }
    report.note(
        "note: this checked the tokens in this shell or shadow.env. atr serve reads them only at start; after editing shadow.env run `atr service restart`, then `atr doctor` shows what the service sees",
    );
    report.note(if report.ok {
        "slack test passed"
    } else {
        "slack test FAILED"
    });
    Ok((redact(&report.out, &secrets), report.ok))
}

struct Report {
    out: String,
    ok: bool,
    secrets: Vec<String>,
    bot_env: String,
    app_env: String,
}

impl Report {
    fn note(&mut self, line: &str) {
        self.out.push_str(line);
        self.out.push('\n');
    }

    fn step(&mut self, name: &str, res: std::result::Result<String, String>) {
        match res {
            Ok(detail) => self.note(&format!("ok    {name}: {detail}")),
            Err(e) => {
                self.ok = false;
                let refs: Vec<&str> = self.secrets.iter().map(String::as_str).collect();
                let e = redact(&e, &refs);
                self.note(&format!("FAIL  {name}: {e}"));
                if let Some(fix) = fix_for(&e, &self.bot_env, &self.app_env) {
                    self.note(&format!("      fix: {fix}"));
                }
            }
        }
    }
}

//! Telegram pollers for the assistant roster (#673, part 1).
//!
//! A `[[telegram.bot]]` with its own token (`token_env` / `token_file`) gets
//! its own long poll, here; every other bot shares the `[telegram]` token and
//! is reached by chat id through the shared poller ([`super::bot_loop`]).
//! Each poller answers only the chats it owns
//! ([`crate::config::Config::telegram_poller_for_chat`]), so a chat is
//! always answered by exactly one bot. Updates go through the same
//! [`super::dispatch_polled_update`] as the shared bot, so tasks still start
//! only through the existing create path. With no roster nothing here runs
//! a poll.

use super::*;
use std::collections::HashSet;

/// How often the roster is read for bots that need a poller.
const ROSTER_CHECK: Duration = Duration::from_secs(5);

/// `meta` key holding the next `getUpdates` offset of a poller.
pub(super) fn offset_key(poller: &str) -> String {
    if poller == crate::config::DEFAULT_BOT {
        "telegram_offset".to_string()
    } else {
        format!("telegram_offset.{poller}")
    }
}

/// The roster bots with their own token, by name, while the Telegram bot is on.
fn own_token_bots(config: &ConfigHandle) -> Vec<String> {
    let cfg = config.read();
    if !cfg.telegram.enabled {
        return Vec::new();
    }
    cfg.telegram
        .bots
        .iter()
        .filter(|b| b.has_own_token())
        .map(|b| b.name.clone())
        .collect()
}

/// Start (and keep) one poller per roster bot with its own token. A poller
/// ends by itself when its bot is gone from the config, loses its token, or
/// the Telegram bot is turned off; the next check starts it again when the
/// bot is back.
pub(super) async fn run(shared: Arc<Shared>) {
    let running: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    loop {
        for name in own_token_bots(&shared.config) {
            let fresh = running
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.clone());
            if fresh {
                let shared2 = shared.clone();
                // Leaves the set when the poller ends, even by a panic, so the
                // next check starts it again.
                let slot = Running {
                    set: running.clone(),
                    name,
                };
                tokio::spawn(async move {
                    bot_poller(shared2, &slot.name).await;
                    drop(slot);
                });
            }
        }
        tokio::time::sleep(ROSTER_CHECK).await;
    }
}

/// A running poller's name in the set; removed when dropped.
struct Running {
    set: Arc<Mutex<HashSet<String>>>,
    name: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.name);
    }
}

/// The long poll of one roster bot's own token.
async fn bot_poller(shared: Arc<Shared>, name: &str) {
    let mut err_streak = 0u32;
    let mut lock = crate::bot_lock::Holder::new(crate::bot_lock::Kind::Telegram);
    let mut commands_set = false;
    tracing::info!(bot = name, "telegram: roster bot poller started");
    loop {
        let Some((cfg, token)) = poller_settings(&shared.config, name) else {
            lock.release();
            tracing::info!(bot = name, "telegram: roster bot poller stopped");
            return;
        };
        let Some(token) = token else {
            tracing::warn!(
                bot = name,
                "telegram: roster bot has token_env/token_file set but no token is there"
            );
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        };
        if !lock.may_receive(&shared.config.path, &api_base(&cfg), &token) {
            // Another process polls this token: never poll it twice.
            tokio::time::sleep(Duration::from_secs(30)).await;
            continue;
        }
        let shared2 = shared.clone();
        let bot = name.to_string();
        let set_menu = !commands_set;
        let (outcome, menu_ok) = tokio::task::spawn_blocking(move || {
            // The same `/` menu as the shared bot, once per poller.
            let menu_ok = set_menu && set_commands(&cfg, &token);
            (poll_token_once(&shared2, &cfg, &token, &bot), menu_ok)
        })
        .await
        .unwrap_or((PollOutcome::Backoff(None), false));
        commands_set |= menu_ok;
        match outcome {
            PollOutcome::Ok => {
                err_streak = 0;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            PollOutcome::Backoff(retry_after) => {
                err_streak = err_streak.saturating_add(1);
                backoff_while_on(&shared.config, poll_backoff_delay(err_streak, retry_after)).await;
            }
        }
    }
}

/// The `[telegram]` settings as bot `name` sees them, and its token (`None`
/// inside when the secret is missing). `None` when the poller should end:
/// the bot is gone, has no own token any more, or Telegram is off.
fn poller_settings(config: &ConfigHandle, name: &str) -> Option<(TelegramConfig, Option<String>)> {
    let cfg = config.read();
    if !cfg.telegram.enabled {
        return None;
    }
    let bot = cfg.bot(name).filter(|b| b.has_own_token())?;
    let token = bot.own_token();
    Some((cfg.for_bot(Some(bot)).telegram, token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_poller_keeps_its_offset_key() {
        assert_eq!(offset_key(crate::config::DEFAULT_BOT), "telegram_offset");
        assert_eq!(offset_key("alpha"), "telegram_offset.alpha");
    }
}

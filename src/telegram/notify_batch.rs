use super::*;
use crate::app::ConfigHandle;
use crate::util::ResultLogExt;

pub(super) const MAX_BATCH_LINES: usize = 500;
pub(super) const DEDUPE_TTL: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BatchItem {
    pub(super) chain_key: Option<String>,
    pub(super) text: String,
    pub(super) multiline: bool,
}

pub(super) struct Batch {
    items: Vec<BatchItem>,
    dropped: usize,
    last: Instant,
}

pub(super) static BATCH: OnceLock<Mutex<Batch>> = OnceLock::new();
pub(super) fn batch() -> &'static Mutex<Batch> {
    BATCH.get_or_init(|| {
        Mutex::new(Batch {
            items: Vec::new(),
            dropped: 0,
            last: Instant::now(),
        })
    })
}

#[derive(Default)]
pub(super) struct AlertDedupe {
    entries: HashMap<String, (String, Instant)>,
}

impl AlertDedupe {
    pub(super) fn check(&mut self, task_key: &str, state_key: &str, now: Instant) -> bool {
        if task_key.is_empty() || state_key.is_empty() {
            return true;
        }
        if let Some((prev_state, at)) = self.entries.get(task_key) {
            if prev_state == state_key && now.saturating_duration_since(*at) < DEDUPE_TTL {
                return false;
            }
        }
        self.entries
            .insert(task_key.to_string(), (state_key.to_string(), now));
        if self.entries.len() > 2000 {
            self.entries
                .retain(|_, (_, at)| now.saturating_duration_since(*at) < DEDUPE_TTL);
        }
        true
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

static DEDUPE: OnceLock<Mutex<AlertDedupe>> = OnceLock::new();
fn dedupe() -> &'static Mutex<AlertDedupe> {
    DEDUPE.get_or_init(|| Mutex::new(AlertDedupe::default()))
}

pub fn should_send_alert(task_key: &str, state_key: &str) -> bool {
    dedupe()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .check(task_key, state_key, Instant::now())
}

fn format_with_prefix(cfg: &TelegramConfig, body: &str) -> String {
    let prefix = if cfg.prefix.is_empty() {
        "atr:"
    } else {
        cfg.prefix.as_str()
    };
    sanitize(&format!("{prefix} {body}"), &[])
}

pub fn enqueue_notify(cfg: &TelegramConfig, body: &str) {
    let line = format_with_prefix(cfg, body);
    push_batch_item(BatchItem {
        chain_key: None,
        text: line,
        multiline: false,
    });
}

pub fn enqueue_alert(cfg: &TelegramConfig, card: &super::alert::AlertCard) {
    if !should_send_alert(&card.task_key, &card.state_key) {
        tracing::debug!(
            task = %card.task_key,
            state = %card.state_key,
            "telegram alert deduped"
        );
        return;
    }
    let text = format_with_prefix(cfg, &card.text);
    push_batch_item(BatchItem {
        chain_key: Some(card.chain_key.clone()),
        text,
        multiline: true,
    });
}

fn push_batch_item(item: BatchItem) {
    let mut b = batch().lock().unwrap_or_else(|e| e.into_inner());
    if b.items.len() < MAX_BATCH_LINES {
        b.items.push(item);
    } else {
        b.dropped += 1;
    }
}

#[cfg(test)]
pub(crate) fn pending_notify_lines() -> Vec<String> {
    batch()
        .lock()
        .unwrap()
        .items
        .iter()
        .map(|i| i.text.clone())
        .collect()
}

pub fn flush_due(shared: &Shared) {
    // telegram agent: settle queued task keys on the existing notify tick (no-op when off).
    crate::tgagent::on_notify_tick(&shared.config, &shared.db);
    // #402 watch: stuck tasks, held incidents, ready pull requests.
    super::watch::on_tick(shared);
    // #402 automations: due reminders (off: returns before any read).
    crate::automations::on_tick(shared);
    // #402 suggestions: a periodic read-only pass (off: returns at once).
    super::suggestions::on_tick(shared);
    // #673: messages between roster bots that wait for a free chat (fewer
    // than two bots: returns before any read).
    super::bot_mail_cmds::on_tick(shared);
    let cfg = shared.config.read().telegram.clone();
    if !cfg.enabled && bot_token(&cfg).is_none() {
        let mut b = batch().lock().unwrap_or_else(|e| e.into_inner());
        b.items.clear();
        b.dropped = 0;
        return;
    }
    let due = {
        let b = batch().lock().unwrap_or_else(|e| e.into_inner());
        !b.items.is_empty() && (b.items.len() >= 8 || b.last.elapsed() >= cfg.notify_interval)
    };
    if due {
        flush_now(&shared.config);
    }
}

pub(super) fn format_batch_chunks(
    items: Vec<BatchItem>,
    dropped: usize,
    secret: &str,
) -> Vec<String> {
    let mut unique: Vec<BatchItem> = Vec::with_capacity(items.len());
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in items {
        if seen.insert(item.text.clone()) {
            unique.push(item);
        }
    }

    // Group items that share a `chain_key` contiguously in first-seen order.
    let mut ordered: Vec<BatchItem> = Vec::with_capacity(unique.len());
    let mut consumed = vec![false; unique.len()];
    for i in 0..unique.len() {
        if consumed[i] {
            continue;
        }
        consumed[i] = true;
        let chain = unique[i].chain_key.clone();
        ordered.push(unique[i].clone());
        if let Some(ref ck) = chain {
            for j in (i + 1)..unique.len() {
                if !consumed[j] && unique[j].chain_key.as_deref() == Some(ck.as_str()) {
                    consumed[j] = true;
                    ordered.push(unique[j].clone());
                }
            }
        }
    }

    if dropped > 0 {
        ordered.push(BatchItem {
            chain_key: None,
            text: format!("(+{dropped} more omitted)"),
            multiline: false,
        });
    }

    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_multiline = false;
    for item in ordered {
        let piece = sanitize_full(&item.text, &[secret]);
        let sep = if cur.is_empty() {
            ""
        } else if cur_multiline || item.multiline {
            "\n\n"
        } else {
            "\n"
        };
        if !cur.is_empty() && cur.len() + sep.len() + piece.len() > status::TG_MSG_LIMIT {
            chunks.push(std::mem::take(&mut cur));
            cur_multiline = false;
        }
        if cur.is_empty() && piece.len() > status::TG_MSG_LIMIT {
            chunks.extend(status::split_telegram_text(&piece, status::TG_MSG_LIMIT));
            cur_multiline = false;
            continue;
        }
        let sep = if cur.is_empty() {
            ""
        } else if cur_multiline || item.multiline {
            "\n\n"
        } else {
            "\n"
        };
        cur.push_str(sep);
        cur.push_str(&piece);
        cur_multiline = item.multiline;
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

pub(super) fn flush_now(config: &ConfigHandle) {
    let cfg = config.read().telegram.clone();
    let (items, dropped) = {
        let mut b = batch().lock().unwrap_or_else(|e| e.into_inner());
        if b.items.is_empty() {
            return;
        }
        let items = b.items.split_off(0);
        let dropped = std::mem::take(&mut b.dropped);
        b.last = Instant::now();
        (items, dropped)
    };
    let token = bot_token(&cfg);
    let secret = token.as_deref().unwrap_or("");
    for chunk in format_batch_chunks(items, dropped, secret) {
        send_all(config, &chunk, None);
    }
}

pub(super) fn maybe_daily(config: &ConfigHandle, db: &Db) {
    let cfg = config.snapshot();
    let spec = cfg.telegram.daily_summary.trim();
    if spec.is_empty() || !cfg.telegram.enabled {
        return;
    }
    let Some((h, m, tz)) = parse_daily_spec(spec, &cfg.display_timezone) else {
        return;
    };
    let (ch, cm) = tz.now_local_hm();
    if (ch, cm) < (h, m) {
        return;
    }
    let today = tz.today();
    if db.meta_get("telegram_daily").ok().flatten().as_deref() == Some(today.as_str()) {
        return;
    }
    db.meta_set("telegram_daily", &today).or_log("db.meta_set");
    let text = super::format::daily_summary_text_for(config, db, &tz);
    let chunks = status::split_telegram_text(&text, status::TG_MSG_LIMIT);
    // One line per day, so the log shows the digest fired (the send result
    // itself is in the Telegram health state).
    tracing::info!(
        day = %today,
        at = %spec,
        messages = chunks.len(),
        "telegram daily digest: sending"
    );
    for chunk in chunks {
        send_all(config, &chunk, None);
    }
}

pub(crate) fn parse_daily_spec(
    spec: &str,
    fallback: &crate::tz::DisplayTz,
) -> Option<(u32, u32, crate::tz::DisplayTz)> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let hhmm = parts.next()?;
    let (h, m) = parse_hhmm(hhmm)?;
    let tz = match parts.next() {
        Some(zone) if parts.next().is_none() => crate::tz::DisplayTz::parse(zone).ok()?,
        Some(_) => return None,
        None => fallback.clone(),
    };
    Some((h, m, tz))
}

pub(super) fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once(':')?;
    let h: u32 = a.parse().ok()?;
    let m: u32 = b.parse().ok()?;
    (h < 24 && m < 60).then_some((h, m))
}

#[doc(hidden)]
pub fn clear_notify_batch() {
    let mut b = crate::util::lock_or_recover(batch());
    b.items.clear();
    b.dropped = 0;
    b.last = Instant::now();
    dedupe().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

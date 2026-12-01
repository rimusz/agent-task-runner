use super::*;

pub(super) const MAX_BATCH_LINES: usize = 500;

pub(super) struct Batch {
    lines: Vec<String>,
    dropped: usize,
    last: Instant,
}

pub(super) static BATCH: OnceLock<Mutex<Batch>> = OnceLock::new();
pub(super) fn batch() -> &'static Mutex<Batch> {
    BATCH.get_or_init(|| {
        Mutex::new(Batch {
            lines: Vec::new(),
            dropped: 0,
            last: Instant::now(),
        })
    })
}

pub fn enqueue_notify(cfg: &TelegramConfig, body: &str) {
    let prefix = if cfg.prefix.is_empty() {
        "atr:"
    } else {
        cfg.prefix.as_str()
    };
    let line = sanitize(&format!("{prefix} {body}"), &[]);
    let mut b = batch().lock().unwrap_or_else(|e| e.into_inner());
    if b.lines.len() < MAX_BATCH_LINES {
        b.lines.push(line);
    } else {
        b.dropped += 1;
    }
}

#[cfg(test)]
pub(crate) fn pending_notify_lines() -> Vec<String> {
    batch().lock().unwrap().lines.clone()
}

pub fn flush_due(shared: &Shared) {
    // telegram agent: settle queued task keys on the existing notify tick (no-op when off).
    crate::tgagent::on_notify_tick(shared);
    let cfg = shared.config.read().unwrap().telegram.clone();
    if !cfg.enabled && bot_token(&cfg).is_none() {
        let mut b = batch().lock().unwrap_or_else(|e| e.into_inner());
        b.lines.clear();
        b.dropped = 0;
        return;
    }
    let due = {
        let b = batch().lock().unwrap_or_else(|e| e.into_inner());
        !b.lines.is_empty() && (b.lines.len() >= 8 || b.last.elapsed() >= cfg.notify_interval)
    };
    if due {
        flush_now(shared);
    }
}

pub(super) fn flush_now(shared: &Shared) {
    let cfg = shared.config.read().unwrap().telegram.clone();
    let mut lines = {
        let mut b = batch().lock().unwrap_or_else(|e| e.into_inner());
        if b.lines.is_empty() {
            return;
        }
        let mut lines = b.lines.split_off(0);
        let dropped = std::mem::take(&mut b.dropped);
        b.last = Instant::now();
        if dropped > 0 {
            lines.push(format!("(+{dropped} more omitted)"));
        }
        lines
    };
    let text = sanitize(
        &std::mem::take(&mut lines).join("\n"),
        &[bot_token(&cfg).as_deref().unwrap_or("")],
    );
    send_all(shared, &text, None);
}

pub(super) fn maybe_daily(shared: &Shared) {
    let cfg = shared.config.read().unwrap().clone();
    let spec = cfg.telegram.daily_summary.trim();
    if spec.is_empty() || !cfg.telegram.enabled {
        return;
    }
    let Some((h, m)) = parse_hhmm(spec) else {
        return;
    };
    let (ch, cm) = cfg.display_timezone.now_local_hm();
    if (ch, cm) < (h, m) {
        return;
    }
    let today = cfg.display_timezone.today();
    if shared
        .db
        .meta_get("telegram_daily")
        .ok()
        .flatten()
        .as_deref()
        == Some(today.as_str())
    {
        return;
    }
    let _ = shared.db.meta_set("telegram_daily", &today);
    send_all(shared, &daily_summary_text(shared), None);
}

pub(super) fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

#[doc(hidden)]
pub fn clear_notify_batch() {
    let mut b = batch().lock().unwrap();
    b.lines.clear();
    b.last = Instant::now();
}

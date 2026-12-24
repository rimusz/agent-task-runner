use super::*;
use crate::app::ConfigHandle;
use crate::db::Db;

/// `/status` window. Bare `/status` is the shared default window (#403: the
/// last 24 hours, rolling). A group name or `all` switches to all-time so
/// `/status failed` can still reach older rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TgStatusScope {
    /// One of [`crate::period::FIXED`]; bare `/status` is the default.
    Window(crate::period::Choice),
    AllTime,
}

impl TgStatusScope {
    pub(super) fn recent() -> Self {
        TgStatusScope::Window(crate::period::DEFAULT)
    }
}

pub(super) struct TgStatusQuery {
    pub(super) filter: status::GroupFilter,
    pub(super) full: bool,
    pub(super) repo: Option<String>,
    pub(super) scope: TgStatusScope,
}

pub(super) fn parse_status_args(rest: &[&str]) -> TgStatusQuery {
    let Some(first) = rest.first().copied().filter(|s| !s.is_empty()) else {
        return TgStatusQuery {
            filter: status::GroupFilter::all(),
            full: true,
            repo: None,
            scope: TgStatusScope::recent(),
        };
    };
    // `/status 7d [repo]`: any of the fixed windows.
    if let Some(c) =
        crate::period::Choice::parse(first).filter(|c| crate::period::FIXED.contains(c))
    {
        let repo = rest
            .get(1)
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return TgStatusQuery {
            filter: status::GroupFilter::all(),
            full: true,
            repo,
            scope: TgStatusScope::Window(c),
        };
    }
    if let Some(filter) = status::GroupFilter::from_name(first) {
        let repo = rest
            .get(1)
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return TgStatusQuery {
            filter,
            full: true,
            repo,
            scope: TgStatusScope::AllTime,
        };
    }
    TgStatusQuery {
        filter: status::GroupFilter::all(),
        full: true,
        repo: Some(first.to_string()),
        scope: TgStatusScope::recent(),
    }
}

pub(super) fn format_status(shared: &Shared, args: &[&str]) -> String {
    let q = parse_status_args(args);
    // Assistant snapshot stays plain text. The chat card is HTML.
    format_status_query(shared, &q, false)
}

pub(super) fn status_messages(shared: &Shared, chat: i64, cmd: &str) -> Vec<Outgoing> {
    let rest: Vec<&str> = cmd.split_whitespace().skip(1).collect();
    status_outgoing(shared, chat, &parse_status_args(&rest), None)
}

pub(super) fn status_outgoing(
    shared: &Shared,
    chat: i64,
    q: &TgStatusQuery,
    edit_message_id: Option<i64>,
) -> Vec<Outgoing> {
    let body = format_status_query(shared, q, true);
    let markup = Some(status_keyboard(q));
    chunk_outgoing(chat, &body, markup, edit_message_id)
}

fn chunk_outgoing(
    chat: i64,
    body: &str,
    markup: Option<Value>,
    edit_message_id: Option<i64>,
) -> Vec<Outgoing> {
    let (mark, rest) = body
        .strip_prefix(HTML_MARK)
        .map(|r| (HTML_MARK, r))
        .unwrap_or(("", body));
    let clean = sanitize_full(rest, &[]);
    let parts = status::split_telegram_text(&clean, status::TG_MSG_LIMIT);
    if parts.is_empty() {
        return vec![Outgoing {
            chat_id: chat,
            text: format!("{mark}(empty)"),
            markup,
            edit_message_id,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        }];
    }
    parts
        .into_iter()
        .enumerate()
        .map(|(i, text)| Outgoing {
            chat_id: chat,
            text: format!("{mark}{text}"),
            markup: if i == 0 { markup.clone() } else { None },
            edit_message_id: if i == 0 { edit_message_id } else { None },
            callback_toast: None,
            task_key: None,
            thread_id: None,
        })
        .collect()
}

#[derive(Debug, Clone)]
pub(super) struct RemoteHostStatus {
    pub(super) name: String,
    pub(super) draining: bool,
    pub(super) status: std::result::Result<Value, String>,
}

pub(super) fn fetch_remote_workers(cfg: &Config) -> Vec<RemoteHostStatus> {
    let remotes: Vec<&crate::hub_config::WorkerEntry> = cfg
        .workers
        .iter()
        .filter(|w| w.enabled && !w.local && !w.status_url.trim().is_empty())
        .collect();
    if remotes.is_empty() {
        return Vec::new();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = remotes
            .iter()
            .map(|w| {
                let name = w.name.clone();
                let draining = w.held();
                let url = w.status_url.clone();
                scope.spawn(move || RemoteHostStatus {
                    name,
                    draining,
                    status: crate::hub::http_status(&url, Duration::from_secs(3))
                        .map_err(|e| format!("{e:#}")),
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

fn task_matches_repo_filter(item: &Value, repo: Option<&str>) -> bool {
    let Some(r) = repo.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let item_repo = item.get("repo").and_then(Value::as_str).unwrap_or("");
    let key = item.get("key").and_then(Value::as_str).unwrap_or("");
    item_repo.eq_ignore_ascii_case(r)
        || key
            .to_ascii_lowercase()
            .starts_with(&format!("{}-", r.to_ascii_lowercase()))
}

fn item_link(item: &Value) -> Option<&str> {
    json_nonempty_str(item.get("pr_url"))
        .or_else(|| json_nonempty_str(item.get("issue_url")))
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
}

fn remote_task_detail(
    cfg: Option<&Config>,
    bucket: status::Bucket,
    item: &Value,
) -> Option<(String, String, Option<String>)> {
    let key = item.get("key").and_then(Value::as_str)?.trim();
    if key.is_empty() {
        return None;
    }
    let st = item.get("status").and_then(Value::as_str).unwrap_or("");
    let why = item
        .get("why")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let detail = match bucket {
        status::Bucket::Failing => {
            if !matches!(st, "needs_attention" | "failed") {
                return None;
            }
            let label = if st == "needs_attention" {
                match crate::notify::row_sent_back_to(cfg, item) {
                    Some(o) => format!("sent back to {o}"),
                    None => "needs you".to_string(),
                }
            } else {
                "failed".to_string()
            };
            let reason = status::first_line(why, 70);
            if reason.is_empty() {
                label
            } else {
                format!("{label}, {reason}")
            }
        }
        status::Bucket::Running => {
            let mut bits = Vec::new();
            if let Some(p) = json_nonempty_str(item.get("provider")) {
                bits.push(p.to_string());
            }
            if let Some(el) = json_nonempty_str(item.get("elapsed")) {
                bits.push(el.to_string());
            }
            if let Some(prog) = json_nonempty_str(item.get("progress")) {
                let p = status::first_line(prog, 50);
                if !p.is_empty() {
                    bits.push(p);
                }
            }
            if bits.is_empty() {
                "running".into()
            } else {
                format!("running ({})", bits.join(" · "))
            }
        }
        status::Bucket::Waiting => {
            let label = if st.is_empty() { "waiting" } else { st };
            let reason = status::first_line(why, 70);
            if reason.is_empty() {
                label.to_string()
            } else {
                format!("{label}, {reason}")
            }
        }
        status::Bucket::Done => {
            let out = json_nonempty_str(item.get("last_outcome")).unwrap_or("done");
            out.to_string()
        }
        status::Bucket::Other => return None,
    };
    let link = item_link(item).map(str::to_string);
    Some((key.to_string(), detail, link))
}

pub(super) fn format_other_hosts(
    cfg: Option<&Config>,
    workers: &[RemoteHostStatus],
    filter: status::GroupFilter,
    repo: Option<&str>,
    html: bool,
) -> String {
    if workers.is_empty() {
        return String::new();
    }
    let mut out = String::from(if html {
        "\n<b>Other hosts</b>\n"
    } else {
        "\nOther hosts\n"
    });
    let show_done = !filter.is_all() && filter.shows(status::Bucket::Done);
    let buckets = [
        status::Bucket::Failing,
        status::Bucket::Running,
        status::Bucket::Waiting,
        status::Bucket::Done,
    ];
    for w in workers {
        let drain = if w.draining { " (draining)" } else { "" };
        let v = match &w.status {
            Ok(v) => v,
            Err(_) => {
                if html {
                    out.push_str(&format!(
                        "• {}{} — <i>unreachable</i>\n",
                        html_escape(&w.name),
                        drain
                    ));
                } else {
                    out.push_str(&format!("• {}{} — unreachable\n", w.name, drain));
                }
                continue;
            }
        };
        let groups = status::groups_view(v);
        let mut rows: Vec<(String, String, Option<String>)> = Vec::new();
        for bucket in buckets {
            if !filter.shows(bucket) {
                continue;
            }
            if bucket == status::Bucket::Done && !show_done {
                continue;
            }
            let Some(items) = groups.get(bucket.json_key()).and_then(Value::as_array) else {
                continue;
            };
            for item in items {
                if !task_matches_repo_filter(item, repo) {
                    continue;
                }
                if let Some(row) = remote_task_detail(cfg, bucket, item) {
                    rows.push(row);
                }
            }
        }
        if rows.is_empty() {
            if html {
                out.push_str(&format!("• {}{} — idle\n", html_escape(&w.name), drain));
            } else {
                out.push_str(&format!("• {}{} — idle\n", w.name, drain));
            }
            continue;
        }
        if html {
            out.push_str(&format!("• <b>{}</b>{drain}\n", html_escape(&w.name)));
        } else {
            out.push_str(&format!("• {}{drain}\n", w.name));
        }
        let total = rows.len();
        for (key, detail, link) in rows.into_iter().take(8) {
            let link_suffix = link.as_deref().map(|u| format!(" {u}")).unwrap_or_default();
            if html {
                out.push_str(&format!(
                    "  • <code>{}</code> — {}{}\n",
                    html_escape(&key),
                    html_escape(&detail),
                    html_escape(&link_suffix),
                ));
            } else {
                out.push_str(&format!("  • {key} — {detail}{link_suffix}\n"));
            }
        }
        if total > 8 {
            out.push_str(&format!("  … {} more\n", total - 8));
        }
    }
    out
}

pub(super) fn format_status_query(shared: &Shared, q: &TgStatusQuery, html: bool) -> String {
    let cfg = shared.config.snapshot();
    let opts = crate::app::StatusJsonOpts {
        repo: q.repo.as_deref(),
        since_ts: match q.scope {
            TgStatusScope::Window(c) => c.since(Timestamp::now()),
            TgStatusScope::AllTime => None,
        },
        ..crate::app::StatusJsonOpts::default()
    };
    let v = shared.status_json_opts(&opts);
    let paused = shared.intake.paused.load(Ordering::Relaxed);
    let remote = if cfg.hub.enabled || !cfg.workers.is_empty() {
        fetch_remote_workers(&cfg)
    } else {
        Vec::new()
    };
    format_status_body_with(Some(&cfg), &v, paused, q, html, &remote)
}

/// Phone card for `/status`. The recent window is the last 24 hours (#403).
/// Repos and the 7-day cache block stay on `/repos` and `/usage`.
#[cfg(test)]
pub(super) fn format_status_body(v: &Value, paused: bool, q: &TgStatusQuery, html: bool) -> String {
    format_status_body_with(None, v, paused, q, html, &[])
}

pub(super) fn format_status_body_with(
    cfg: Option<&Config>,
    v: &Value,
    paused: bool,
    q: &TgStatusQuery,
    html: bool,
    remote: &[RemoteHostStatus],
) -> String {
    let now = Timestamp::now();
    let day_label = utc_tz().format_day_label(now);
    let scope = match q.scope {
        TgStatusScope::Window(c) => format!("{day_label} · {} (UTC)", c.label()),
        TgStatusScope::AllTime => "All (UTC)".to_string(),
    };
    let intake = if paused { "paused" } else { "on" };
    let mut out = String::new();
    if html {
        out.push_str(HTML_MARK);
        out.push_str(&format!(
            "<b>atr · {}</b> · intake {}\n",
            html_escape(&scope),
            intake
        ));
    } else {
        out.push_str(&format!("atr · {scope} · intake {intake}\n"));
    }
    if let Some(line) = v
        .get("host")
        .and_then(|h| h.get("line"))
        .and_then(|x| x.as_str())
    {
        if html {
            let esc = html_escape(line);
            out.push_str(&esc);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    let groups = status::groups_view(v);
    let tasks = html_task_sections(&groups, q.filter, q.full, html);
    if !tasks.is_empty() {
        out.push('\n');
        out.push_str(&tasks);
    }
    let other_hosts = format_other_hosts(cfg, remote, q.filter, q.repo.as_deref(), html);
    if !other_hosts.is_empty() {
        out.push_str(&other_hosts);
    }
    let providers = if html {
        format_status_providers_html(v)
    } else {
        format_status_providers(v)
    };
    if !providers.is_empty() {
        out.push_str(if html {
            "\n<b>Providers</b>\n"
        } else {
            "\nProviders\n"
        });
        out.push_str(&providers);
    }
    if matches!(q.scope, TgStatusScope::Window(_)) {
        let failing = v
            .get("hidden_older_failing")
            .and_then(|n| n.as_u64())
            .unwrap_or(0);
        let done = v
            .get("hidden_older_done")
            .and_then(|n| n.as_u64())
            .unwrap_or(0);
        if failing > 0 {
            let line = format!("History: {failing} older failed/attn (hidden)");
            if html {
                out.push_str(&format!("\n<i>{}</i>\n", html_escape(&line)));
            } else {
                out.push_str(&format!("\n{line}\n"));
            }
        } else if done > 0 {
            let line = format!("History: {done} older done (hidden)");
            if html {
                out.push_str(&format!("\n<i>{}</i>\n", html_escape(&line)));
            } else {
                out.push_str(&format!("\n{line}\n"));
            }
        }
    }
    out
}

fn html_task_sections(
    groups: &Value,
    filter: status::GroupFilter,
    full: bool,
    html: bool,
) -> String {
    if html {
        let plain = status::format_telegram_task_sections_opts(
            groups,
            filter,
            full,
            status::TG_MSG_LIMIT * 8,
        );
        htmlize_task_sections(&plain)
    } else {
        status::format_telegram_task_sections_opts(groups, filter, full, status::TG_MSG_LIMIT * 8)
    }
}

/// Turn the plain section renderer into Telegram HTML without truncating.
fn htmlize_task_sections(plain: &str) -> String {
    let mut out = String::new();
    for line in plain.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("• ") {
            if let Some((key, tail)) = rest.split_once(" — ") {
                out.push_str("• <code>");
                out.push_str(&html_escape(key));
                out.push_str("</code> — ");
                out.push_str(&html_escape(tail));
                out.push('\n');
            } else {
                out.push_str("• <code>");
                out.push_str(&html_escape(rest));
                out.push_str("</code>\n");
            }
        } else if trimmed.ends_with(')') && !trimmed.starts_with('…') && !trimmed.contains(" more")
        {
            out.push_str("<b>");
            out.push_str(&html_escape(trimmed));
            out.push_str("</b>\n");
        } else {
            out.push_str(&html_escape(trimmed));
            out.push('\n');
        }
    }
    out
}

fn status_keyboard(q: &TgStatusQuery) -> Value {
    let mark = |id: &str, label: &str, on: bool| {
        json!({
            "text": if on { format!("{label} ●") } else { label.to_string() },
            "callback_data": id,
        })
    };
    let recent = q.scope == TgStatusScope::recent() && q.filter.is_all();
    let running = q.filter.running && !q.filter.failing && !q.filter.done;
    let failed = q.filter.failing && !q.filter.running && !q.filter.done;
    let all = q.scope == TgStatusScope::AllTime && q.filter.is_all();
    json!({
        "inline_keyboard": [[
            mark(
                &format!("st:{}", crate::period::DEFAULT.token()),
                crate::period::DEFAULT.label(),
                recent,
            ),
            mark("st:run", "Running", running),
            mark("st:fail", "Failed (all)", failed),
            mark("st:all", "All", all),
        ], [
            {"text": "↻ Refresh", "callback_data": "st:refresh"},
        ]]
    })
}

pub(super) fn nav_outgoing(
    shared: &Shared,
    chat: i64,
    data: &str,
    edit: Option<i64>,
) -> Vec<Outgoing> {
    if let Some(q) = status_callback(data) {
        return status_outgoing(shared, chat, &q, edit);
    }
    if let Some(o) = tasks_nav_callback(&shared.config, &shared.db, chat, data, edit) {
        return vec![o];
    }
    if let Some(tok) = usage_callback(data) {
        return vec![super::commands::usage_outgoing(
            &shared.config,
            &shared.db,
            chat,
            &tok,
            None,
            edit,
        )];
    }
    if data == "ho:refresh" {
        return vec![super::commands::hosts_outgoing(shared, chat, edit)];
    }
    if let Some(o) = super::commands::help_callback(shared, chat, data, edit) {
        return vec![o];
    }
    vec![Outgoing {
        chat_id: chat,
        text: "unknown button".into(),
        markup: None,
        edit_message_id: None,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }]
}

pub(super) fn status_callback(data: &str) -> Option<TgStatusQuery> {
    let q = match data {
        "st:refresh" => parse_status_args(&[]),
        // `st:24h` (and `st:today`, the button of an older card).
        d if d
            .strip_prefix("st:")
            .and_then(crate::period::Choice::parse)
            .is_some_and(|c| crate::period::FIXED.contains(&c)) =>
        {
            parse_status_args(&[d.trim_start_matches("st:")])
        }
        "st:run" => TgStatusQuery {
            filter: status::GroupFilter::from_name("running").unwrap(),
            full: true,
            repo: None,
            scope: TgStatusScope::recent(),
        },
        "st:fail" => parse_status_args(&["failed"]),
        "st:all" => parse_status_args(&["all"]),
        _ => return None,
    };
    Some(q)
}

pub(super) fn json_nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(|x| x.as_str()).and_then(nonempty)
}

pub(super) fn nonempty(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() || t == "-" {
        None
    } else {
        Some(t)
    }
}

pub(super) fn on_off(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

pub(super) fn join_dot(parts: &[&str]) -> String {
    parts
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(super) fn repo_bullet(
    name: &str,
    github: Option<&str>,
    label: Option<&str>,
    on: bool,
) -> String {
    let gh = github.and_then(nonempty);
    let label = label.and_then(nonempty);
    let detail = match (gh, label) {
        (Some(g), Some(l)) => format!(" ({g}, {l})"),
        (Some(g), None) => format!(" ({g})"),
        (None, Some(l)) => format!(" ({l})"),
        (None, None) => String::new(),
    };
    format!("• {name}{detail} — {}\n", on_off(on))
}

/// `max_parallel = 0` defers the cap to host task-type slots.
fn provider_load(inflight: u64, max: u64) -> String {
    if max == 0 {
        format!("{inflight} (host slots)")
    } else {
        format!("{inflight}/{max}")
    }
}

pub(super) fn format_status_providers(v: &Value) -> String {
    let mut out = String::new();
    let Some(ps) = v.get("providers").and_then(|p| p.as_array()) else {
        return out;
    };
    for p in ps {
        let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("-");
        let on = p.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
        let inflight = p.get("inflight").and_then(|x| x.as_u64()).unwrap_or(0);
        let max = p.get("max_parallel").and_then(|x| x.as_u64()).unwrap_or(0);
        let mut bits = vec![
            on_off(on).to_string(),
            format!("{} busy", provider_load(inflight, max)),
        ];
        if let Some(model) = p.get("model").and_then(|x| x.as_str()) {
            if !model.is_empty() && model != "-" {
                bits.push(format!("model {model}"));
            }
        }
        if p.get("cooling").and_then(|x| x.as_bool()).unwrap_or(false) {
            bits.push("cooling".into());
        }
        if p.get("skip_new").and_then(|x| x.as_bool()).unwrap_or(false) {
            bits.push("skipping new".into());
        }
        if p.get("degraded").and_then(|x| x.as_bool()).unwrap_or(false) {
            bits.push("degraded".into());
        }
        if let Some(reset) = json_nonempty_str(p.get("quota_reset")).and_then(human_reset_date) {
            bits.push(format!("resets {reset}"));
        }
        let usage = p.get("usage").and_then(|x| x.as_str()).unwrap_or("");
        match human_usage_line(usage) {
            None => {
                bits.push("usage not reported".into());
                out.push_str(&format!("• {name} — {}\n", bits.join(" · ")));
            }
            Some(line) => {
                out.push_str(&format!("• {name} — {}\n  {line}\n", bits.join(" · ")));
            }
        }
    }
    out
}

/// Compact day+month from display-timezone stamps (`2026-10-15 07:00 Zone`)
/// or leftover ISO timestamps. None when missing.
pub(super) fn human_reset_date(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s == "-" {
        return None;
    }
    if let Some(date) = s.split_whitespace().next() {
        if let Ok(d) = Date::strptime("%Y-%m-%d", date) {
            return Some(day_month(&format!("{}", d.strftime("%d %b"))));
        }
    }
    if let Some(dt) = crate::rfc3339::parse_fixed(s) {
        return Some(day_month(&format!("{}", dt.strftime("%d %b"))));
    }
    if s.contains('T') && s.len() > 16 {
        return Some(s.chars().take(10).collect());
    }
    Some(s.to_string())
}

pub(super) fn day_month(padded: &str) -> String {
    padded.trim_start_matches('0').to_string()
}

/// Shared `format_provider_usage` text, compacted for a phone. None means
/// "not reported" (shown on the provider line, not indented).
pub(super) fn human_usage_line(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s == "-" {
        return None;
    }
    let s = s.strip_prefix("usage:").map(str::trim).unwrap_or(s);
    if s.eq_ignore_ascii_case("not reported") {
        return None;
    }
    let parts: Vec<String> = s
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(humanize_usage_part)
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

pub(super) fn humanize_usage_part(part: &str) -> String {
    let mut s = part.to_string();
    if let Some(i) = s.find(", resets ") {
        s.truncate(i);
    }
    s = s.replace(", window reset", "");
    s = s.replace("extra credits $", "extra $");
    s = s.replace(" used", "");
    if let Some(rest) = s.strip_prefix("weekly") {
        s = format!("week{rest}");
    }
    s = drop_whole_percent_decimals(&s);
    s.trim().to_string()
}

pub(super) fn drop_whole_percent_decimals(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(idx) = rest.find(".0%") {
        out.push_str(&rest[..idx]);
        out.push('%');
        rest = &rest[idx + 3..];
    }
    out.push_str(rest);
    out
}

const TASK_PAGE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TaskListScope {
    /// One of [`crate::period::FIXED`] (#403): 24 hours, 7 days, 30 days.
    Window(crate::period::Choice),
    Failed,
    All,
}

impl TaskListScope {
    fn recent() -> Self {
        TaskListScope::Window(crate::period::DEFAULT)
    }
}

fn parse_task_args(repo: Option<&str>) -> (TaskListScope, Option<String>, usize) {
    let Some(first) = repo.map(str::trim).filter(|s| !s.is_empty()) else {
        return (TaskListScope::recent(), None, 0);
    };
    match first.to_ascii_lowercase().as_str() {
        "all" => (TaskListScope::All, None, 0),
        "failed" | "fail" => (TaskListScope::Failed, None, 0),
        // `/tasks 7` and `/tasks 30` were the day tabs before the shared
        // windows; they keep that meaning here (elsewhere a bare number can
        // be a repo name).
        "7" => (TaskListScope::Window(crate::period::Choice::Days7), None, 0),
        "30" => (
            TaskListScope::Window(crate::period::Choice::Days30),
            None,
            0,
        ),
        w => match crate::period::Choice::parse(w).filter(|c| crate::period::FIXED.contains(c)) {
            Some(c) => (TaskListScope::Window(c), None, 0),
            None => (TaskListScope::recent(), Some(first.to_string()), 0),
        },
    }
}

pub(super) fn tasks_command_outgoing(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    arg: Option<&str>,
) -> Outgoing {
    let (scope, repo, page) = parse_task_args(arg);
    tasks_outgoing(config, db, chat, scope, repo.as_deref(), page, None)
}

pub(super) fn tasks_outgoing(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    scope: TaskListScope,
    repo: Option<&str>,
    page: usize,
    edit_message_id: Option<i64>,
) -> Outgoing {
    let (text, markup) = tasks_card(config, db, scope, repo, page);
    Outgoing {
        chat_id: chat,
        text,
        markup: Some(markup),
        edit_message_id,
        callback_toast: None,
        task_key: None,
        thread_id: None,
    }
}

fn tasks_card(
    config: &ConfigHandle,
    db: &Db,
    scope: TaskListScope,
    repo: Option<&str>,
    page: usize,
) -> (String, Value) {
    let cfg = config.snapshot();
    let utc = utc_tz();
    let now = Timestamp::now();
    let mut rows: Vec<crate::db::Task> = Vec::new();
    let mut older_hidden = 0usize;
    let mut failed_all = 0usize;
    for t in db.list_tasks().unwrap_or_default() {
        if let Some(f) = repo {
            if !cfg.task_matches_repo(&t, f) {
                continue;
            }
        }
        let updated = crate::rfc3339::parse(&t.updated);
        let sticky = t.status == "running" || t.status == "queued" || t.status == "held";
        let failing = matches!(
            t.status.as_str(),
            "failed" | "needs_attention" | "cancelled"
        );
        if failing {
            failed_all += 1;
        }
        let keep = match scope {
            TaskListScope::All => true,
            TaskListScope::Failed => failing,
            TaskListScope::Window(c) => {
                let since = c.since(now).unwrap_or(now);
                sticky || updated.is_some_and(|u| u >= since)
            }
        };
        if keep {
            rows.push(t);
        } else if matches!(scope, TaskListScope::Window(_)) {
            older_hidden += 1;
        }
    }
    let total = rows.len();
    let pages = total.div_ceil(TASK_PAGE).max(1);
    let page = page.min(pages - 1);
    let start = page * TASK_PAGE;
    let slice = if start < rows.len() {
        &rows[start..(start + TASK_PAGE).min(rows.len())]
    } else {
        &[]
    };
    let label = match scope {
        TaskListScope::Window(c) => c.label(),
        TaskListScope::Failed => "Failed",
        TaskListScope::All => "All",
    };
    let mut body = format!("<b>Tasks · {label} ({total}) · UTC</b>\n");
    if slice.is_empty() {
        body.push_str("\n(none)\n");
    }
    for (i, t) in slice.iter().enumerate() {
        let n = start + i + 1;
        let updated = crate::rfc3339::parse(&t.updated)
            .map(|u| utc.format_time_or_date(u, now))
            .unwrap_or_else(|| "-".into());
        let repo_name = cfg.task_repo_name(t);
        let bits = join_dot(&[
            nonempty(&repo_name).unwrap_or(""),
            t.provider.as_deref().and_then(nonempty).unwrap_or(""),
            status::display_status(&t.status),
            &updated,
        ]);
        body.push('\n');
        body.push_str(&format!("{n}. <code>{}</code>\n", html_escape(&t.key)));
        if !bits.is_empty() {
            body.push_str(&format!("   {}\n", html_escape(&bits)));
        }
    }
    let from = if total == 0 { 0 } else { start + 1 };
    let to = start + slice.len();
    body.push_str(&format!("\nShowing {from}–{to} of {total}"));
    if matches!(scope, TaskListScope::Window(_)) && older_hidden > 0 {
        body.push_str(&format!(" ({older_hidden} older hidden)"));
    }
    body.push('\n');
    let text = format!("{HTML_MARK}{}", sanitize_full(&body, &[]));
    let markup = tasks_keyboard(scope, page, pages, slice.len(), failed_all);
    (text, markup)
}

fn scope_token(scope: TaskListScope) -> &'static str {
    match scope {
        TaskListScope::Window(c) => c.token(),
        TaskListScope::Failed => "fail",
        TaskListScope::All => "all",
    }
}

/// A `ts:` / `ti:` token; `today` is on the buttons of an older card.
fn parse_scope_token(s: &str) -> Option<TaskListScope> {
    match s {
        "fail" => Some(TaskListScope::Failed),
        "all" => Some(TaskListScope::All),
        w => crate::period::Choice::parse(w)
            .filter(|c| crate::period::FIXED.contains(c))
            .map(TaskListScope::Window),
    }
}

fn tasks_keyboard(
    scope: TaskListScope,
    page: usize,
    pages: usize,
    shown: usize,
    failed_all: usize,
) -> Value {
    let tok = scope_token(scope);
    let mut inspect = Vec::new();
    for i in 0..shown.min(4) {
        inspect.push(json!({
            "text": format!("Inspect #{}", page * TASK_PAGE + i + 1),
            "callback_data": format!("ti:{tok}:{page}:{i}"),
        }));
    }
    let tab = |id: &str, label: String, on: bool| {
        json!({
            "text": if on { format!("{label} ●") } else { label },
            "callback_data": id,
        })
    };
    let mut rows = Vec::new();
    if !inspect.is_empty() {
        rows.push(Value::Array(inspect));
    }
    let mut tabs: Vec<Value> = crate::period::FIXED
        .iter()
        .map(|c| {
            tab(
                &format!("ts:{}:0", c.token()),
                c.label().into(),
                scope == TaskListScope::Window(*c),
            )
        })
        .collect();
    tabs.push(tab(
        "ts:fail:0",
        format!("Failed ({failed_all})"),
        scope == TaskListScope::Failed,
    ));
    tabs.push(tab("ts:all:0", "All".into(), scope == TaskListScope::All));
    rows.push(Value::Array(tabs));
    let mut nav = Vec::new();
    if page > 0 {
        nav.push(json!({
            "text": "◀ Prev",
            "callback_data": format!("ts:{tok}:{}", page - 1),
        }));
    }
    if page + 1 < pages {
        nav.push(json!({
            "text": "Next ▶",
            "callback_data": format!("ts:{tok}:{}", page + 1),
        }));
    }
    if !nav.is_empty() {
        rows.push(Value::Array(nav));
    }
    json!({ "inline_keyboard": rows })
}

pub(super) fn tasks_nav_callback(
    config: &ConfigHandle,
    db: &Db,
    chat: i64,
    data: &str,
    edit: Option<i64>,
) -> Option<Outgoing> {
    let mut parts = data.split(':');
    let kind = parts.next()?;
    if kind == "ts" {
        let scope = parse_scope_token(parts.next()?)?;
        let page: usize = parts.next()?.parse().unwrap_or(0);
        return Some(tasks_outgoing(config, db, chat, scope, None, page, edit));
    }
    if kind == "ti" {
        let scope = parse_scope_token(parts.next()?)?;
        let page: usize = parts.next()?.parse().unwrap_or(0);
        let idx: usize = parts.next()?.parse().unwrap_or(0);
        let key = task_key_at(config, db, scope, page, idx);
        let card = key.and_then(|k| super::task_card::task_card(config, db, &k));
        let (text, markup) = card.unwrap_or_else(|| ("that task is not on this page".into(), None));
        return Some(Outgoing {
            chat_id: chat,
            text,
            markup,
            edit_message_id: None,
            callback_toast: None,
            task_key: None,
            thread_id: None,
        });
    }
    None
}

fn task_key_at(
    config: &ConfigHandle,
    db: &Db,
    scope: TaskListScope,
    page: usize,
    idx: usize,
) -> Option<String> {
    let rows = listed_tasks(config, db, scope, None);
    let start = page * TASK_PAGE;
    rows.get(start + idx).map(|t| t.key.clone())
}

fn listed_tasks(
    config: &ConfigHandle,
    db: &Db,
    scope: TaskListScope,
    repo: Option<&str>,
) -> Vec<crate::db::Task> {
    let cfg = config.snapshot();
    let now = Timestamp::now();
    let mut rows = Vec::new();
    for t in db.list_tasks().unwrap_or_default() {
        if let Some(f) = repo {
            if !cfg.task_matches_repo(&t, f) {
                continue;
            }
        }
        let updated = crate::rfc3339::parse(&t.updated);
        let sticky = t.status == "running" || t.status == "queued" || t.status == "held";
        let failing = matches!(
            t.status.as_str(),
            "failed" | "needs_attention" | "cancelled"
        );
        let keep = match scope {
            TaskListScope::All => true,
            TaskListScope::Failed => failing,
            TaskListScope::Window(c) => {
                let since = c.since(now).unwrap_or(now);
                sticky || updated.is_some_and(|u| u >= since)
            }
        };
        if keep {
            rows.push(t);
        }
    }
    rows
}

fn format_status_providers_html(v: &Value) -> String {
    let mut out = String::new();
    let Some(ps) = v.get("providers").and_then(|p| p.as_array()) else {
        return out;
    };
    for p in ps {
        let name = p.get("name").and_then(|x| x.as_str()).unwrap_or("-");
        let on = p.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
        let inflight = p.get("inflight").and_then(|x| x.as_u64()).unwrap_or(0);
        let max = p.get("max_parallel").and_then(|x| x.as_u64()).unwrap_or(0);
        let cooling = p.get("cooling").and_then(|x| x.as_bool()).unwrap_or(false);
        let skip = p.get("skip_new").and_then(|x| x.as_bool()).unwrap_or(false);
        let degraded = p.get("degraded").and_then(|x| x.as_bool()).unwrap_or(false);
        let dot = if !on {
            "🔴"
        } else if cooling || skip || degraded {
            "🟡"
        } else {
            "🟢"
        };
        let mut bits = vec![on_off(on).to_string(), provider_load(inflight, max)];
        if cooling {
            bits.push("cooling".into());
        }
        if skip {
            bits.push("skipping new".into());
        }
        if degraded {
            bits.push("degraded".into());
        }
        let usage = p.get("usage").and_then(|x| x.as_str()).unwrap_or("");
        if let Some(line) = human_usage_line(usage) {
            bits.push(line);
        } else if on {
            bits.push("usage not reported".into());
        }
        let joined = bits.join(" · ");
        if let Some(reset) = json_nonempty_str(p.get("quota_reset")).and_then(human_reset_date) {
            if !joined.to_ascii_lowercase().contains("reset") {
                bits.push(format!("resets {reset}"));
            }
        }
        out.push_str(&format!(
            "{dot} {} — {}\n",
            html_escape(name),
            html_escape(&bits.join(" · "))
        ));
    }
    out
}

fn utc_tz() -> crate::tz::DisplayTz {
    crate::tz::DisplayTz::parse("UTC").expect("UTC")
}

/// `134k`, `2.2k`, `168.9M`, `1.2B`; plain digits under 1000.
pub(super) fn fmt_tokens(n: i64) -> String {
    let n = n.max(0) as f64;
    let (v, suffix) = if n >= 1e9 {
        (n / 1e9, "B")
    } else if n >= 1e6 {
        (n / 1e6, "M")
    } else if n >= 1e3 {
        (n / 1e3, "k")
    } else {
        return format!("{}", n as i64);
    };
    if v >= 100.0 {
        format!("{v:.0}{suffix}")
    } else {
        let s = format!("{v:.1}");
        format!("{}{suffix}", s.strip_suffix(".0").unwrap_or(&s))
    }
}

fn usage_period_token(spec: &str) -> Option<&'static str> {
    crate::usage::parse_period(spec)
        .ok()?
        .choice()
        .filter(|c| crate::period::FIXED.contains(c))
        .map(|c| c.token())
}

fn usage_keyboard(spec: &str) -> Value {
    let cur = usage_period_token(spec);
    let tab = |tok: &str, label: &str| {
        json!({
            "text": if cur == Some(tok) { format!("{label} ●") } else { label.to_string() },
            "callback_data": format!("us:{tok}"),
        })
    };
    // A custom card refreshes its own dates; the buttons are the fixed windows.
    let refresh = match cur {
        Some(t) => format!("us:r:{t}"),
        None => format!("us:r:{}", spec.trim()),
    };
    let mut row: Vec<Value> = crate::period::FIXED
        .iter()
        .map(|c| tab(c.token(), c.label()))
        .collect();
    row.push(json!({"text": "↻ Refresh", "callback_data": refresh}));
    json!({"inline_keyboard": [row]})
}

/// `us:<period>` / `us:r:<period>` taps: a fixed window (`us:today` from an
/// older card reads as 24 hours), or the dates of a custom card's refresh.
pub(super) fn usage_callback(data: &str) -> Option<String> {
    let tok = data.strip_prefix("us:")?;
    let tok = tok.strip_prefix("r:").unwrap_or(tok);
    if let Some(c) = crate::period::Choice::parse(tok).filter(|c| crate::period::FIXED.contains(c))
    {
        return Some(c.token().to_string());
    }
    // Dates (`2026-12-01..2026-12-09`) or another number of days (`14d`),
    // so the Refresh button of such a card works too.
    let plain = tok.len() <= 40
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    (plain && crate::usage::parse_period(tok).is_ok()).then(|| tok.to_string())
}

/// `/usage [period] [repo]` card: plan quotas first, then tokens and cache.
pub(super) fn format_usage_card(
    config: &ConfigHandle,
    db: &Db,
    spec: &str,
    repo: Option<&str>,
) -> (String, Option<Value>) {
    let period = match crate::usage::parse_period(spec) {
        Ok(p) => p,
        Err(e) => return (format!("usage: {e:#}"), None),
    };
    match crate::usage::report_filtered(config, db, &period, repo) {
        Ok(r) => {
            let mut body = format_usage_body(&r);
            // Plan quotas are per provider, not per repo; keep them on every card.
            let quotas = plan_quotas_html(config, db);
            let at = body
                .match_indices('\n')
                .nth(1)
                .map(|(i, _)| i + 1)
                .unwrap_or(body.len());
            body.insert_str(at, &format!("\n{quotas}"));
            (
                format!("{HTML_MARK}{}", sanitize_full(&body, &[])),
                Some(usage_keyboard(spec)),
            )
        }
        Err(e) => (format!("usage: {e:#}"), None),
    }
}

fn plan_quotas_html(config: &ConfigHandle, db: &Db) -> String {
    let cfg = config.snapshot();
    let tz = &cfg.display_timezone;
    let now = crate::clock::Clock::system().now();
    let mut out = String::from("<b>Plan quotas</b>\n");
    let mut none = Vec::new();
    for p in cfg.providers.iter().filter(|p| p.enabled) {
        let view = crate::reported::provider_usage_view(db, &p.name);
        let raw = crate::dashboard::dashboard_usage_line(&p.name, &view, tz, now);
        match human_usage_line(&raw) {
            Some(line) => out.push_str(&format!(
                "• {}: {}\n",
                html_escape(&p.name),
                html_escape(&line)
            )),
            None => none.push(p.name.clone()),
        }
    }
    if !none.is_empty() {
        out.push_str(&format!(
            "• {}: not reported\n",
            html_escape(&none.join(" / "))
        ));
    }
    out
}

pub(super) fn format_usage_body(report: &crate::usage::SavingsReport) -> String {
    let mut out = format!(
        "<b>📈 Usage · {}</b>\n{} → {} · {}\n",
        html_escape(&report.label),
        html_escape(&report.from),
        html_escape(&report.to),
        html_escape(&report.timezone)
    );
    out.push_str("\n<b>Tokens &amp; cache</b>\n");
    if report.by_provider.is_empty() {
        out.push_str("(no runs)\n");
    }
    for r in &report.by_provider {
        out.push_str(&format!(
            "• {} — {}\n",
            html_escape(&r.provider),
            usage_row_line(r, row_read(r))
        ));
    }
    // The total row has no kind: its "in" is each provider's own, summed.
    let read: i64 = report.by_provider.iter().map(row_read).sum();
    out.push_str(&format!(
        "\n<b>Total</b>: {}\n",
        usage_row_line(&report.total, read)
    ));
    let min = fmt_tokens(report.headline_min_input);
    out.push_str(&format!(
        "\nCache: headline {} (≥ {min} tokens) · first-run {} · resume {} · short {} ({} runs)\n",
        fmt_pct(report.headline.hit),
        fmt_pct(report.first_run.hit),
        fmt_pct(report.resume.hit),
        fmt_pct(report.short.hit),
        report.short.runs
    ));
    out
}

/// Everything a provider row read, by its kind's rule (`prompt_tokens`: a
/// codex input already holds its cache writes).
pub(super) fn row_read(r: &crate::usage::SavingsRow) -> i64 {
    crate::usage::prompt_tokens(&r.kind, r.input, r.cache_read, r.cache_write)
}

/// `219k in · 39% cached · 2.2k out · saved $0.06`, human units: the same
/// figures as a provider row on the hub dashboard (#403). `read` ("in") is
/// everything read ([`row_read`], or the providers' sum for the total).
pub(super) fn usage_row_line(r: &crate::usage::SavingsRow, read: i64) -> String {
    let input = format!("{} in", fmt_tokens(read));
    let cached = format!("{} cached", fmt_pct(r.hit));
    let output = format!("{} out", fmt_tokens(r.output));
    let saved = fmt_saved(r.saved_usd);
    join_dot(&[&input, &cached, &output, &saved])
}

pub(super) fn fmt_pct(h: Option<f64>) -> String {
    h.map(|x| format!("{:.0}%", x * 100.0))
        .unwrap_or_else(|| "-".into())
}

pub(super) fn fmt_saved(v: Option<f64>) -> String {
    v.map(|x| format!("saved ${x:.2}"))
        .unwrap_or_else(|| "saved -".into())
}

pub(super) fn format_repos(config: &ConfigHandle) -> String {
    let cfg = config.snapshot();
    let repos = cfg.effective_repos();
    let mut out = String::from("Repos\n");
    if repos.is_empty() {
        out.push_str("(none)\n");
    } else {
        for r in &repos {
            out.push_str(&repo_bullet(
                &r.name,
                nonempty(&r.github),
                nonempty(&r.label),
                r.enabled,
            ));
        }
    }
    sanitize(&out, &[])
}

pub(super) fn format_shadow(config: &ConfigHandle, db: &Db) -> String {
    let cfg = config.snapshot();
    let tz = &cfg.display_timezone;
    let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
    let rows = match db.list_shadow_results(None) {
        Ok(r) => r,
        Err(e) => return format!("shadow report: {e:#}"),
    };
    let mut out = format!("Shadow · {}\n", tz.label);
    if !names.is_empty() {
        out.push_str("\nUsage\n");
        let now = crate::clock::Clock::system().now();
        for name in &names {
            let raw = crate::reported::format_provider_usage(
                &crate::reported::provider_usage_view(db, name),
                tz,
                now,
            );
            let line = human_usage_line(&raw).unwrap_or_else(|| "not reported".into());
            out.push_str(&format!("• {name} — {line}\n"));
        }
    }
    let mut latest = BTreeMap::new();
    for r in &rows {
        latest.insert(r.task_key.clone(), r.clone());
    }
    let latest: Vec<_> = latest.into_values().collect();
    if latest.is_empty() {
        out.push_str("\n(no runs)\n");
        return sanitize(&out, &[]);
    }
    out.push_str("\nRuns\n");
    let mut tot_ms = 0i64;
    let mut tot_in = 0i64;
    let mut tot_out = 0i64;
    let mut tot_cr = 0i64;
    let mut tot_cw = 0i64;
    let mut tot_cost = 0.0;
    for r in &rows {
        tot_ms += r.duration_ms;
        tot_in += r.input;
        tot_out += r.output;
        tot_cr += r.cache_read;
        tot_cw += r.cache_write;
        tot_cost += r.cost_usd;
    }
    for r in &latest {
        let outcome = nonempty(&r.outcome).unwrap_or("-");
        out.push_str(&format!("• {} · {} — {outcome}\n", r.task_key, r.provider));
        let dur =
            crate::duration::format_duration(Duration::from_millis(r.duration_ms.max(0) as u64));
        out.push_str(&format!(
            "  {dur} · in {} · out {} · cache {}\n",
            r.input, r.output, r.cache_read
        ));
        let hit = r
            .cache_hit
            .map(|h| format!("hit {:.0}%", h * 100.0))
            .unwrap_or_else(|| "hit -".into());
        out.push_str(&format!("  {hit} · ${:.4}\n", r.cost_usd));
        if let Some(d) = nonempty(&r.diffstat) {
            out.push_str(&format!("  {d}\n"));
        }
        if let Some(v) = nonempty(&r.verify) {
            out.push_str(&format!("  verify {v}\n"));
        }
        if let Some(t) = nonempty(&r.tests) {
            let first = t.lines().next().unwrap_or(t);
            out.push_str(&format!("  tests {first}\n"));
        }
    }
    let tot_hit = hit_ratio_from_sums("claude", tot_in, tot_cr, tot_cw)
        .map(|h| format!("hit {:.0}%", h * 100.0))
        .unwrap_or_else(|| "hit -".into());
    let tot_dur = crate::duration::format_duration(Duration::from_millis(tot_ms.max(0) as u64));
    out.push_str(&format!(
        "\nTotals · {} runs\n{tot_dur} · in {tot_in} · out {tot_out} · cache {tot_cr}\n{tot_hit} · ${tot_cost:.4}\n",
        rows.len()
    ));
    for r in &latest {
        if db.session_prefix_changed(&r.task_key).unwrap_or(false) {
            out.push_str(&format!("cache prefix changed · {}\n", r.task_key));
        }
    }
    sanitize(&out, &[])
}

pub(super) fn format_providers(config: &ConfigHandle, db: &Db) -> String {
    let cfg = config.snapshot();
    let mut out = String::from("Providers\n");
    // Config load refuses an empty `[[provider]]` list, so the `Chat:`
    // line below is always there in practice.
    if cfg.providers.is_empty() {
        out.push_str("(none)\n");
        return sanitize(&out, &[]);
    }
    for p in &cfg.providers {
        let over = db.enabled_override(&p.name).ok().flatten();
        let en = over.unwrap_or(p.enabled);
        let mut line = format!("• {} · {} · {}", p.name, p.kind, on_off(en));
        if let Some(o) = over {
            if o != p.enabled {
                line.push_str(&format!(" (config {})", on_off(p.enabled)));
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    for list in cfg.class_lists() {
        out.push_str(&list.line());
        out.push('\n');
    }
    out.push_str(&chat_providers_line(&cfg));
    out.push('\n');
    sanitize(&out, &[])
}

/// What starts the chat assistant's line in `/providers` (#500).
pub const CHAT_PROVIDERS_PREFIX: &str = "Chat: ";

/// The order the chat assistant tries providers in (`[telegram.assistant]
/// providers`, else its single `provider`, else the first available one),
/// as one `/providers` line: `Chat: grok > agy > spark`.
pub fn chat_providers_line(cfg: &Config) -> String {
    format!(
        "{CHAT_PROVIDERS_PREFIX}{}",
        cfg.telegram.assistant.display()
    )
}

fn digest_task_link(cfg: &Config, t: &crate::db::Task) -> String {
    let pr = t.result_pr_url.trim();
    if pr.starts_with("http://") || pr.starts_with("https://") {
        return pr.to_string();
    }
    super::alert::issue_url_for_task(cfg, t).unwrap_or_default()
}

fn digest_task_reason(t: &crate::db::Task) -> String {
    let why = if t.status == "held" || t.status == "queued" {
        status::waiting_why(t)
    } else {
        status::failing_why(&t.result_text, None)
    };
    let line = status::first_line(&why, 70);
    if !line.is_empty() {
        return line;
    }
    status::first_line(&t.title, 70)
}

fn append_digest_list(out: &mut String, heading: &str, items: Vec<String>) {
    if items.is_empty() {
        return;
    }
    let total = items.len();
    out.push_str(&format!("\n{heading} ({total})\n"));
    for line in items.iter().take(10) {
        out.push_str(line);
        out.push('\n');
    }
    if total > 10 {
        out.push_str(&format!("… {} more\n", total - 10));
    }
}

pub fn daily_summary_text(shared: &Shared) -> String {
    let cfg = shared.config.snapshot();
    let tz =
        super::notify_batch::parse_daily_spec(&cfg.telegram.daily_summary, &cfg.display_timezone)
            .map(|(_, _, z)| z)
            .unwrap_or_else(|| cfg.display_timezone.clone());
    daily_summary_text_for(shared, &tz)
}

pub(crate) fn daily_summary_text_for(shared: &Shared, tz: &crate::tz::DisplayTz) -> String {
    let cfg = shared.config.snapshot();
    let day = tz.today();
    let tasks = shared.db.list_tasks().unwrap_or_default();
    // The shared default window (#403): the last 24 hours, not the calendar day.
    let window = crate::period::DEFAULT;
    let since = window
        .since(Timestamp::now())
        .unwrap_or_else(Timestamp::now);
    let is_today = |t: &crate::db::Task| {
        crate::rfc3339::parse(&t.updated)
            .map(|u| u >= since)
            .unwrap_or(false)
    };
    let visible: Vec<&crate::db::Task> = tasks
        .iter()
        .filter(|t| !is_assistant_key(&t.key) && !crate::tui::is_tui_key(&t.key))
        .collect();
    let done = visible
        .iter()
        .filter(|t| matches!(t.status.as_str(), "done" | "waiting") && is_today(t))
        .count();
    let failed = visible
        .iter()
        .filter(|t| matches!(t.status.as_str(), "failed" | "needs_attention") && is_today(t))
        .count();
    let running = visible.iter().filter(|t| t.status == "running").count();
    let held = visible
        .iter()
        .filter(|t| matches!(t.status.as_str(), "held" | "queued"))
        .count();
    let mut out = format!("daily {day} ({})\n", tz.label);
    out.push_str(&format!(
        "tasks in the {}: done={done} failed={failed} · now: running={running} queued={held}\n",
        window.phrase()
    ));

    // #424: a needs_attention task its repo owner has goes in its own list,
    // "Sent back", not under "Needs you".
    let mut needs_you: Vec<String> = Vec::new();
    let mut sent_back: Vec<String> = Vec::new();
    for t in visible
        .iter()
        .filter(|t| matches!(t.status.as_str(), "needs_attention" | "failed") && is_today(t))
    {
        let reason = digest_task_reason(t);
        let owner = crate::notify::task_sent_back_to(&cfg, &shared.db, t);
        let state = match (&owner, t.status.as_str()) {
            (Some(o), _) => format!("sent back to {o}"),
            (None, "needs_attention") => "needs you".to_string(),
            (None, _) => "failed".to_string(),
        };
        let link = digest_task_link(&cfg, t);
        let mut line = format!("• {} — {state}", t.key);
        if !reason.is_empty() {
            line.push_str(&format!(", {reason}"));
        }
        if !link.is_empty() {
            line.push_str(&format!(" {link}"));
        }
        if owner.is_some() {
            sent_back.push(line);
        } else {
            needs_you.push(line);
        }
    }
    append_digest_list(&mut out, "Needs you", needs_you);
    append_digest_list(&mut out, "Sent back", sent_back);

    let still_open: Vec<String> = visible
        .iter()
        .filter(|t| matches!(t.status.as_str(), "running" | "queued" | "held"))
        .map(|t| {
            let reason = digest_task_reason(t);
            let link = digest_task_link(&cfg, t);
            let mut s = format!("• {} — {}", t.key, t.status);
            if !reason.is_empty() {
                s.push_str(&format!(", {reason}"));
            }
            if !link.is_empty() {
                s.push_str(&format!(" {link}"));
            }
            s
        })
        .collect();
    append_digest_list(&mut out, "Still open", still_open);

    let done_lines: Vec<String> = visible
        .iter()
        .filter(|t| matches!(t.status.as_str(), "done" | "waiting") && is_today(t))
        .map(|t| {
            let last_outcome = shared
                .db
                .list_runs(Some(&t.key))
                .ok()
                .and_then(|rs| rs.into_iter().last())
                .and_then(|r| r.outcome);
            let label = match last_outcome
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(o) => o.to_string(),
                None => "done".into(),
            };
            let title = status::first_line(&t.title, 70);
            let link = digest_task_link(&cfg, t);
            let mut s = format!("• {} — {label}", t.key);
            if !title.is_empty() {
                s.push_str(&format!(" · {title}"));
            }
            if !link.is_empty() {
                s.push_str(&format!(" {link}"));
            }
            s
        })
        .collect();
    append_digest_list(&mut out, "Done", done_lines);

    if cfg.hub.enabled || !cfg.workers.is_empty() {
        let remote = fetch_remote_workers(&cfg);
        let hosts =
            format_other_hosts(Some(&cfg), &remote, status::GroupFilter::all(), None, false);
        if !hosts.is_empty() {
            out.push_str(&hosts);
        }
    }

    // The provider lines cover the same window as the task line above: the
    // rows recorded (and runs started) since `since`, not the calendar day.
    let usage = shared
        .db
        .usage_by_day_range_since(&tz.day(since), &day, tz, None, Some(since))
        .unwrap_or_default();
    let mut runs = shared
        .db
        .runs_on_day(tz, &tz.day(since))
        .unwrap_or_default();
    if tz.day(since) != day {
        runs.extend(shared.db.runs_on_day(tz, &day).unwrap_or_default());
    }
    runs.retain(|r| crate::tz::DisplayTz::parse_utc(&r.started).is_some_and(|t| t >= since));
    let now = crate::clock::Clock::system().now();
    if !cfg.providers.is_empty() {
        out.push_str("\nProviders\n");
    }
    for p in &cfg.providers {
        let rows = usage.iter().filter(|r| r.provider == p.name);
        let (input, cache_read, cache_write, cost) = rows.fold((0, 0, 0, 0.0), |a, r| {
            (
                a.0 + r.input,
                a.1 + r.cache_read,
                a.2 + r.cache_write,
                a.3 + r.cost_usd,
            )
        });
        let hit = hit_ratio_from_sums(&p.kind, input, cache_read, cache_write)
            .map(|h| format!("{:.0}%", h * 100.0))
            .unwrap_or_else(|| "-".into());
        let ok = runs
            .iter()
            .filter(|r| r.provider == p.name && r.outcome.as_deref() == Some("success"))
            .count();
        let fail = runs
            .iter()
            .filter(|r| {
                r.provider == p.name
                    && matches!(
                        r.outcome.as_deref(),
                        Some("failed" | "needs_attention" | "verify_failed")
                    )
            })
            .count();
        let view = crate::reported::provider_usage_view(&shared.db, &p.name);
        let raw_plan = crate::dashboard::dashboard_usage_line(&p.name, &view, tz, now);
        let plan_suffix = human_usage_line(&raw_plan)
            .map(|l| format!(" · {l}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{} ${:.2} hit={hit} ok={ok} fail={fail}{plan_suffix}\n",
            p.name, cost
        ));
    }
    let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config.path));
    let redacted = crate::dashboard::redact_secret_values(&out, &secrets);
    sanitize_full(&redacted, &[])
}

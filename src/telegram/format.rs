use super::*;

pub(super) struct TgStatusQuery {
    pub(super) filter: status::GroupFilter,
    pub(super) full: bool,
    pub(super) repo: Option<String>,
}

pub(super) fn parse_status_args(rest: &[&str]) -> TgStatusQuery {
    let Some(first) = rest.first().copied().filter(|s| !s.is_empty()) else {
        return TgStatusQuery {
            filter: status::GroupFilter::all(),
            full: false,
            repo: None,
        };
    };
    if let Some(filter) = status::GroupFilter::from_name(first) {
        let full = true;
        let repo = rest
            .get(1)
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return TgStatusQuery { filter, full, repo };
    }
    TgStatusQuery {
        filter: status::GroupFilter::all(),
        full: false,
        repo: Some(first.to_string()),
    }
}

pub(super) fn format_status(shared: &Shared, args: &[&str]) -> String {
    let q = parse_status_args(args);
    format_status_query(shared, &q)
}

pub(super) fn status_messages(shared: &Shared, chat: i64, cmd: &str) -> Vec<Outgoing> {
    let rest: Vec<&str> = cmd.split_whitespace().skip(1).collect();
    let q = parse_status_args(&rest);
    let body = format_status_query(shared, &q);
    status::split_telegram_text(&body, status::TG_MSG_LIMIT)
        .into_iter()
        .map(|text| Outgoing {
            chat_id: chat,
            text,
            markup: None,
        })
        .collect()
}

pub(super) fn format_status_query(shared: &Shared, q: &TgStatusQuery) -> String {
    let v = shared.status_json_filtered(q.repo.as_deref());
    let tz = shared.config.read().unwrap().display_timezone.label.clone();
    let paused = shared.intake_paused.load(Ordering::Relaxed);
    sanitize(
        &format_status_body(&v, &tz, paused, q.repo.as_deref(), q.filter, q.full),
        &[],
    )
}

/// Phone-readable `/status` body. Facts come from `status_json`; this only
/// changes presentation (no `en=` / `in=` jargon, human dates, usage indented).
pub(super) fn format_status_body(
    v: &Value,
    tz: &str,
    paused: bool,
    repo: Option<&str>,
    filter: status::GroupFilter,
    full: bool,
) -> String {
    let mut out = format!(
        "atr · {tz} · intake {}\n",
        if paused { "paused" } else { "on" }
    );
    let repos = format_status_repos(v, repo);
    if !repos.is_empty() {
        out.push_str("\nRepos\n");
        out.push_str(&repos);
    }
    let providers = format_status_providers(v);
    if !providers.is_empty() {
        out.push_str("\nProviders\n");
        out.push_str(&providers);
    }
    if let Some(c) = v.get("cache") {
        out.push_str("\nCache\n");
        out.push_str(&format_status_cache(c));
    }
    if let Some(line) = v
        .get("host")
        .and_then(|h| h.get("line"))
        .and_then(|x| x.as_str())
    {
        out.push('\n');
        out.push_str(line);
        out.push('\n');
    }
    let groups = status::groups_view(v);
    let budget = MAX_TEXT.saturating_sub(out.len().saturating_add(1));
    let tasks = status::format_telegram_task_sections_opts(&groups, filter, full, budget);
    if !tasks.is_empty() {
        out.push('\n');
        out.push_str(&tasks);
    }
    out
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

pub(super) fn format_status_repos(v: &Value, repo: Option<&str>) -> String {
    let mut out = String::new();
    let Some(repos) = v.get("repos").and_then(|p| p.as_array()) else {
        return out;
    };
    for r in repos {
        if let Some(f) = repo {
            if r.get("name").and_then(|x| x.as_str()) != Some(f)
                && r.get("github").and_then(|x| x.as_str()) != Some(f)
            {
                continue;
            }
        }
        let name = r.get("name").and_then(|x| x.as_str()).unwrap_or("-");
        let on = r.get("enabled").and_then(|x| x.as_bool()).unwrap_or(false);
        out.push_str(&repo_bullet(
            name,
            json_nonempty_str(r.get("github")),
            json_nonempty_str(r.get("label")),
            on,
        ));
    }
    out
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
        let mut bits = vec![on_off(on).to_string(), format!("{inflight}/{max} busy")];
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

pub(super) fn format_status_cache(cache: &Value) -> String {
    let pct = |k: &str| {
        cache
            .get(k)
            .and_then(|v| v.as_f64())
            .map(|x| format!("{:.0}%", x * 100.0))
            .unwrap_or_else(|| "-".into())
    };
    format!(
        "headline {} · first-run {} · resume {} · short {}\n",
        pct("headline_hit"),
        pct("first_run_hit"),
        pct("resume_hit"),
        pct("short_hit"),
    )
}

pub(super) fn format_tasks(shared: &Shared, repo: Option<&str>) -> String {
    let cfg = shared.config.read().unwrap().clone();
    let tz = &cfg.display_timezone;
    let mut out = format!("Tasks · {}\n", tz.label);
    let mut n = 0;
    for t in shared.db.list_tasks().unwrap_or_default() {
        if let Some(f) = repo {
            if !cfg.task_matches_repo(&t, f) {
                continue;
            }
        }
        n += 1;
        out.push('\n');
        out.push_str(&format!(
            "• {} — {}\n",
            t.key,
            status::display_status(&t.status)
        ));
        let repo_name = cfg.task_repo_name(&t);
        let bits = join_dot(&[
            nonempty(&repo_name).unwrap_or(""),
            nonempty(&t.role).unwrap_or(""),
            t.provider.as_deref().and_then(nonempty).unwrap_or(""),
        ]);
        if !bits.is_empty() {
            out.push_str(&format!("  {bits}\n"));
        }
        out.push_str(&format!("  {}\n", tz.format_str(&t.updated)));
    }
    if n == 0 {
        out.push_str("(none)\n");
    }
    sanitize(&out, &[])
}

pub(super) fn format_task(shared: &Shared, key: &str) -> String {
    if key.is_empty() {
        return "usage: /task <key>".into();
    }
    let cfg = shared.config.read().unwrap().clone();
    let tz = &cfg.display_timezone;
    let Some(t) = shared.db.get_task(key).ok().flatten() else {
        return format!("unknown task {key}");
    };
    let last = shared
        .db
        .list_runs(Some(key))
        .ok()
        .and_then(|r| r.into_iter().last());
    let mut out = format!("{key} — {}\n", status::display_status(&t.status));
    let repo = cfg.task_repo_name(&t);
    let bits = join_dot(&[
        nonempty(&repo).unwrap_or(""),
        nonempty(&t.role).unwrap_or(""),
        t.provider.as_deref().and_then(nonempty).unwrap_or(""),
    ]);
    if !bits.is_empty() {
        out.push_str(&format!("{bits}\n"));
    }
    if let Some(title) = nonempty(&t.title) {
        out.push_str(&format!("{title}\n"));
    }
    if let Some(parent) = t.parent_key.as_deref().and_then(nonempty) {
        out.push_str(&format!("parent {parent}\n"));
    }
    if t.shadow {
        out.push_str("shadow\n");
    }
    out.push_str(&format!("updated {}\n", tz.format_str(&t.updated)));
    if let Ok(kids) = shared.db.children_of(key) {
        if !kids.is_empty() {
            out.push_str("\nChildren\n");
            for c in kids {
                out.push_str(&format!(
                    "• {} — {}\n",
                    c.key,
                    status::display_status(&c.status)
                ));
            }
        }
    }
    if let Some(r) = last {
        let ended = tz.format_opt(r.ended.as_deref());
        out.push_str(&format!(
            "\nLast run {}\n",
            join_dot(&[
                r.outcome.as_deref().and_then(nonempty).unwrap_or("-"),
                &ended,
            ])
        ));
    }
    sanitize(&out, &[])
}

pub(super) fn format_usage(shared: &Shared, spec: &str, repo: Option<&str>) -> String {
    let period = match crate::usage::parse_period(spec) {
        Ok(p) => p,
        Err(e) => return format!("usage: {e:#}"),
    };
    match crate::usage::report_filtered(shared, &period, repo) {
        Ok(r) => sanitize(&format_usage_body(&r), &[]),
        Err(e) => format!("usage: {e:#}"),
    }
}

pub(super) fn format_usage_body(report: &crate::usage::SavingsReport) -> String {
    let mut out = format!(
        "Usage · {}\n{} → {} · {}\n",
        report.period, report.from, report.to, report.timezone
    );
    for r in &report.by_provider {
        out.push_str(&format!("\n• {}\n  {}\n", r.provider, usage_row_lines(r)));
        out.push_str(&format!("  {}\n", usage_saved_line(r)));
    }
    out.push_str(&format!(
        "\nTotal\n{}\n{}\n",
        usage_row_lines(&report.total),
        usage_saved_line(&report.total)
    ));
    let min = report.headline_min_input;
    out.push_str(&format!(
        "\nCache\nheadline {} (≥ {min} tokens) · first-run {} · resume {}\nshort {} ({} runs)\n",
        fmt_pct(report.headline.hit),
        fmt_pct(report.first_run.hit),
        fmt_pct(report.resume.hit),
        fmt_pct(report.short.hit),
        report.short.runs
    ));
    out
}

pub(super) fn usage_row_lines(r: &crate::usage::SavingsRow) -> String {
    let input = format!("in {}", r.input);
    let cached = format!("cached {}", r.cache_read);
    let write = format!("write {}", r.cache_write);
    let output = format!("out {}", r.output);
    join_dot(&[&input, &cached, &write, &output])
}

pub(super) fn usage_saved_line(r: &crate::usage::SavingsRow) -> String {
    let hit = format!("hit {}", fmt_pct(r.hit));
    let saved = fmt_saved(r.saved_usd);
    join_dot(&[&hit, &saved])
}

pub(super) fn fmt_pct(h: Option<f64>) -> String {
    h.map(|x| format!("{:.0}%", x * 100.0))
        .unwrap_or_else(|| "-".into())
}

pub(super) fn fmt_saved(v: Option<f64>) -> String {
    v.map(|x| format!("saved ${x:.4}"))
        .unwrap_or_else(|| "saved -".into())
}

pub(super) fn format_repos(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap().clone();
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

pub(super) fn format_shadow(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap().clone();
    let tz = &cfg.display_timezone;
    let names: Vec<&str> = cfg.providers.iter().map(|p| p.name.as_str()).collect();
    let rows = match shared.db.list_shadow_results(None) {
        Ok(r) => r,
        Err(e) => return format!("shadow report: {e:#}"),
    };
    let mut out = format!("Shadow · {}\n", tz.label);
    if !names.is_empty() {
        out.push_str("\nUsage\n");
        let now = crate::clock::Clock::system().now();
        for name in &names {
            let raw = crate::reported::format_provider_usage(
                &crate::reported::provider_usage_view(&shared.db, name),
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
        if shared
            .db
            .session_prefix_changed(&r.task_key)
            .unwrap_or(false)
        {
            out.push_str(&format!("cache prefix changed · {}\n", r.task_key));
        }
    }
    sanitize(&out, &[])
}

pub(super) fn format_providers(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap().clone();
    let mut out = String::from("Providers\n");
    if cfg.providers.is_empty() {
        out.push_str("(none)\n");
        return sanitize(&out, &[]);
    }
    for p in &cfg.providers {
        let over = shared.db.enabled_override(&p.name).ok().flatten();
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
    sanitize(&out, &[])
}

pub fn daily_summary_text(shared: &Shared) -> String {
    let cfg = shared.config.read().unwrap().clone();
    let tz = &cfg.display_timezone;
    let day = tz.today();
    let tasks = shared.db.list_tasks().unwrap_or_default();
    let idle = tasks.iter().filter(|t| t.status == "waiting").count();
    let attn = tasks
        .iter()
        .filter(|t| t.status == "needs_attention")
        .count();
    let running = tasks.iter().filter(|t| t.status == "running").count();
    let held = tasks.iter().filter(|t| t.status == "held").count();
    let mut out = format!("daily {day} ({})\n", tz.label);
    out.push_str(&format!(
        "tasks idle={idle} needs_attention={attn} held={held} running={running}\n"
    ));
    let usage = shared.db.usage_by_day_tz(1, tz).unwrap_or_default();
    let runs = shared.db.runs_on_day(tz, &day).unwrap_or_default();
    for p in &cfg.providers {
        let u = usage.iter().find(|r| r.provider == p.name && r.day == day);
        let hit = u
            .and_then(|u| hit_ratio_from_sums(&p.kind, u.input, u.cache_read, u.cache_write))
            .map(|h| format!("{:.0}%", h * 100.0))
            .unwrap_or_else(|| "-".into());
        let cost = u.map(|u| u.cost_usd).unwrap_or(0.0);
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
        out.push_str(&format!(
            "{} ${:.2} hit={hit} ok={ok} fail={fail}\n",
            p.name, cost
        ));
    }
    sanitize(&out, &[])
}

use crate::app::Shared;
use crate::config::Config;
use crate::db::Db;
use crate::providers::hit_ratio_from_sums;
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use jiff::{SignedDuration, Timestamp};
use serde_json::{json, Value};

const PAGE: &str = include_str!("dashboard.html");
const LOG_LINES: usize = 50;

static STARTED: std::sync::OnceLock<Timestamp> = std::sync::OnceLock::new();

/// Remember process start for the dashboard uptime badge (first call wins).
pub fn mark_started() {
    let _ = STARTED.set(Timestamp::now());
}

/// When this process started serving, if it has.
pub fn started() -> Option<Timestamp> {
    STARTED.get().copied()
}

pub fn extra_bind(listen: &str, bind: &str) -> Option<String> {
    let bind = bind.trim();
    if bind.is_empty() || is_loopback_host(bind) {
        return None;
    }
    let (host, port) = split_host_port(listen)?;
    let norm_host = host.trim_matches(['[', ']']);
    let norm_bind = bind.trim_matches(['[', ']']);
    if norm_host.eq_ignore_ascii_case(norm_bind) {
        return None;
    }
    if let Ok(ip) = norm_bind.parse::<std::net::IpAddr>() {
        if let Ok(port_num) = port.parse::<u16>() {
            let sa = std::net::SocketAddr::new(ip, port_num);
            if sa.ip().is_loopback() {
                return None;
            }
            return Some(sa.to_string());
        }
        return Some(match ip {
            std::net::IpAddr::V6(_) => format!("[{ip}]:{port}"),
            std::net::IpAddr::V4(_) => format!("{ip}:{port}"),
        });
    }
    Some(format!("{bind}:{port}"))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

fn split_host_port(listen: &str) -> Option<(&str, &str)> {
    let listen = listen.trim();
    if let Some(rest) = listen.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        return Some((h, p));
    }
    listen.rsplit_once(':')
}

/// What this process serves at `/`, and who may read this machine's own page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// A hub: `/` is the hub dashboard for every worker. This machine's own
    /// page moves to `/machine` and answers local requests only.
    Hub,
    /// Plain atr (no hub, not `--role worker`): `/` is this machine's page.
    Machine,
    /// `--role worker` (#242): `/` is the worker's own small page
    /// (`crate::worker_page`), local requests only. `full` is
    /// `[dashboard] worker_page = true`: this machine's full page also answers
    /// at `/machine`, local requests only. Without it the full page is 404.
    Worker { full: bool },
    /// No page: `[dashboard] enabled = false`.
    Off,
}

pub fn surface(cfg: &Config, role: crate::app::Role) -> Surface {
    if !cfg.dashboard.enabled {
        Surface::Off
    } else if cfg.hub.enabled && role.runs_hub() {
        Surface::Hub
    } else if role == crate::app::Role::Worker {
        Surface::Worker {
            full: cfg.dashboard.worker_page,
        }
    } else {
        Surface::Machine
    }
}

/// True for a request made on this machine itself: a loopback `Host` and no
/// proxy headers. Tailscale Serve (and any reverse proxy) keeps the public
/// `Host` and adds `X-Forwarded-*`, so a request that came over the tailnet
/// is not local even though it reaches the loopback listener.
pub fn is_local_request(headers: &axum::http::HeaderMap) -> bool {
    const PROXY: [&str; 5] = [
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
        "forwarded",
        "tailscale-user-login",
    ];
    if PROXY.iter().any(|h| headers.contains_key(*h)) {
        return false;
    }
    match headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        Some(host) => {
            let h = host.trim();
            let name = match h.strip_prefix('[') {
                Some(rest) => rest.split(']').next().unwrap_or(""),
                None => h.rsplit_once(':').map(|(a, _)| a).unwrap_or(h),
            };
            is_loopback_host(name)
        }
        None => true,
    }
}

/// [`is_local_request`], and the connection itself came from this machine
/// when the listener knows its peer (`atr serve` does). A `listen` on another
/// interface therefore never serves a local-only page, whatever `Host` says.
pub fn is_local(headers: &axum::http::HeaderMap, peer: Option<std::net::SocketAddr>) -> bool {
    peer.is_none_or(|p| p.ip().to_canonical().is_loopback()) && is_local_request(headers)
}

fn not_here(text: &'static str) -> Response {
    (StatusCode::NOT_FOUND, text).into_response()
}

const NO_FULL_PAGE_WORKER: &str = "no full dashboard on a worker: open the hub dashboard (this worker's own small page is http://127.0.0.1:<port>/ on the machine itself, and it still answers /status)";
const WORKER_LOCAL_ONLY: &str = "a worker's page answers on the machine itself only (http://127.0.0.1:<port>/); open the hub dashboard (this machine still answers /status)";
const LOCAL_ONLY: &str = "this machine's page answers on the machine itself only (http://127.0.0.1:<port>/machine); the hub dashboard shows every machine";

/// This machine's full page; with an assistant roster (#673) it links to it.
fn machine_page(shared: &Shared) -> Response {
    let roster = shared.config.read().has_bots();
    let page = crate::roster_page::with_link(PAGE, "</header>", roster).into_owned();
    (
        StatusCode::OK,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'",
            ),
        ],
        Html(page),
    )
        .into_response()
}

fn surface_of(shared: &Shared) -> Surface {
    surface(&shared.config.read(), shared.role())
}

const OFF: &str = "dashboard disabled";

/// Query flag asking a server-rendered status page for its inner HTML fragment
/// (`?fragment=1`) so the inline updater can replace content in place.
pub(crate) fn is_fragment_query(query: Option<&str>) -> bool {
    query.is_some_and(|q| {
        q.split('&')
            .any(|pair| matches!(pair.split_once('='), Some(("fragment", "1" | "true"))))
    })
}

/// Header marking a server-rendered HTML fragment response so the inline
/// updater ignores unexpected full pages (for example, a proxy login page).
pub(crate) const FRAGMENT_HEADER: header::HeaderName =
    header::HeaderName::from_static("x-atr-fragment");

/// Small inline script shared by server-rendered pages (`/`, `/roster`) to
/// update `#content` in place instead of using a fast `<meta http-equiv="refresh">`.
///
/// Guarantees:
/// - one chained `setTimeout` timer at a time (no overlapping intervals),
/// - at most one in-flight fetch (skipped if one is running; aborted on hide),
/// - pauses while `document.hidden` and refreshes once on becoming visible,
/// - no per-update listeners (one `visibilitychange` listener on `document`),
/// - skips DOM replacement when the fragment HTML did not change.
pub(crate) fn fragment_refresh_script(secs: u32) -> String {
    format!(
        r#"<script>
(() => {{
  const every = {secs} * 1000;
  const root = document.getElementById("content");
  const err = document.getElementById("err");
  if (!root) return;
  let timer = null;
  let ctrl = null;
  let reqId = 0;
  let lastHtml = root.innerHTML;
  function url() {{
    try {{
      const u = new URL(location.href);
      u.searchParams.set("fragment", "1");
      return u.pathname + u.search;
    }} catch (_) {{
      return "?fragment=1";
    }}
  }}
  function stop() {{
    if (timer !== null) {{
      clearTimeout(timer);
      timer = null;
    }}
    if (ctrl) {{
      ctrl.abort();
      ctrl = null;
    }}
    reqId++;
  }}
  function schedule() {{
    if (document.hidden || timer !== null || ctrl !== null) return;
    timer = setTimeout(refresh, every);
  }}
  async function refresh() {{
    if (document.hidden || ctrl !== null) return;
    if (timer !== null) {{
      clearTimeout(timer);
      timer = null;
    }}
    const id = ++reqId;
    const c = typeof AbortController === "function" ? new AbortController() : {{ abort() {{}}, signal: undefined }};
    ctrl = c;
    try {{
      const r = await fetch(url(), {{ cache: "no-store", signal: c.signal }});
      if (!r.ok) throw new Error("HTTP " + r.status);
      if (r.headers && r.headers.get && r.headers.get("x-atr-fragment") !== "1") {{
        throw new Error("unexpected response");
      }}
      const html = await r.text();
      if (id !== reqId) return;
      if (html !== lastHtml) {{
        root.innerHTML = html;
        lastHtml = html;
        const first = root.firstElementChild;
        if (first && first.dataset && first.dataset.title) document.title = first.dataset.title;
      }}
      if (err) {{
        err.hidden = true;
        err.textContent = "";
      }}
    }} catch (e) {{
      if (id !== reqId || (e && e.name === "AbortError")) return;
      if (err) {{
        err.textContent = "Could not update (" + (e && e.message ? e.message : e) + "). Showing the last update.";
        err.hidden = false;
      }}
    }} finally {{
      if (id === reqId) {{
        ctrl = null;
        schedule();
      }}
    }}
  }}
  document.addEventListener("visibilitychange", () => {{
    if (document.hidden) stop();
    else refresh();
  }});
  schedule();
}})();
</script>
"#
    )
}

/// `GET /`: the hub dashboard on a hub, a worker's own small page on a
/// worker (local requests only), else this machine's page. `local` is
/// [`is_local`] for the request.
pub async fn page(shared: std::sync::Arc<Shared>, query: Option<&str>, local: bool) -> Response {
    match surface_of(&shared) {
        Surface::Hub => crate::hub::dash::page(shared.config.read().has_bots()),
        Surface::Machine => machine_page(&shared),
        Surface::Worker { full } if local => {
            crate::worker_page::response(shared, full, is_fragment_query(query)).await
        }
        Surface::Worker { .. } => not_here(WORKER_LOCAL_ONLY),
        Surface::Off => not_here(OFF),
    }
}

/// `GET /machine`: this machine's own full page. On a hub, and on a worker
/// that keeps it (`[dashboard] worker_page`), it answers local requests only.
pub async fn machine(shared: &Shared, local: bool) -> Response {
    match surface_of(shared) {
        Surface::Machine => machine_page(shared),
        Surface::Worker { full: false } => not_here(NO_FULL_PAGE_WORKER),
        Surface::Hub | Surface::Worker { full: true } if local => machine_page(shared),
        Surface::Hub | Surface::Worker { full: true } => not_here(LOCAL_ONLY),
        Surface::Off => not_here(OFF),
    }
}

/// `GET /roster` and `GET /roster/thread/<id>` (#673): the assistant roster
/// of this process, for whoever may read its `dashboard.json`. 404 without a
/// roster.
pub async fn roster(
    shared: std::sync::Arc<Shared>,
    thread: Option<i64>,
    query: Option<&str>,
    local: bool,
) -> Response {
    match surface_of(&shared) {
        Surface::Hub | Surface::Machine => {}
        Surface::Worker { full: true } if local => {}
        Surface::Worker { full: true } => return not_here(LOCAL_ONLY),
        Surface::Worker { full: false } => return not_here(NO_FULL_PAGE_WORKER),
        Surface::Off => return not_here(OFF),
    }
    let fragment = thread.is_none() && is_fragment_query(query);
    crate::roster_page::response(shared, thread, fragment).await
}

/// `GET /hub.json`: the hub dashboard's data. Hubs only.
pub async fn hub_json(shared: std::sync::Arc<Shared>, query: Option<&str>) -> Response {
    match surface_of(&shared) {
        Surface::Hub => crate::hub::dash::json_response(shared, query.map(str::to_string)).await,
        _ => (StatusCode::NOT_FOUND, Json(json!({"ok": false}))).into_response(),
    }
}

pub async fn json(shared: std::sync::Arc<Shared>, query: Option<&str>, local: bool) -> Response {
    let allowed = match surface_of(&shared) {
        Surface::Hub | Surface::Machine => true,
        Surface::Worker { full } => full && local,
        Surface::Off => false,
    };
    if !allowed {
        return (StatusCode::NOT_FOUND, Json(json!({"ok": false}))).into_response();
    }
    let cfg = shared.config.snapshot();
    let _ = crate::plan_usage::refresh(&cfg.providers, &shared.db).await;
    let period = crate::usage::period_from_query(query);
    let repo = crate::usage::repo_from_query(query);
    // DB reads, host sampling, and git/progress lookups are blocking work:
    // keep them off the async workers so `/`, `/health`, and `/status` stay
    // responsive while the host is busy.
    match tokio::task::spawn_blocking(move || snapshot_period(&shared, &period, repo.as_deref()))
        .await
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("dashboard snapshot: {e}")})),
        )
            .into_response(),
    }
}

pub fn snapshot(shared: &Shared) -> Value {
    snapshot_period(shared, &crate::usage::default_period(), None)
}

pub fn snapshot_period(
    shared: &Shared,
    period: &crate::usage::Period,
    repo: Option<&str>,
) -> Value {
    let cfg = shared.config.snapshot();
    let tz = &cfg.display_timezone;
    let inflight = crate::util::lock_or_recover(&shared.run.inflight).clone();
    let tasks = shared.db.list_tasks().unwrap_or_default();
    let runs = shared.db.list_runs(None).unwrap_or_default();
    let secrets = collect_secrets_with_path(&cfg, Some(&shared.config.path));
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let now = crate::clock::Clock::system().now();
    let host_tripped = *crate::util::lock_or_recover(&shared.run.host_gate_tripped_at);
    let (host, slot_holders, external_heavy) =
        crate::compute::host_status(crate::compute::HostStatusIn {
            cfg: &cfg,
            db: &shared.db,
            inflight_keys: inflight.keys().map(String::as_str).collect(),
            tripped_at: host_tripped,
            disk_path: &cfg.worktree_root,
        });
    let host_wait = host
        .get("waiting")
        .and_then(|w| w.as_str())
        .map(str::to_string);
    let caps = crate::compute::caps_from_status(&cfg.host, &host);
    let last_start = *crate::util::lock_or_recover(&shared.run.last_host_start);
    let latest_run_by_task = shared.db.latest_runs_by_task().unwrap_or_default();

    let mut running = Vec::new();
    let mut queued = Vec::new();
    for t in &tasks {
        if let Some(f) = repo {
            if !cfg.task_matches_repo(t, f) {
                continue;
            }
        }
        let cached_last = latest_run_by_task.get(t.key.as_str());
        let live = inflight.contains_key(&t.key) || t.status == "running";
        if live {
            let mut j = task_json(&cfg, t, "running", cached_last);
            j["title"] = json!(redact(&t.title, &secret_refs));
            j["progress"] = json!(progress_for(&shared.db, t, &secrets));
            running.push(j);
        } else if t.status == "queued" || t.status == "held" {
            let mut j = task_json(&cfg, t, t.status.as_str(), cached_last);
            j["title"] = json!(redact(&t.title, &secret_refs));
            j["hold_reason"] = json!(redact(&t.hold_reason, &secret_refs));
            j["retry_reason"] = json!(redact(&t.retry_reason, &secret_refs));
            if t.status == "held" && !t.hold_reason.is_empty() {
                j["reason"] = json!(redact(&t.hold_reason, &secret_refs));
            } else if !t.retry_reason.is_empty() {
                let mut why = format!("retry: {}", redact(&t.retry_reason, &secret_refs));
                if !t.retry_next_at.is_empty() {
                    why.push_str(" at ");
                    why.push_str(&t.retry_next_at);
                }
                j["reason"] = json!(why);
            } else if !t.deps.is_empty() {
                j["reason"] = json!(format!("after {}", t.deps));
            }
            if j["reason"].is_null() && t.status == "queued" {
                if let Some(why) = crate::compute::queued_wait_reason(
                    &cfg,
                    t,
                    host_wait.as_deref(),
                    &slot_holders,
                    external_heavy,
                    &caps,
                    last_start,
                ) {
                    j["reason"] = json!(why);
                }
            }
            if j["reason"].is_null() {
                if let Some(why) = crate::scheduler::slot_wait_reason(
                    &cfg,
                    &shared.db,
                    &inflight,
                    t,
                    &crate::clock::Clock::system(),
                ) {
                    j["reason"] = json!(redact(&why, &secret_refs));
                }
            }
            if j["reason"].is_null() && !t.loop_flows_note.is_empty() {
                j["reason"] = json!(redact(&t.loop_flows_note, &secret_refs));
            }
            queued.push(j);
        }
    }

    // Hide a task's finished runs only while it has a run that is still open.
    // The scheduler keeps its in-flight slot until after the status flips to
    // waiting/queued, so `inflight` alone would briefly hide a just-finished run.
    let open: std::collections::HashSet<&str> = runs
        .iter()
        .filter(|r| r.ended.is_none())
        .map(|r| r.task_key.as_str())
        .collect();
    let mut finished = Vec::new();
    for r in &runs {
        if r.ended.is_none() {
            continue;
        }
        if open.contains(r.task_key.as_str()) {
            continue;
        }
        // Telegram assistant runs are summarized on their own line, not here.
        if crate::telegram::is_assistant_key(&r.task_key) {
            continue;
        }
        let task = tasks.iter().find(|t| t.key == r.task_key);
        if let Some(f) = repo {
            match task {
                Some(t) if cfg.task_matches_repo(t, f) => {}
                _ => continue,
            }
        }
        let result = r.outcome.as_deref().unwrap_or("-");
        let reason = if result == "success" {
            String::new()
        } else {
            result.to_string()
        };
        let mut j = task_json_run(&cfg, task, r, result, &reason);
        let (tokens, cost) = shared.db.run_totals(r.id).unwrap_or((0, None));
        j["tokens"] = json!(tokens);
        j["cost_usd"] = json!(cost);
        j["finished_at"] = json!(r.ended.as_deref().map(|e| tz.format_str(e)));
        j["ended_utc"] = json!(r.ended);
        let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        j["prompt"] = json!(shared
            .db
            .run_prompt(&r.task_key, r.id)
            .ok()
            .flatten()
            .map(|b| redact(&first_line(&b, 90), &refs))
            .unwrap_or_default());
        j["result_url"] = json!(format!("tasks/{}/result", r.task_key));
        finished.push(j);
        if finished.len() >= 20 {
            break;
        }
    }

    // A task parked before it ever started (no run row) still shows, with the
    // same reason `atr status` reads from `result_text`.
    let have_run: std::collections::HashSet<String> = finished
        .iter()
        .filter_map(|j| j.get("key").and_then(|k| k.as_str()).map(str::to_string))
        .collect();
    for t in &tasks {
        if t.status != "needs_attention" || have_run.contains(t.key.as_str()) {
            continue;
        }
        if inflight.contains_key(&t.key) {
            continue;
        }
        if let Some(f) = repo {
            if !cfg.task_matches_repo(t, f) {
                continue;
            }
        }
        let reason = redact(
            t.result_text
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or(""),
            &secret_refs,
        );
        let red_title = redact(&t.title, &secret_refs);
        finished.push(json!({
            "key": t.key,
            "repo": short_repo(t.repo.as_deref()),
            "provider": t.provider.clone().unwrap_or_else(|| "-".into()),
            "model": "-",
            "elapsed": "-",
            "state": "needs_attention",
            "result": "needs_attention",
            "reason": reason,
            "finished_at": tz.format_str(t.finished_time().unwrap_or(&t.updated)),
            "ended_utc": t.finished_time().unwrap_or(&t.updated),
            "tokens": 0,
            "cost_usd": Value::Null,
            "prompt": red_title,
            "result_url": format!("tasks/{}/result", t.key),
            "title": red_title,
            "route_reason": t.route_reason,
            "cache_class": Value::Null,
            "cache_reason": Value::Null,
        }));
    }

    let since_5h = crate::rfc3339::millis(now - SignedDuration::from_hours(5));
    let since_7d = crate::rfc3339::millis(now - SignedDuration::from_hours(24 * 7));
    let stats_5h = shared.db.provider_run_stats(&since_5h).unwrap_or_default();
    let stats_7d = shared.db.provider_run_stats(&since_7d).unwrap_or_default();
    let last_ok = shared.db.last_success_by_provider().unwrap_or_default();
    let stat = |v: &[crate::db::ProviderRunStats], n: &str| {
        v.iter()
            .find(|s| s.provider == n)
            .cloned()
            .unwrap_or_default()
    };
    let plan_rows = crate::plan_usage::stored_rows(&shared.db);
    let providers: Vec<Value> = cfg
        .providers
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let enabled = shared
                .db
                .enabled_override(&p.name)
                .ok()
                .flatten()
                .unwrap_or(p.enabled);
            let (cooling, _) = shared
                .db
                .provider_blocked(&p.name)
                .unwrap_or((false, false));
            let view = crate::reported::provider_usage_view(&shared.db, &p.name);
            let spark = hides_dashboard_usage(p);
            let usage_line = if spark {
                "-".to_string()
            } else {
                dashboard_usage_line_from(&p.name, &view, tz, now, &plan_rows)
            };
            let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
            json!({
                "order": i + 1,
                "name": p.name,
                "enabled": enabled,
                "cooling": cooling,
                "usage": redact(&usage_line, &refs),
                "usage_line": redact(&usage_line, &refs),
                "usage_reported": usage_line != "-",
                "usage_segments": [],
                "plan_line": "",
                "model": crate::model_fallback::active_label(&shared.db, p),
                "version": crate::providers::recorded_version(&shared.config.path, &p.name).map(|(v, _)| v),
                "last_success": last_ok.get(&p.name).map(|e| tz.format_str(e)),
                "runs_5h": stat(&stats_5h, &p.name).runs,
                "tokens_5h": stat(&stats_5h, &p.name).tokens,
                "runs_7d": stat(&stats_7d, &p.name).runs,
                "tokens_7d": stat(&stats_7d, &p.name).tokens,
            })
        })
        .collect();

    // The "Last 24 hours" card (#403: the shared default window, rolling;
    // it was the calendar day). The JSON keys keep their old names.
    let window = crate::period::DEFAULT;
    let since = window.since(now).unwrap_or(now);
    let window_start = crate::rfc3339::millis(since);
    let mut usage_today: Vec<crate::db::UsageDay> = Vec::new();
    for row in shared
        .db
        .usage_by_day_range_since(&tz.day(since), &tz.day(now), tz, None, Some(since))
        .unwrap_or_default()
    {
        match usage_today.iter_mut().find(|u| u.provider == row.provider) {
            Some(u) => {
                u.input += row.input;
                u.output += row.output;
                u.cache_read += row.cache_read;
                u.cache_write += row.cache_write;
                u.cost_usd += row.cost_usd;
                u.runs += row.runs;
            }
            None => usage_today.push(row),
        }
    }
    // atr's own marker runs are not a provider row (#527).
    let run_stats: Vec<crate::db::ProviderRunStats> = shared
        .db
        .provider_run_stats(&window_start)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !crate::usage::is_marker_provider(&cfg, &s.provider))
        .collect();
    let mut names: Vec<String> = run_stats.iter().map(|s| s.provider.clone()).collect();
    for u in &usage_today {
        if !names.contains(&u.provider) {
            names.push(u.provider.clone());
        }
    }
    let (mut runs_today, mut ok_today) = (0i64, 0i64);
    let today: Vec<Value> = names
        .iter()
        .map(|name| {
            let st = run_stats
                .iter()
                .find(|s| &s.provider == name)
                .cloned()
                .unwrap_or_default();
            runs_today += st.runs;
            ok_today += st.successes;
            let u = usage_today.iter().find(|u| &u.provider == name);
            let kind = cfg
                .provider(name)
                .map(|p| p.kind.as_str())
                .unwrap_or(name.as_str());
            let hit = u
                .and_then(|u| hit_ratio_from_sums(kind, u.input, u.cache_read, u.cache_write))
                .map(|h| format!("{:.0}%", h * 100.0))
                .unwrap_or_else(|| "-".into());
            json!({
                "provider": name,
                "day": window.phrase(),
                "runs": st.runs,
                "success": st.successes,
                "cost_usd": st.cost_usd,
                "input": u.map(|u| u.input).unwrap_or(0),
                "output": u.map(|u| u.output).unwrap_or(0),
                "cached": u.map(|u| u.cache_read).unwrap_or(0),
                "cache_write": u.map(|u| u.cache_write).unwrap_or(0),
                // Everything read, by the kind's rule (as the hub and /usage).
                "read": u
                    .map(|u| crate::usage::prompt_tokens(kind, u.input, u.cache_read, u.cache_write))
                    .unwrap_or(0),
                "hit": hit,
            })
        })
        .collect();
    let stats_today = json!({
        "window": window.label(),
        "runs": runs_today,
        "success": ok_today,
        "success_rate": (runs_today > 0).then(|| (ok_today as f64 / runs_today as f64 * 100.0).round()),
    });

    let savings = crate::usage::report_filtered(&shared.config, &shared.db, period, repo)
        .map(|r| r.to_json())
        .unwrap_or_else(|_| json!({"period": period.label(), "by_provider": [], "by_day": []}));
    let repos = repo_rows(&cfg, &shared.config.path);
    let mut v = json!({
        "ok": true,
        "version": crate::VERSION,
        "now": tz.format(Timestamp::now()),
        "timezone": tz.label,
        "bind": cfg.dashboard.bind,
        "listen": cfg.listen,
        "intake_paused": shared.intake.paused.load(std::sync::atomic::Ordering::Relaxed),
        "github_intake": crate::github::poller_state(
            &cfg,
            shared.intake.paused.load(std::sync::atomic::Ordering::Relaxed),
        )
        .json(),
        "driver": cfg.driver_name(),
        "class_lists": cfg.class_lists_value(),
        "stats_today": stats_today,
        "health": health(&cfg, &shared.config.path, now),
        "selfheal": crate::selfheal::status_json(&shared.config, &shared.db),
        "github_auth": crate::gh_token::status_json(&cfg, &shared.config.path, Timestamp::now()),
        "telegram_health": crate::telegram_health::status_json(&cfg, &shared.config.path, Timestamp::now()),
        "slack_health": crate::slack::health_status_json(&cfg, &shared.config.path, Timestamp::now()),
        "repos": repos,
        "telegram_assistant": telegram_assistant_from(&cfg, &tasks, &runs),
        "running": running,
        "queued": queued,
        "host": host,
        "hub_placement": cfg.hub.enabled.then(crate::hub::placement::status_json),
        "hub_routing": cfg.hub.enabled.then(crate::hub::router::status_json),
        "shared_config": crate::shared_config::status_json(
            &cfg,
            &shared.db,
            &shared.fleet.shared_cfg,
            shared.serve.http_bound.load(std::sync::atomic::Ordering::Relaxed),
        ),
        "finished": finished,
        "providers": providers,
        "plan_usage": plan_rows,
        "today": today,
        "savings": savings,
        "logs": tail_logs(&cfg, &secrets),
    });
    add_process_fields(shared, &cfg, &mut v);
    v
}

/// The dashboard fields that are on only some hosts or kept in this
/// process's memory.
fn add_process_fields(shared: &Shared, cfg: &Config, v: &mut Value) {
    let tz = &cfg.display_timezone;
    // telegram agent: counts only, omitted entirely while the agent is off.
    if let Some(extra) = crate::tgagent::dashboard_field(cfg) {
        v["telegram_agent"] = extra;
    }
    // Items (#402): this process's (its bot's) items, only while on.
    if crate::items::enabled(cfg) {
        v["items"] = crate::items::dashboard_view(&shared.db, Timestamp::now(), &|t| tz.format(t));
    }
    // #675: each roster bot's usage today against its daily budget, for the
    // roster page; omitted entirely without a `[[telegram.bot]]`.
    if let Some(budgets) = crate::telegram::budget::dashboard_view(cfg, &shared.db) {
        v["roster_budgets"] = budgets;
    }
    // Hub: each worker's last pushed heartbeat. Worker: where it reports.
    v["hub_heartbeats"] = json!(crate::hub_report::hub_status_json(cfg, &shared.db));
    v["hub_report"] = json!(crate::hub_report::worker_status_json(cfg, &shared.db));
    // Run counters and phase times of this `atr serve` (#557), with `since`
    // also in the display time zone.
    let mut runs = shared.run.metrics.to_json();
    if let Some(t) = runs["since"]
        .as_str()
        .and_then(|s| s.parse::<Timestamp>().ok())
    {
        runs["since_local"] = json!(tz.format(t));
    }
    v["run_metrics"] = runs;
}

fn task_json(
    cfg: &Config,
    t: &crate::db::Task,
    state: &str,
    last: Option<&crate::db::RunRow>,
) -> Value {
    let model = last
        .and_then(|r| r.model.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.provider(t.provider.as_deref().unwrap_or(""))
                .map(|p| p.model.clone())
        })
        .unwrap_or_default();
    let started = last
        .map(|r| r.started.as_str())
        .unwrap_or(t.updated.as_str());
    json!({
        "key": t.key,
        "repo": short_repo(t.repo.as_deref()),
        "provider": t.provider.clone().unwrap_or_else(|| "-".into()),
        "model": if model.is_empty() { "-".into() } else { model },
        "elapsed": format_elapsed(started),
        "started_utc": started,
        "state": state,
        "result": Value::Null,
        "reason": Value::Null,
        "parent": t.parent_key,
        "role": t.role,
        "title": t.title,
        "after": t.deps,
        "hold_reason": t.hold_reason,
        "retry_reason": t.retry_reason,
        "retry_next_at": t.retry_next_at,
        "check_only": t.check_only,
        "loop_flows": t.loop_flows,
        "loop_flows_note": t.loop_flows_note,
        "route_reason": t.route_reason,
    })
}

fn task_json_run(
    cfg: &Config,
    task: Option<&crate::db::Task>,
    r: &crate::db::RunRow,
    result: &str,
    reason: &str,
) -> Value {
    let model = r
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            task.and_then(|t| t.provider.as_deref())
                .and_then(|n| cfg.provider(n))
                .map(|p| p.model.clone())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "-".into());
    let elapsed = match (&r.started, &r.ended) {
        (s, Some(e)) => format_span(s, e),
        (s, None) => format_elapsed(s),
    };
    json!({
        "key": r.task_key,
        "repo": short_repo(task.and_then(|t| t.repo.as_deref())),
        "provider": r.provider,
        "model": model,
        "elapsed": elapsed,
        "state": result,
        "result": result,
        "reason": reason,
        "parent": task.and_then(|t| t.parent_key.clone()),
        "role": task.map(|t| t.role.as_str()).unwrap_or("worker"),
        "title": task.map(|t| t.title.as_str()).unwrap_or(""),
        "route_reason": task.map(|t| t.route_reason.as_str()).unwrap_or(""),
        "cache_class": r.cache_class,
        "cache_reason": r.cache_reason,
    })
}

/// Repos the dashboard lists: watched repos (a disabled-GitHub placeholder
/// default is hidden) and the shadow repo. The Telegram assistant is reported
/// separately by [`telegram_assistant`].
/// `token_env` is the env var NAME that would be used, never its value.
pub fn repo_rows(cfg: &Config, config_path: &std::path::Path) -> Vec<Value> {
    let token_env = |repo: &str| {
        crate::gh_token::resolve_for(cfg, Some(config_path), Some(repo)).map(|(k, _)| k)
    };
    let github_on = cfg.intake_allows(crate::task::SourceKind::Github);
    let mut out = Vec::new();
    for r in cfg.effective_repos() {
        if r.shorthand && (!github_on || r.github.trim().is_empty()) {
            continue;
        }
        out.push(json!({
            "name": r.name,
            "enabled": r.enabled,
            "mode": "direct",
            "github": r.github,
            "label": r.label,
            "path": r.path.display().to_string(),
            "shorthand": r.shorthand,
            "token_env": if r.github.is_empty() { None } else { token_env(&r.github) },
        }));
    }
    if cfg.shadow.enabled && !cfg.shadow.repo.trim().is_empty() {
        let env = if cfg.shadow.gh_token_env.trim().is_empty() {
            token_env(&cfg.shadow.repo)
        } else {
            Some(cfg.shadow.gh_token_env.trim().to_string())
        };
        out.push(json!({
            "name": cfg.shadow.repo.rsplit('/').next().unwrap_or(&cfg.shadow.repo),
            "enabled": true,
            "mode": "shadow",
            "github": cfg.shadow.repo,
            "label": "",
            "path": cfg.shadow.repo_path.display().to_string(),
            "shorthand": false,
            "token_env": env,
        }));
    }
    out
}

/// The Telegram assistant as its own read-only block (not a repo): provider,
/// workspace, chats and runs in the last 24 hours, last activity. `null` when disabled.
pub fn telegram_assistant(cfg: &Config, db: &crate::db::Db) -> Value {
    if !(cfg.telegram.enabled && cfg.telegram.assistant.enabled) {
        return Value::Null;
    }
    let tasks = db.list_tasks().unwrap_or_default();
    let runs = db.list_runs(None).unwrap_or_default();
    telegram_assistant_from(cfg, &tasks, &runs)
}

fn telegram_assistant_from(
    cfg: &Config,
    tasks: &[crate::db::Task],
    runs: &[crate::db::RunRow],
) -> Value {
    if !(cfg.telegram.enabled && cfg.telegram.assistant.enabled) {
        return Value::Null;
    }
    let tz = &cfg.display_timezone;
    let now = crate::clock::Clock::system().now();
    // The shared default window (#403), rolling: the last 24 hours.
    let day_start = crate::period::DEFAULT
        .since(now)
        .map(crate::rfc3339::millis)
        .unwrap_or_default();
    let tasks: Vec<&crate::db::Task> = tasks
        .iter()
        .filter(|t| crate::telegram::is_assistant_key(&t.key))
        .collect();
    let runs_today: Vec<&crate::db::RunRow> = runs
        .iter()
        .filter(|r| crate::telegram::is_assistant_key(&r.task_key) && r.started >= day_start)
        .collect();
    let mut chats: Vec<&str> = runs_today.iter().map(|r| r.task_key.as_str()).collect();
    chats.sort_unstable();
    chats.dedup();
    let last = tasks.iter().map(|t| t.updated.as_str()).max();
    let ast = &cfg.telegram.assistant;
    let provider = ast.provider.trim();
    let configured = ast.display();
    // The provider the assistant actually used last (its newest run).
    let last_provider = runs
        .iter()
        .filter(|r| crate::telegram::is_assistant_key(&r.task_key))
        .max_by_key(|r| r.id)
        .map(|r| r.provider.clone());
    let display = match &last_provider {
        Some(p) if configured != *p => format!("{p} (config: {configured})"),
        Some(p) => p.clone(),
        None => configured.clone(),
    };
    json!({
        "enabled": true,
        "provider": if provider.is_empty() { None } else { Some(provider) },
        "providers": ast.providers,
        "configured": configured,
        "last_provider": last_provider,
        "provider_display": display,
        "workspace": cfg.worktree_root.join("_src").join("assistant").display().to_string(),
        // In the last 24 hours (#403); the names stay for old readers.
        "chats_today": chats.len(),
        "runs_today": runs_today.len(),
        "chats_total": tasks.len(),
        "last_activity": last.map(|e| tz.format_str(e)),
    })
}

/// One-line text form shared by `atr status`.
pub fn telegram_assistant_line(v: &Value) -> Option<String> {
    if v.is_null() {
        return None;
    }
    Some(format!(
        "telegram assistant: provider {}, workspace {}, {} chats / {} runs in the {}, last activity {}",
        v["provider_display"].as_str().unwrap_or("-"),
        v["workspace"].as_str().unwrap_or("-"),
        v["chats_today"].as_u64().unwrap_or(0),
        v["runs_today"].as_u64().unwrap_or(0),
        crate::period::DEFAULT.phrase(),
        v["last_activity"].as_str().unwrap_or("-"),
    ))
}

fn health(cfg: &Config, config_path: &std::path::Path, now: Timestamp) -> Value {
    let gh = crate::gh_token::status_json(cfg, config_path, now);
    let tg = crate::telegram_health::status_json(cfg, config_path, now);
    let clis: Vec<Value> = cfg
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| {
            json!({
                "name": p.name,
                "version": crate::providers::recorded_version(config_path, &p.name).map(|(v, _)| v),
                "present": p.cli.exists(),
            })
        })
        .collect();
    let uptime = STARTED
        .get()
        .map(|s| secs_human((now - *s).as_secs().max(0) as u64));
    json!({
        "github": gh,
        "telegram": {"enabled": cfg.telegram.enabled, "level": tg["level"], "message": tg["message"]},
        "clis": clis,
        "uptime": uptime,
    })
}

/// Spark (local or a Codex-kind preset that inherits Codex auth) does not
/// show a usage cell or `plan_line` on the dashboard.
fn hides_dashboard_usage(p: &crate::config::Provider) -> bool {
    spark_usage_hidden(&p.name, &p.preset, &p.model)
}

pub(crate) fn spark_usage_hidden(name: &str, preset: &str, model: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let preset = preset.to_ascii_lowercase();
    let model = model.to_ascii_lowercase();
    name == "spark" || preset == "spark" || model.starts_with("spark/")
}

/// One dashboard usage string. Plan meters and stored windows are merged by
/// label. One reset date: the later timestamp when they differ. Billing and
/// extra-credit meters are left out. Raw keys (`cursor_models`, `seven_day`)
/// are shown as short labels.
pub(crate) fn dashboard_usage_line(
    provider: &str,
    view: &crate::reported::ProviderUsageView,
    tz: &crate::tz::DisplayTz,
    now: Timestamp,
) -> String {
    dashboard_usage_line_from(provider, view, tz, now, &crate::plan_usage::cached_rows())
}

/// Same line as [`dashboard_usage_line`], from `rows` instead of the
/// process-wide cache. The dashboard snapshot passes the rows stored for
/// its state db.
pub(crate) fn dashboard_usage_line_from(
    provider: &str,
    view: &crate::reported::ProviderUsageView,
    tz: &crate::tz::DisplayTz,
    now: Timestamp,
    rows: &[crate::plan_usage::PlanRow],
) -> String {
    let mine: Vec<_> = rows.iter().filter(|r| r.provider == provider).collect();
    if mine.iter().any(|r| {
        r.reason.as_deref() == Some(crate::plan_usage::CODEX_API_KEY_REASON)
            || r.error.as_deref() == Some(crate::plan_usage::CODEX_API_KEY_REASON)
    }) {
        return "API key; usage not supported".into();
    }
    if mine.iter().any(|r| {
        r.status == "ok" && (r.metric.starts_with("gemini_") || r.metric.starts_with("claude_gpt_"))
    }) {
        let owned: Vec<_> = mine.iter().map(|r| (*r).clone()).collect();
        if let Some(line) = crate::plan_usage::agy_status_line(&owned, tz) {
            return line;
        }
    }
    let mut meters: Vec<UsageMeter> = Vec::new();
    for r in &mine {
        if r.status != "ok" {
            continue;
        }
        let Some(label) = usage_label(&r.metric) else {
            continue;
        };
        push_meter(
            &mut meters,
            label,
            r.pct,
            r.resets_at.as_deref().and_then(crate::rfc3339::parse),
        );
    }
    for w in &view.windows {
        let Some(label) = usage_label(&w.name) else {
            continue;
        };
        push_meter(&mut meters, label, w.percent_used, w.resets_at);
    }
    if meters.is_empty() {
        return "-".into();
    }
    meters.sort_by_key(|m| label_rank(&m.label));
    let mut parts: Vec<String> = meters
        .iter()
        .map(|m| match m.pct {
            Some(p) => format!("{} {}%", m.label, pct_text(p)),
            None => m.label.clone(),
        })
        .collect();
    if let Some(t) = meters.iter().filter_map(|m| m.reset).max() {
        let _ = now;
        parts.push(format!("resets {}", tz.format_compact(t)));
    }
    parts.join(" · ")
}

struct UsageMeter {
    label: String,
    pct: Option<f64>,
    reset: Option<Timestamp>,
}

fn push_meter(
    out: &mut Vec<UsageMeter>,
    label: String,
    pct: Option<f64>,
    reset: Option<Timestamp>,
) {
    if let Some(existing) = out.iter_mut().find(|m| m.label == label) {
        if existing.pct.is_none() {
            existing.pct = pct;
        }
        if reset > existing.reset {
            existing.reset = reset;
        }
        return;
    }
    out.push(UsageMeter { label, pct, reset });
}

fn usage_label(metric: &str) -> Option<String> {
    let key = metric.trim();
    if key.is_empty() {
        return None;
    }
    let lower = key.to_ascii_lowercase();
    if lower.contains("billing")
        || lower.contains("extra")
        || lower.contains("credit")
        || lower.contains("_x.ai")
    {
        return None;
    }
    let label = match lower.as_str() {
        "five_hour" | "fivehour" | "5h" => "5h",
        "seven_day" | "sevenday" | "7d" => "7d",
        "weekly" => "weekly",
        "cursor_models" | "models" => "models",
        "other_models" | "other" => "other",
        "on_demand_usd" | "on_demand" | "on-demand" => "on-demand",
        _ => return Some(lower.replace('_', " ")),
    };
    Some(label.into())
}

fn label_rank(label: &str) -> u8 {
    match label {
        "5h" => 0,
        "7d" => 1,
        "weekly" => 2,
        "models" => 3,
        "other" => 4,
        "on-demand" => 5,
        _ => 9,
    }
}

fn pct_text(p: f64) -> String {
    let p = (p * 10.0).round() / 10.0;
    if (p - p.round()).abs() < 0.05 {
        format!("{p:.0}")
    } else {
        format!("{p:.1}")
    }
}

pub(crate) fn first_line(body: &str, max: usize) -> String {
    let line = body
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() > max {
        format!("{}…", line.chars().take(max).collect::<String>())
    } else {
        line.to_string()
    }
}

/// One-line hint from the latest event of the task's open run.
pub(crate) fn progress_for(db: &Db, t: &crate::db::Task, secrets: &[String]) -> String {
    let Some(run) = db
        .list_runs(Some(&t.key))
        .ok()
        .and_then(|rs| rs.into_iter().rev().find(|r| r.ended.is_none()))
    else {
        return String::new();
    };
    progress_for_run(db, run.id, secrets)
}

pub(crate) fn progress_for_run(db: &Db, run_id: i64, secrets: &[String]) -> String {
    let Some(ev) = db.last_event_for_run(run_id).ok().flatten() else {
        return String::new();
    };
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    redact(&event_line(&ev.kind, &ev.raw), &refs)
}

fn event_line(kind: &str, raw: &str) -> String {
    let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| v.get(*k).and_then(Value::as_str))
            .map(str::to_string)
    };
    let label =
        pick(&["tool", "tool_name", "name", "subtype", "type"]).unwrap_or_else(|| kind.to_string());
    let text = pick(&["text", "message", "summary", "description", "result"]).unwrap_or_default();
    let text = first_line(&text, 100);
    if text.is_empty() {
        label
    } else {
        format!("{label}: {text}")
    }
}

fn short_repo(repo: Option<&str>) -> String {
    let Some(r) = repo.filter(|s| !s.is_empty()) else {
        return "-".into();
    };
    std::path::Path::new(r)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(r)
        .to_string()
}

pub(crate) fn format_elapsed(started: &str) -> String {
    let Some(ts) = crate::rfc3339::parse(started) else {
        return "-".into();
    };
    secs_human((Timestamp::now() - ts).as_secs().max(0) as u64)
}

fn format_span(start: &str, end: &str) -> String {
    let Some(a) = crate::rfc3339::parse(start) else {
        return "-".into();
    };
    let Some(b) = crate::rfc3339::parse(end) else {
        return format_elapsed(start);
    };
    secs_human((b - a).as_secs().unsigned_abs())
}

pub(crate) fn secs_human(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let m = secs / 60;
    let s = secs % 60;
    if m < 60 {
        return if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        };
    }
    let h = m / 60;
    let m = m % 60;
    if m == 0 {
        format!("{h}h")
    } else {
        format!("{h}h {m}m")
    }
}

pub(crate) fn tail_logs(cfg: &Config, secrets: &[String]) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL_READ_BYTES: u64 = 64 * 1024;
    if cfg.log.path.as_os_str().is_empty() {
        return Vec::new();
    }
    let Ok(mut f) = std::fs::File::open(&cfg.log.path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(TAIL_READ_BYTES);
    if start > 0 && f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.take(TAIL_READ_BYTES).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let slice = if start > 0 {
        // Discard potential partial first line (or split multi-byte char) at seek offset.
        text.split_once('\n')
            .map(|(_, rest)| rest)
            .unwrap_or(text.as_ref())
    } else {
        text.as_ref()
    };
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    slice
        .lines()
        .rev()
        .take(LOG_LINES)
        .map(|l| redact(l, &refs))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

pub(crate) fn collect_secrets(cfg: &Config) -> Vec<String> {
    collect_secrets_with_path(cfg, None)
}

pub(crate) fn collect_secrets_with_path(
    cfg: &Config,
    config_path: Option<&std::path::Path>,
) -> Vec<String> {
    let mut s = Vec::new();
    let mut push = |val: String| {
        let trimmed = val.trim().to_string();
        if !trimmed.is_empty() && !s.contains(&trimmed) {
            s.push(trimmed);
        }
    };
    if let Some(t) = crate::telegram::bot_token(&cfg.telegram) {
        push(t);
    }
    // #673: each roster bot's own Telegram token.
    for t in cfg.telegram.bots.iter().filter_map(|b| b.own_token()) {
        push(t);
    }
    if let Some(t) = crate::slack::bot_token_from(&cfg.slack, config_path) {
        push(t);
    }
    if let Some(t) = crate::slack::app_token_from(&cfg.slack, config_path) {
        push(t);
    }
    if let Some(t) = crate::mcp::read_token(&cfg.mcp) {
        push(t);
    }
    let mut names: Vec<&str> = vec![
        cfg.telegram.bot_token_env.as_str(),
        cfg.slack.bot_token_env.as_str(),
        cfg.slack.app_token_env.as_str(),
        cfg.mcp.token_env.as_str(),
        cfg.shadow.gh_token_env.as_str(),
        "ATR_TELEGRAM_TOKEN",
        "ATR_SLACK_BOT_TOKEN",
        "ATR_SLACK_APP_TOKEN",
        "ATR_MCP_TOKEN",
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "ATR_SHADOW_GH_TOKEN",
        "ATR_GH_TOKEN",
        "MOONSHOT_API_KEY",
        "DASHSCOPE_API_KEY",
        "MIMO_API_KEY",
        "GEMINI_API_KEY",
        "OPENAI_API_KEY",
        "CURSOR_API_KEY",
        "ZAI_API_KEY",
        "MINIMAX_API_KEY",
        "DEEPSEEK_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ];
    for env_name in cfg.github.tokens.values() {
        names.push(env_name.as_str());
    }
    let shadow_env = config_path.map(crate::telegram_setup::shadow_env_path);
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if let Ok(v) = std::env::var(name) {
            push(v);
        }
        if let Some(ref p) = shadow_env {
            if let Some(v) = crate::telegram_setup::read_shadow_env_var(p, name) {
                push(v);
            }
        }
    }
    s
}

pub(crate) fn redact_secret_values(text: &str, secrets: &[String]) -> String {
    let mut s = text.replace('\u{0000}', "");
    for sec in secrets {
        if !sec.is_empty() {
            s = s.replace(sec.as_str(), "***");
        }
    }
    crate::github_auth::redact_secrets(&s)
}

fn redact(text: &str, secrets: &[&str]) -> String {
    crate::telegram::sanitize(text, secrets)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::Shared;
    use std::sync::Arc;

    fn harness() -> (Arc<Shared>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let dbp = dir.path().join("s.db");
        let logp = dir.path().join("atr.log");
        std::fs::write(&logp, "hello tok-secret line\nkeep this\n").unwrap();
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let cfg = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
display_timezone = "UTC"
[github]
poll_interval = "60s"
[telegram]
enabled = true
bot_token_env = "ATR_TEST_DASH_TOKEN"
allowed_chat_ids = [1]
[dashboard]
enabled = true
bind = "127.0.0.1"
[log]
path = "{log}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            db = dbp.display(),
            root = dir.path().display(),
            log = logp.display(),
        );
        let path = dir.path().join("c.toml");
        std::fs::write(&path, &cfg).unwrap();
        let raw: crate::config::RawConfig = toml::from_str(&cfg).unwrap();
        let parsed = crate::config::Config::from_raw(raw).unwrap();
        (Shared::from_config(path, parsed).unwrap(), dir)
    }

    #[test]
    fn items_are_on_the_machine_page_only_while_on() {
        let (shared, _dir) = harness();
        shared.db.item_create("Ship it", "", "tg:1").unwrap();
        let snap = snapshot(&shared);
        assert!(snap.get("items").is_none(), "items off: no key");
        shared.config.write().telegram.items.enabled = true;
        let snap = snapshot(&shared);
        assert_eq!(snap["items"]["open"], 1, "{}", snap["items"]);
        assert_eq!(snap["items"]["rows"][0]["title"], "Ship it");
        let page = include_str!("dashboard.html");
        assert!(page.contains(r#"id="itemsCard" hidden"#));
    }

    #[test]
    fn extra_bind_only_when_remote() {
        assert_eq!(extra_bind("127.0.0.1:7420", "127.0.0.1"), None);
        assert_eq!(extra_bind("127.0.0.1:7420", "localhost"), None);
        assert_eq!(
            extra_bind("127.0.0.1:7420", "<tailscale-ip>"),
            Some("<tailscale-ip>:7420".into())
        );
        assert_eq!(extra_bind("<tailscale-ip>:7420", "<tailscale-ip>"), None);
    }

    #[test]
    fn repo_rows_hide_placeholder_and_list_shadow_and_assistant() {
        let dir = tempfile::tempdir().unwrap();
        let base = |extra: &str| {
            format!(
                r#"
listen = "127.0.0.1:0"
worktree_root = "/tmp/w"
repo_path = "~/atr-scratch"
task_key_prefix = "scratch"
system_prompt_file = "/tmp/p.md"
{extra}
[[provider]]
name = "claude"
kind = "claude"
"#
            )
        };
        let off = crate::config::parse_config_toml(&base(
            "[github]\nenabled = false\nrepo = \"owner/app-team\"\n[shadow]\nenabled = true\nrepo = \"OtherOrg/app-repo\"\nrepo_path = \"/tmp/s\"\ngh_token_env = \"ATR_SHADOW_GH_TOKEN\"\n[telegram]\nenabled = true\n[telegram.assistant]\nenabled = true\n",
        ))
        .unwrap();
        let rows = repo_rows(&off, &dir.path().join("c.toml"));
        let modes: Vec<&str> = rows.iter().map(|r| r["mode"].as_str().unwrap()).collect();
        assert_eq!(modes, ["shadow"], "assistant is not a repo: {rows:?}");
        assert_eq!(rows[0]["github"], "OtherOrg/app-repo");
        assert_eq!(rows[0]["token_env"], "ATR_SHADOW_GH_TOKEN");
        let on = crate::config::parse_config_toml(&base(
            "[github]\nenabled = true\nrepo = \"acme/app\"\nlabel = \"for:atr\"\n",
        ))
        .unwrap();
        let rows = repo_rows(&on, &dir.path().join("c.toml"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["mode"], "direct");
        assert_eq!(rows[0]["github"], "acme/app");
        assert!(!rows.iter().any(|r| r.to_string().contains("ghp_")));
    }

    #[test]
    fn event_line_and_first_line() {
        assert_eq!(
            event_line("tool", r#"{"tool":"bash","text":"cargo test\nmore"}"#),
            "bash: cargo test"
        );
        assert_eq!(event_line("assistant", "not json"), "assistant");
        assert_eq!(first_line("\n  hello world\nx", 5), "hello…");
    }

    /// #527: atr's own marker runs (`task_timeout` of a task with no
    /// provider) are not a provider row in the "Last 24 hours" card, nor runs.
    #[test]
    fn last_24_hours_card_has_no_atr_marker_row() {
        let (shared, _dir) = harness();
        shared.db.upsert_task("fin-1", "/tmp/r", None).unwrap();
        let run = shared.db.start_run("fin-1", "claude", "opus").unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        shared.db.upsert_task("late-1", "/tmp/r", None).unwrap();
        let marker = shared.db.start_run("late-1", "atr", "").unwrap();
        shared.db.finish_run(marker, "task_timeout", None).unwrap();
        let snap = snapshot(&shared);
        let names: Vec<&str> = snap["today"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["provider"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["claude"], "{}", snap["today"]);
        assert_eq!(snap["stats_today"]["runs"], 1);
        assert_eq!(snap["stats_today"]["success_rate"], 100.0);
    }

    #[test]
    fn snapshot_has_stats_health_and_finished_details() {
        let (shared, _dir) = harness();
        shared.db.upsert_task("fin-1", "/tmp/r", None).unwrap();
        let run = shared.db.start_run("fin-1", "claude", "opus").unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        let snap = snapshot(&shared);
        assert_eq!(snap["stats_today"]["runs"], 1);
        assert_eq!(snap["stats_today"]["success_rate"], 100.0);
        assert!(snap["health"]["clis"].is_array());
        let f = &snap["finished"][0];
        assert_eq!(f["result_url"], "tasks/fin-1/result");
        assert!(f["finished_at"].is_string());
        assert_eq!(snap["today"][0]["runs"], 1);
        assert_eq!(snap["providers"][0]["runs_7d"], 1);
        // #557: this process's run counters, `since` also in the display zone.
        shared.run.metrics.run_started();
        let snap = snapshot(&shared);
        assert_eq!(snap["run_metrics"]["runs"]["started"], 1);
        assert_eq!(snap["run_metrics"]["runs"]["in_progress"], 1);
        assert!(snap["run_metrics"]["since_local"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        let html = include_str!("dashboard.html");
        for needle in [
            "cache hit %",
            "no pricing",
            "statusFilter",
            "windowFilter",
            "th.sortable",
            "tr.total",
            "<title>",
            "Runs since start",
            "paintRuns(d.run_metrics",
        ] {
            assert!(html.contains(needle), "{needle}");
        }
    }

    #[test]
    fn snapshot_github_not_configured_is_neutral() {
        let (shared, dir) = harness();
        std::fs::write(
            dir.path().join("github-auth.json"),
            r#"{"state":"failing","failing_since":"x","last_error":"401"}"#,
        )
        .unwrap();
        let snap = snapshot(&shared);
        assert_eq!(snap["github_auth"]["level"], "off");
        assert_eq!(snap["github_auth"]["configured"], false);
        assert_eq!(snap["health"]["github"]["level"], "off");
        assert_eq!(snap["health"]["github"]["configured"], false);
        assert_ne!(snap["health"]["github"]["level"], "fail");
        assert_ne!(snap["health"]["github"]["level"], "warn");
        // #245: neutral, but not silent: the page can say intake is off.
        assert_eq!(snap["github_intake"]["state"], "off");
        assert_eq!(snap["github_intake"]["reason"], "[github] enabled = false");
        assert!(
            PAGE.contains(r#"d.github_intake.state === "off") ? " · GitHub intake off""#),
            "the header line of the page names GitHub intake that is off"
        );
        shared.config.write().github.enabled = true;
        assert_eq!(snapshot(&shared)["github_intake"]["state"], "on");
        shared.set_intake_paused(true);
        assert_eq!(snapshot(&shared)["github_intake"]["state"], "paused");
    }

    #[test]
    fn snapshot_github_fail_when_configured() {
        let (shared, dir) = harness();
        shared.config.write().github.enabled = true;
        std::fs::write(
            dir.path().join("github-auth.json"),
            r#"{"state":"failing","failing_since":"x","last_error":"401"}"#,
        )
        .unwrap();
        let snap = snapshot(&shared);
        assert_eq!(snap["github_auth"]["level"], "fail");
        assert_eq!(snap["github_auth"]["configured"], true);
        assert_eq!(snap["health"]["github"]["level"], "fail");
        assert!(
            snap["health"]["github"]["message"]
                .as_str()
                .unwrap()
                .contains("401"),
            "{snap}"
        );
    }

    #[test]
    fn snapshot_github_unknown_when_configured_but_not_connected() {
        let (shared, _dir) = harness();
        shared.config.write().github.enabled = true;
        let snap = snapshot(&shared);
        assert_eq!(snap["github_auth"]["level"], "unknown");
        assert_eq!(snap["github_auth"]["configured"], true);
        assert_eq!(snap["health"]["github"]["level"], "unknown");
        assert_ne!(snap["health"]["github"]["level"], "fail");
        assert_ne!(snap["health"]["github"]["level"], "warn");
    }

    #[test]
    fn snapshot_has_version_and_tz_once_in_meta() {
        let (shared, _dir) = harness();
        let snap = snapshot(&shared);
        assert_eq!(snap["version"], crate::VERSION);
        let html = include_str!("dashboard.html");
        assert!(html.contains("id=\"ver\""));
        assert!(html.contains("!now.includes(d.timezone)"));
    }

    #[test]
    fn finished_run_visible_while_inflight_slot_is_still_held() {
        let (shared, _dir) = harness();
        shared
            .db
            .upsert_task("race-1", "/tmp/my-repo", None)
            .unwrap();
        let run = shared.db.start_run("race-1", "claude", "opus").unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        shared.db.set_status("race-1", "waiting").unwrap();
        // Scheduler drops its in-flight slot only after the status flip.
        shared.run.inflight.lock().unwrap().insert(
            "race-1".into(),
            crate::app::InFlight {
                provider: "claude".into(),
                pid: 0,
                run_id: run,
                kill: Default::default(),
                shadow: false,
            },
        );
        let v = snapshot(&shared);
        let finished = v["finished"].as_array().unwrap();
        assert!(
            finished
                .iter()
                .any(|t| t["key"] == "race-1" && t["result"] == "success"),
            "{v}"
        );
    }

    #[test]
    fn finished_excludes_telegram_assistant_runs() {
        let (shared, _dir) = harness();
        for key in ["tg12345", "job-1"] {
            shared.db.upsert_task(key, "/tmp/my-repo", None).unwrap();
            let run = shared.db.start_run(key, "claude", "opus").unwrap();
            shared.db.finish_run(run, "success", Some(0)).unwrap();
            shared.db.set_status(key, "waiting").unwrap();
        }
        let v = snapshot(&shared);
        let keys: Vec<&str> = v["finished"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["key"].as_str().unwrap())
            .collect();
        assert_eq!(keys, ["job-1"], "{v}");
    }

    #[test]
    fn snapshot_redacts_secrets_and_lists_tasks() {
        // The process-wide plan cache may hold another test's meters, or meters
        // read for a different state db. This snapshot must ignore them.
        let _plan_cache = crate::plan_usage::test_cache_lock();
        crate::plan_usage::cache_clear();
        crate::plan_usage::cache_put(vec![
            ok_row("claude", "five_hour", 1.0, "2026-11-26T13:40:00Z"),
            ok_row("claude", "seven_day", 4.0, "2026-11-28T00:00:00Z"),
        ]);
        std::env::set_var("ATR_TEST_DASH_TOKEN", "tok-secret");
        let (shared, _dir) = harness();
        shared
            .db
            .upsert_task("acme-1", "/tmp/my-repo", None)
            .unwrap();
        shared.db.set_status("acme-1", "queued").unwrap();
        shared
            .db
            .upsert_task("done-1", "/tmp/my-repo", None)
            .unwrap();
        let run = shared.db.start_run("done-1", "claude", "opus").unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();

        let v = snapshot(&shared);
        assert_eq!(v["ok"], true);
        assert_eq!(v["bind"], "127.0.0.1");
        let queued = v["queued"].as_array().unwrap();
        assert!(queued.iter().any(|t| t["key"] == "acme-1"), "{v}");
        assert_eq!(queued[0]["repo"], "my-repo");
        assert!(
            v["repos"]
                .as_array()
                .is_some_and(|a| a.iter().all(|r| r["shorthand"] != true)),
            "{v}"
        );
        let finished = v["finished"].as_array().unwrap();
        assert!(
            finished
                .iter()
                .any(|t| t["key"] == "done-1" && t["result"] == "success"),
            "{v}"
        );
        let usage = v["providers"][0]["usage"].as_str().unwrap();
        assert_eq!(usage, "-", "not-reported usage shows a dash");
        assert_eq!(v["providers"][0]["usage_reported"], false);
        assert!(v["today"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r.get("cached").is_some()));
        let logs = v["logs"].as_array().unwrap();
        let joined = logs
            .iter()
            .map(|x| x.as_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("keep this"), "{joined}");
        assert!(!joined.contains("tok-secret"), "{joined}");
        assert!(!serde_json::to_string(&v).unwrap().contains("tok-secret"));
        // The machine page opens on the shared default, the last 24 hours (#403).
        assert!(v["savings"]["period"] == "24h", "{v}");
        assert_eq!(v["savings"]["label"], "last 24 hours");
        assert_eq!(v["stats_today"]["window"], "24 hours");
        assert!(v["savings"]["by_provider"].is_array(), "{v}");
        assert!(v["savings"]["by_day"].is_array(), "{v}");
        assert!(v["savings"]["headline"].is_object(), "{v}");
        assert!(v["savings"]["first_run"].is_object(), "{v}");
        assert!(v["savings"]["resume"].is_object(), "{v}");
        assert!(v["savings"]["short"].is_object(), "{v}");
        assert!(
            v["plan_usage"].as_array().is_some_and(|a| a.is_empty()),
            "{v}"
        );
        crate::plan_usage::cache_clear();
    }

    /// Meters shown on the machine page come from the state db this snapshot
    /// was built for, not from the process-wide cache.
    #[test]
    fn snapshot_usage_reads_plan_rows_stored_for_its_state_db() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        crate::plan_usage::cache_clear();
        let (shared, _dir) = harness();
        crate::plan_usage::store_rows_for_test(
            &shared.db,
            vec![
                ok_row("claude", "five_hour", 1.0, "2026-11-26T13:40:00Z"),
                ok_row("claude", "seven_day", 4.0, "2026-11-28T00:00:00Z"),
            ],
        );
        // A later write to the process-wide cache must not replace this db's row.
        crate::plan_usage::cache_clear();
        crate::plan_usage::cache_put(vec![ok_row(
            "claude",
            "weekly",
            90.0,
            "2026-12-01T00:00:00Z",
        )]);
        let v = snapshot(&shared);
        assert_eq!(
            v["providers"][0]["usage"].as_str().unwrap(),
            "5h 1% · 7d 4% · resets Nov 28"
        );
        assert_eq!(v["plan_usage"].as_array().unwrap().len(), 2);
        let (other, _other_dir) = harness();
        let w = snapshot(&other);
        assert_eq!(w["providers"][0]["usage"].as_str().unwrap(), "-");
        assert!(w["plan_usage"].as_array().unwrap().is_empty());
        crate::plan_usage::cache_clear();
    }

    /// #403: "24 hours" is the rows recorded since now - 24 h, not the two
    /// calendar days it touches. A row 25 h old is left out and a row 23 h
    /// old (the day before, most hours of the day) is in: tokens, cost and
    /// cache-miss rows in the usage report, and the machine page's card.
    #[test]
    fn the_last_24_hours_cut_rows_at_now_minus_24_hours() {
        let (shared, _dir) = harness();
        let now = Timestamp::now();
        let ago = |h: i64| crate::rfc3339::secs(now - SignedDuration::from_hours(h));
        for (key, hours, input, cost) in [("old-25h", 25, 1_000, 5.0), ("new-23h", 23, 70, 0.7)] {
            shared.db.upsert_task(key, "/repo", None).unwrap();
            let run = shared.db.start_run(key, "claude", "m").unwrap();
            shared.db.finish_run(run, "success", Some(0)).unwrap();
            shared
                .db
                .set_run_times(run, &ago(hours), &ago(hours))
                .unwrap();
            shared
                .db
                .set_run_cache_classification(run, "avoidable", "idle", Some(600))
                .unwrap();
            shared
                .db
                .insert_usage_at(
                    run,
                    None,
                    "claude",
                    input,
                    5,
                    100,
                    0,
                    Some(cost),
                    Some("est"),
                    "{}",
                    &ago(hours),
                )
                .unwrap();
        }
        let day =
            crate::usage::report(&shared.config, &shared.db, &crate::usage::Period::Hours(24))
                .unwrap();
        let claude = day
            .by_provider
            .iter()
            .find(|r| r.provider == "claude")
            .unwrap();
        assert_eq!(claude.input, 70, "only the row 23 h old: {claude:?}");
        assert_eq!(claude.runs, 1);
        assert!((claude.cost_usd - 0.7).abs() < 1e-9, "{claude:?}");
        assert_eq!(day.cache_misses.avoidable, 1, "{:?}", day.cache_misses);
        // Two days hold both rows (unless now is just past midnight, when the
        // older one is three days back).
        let two = crate::usage::report(&shared.config, &shared.db, &crate::usage::Period::Days(3))
            .unwrap();
        let claude = two
            .by_provider
            .iter()
            .find(|r| r.provider == "claude")
            .unwrap();
        assert_eq!(claude.input, 1_070, "{claude:?}");
        assert_eq!(two.cache_misses.avoidable, 2);
        // The machine page's "Last 24 hours" card.
        let v = snapshot(&shared);
        let card = v["today"].as_array().unwrap();
        let row = card.iter().find(|r| r["provider"] == "claude").unwrap();
        assert_eq!(row["input"], 70, "{row}");
        assert_eq!(row["runs"], 1, "{row}");
        assert_eq!(v["stats_today"]["runs"], 1);
    }

    #[test]
    fn snapshot_savings_thirty_days_and_custom() {
        std::env::set_var("ATR_TEST_DASH_TOKEN", "tok-secret");
        let (shared, _dir) = harness();
        shared
            .db
            .upsert_task("acme-s", "/tmp/my-repo", None)
            .unwrap();
        let run = shared.db.start_run("acme-s", "claude", "opus").unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        shared
            .db
            .insert_usage_at(
                run,
                None,
                "claude",
                100,
                50,
                800,
                20,
                Some(2.05),
                Some("est"),
                "{}",
                "2026-10-02T12:00:00Z",
            )
            .unwrap();
        let month = snapshot_period(&shared, &crate::usage::Period::Days(30), None);
        let sav = &month["savings"];
        assert_eq!(sav["period"], "30d");
        assert_eq!(sav["label"], "last 30 days");
        let prov = sav["by_provider"].as_array().unwrap();
        if sav["from"].as_str().unwrap() <= "2026-10-02"
            && sav["to"].as_str().unwrap() >= "2026-10-02"
        {
            let claude = prov.iter().find(|p| p["provider"] == "claude").unwrap();
            assert_eq!(claude["cached"], 800);
            assert_eq!(claude["tokens_saved"], 800);
            assert!(claude["saved_usd"].as_f64().unwrap() > 0.0, "{claude}");
            assert_eq!(claude["hit"], "87%");
        }
        let custom = snapshot_period(
            &shared,
            &crate::usage::Period::Custom {
                from: crate::usage::parse_ymd("2026-10-01").unwrap(),
                to: crate::usage::parse_ymd("2026-10-03").unwrap(),
            },
            None,
        );
        let sav = &custom["savings"];
        assert_eq!(sav["from"], "2026-10-01");
        assert_eq!(sav["to"], "2026-10-03");
        assert_eq!(sav["by_day"].as_array().unwrap().len(), 3);
        let claude = sav["by_provider"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "claude")
            .unwrap();
        assert_eq!(claude["tokens_saved"], 800);
        assert_eq!(sav["total"]["tokens_saved"], 800);
    }

    #[test]
    fn page_has_no_buttons() {
        assert!(!PAGE.contains("<button"));
        assert!(!PAGE.contains("<form"));
        assert!(PAGE.contains("dashboard.json"));
        assert!(PAGE.contains("5000"));
        assert!(PAGE.contains("Token savings"));
        assert!(PAGE.contains("id=\"period\""));
        assert!(PAGE.contains("<svg"));
        assert!(PAGE.contains("prefers-color-scheme: dark"));
        assert!(PAGE.contains("color-scheme: light"));
        assert!(!PAGE.contains("id=\"statusText\">Online"));
        assert!(PAGE.contains("Loading…"));
    }

    /// Headless Chrome over the machine page. `scheme` is `dark` or `light`
    /// (`--blink-settings=preferredColorScheme`). `None` when Chrome is not
    /// installed outside CI.
    fn machine_chrome(
        v: &serde_json::Value,
        script: &str,
        scheme: &str,
    ) -> Option<serde_json::Value> {
        let mut names: Vec<std::path::PathBuf> = std::env::var_os("CHROME")
            .map(std::path::PathBuf::from)
            .into_iter()
            .collect();
        names.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
        for n in [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ] {
            names.push(n.into());
        }
        let chrome = names.into_iter().find(|n| {
            std::process::Command::new(n)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        });
        let Some(chrome) = chrome else {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI has no Chrome or Chromium (set CHROME to its path)"
            );
            eprintln!("no Chrome or Chromium: skipping");
            return None;
        };
        let page = PAGE.replacen(
            "const r = await fetch(\"dashboard.json?\" + query(), {cache: \"no-store\", signal: c ? c.signal : undefined});",
            &format!("const r = {{ok: true, json: async () => ({v})}};"),
            1,
        );
        assert_ne!(page, PAGE, "the fetch line moved; update this test");
        let probe = format!(
            r#"<script>
function report(o) {{ parent.document.title = "probe " + JSON.stringify(o); }}
{script}
</script>
</body>"#
        );
        let page = page.replacen("</body>", &probe, 1);
        let wrapper = format!(
            "<!DOCTYPE html><html><head><title>wait</title></head><body style=\"margin:0\">\
             <iframe style=\"width:1100px;height:800px;border:0\" srcdoc=\"{}\"></iframe></body></html>",
            page.replace('&', "&amp;").replace('"', "&quot;")
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("index.html");
        std::fs::write(&file, wrapper).unwrap();
        let prefer = if scheme == "dark" { "0" } else { "1" };
        let mut cmd = std::process::Command::new(chrome);
        cmd.arg("--headless=new")
            .arg("--no-sandbox")
            .arg("--disable-gpu")
            .arg(format!("--blink-settings=preferredColorScheme={prefer}"))
            .arg(format!(
                "--user-data-dir={}",
                dir.path().join("profile").display()
            ))
            .arg("--window-size=1200,900")
            .arg("--virtual-time-budget=8000")
            .arg("--dump-dom")
            .arg(format!("file://{}", file.display()));
        let out = crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(120))
            .unwrap_or_else(|e| panic!("Chrome is installed but did not run the page: {e:#}"));
        let dom = String::from_utf8_lossy(&out.stdout);
        let at = dom.find("<title>probe ").unwrap_or_else(|| {
            panic!(
                "Chrome ran but the probe wrote no result\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        let text = &dom[at + "<title>probe ".len()..];
        let text = &text[..text.find("</title>").unwrap()];
        Some(serde_json::from_str(&text.replace("&quot;", "\"").replace("&amp;", "&")).unwrap())
    }

    /// Light is the default theme: the failure banner and the savings chart
    /// take their colours from the theme variables. The dark failure wash is
    /// checked as a computed style (the dark rule must win over the base
    /// rule), not by where a hex sits in the file.
    #[test]
    fn banner_and_chart_follow_the_theme() {
        let base = PAGE
            .lines()
            .find(|l| l.starts_with(".banner.fail"))
            .expect("base banner rule");
        assert!(base.contains("color: var(--fail)"), "{base}");
        assert!(!base.contains("#ffa198"), "{base}");
        let spark = &PAGE[PAGE.find("function sparkBars").unwrap()..];
        let spark = &spark[..spark.find("\n}\n").unwrap()];
        for hex in ["#30363d", "#8b949e", "#4c8bf5", "#e3b341"] {
            assert!(!spark.contains(hex), "chart hard-codes {hex}");
        }
        assert!(spark.contains("var(--muted)") && spark.contains("var(--border)"));
        let probe = r#"
setTimeout(() => {
  const b = document.getElementById("ghauth");
  b.className = "banner fail";
  b.hidden = false;
  report({
    dark: matchMedia("(prefers-color-scheme: dark)").matches,
    color: getComputedStyle(b).color,
  });
}, 200);
"#;
        let snap = serde_json::json!({"github_auth": {"level": "off", "configured": false}});
        let Some(dark) = machine_chrome(&snap, probe, "dark") else {
            return;
        };
        assert_eq!(dark["dark"], true, "{dark}");
        assert_eq!(dark["color"], "rgb(255, 161, 152)", "{dark}");
        let Some(light) = machine_chrome(&snap, probe, "light") else {
            return;
        };
        assert_eq!(light["dark"], false, "{light}");
        assert_eq!(light["color"], "rgb(207, 34, 46)", "{light}");
    }

    /// Enter and Space sort a column, and the 5 s refresh puts focus back
    /// on that header.
    #[test]
    fn header_sort_follows_enter_and_space_and_keeps_focus() {
        let snap = serde_json::json!({
            "now": "2026-12-03 10:00",
            "running": [
                {"key": "b-task", "repo": "app-repo", "provider": "claude", "model": "m",
                 "started_utc": "2026-12-03T08:00:00Z", "progress": "one"},
                {"key": "a-task", "repo": "app-repo", "provider": "claude", "model": "m",
                 "started_utc": "2026-12-03T09:00:00Z", "progress": "two"}
            ]
        });
        let probe = r#"
setTimeout(async () => {
  const th = () => document.querySelector('table[data-id="running"] th[data-col="0"]');
  const keys = () => [...document.querySelectorAll('table[data-id="running"] tbody tr')].map(r => r.cells[0].textContent);
  th().focus();
  th().dispatchEvent(new KeyboardEvent("keydown", {key: "Enter", bubbles: true}));
  const afterEnter = {sort: th().getAttribute("aria-sort"), keys: keys(), focused: document.activeElement === th()};
  th().dispatchEvent(new KeyboardEvent("keydown", {key: " ", bubbles: true}));
  const afterSpace = {sort: th().getAttribute("aria-sort"), keys: keys(), focused: document.activeElement === th()};
  await tick(false);
  report({afterEnter, afterSpace, afterTick: document.activeElement === th() && th().getAttribute("aria-sort") === "descending"});
}, 300);
"#;
        let Some(r) = machine_chrome(&snap, probe, "light") else {
            return;
        };
        assert_eq!(r["afterEnter"]["sort"], "ascending", "{r}");
        assert_eq!(
            r["afterEnter"]["keys"],
            serde_json::json!(["a-task", "b-task"]),
            "{r}"
        );
        assert_eq!(r["afterEnter"]["focused"], true, "{r}");
        assert_eq!(r["afterSpace"]["sort"], "descending", "{r}");
        assert_eq!(
            r["afterSpace"]["keys"],
            serde_json::json!(["b-task", "a-task"]),
            "{r}"
        );
        assert_eq!(r["afterSpace"]["focused"], true, "{r}");
        assert_eq!(r["afterTick"], true, "{r}");
    }

    /// Fails if `html` contains any `<meta http-equiv="refresh" ...>` tag with a
    /// delay under 5 minutes (300 s) or an unparseable delay.
    pub(crate) fn assert_no_fast_meta_refresh(html: &str) {
        let lower = html.to_ascii_lowercase();
        let mut rest = lower.as_str();
        while let Some(start) = rest.find("<meta") {
            let after = &rest[start..];
            let Some(end) = after.find('>') else { break };
            let tag = &after[..=end];
            if tag.contains("http-equiv") && tag.contains("refresh") {
                let secs = tag.find("content=").and_then(|pos| {
                    let v = tag[pos + "content=".len()..].trim_start();
                    let inner = if let Some(q) = v.strip_prefix('"') {
                        q.split('"').next()?
                    } else if let Some(q) = v.strip_prefix('\'') {
                        q.split('\'').next()?
                    } else {
                        v.split(|c: char| c.is_ascii_whitespace() || c == '>')
                            .next()?
                    };
                    inner.split(';').next()?.trim().parse::<u64>().ok()
                });
                assert!(
                    secs.is_some_and(|s| s >= 300),
                    "found fast meta refresh (< 300s) in served HTML: {tag}"
                );
            }
            rest = &after[end + 1..];
        }
    }

    #[test]
    fn fast_meta_refresh_checker_catches_short_delays_and_accepts_slow_or_none() {
        assert_no_fast_meta_refresh("<html><head><title>ok</title></head></html>");
        assert_no_fast_meta_refresh(
            "<noscript><meta http-equiv=\"refresh\" content=\"300\"></noscript>",
        );
        for bad in [
            "<meta http-equiv=\"refresh\" content=\"10\">",
            "<META HTTP-EQUIV='Refresh' CONTENT='30'>",
            "<meta http-equiv=\"refresh\" content=\"299;url=/\">",
            "<meta http-equiv=\"refresh\" content=\"bad\">",
        ] {
            let hit = std::panic::catch_unwind(|| assert_no_fast_meta_refresh(bad));
            assert!(hit.is_err(), "expected checker to reject {bad}");
        }
    }

    #[test]
    fn is_fragment_query_parses_fragment_flag() {
        assert!(is_fragment_query(Some("fragment=1")));
        assert!(is_fragment_query(Some("a=1&fragment=true&b=2")));
        assert!(!is_fragment_query(None));
        assert!(!is_fragment_query(Some("")));
        assert!(!is_fragment_query(Some("fragment=0")));
        assert!(!is_fragment_query(Some("xfragment=1")));
    }

    #[test]
    fn machine_page_has_no_meta_refresh_and_pauses_when_hidden() {
        assert_no_fast_meta_refresh(PAGE);
        assert!(PAGE.contains("visibilitychange"));
        assert!(PAGE.contains("AbortController"));
        assert!(PAGE.contains("<noscript>"));
        let snap = serde_json::json!({"now": "2026-12-03 10:00", "running": []});
        let probe = r#"
(async () => {
  let hidden = false;
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  await new Promise(r => setTimeout(r, 150));
  const liveBefore = liveTimer !== null;
  const pollBefore = pollTimer !== null;
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  const afterHide = { live: liveTimer === null, poll: pollTimer === null };
  let calls = 0;
  const origTick = tick;
  tick = async function(force) { calls++; return origTick.call(this, force); };
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 150));
  report({
    liveBefore,
    pollBefore,
    afterHide,
    resumedCalls: calls,
    liveAfter: liveTimer !== null,
    pollAfter: pollTimer !== null,
  });
})();
"#;
        let Some(r) = machine_chrome(&snap, probe, "light") else {
            return;
        };
        assert_eq!(r["liveBefore"], true, "{r}");
        assert_eq!(r["pollBefore"], true, "{r}");
        assert_eq!(r["afterHide"]["live"], true, "{r}");
        assert_eq!(r["afterHide"]["poll"], true, "{r}");
        assert_eq!(r["resumedCalls"], 1, "{r}");
        assert_eq!(r["liveAfter"], true, "{r}");
        assert_eq!(r["pollAfter"], true, "{r}");
    }

    #[tokio::test]
    async fn disabled_returns_404() {
        // In every role, the worker's own small page included.
        for role in [None, Some(crate::app::Role::Worker)] {
            let (shared, _dir) = harness();
            shared.config.write().dashboard.enabled = false;
            if let Some(role) = role {
                shared.serve.role.set(role).unwrap();
            }
            let resp = page(shared.clone(), None, true).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{role:?}");
            let resp = machine(&shared, true).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let resp = json(shared.clone(), None, true).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            let resp = hub_json(shared.clone(), None).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }
    }

    #[test]
    fn surface_follows_role_hub_and_config() {
        use crate::app::Role;
        let (shared, _dir) = harness();
        let mut cfg = shared.config.snapshot();
        assert!(!cfg.hub.enabled && !cfg.dashboard.worker_page);
        // Plain atr: unchanged.
        assert_eq!(surface(&cfg, Role::Both), Surface::Machine);
        assert_eq!(surface(&cfg, Role::Hub), Surface::Machine);
        // A worker serves its own small page; the full one only when asked.
        assert_eq!(surface(&cfg, Role::Worker), Surface::Worker { full: false });
        cfg.dashboard.worker_page = true;
        assert_eq!(surface(&cfg, Role::Worker), Surface::Worker { full: true });
        assert_eq!(surface(&cfg, Role::Both), Surface::Machine);
        // A hub shows the hub dashboard; a worker on a hub host keeps its own
        // small page (#242).
        cfg.hub.enabled = true;
        assert_eq!(surface(&cfg, Role::Both), Surface::Hub);
        assert_eq!(surface(&cfg, Role::Hub), Surface::Hub);
        assert_eq!(surface(&cfg, Role::Worker), Surface::Worker { full: true });
        cfg.dashboard.worker_page = false;
        assert_eq!(surface(&cfg, Role::Worker), Surface::Worker { full: false });
        cfg.dashboard.enabled = false;
        for r in [Role::Both, Role::Hub, Role::Worker] {
            assert_eq!(surface(&cfg, r), Surface::Off);
        }
    }

    #[test]
    fn local_request_needs_a_loopback_host_and_no_proxy_headers() {
        let h = |pairs: &[(&str, &str)]| {
            let mut m = axum::http::HeaderMap::new();
            for (k, v) in pairs {
                m.insert(
                    axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    v.parse().unwrap(),
                );
            }
            m
        };
        assert!(is_local_request(&h(&[])));
        assert!(is_local_request(&h(&[("host", "127.0.0.1:7420")])));
        assert!(is_local_request(&h(&[("host", "localhost:7420")])));
        assert!(is_local_request(&h(&[("host", "[::1]:7420")])));
        assert!(!is_local_request(&h(&[("host", "m1.tail1234.ts.net")])));
        assert!(!is_local_request(&h(&[("host", "100.64.0.5:7420")])));
        // Tailscale Serve reaches the loopback listener; a spoofed Host does not
        // make it local.
        assert!(!is_local_request(&h(&[
            ("host", "127.0.0.1:7420"),
            ("x-forwarded-for", "100.64.0.9"),
        ])));
        assert!(!is_local_request(&h(&[
            ("host", "localhost"),
            ("tailscale-user-login", "a@example.com"),
        ])));
        assert!(!is_local_request(&h(&[
            ("host", "localhost"),
            ("forwarded", "for=100.64.0.9"),
        ])));

        // With the connection's peer known, it must be this machine too: a
        // `Host: 127.0.0.1` sent from another machine is not local.
        let lo = h(&[("host", "127.0.0.1:7420")]);
        let peer = |a: &str| Some(a.parse::<std::net::SocketAddr>().unwrap());
        assert!(is_local(&lo, None));
        assert!(is_local(&lo, peer("127.0.0.1:50000")));
        assert!(is_local(&lo, peer("[::1]:50000")));
        assert!(is_local(&lo, peer("[::ffff:127.0.0.1]:50000")));
        assert!(!is_local(&lo, peer("100.64.0.9:50000")));
        assert!(!is_local(&lo, peer("192.168.1.20:50000")));
        assert!(!is_local(&lo, peer("[fd7a:115c:a1e0::1]:50000")));
        // A local peer does not make a proxied request local.
        assert!(!is_local(
            &h(&[("host", "m1.tail1234.ts.net")]),
            peer("127.0.0.1:50000")
        ));
        assert!(!is_local(
            &h(&[
                ("host", "127.0.0.1:7420"),
                ("x-forwarded-for", "100.64.0.9")
            ]),
            peer("127.0.0.1:50000")
        ));
    }

    #[test]
    fn plan_line_short_dates_drop_billing_and_spark_is_blank() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        let tz = crate::tz::DisplayTz::parse("UTC").unwrap();
        crate::plan_usage::cache_clear();
        crate::plan_usage::cache_put(vec![
            ok_row("claude", "five_hour", 1.0, "2026-11-26T13:40:00Z"),
            ok_row("claude", "seven_day", 4.0, "2026-11-28T00:00:00Z"),
            ok_row("grok", "weekly", 12.0, "2026-11-27T04:36:36Z"),
            ok_row("cursor", "cursor_models", 67.3, "2026-12-16T00:00:00Z"),
            ok_row("cursor", "on_demand_usd", 101.1, "2026-12-16T00:00:00Z"),
            ok_row("cursor", "other_models", 100.0, "2026-12-16T00:00:00Z"),
            crate::plan_usage::PlanRow {
                provider: "codex".into(),
                metric: "plan".into(),
                used: None,
                limit: None,
                pct: None,
                resets_at: None,
                source: "codex".into(),
                read_at: "t".into(),
                error: None,
                status: "unknown".into(),
                reason: Some(crate::plan_usage::CODEX_API_KEY_REASON.into()),
            },
        ]);
        let empty = crate::reported::ProviderUsageView::default();
        let claude_view = crate::reported::ProviderUsageView {
            windows: vec![crate::reported::UsageWindowView {
                name: "5h".into(),
                percent_used: Some(1.0),
                resets_at: Some(crate::clock::utc(2026, 11, 26, 13, 40, 0)),
            }],
            extra_credits: Some(9.0),
        };
        assert_eq!(
            dashboard_usage_line("claude", &claude_view, &tz, Timestamp::now()),
            "5h 1% · 7d 4% · resets Nov 28"
        );
        assert_eq!(
            dashboard_usage_line("grok", &empty, &tz, Timestamp::now()),
            "weekly 12% · resets Nov 27"
        );
        assert_eq!(
            dashboard_usage_line("cursor", &empty, &tz, Timestamp::now()),
            "models 67.3% · other 100% · on-demand 101.1% · resets Dec 16"
        );
        assert_eq!(
            dashboard_usage_line("codex", &empty, &tz, Timestamp::now()),
            "API key; usage not supported"
        );
        crate::plan_usage::cache_put(vec![
            ok_row("agy", "gemini_5h", 1.0, "2026-11-26T19:27:00Z"),
            ok_row("agy", "gemini_7d", 1.0, "2026-12-03T14:27:00Z"),
            crate::plan_usage::PlanRow {
                provider: "agy".into(),
                metric: "claude_gpt_5h".into(),
                used: Some(0.0),
                limit: Some(100.0),
                pct: Some(0.0),
                resets_at: None,
                source: "agy usage --json".into(),
                read_at: "t".into(),
                error: None,
                status: "ok".into(),
                reason: None,
            },
            crate::plan_usage::PlanRow {
                provider: "agy".into(),
                metric: "claude_gpt_7d".into(),
                used: Some(0.0),
                limit: Some(100.0),
                pct: Some(0.0),
                resets_at: None,
                source: "agy usage --json".into(),
                read_at: "t".into(),
                error: None,
                status: "ok".into(),
                reason: None,
            },
        ]);
        assert_eq!(
            dashboard_usage_line("agy", &empty, &tz, Timestamp::now()),
            "gemini 5h 1% · 7d 1% · resets Dec 03 · claude/gpt 5h 0% · 7d 0%"
        );
        assert!(
            !dashboard_usage_line("claude", &claude_view, &tz, Timestamp::now()).contains("credit")
        );
        crate::plan_usage::cache_clear();
        assert!(spark_usage_hidden("spark", "", "gpt-5.1-codex"));
        assert!(spark_usage_hidden("local", "spark", ""));
        assert!(spark_usage_hidden("other", "", "spark/deepseek"));
        assert!(!spark_usage_hidden("codex", "", "gpt-5.1-codex"));
        assert!(!PAGE.contains("extra credits"));
        assert!(!PAGE.contains("extra_credits"));
    }

    fn ok_row(provider: &str, metric: &str, pct: f64, reset: &str) -> crate::plan_usage::PlanRow {
        crate::plan_usage::PlanRow {
            provider: provider.into(),
            metric: metric.into(),
            used: Some(pct),
            limit: Some(100.0),
            pct: Some(pct),
            resets_at: Some(reset.into()),
            source: "test".into(),
            read_at: "t".into(),
            error: None,
            status: "ok".into(),
            reason: None,
        }
    }

    #[test]
    fn usage_segments_are_compact_without_zone() {
        let tz = crate::tz::DisplayTz::parse("Europe/Vilnius").unwrap();
        let now = crate::clock::utc(2026, 10, 16, 12, 0, 0);
        let view = crate::reported::ProviderUsageView {
            windows: vec![
                crate::reported::UsageWindowView {
                    name: "5h".into(),
                    percent_used: Some(0.0),
                    resets_at: Some(crate::clock::utc(2026, 10, 16, 17, 20, 0)),
                },
                crate::reported::UsageWindowView {
                    name: "7d".into(),
                    percent_used: Some(4.0),
                    resets_at: Some(crate::clock::utc(2026, 10, 17, 0, 0, 0)),
                },
            ],
            extra_credits: None,
        };
        let segs = crate::reported::provider_usage_segments(&view, &tz, now);
        assert_eq!(segs[0]["text"], "5h 0%");
        assert_eq!(segs[0]["reset"], "resets Oct 16");
        assert_eq!(segs[1]["text"], "7d 4%");
        assert_eq!(segs[1]["reset"], "resets Oct 17");
        assert!(segs[1]["reset_full"]
            .as_str()
            .unwrap()
            .contains("Europe/Vilnius"));
        assert!(!segs[0]["reset"].as_str().unwrap().contains("Vilnius"));
    }

    #[test]
    fn page_drops_zone_suffixes_and_keeps_segments_whole() {
        assert!(PAGE.contains("function usageCell"));
        assert!(PAGE.contains(".seg { white-space: nowrap; }"));
        assert!(PAGE.contains("shortTime(ta.last_activity"));
        assert!(!PAGE.contains("sav.timezone"));
    }

    #[test]
    fn page_has_compact_badges_and_cached_column() {
        assert!(PAGE.contains("CLIs ok"));
        assert!(PAGE.contains("cached"));
        assert!(PAGE.contains("Telegram"));
        assert!(PAGE.contains("savingsRuns"));
    }

    #[test]
    fn page_omits_github_when_not_live_and_scrolls_unbounded_lists() {
        assert!(PAGE.contains("function githubLive"));
        assert!(PAGE.contains("function healthProblem"));
        assert!(PAGE.contains("githubLive(hl.github)"));
        assert!(PAGE.contains("list-scroll"));
        assert!(PAGE.contains("position: sticky"));
        assert!(PAGE.contains("max-height: calc(2.15rem * 6)"));
        assert!(PAGE.contains("null, [\"\",\"\",\"\",\"\",\"\",\"wrap\"], true"));
        assert!(PAGE.contains("null, null, true"));
        assert!(!PAGE.contains("GitHub not connected"));
        assert!(!PAGE.to_ascii_lowercase().contains("github not connected"));
    }

    #[test]
    fn telegram_assistant_block_and_line() {
        let (shared, _dir) = harness();
        let mut cfg = shared.config.snapshot();
        assert!(telegram_assistant(&cfg, &shared.db).is_null());
        assert_eq!(telegram_assistant_line(&Value::Null), None);
        cfg.telegram.enabled = true;
        cfg.telegram.assistant.enabled = true;
        let v = telegram_assistant(&cfg, &shared.db);
        assert_eq!(v["enabled"], true);
        assert_eq!(v["provider_display"], "first available (grok first)");
        assert!(v["workspace"].as_str().unwrap().ends_with("assistant"));
        let line = telegram_assistant_line(&v).unwrap();
        assert!(
            line.starts_with("telegram assistant: provider first available (grok first)"),
            "{line}"
        );
        assert!(
            line.contains("0 chats / 0 runs in the last 24 hours"),
            "{line}"
        );

        // A provider list shows as `a > b`; once a run exists, the provider
        // actually used leads.
        cfg.telegram.assistant.providers = vec!["grok".into(), "claude".into()];
        let v = telegram_assistant(&cfg, &shared.db);
        assert_eq!(v["provider_display"], "grok > claude");
        shared.db.upsert_task("tg42", "", None).unwrap();
        let run = shared.db.start_run("tg42", "claude", "").unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        let v = telegram_assistant(&cfg, &shared.db);
        assert_eq!(v["last_provider"], "claude");
        assert_eq!(v["provider_display"], "claude (config: grok > claude)");
        let line = telegram_assistant_line(&v).unwrap();
        assert!(
            line.starts_with("telegram assistant: provider claude (config: grok > claude)"),
            "{line}"
        );
    }

    #[test]
    fn page_numeric_columns_do_not_wrap() {
        assert!(PAGE.contains("white-space: nowrap; word-break: normal"));
        assert!(PAGE.contains("td.wrap, td.wide { white-space: normal;"));
        assert!(PAGE.contains("class=\"scroll'"));
        assert!(PAGE.contains("list-scroll"));
        assert!(PAGE.contains("shortTime(p.last_success"));
        assert!(PAGE.contains("{t:\"elapsed\",num:true}"));
    }

    #[test]
    fn secs_human_formats() {
        assert_eq!(secs_human(12), "12s");
        assert_eq!(secs_human(75), "1m 15s");
        assert_eq!(secs_human(3600), "1h");
    }

    #[test]
    fn tail_logs_seeks_last_64k_and_redacts_secrets() {
        let (shared, dir) = harness();
        let log_path = dir.path().join("atr.log");
        let mut content = "older-line-that-should-be-skipped\n".repeat(3500);
        content.push_str(&"recent-line\n".repeat(LOG_LINES));
        content.push_str("secret-token=tok123\n");
        std::fs::write(&log_path, &content).unwrap();
        let mut cfg = shared.config.snapshot();
        cfg.log.path = log_path;
        let lines = tail_logs(&cfg, &["tok123".into()]);
        assert!(lines.len() <= LOG_LINES);
        assert!(!lines.iter().any(|l| l.contains("older-line")));
        assert!(lines.iter().any(|l| l == "secret-token=***"));
    }

    #[test]
    fn extra_bind_brackets_bare_ipv6_and_skips_loopback() {
        assert_eq!(
            extra_bind("127.0.0.1:4100", "fd7a::1").as_deref(),
            Some("[fd7a::1]:4100")
        );
        assert_eq!(
            extra_bind("127.0.0.1:4100", "[fd7a::1]").as_deref(),
            Some("[fd7a::1]:4100")
        );
        assert_eq!(extra_bind("[::1]:4100", "::1"), None);
        assert_eq!(extra_bind("[fd7a::1]:4100", "fd7a::1"), None);
    }

    #[test]
    fn route_reason_shown_in_atr_tasks_and_dashboard_json() {
        let _plan_cache = crate::plan_usage::test_cache_lock();
        crate::plan_usage::cache_clear();
        let (shared, _dir) = harness();
        let reason =
            "tier=easy -> spark (windows: spark unknown; host: mhost (load 0.25/0.85, mem 24576 MiB))";
        shared.db.upsert_task("demo-rt1", "/repo", Some(1)).unwrap();
        shared.db.set_task_route_reason("demo-rt1", reason).unwrap();

        // `atr tasks <key>` (both default and --verbose) shows the routing reason.
        let short = crate::app::task_detail_text(&shared, "demo-rt1", false).unwrap();
        assert!(short.contains(&format!("route\t{reason}")), "{short}");
        let verbose = crate::app::task_verbose_text(&shared, "demo-rt1").unwrap();
        assert!(verbose.contains(&format!("route\t{reason}")), "{verbose}");

        // Dashboard JSON exposes `route_reason` on queued tasks.
        let dash = snapshot(&shared);
        let q = dash["queued"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "demo-rt1")
            .expect("queued task in dashboard JSON");
        assert_eq!(q["route_reason"], reason);

        // Finished runs also carry the task's `route_reason`.
        let run = shared
            .db
            .start_run("demo-rt1", "spark", "deepseek")
            .unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();
        shared.db.set_status("demo-rt1", "done").unwrap();
        let dash2 = snapshot(&shared);
        let fin = dash2["finished"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "demo-rt1")
            .expect("finished task in dashboard JSON");
        assert_eq!(fin["route_reason"], reason);
    }

    #[test]
    fn dashboard_json_includes_run_cache_class_reason_and_savings_summary() {
        let _guard = crate::plan_usage::TEST_CACHE_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::plan_usage::cache_clear();
        let (shared, _dir) = harness();
        shared.db.upsert_task("cache-dash", "/repo", None).unwrap();
        let run = shared
            .db
            .start_run("cache-dash", "claude", "claude-opus-5-5")
            .unwrap();
        shared
            .db
            .set_run_cache_classification(run, "avoidable", "idle 1h5m > 1h", Some(3900))
            .unwrap();
        shared.db.finish_run(run, "success", Some(0)).unwrap();

        let snap = snapshot(&shared);
        let fin = snap["finished"].as_array().unwrap();
        let row = fin
            .iter()
            .find(|r| r["key"].as_str() == Some("cache-dash"))
            .unwrap();
        assert_eq!(row["cache_class"].as_str(), Some("avoidable"));
        assert_eq!(row["cache_reason"].as_str(), Some("idle 1h5m > 1h"));
        let cm = &snap["savings"]["cache_misses"];
        assert_eq!(cm["avoidable"].as_i64(), Some(1));
        assert_eq!(cm["avoidable_idle"].as_i64(), Some(1));
        assert_eq!(cm["idle_gaps"][0]["label"].as_str(), Some("1h-2h"));
        assert_eq!(cm["idle_gaps"][0]["count"].as_i64(), Some(1));
    }
}

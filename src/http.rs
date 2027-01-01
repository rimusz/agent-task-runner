use crate::app::{Shared, SubmitOutcome};
use crate::util::ResultLogExt;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

const MAX_HTTP_BODY: usize = 12 * 1024 * 1024;

pub fn router(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/", get(dashboard_page))
        .route("/machine", get(machine_page))
        .route("/hub.json", get(hub_json))
        .route("/dashboard.json", get(dashboard_json))
        .route("/roster", get(roster_page))
        .route("/roster/thread/{id}", get(roster_thread))
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/usage/daily", get(usage_daily))
        .route(crate::shared_config::ROUTE, get(shared_config))
        .route(
            crate::hub_report::ROUTE,
            // Read a little past the limit so an oversized report gets a
            // clean 413 from the handler instead of a reset connection.
            post(hub_report).layer(axum::extract::DefaultBodyLimit::max(
                4 * crate::hub_report::MAX_BODY,
            )),
        )
        // The keyed routes check the key from the headers, then read their
        // own capped body (`keyed_body`, #555).
        .route(crate::hub_command::ROUTE, post(hub_command))
        .route(crate::hub_chat::ROUTE, post(worker_chat))
        .route(crate::hub_task::ROUTE, post(worker_task))
        .route("/tasks/{key}", get(get_task))
        .route("/tasks/{key}/result", get(get_result))
        .route("/mcp", post(mcp_post).get(mcp_get))
        .merge(write_routes(shared.clone()))
        .method_not_allowed_fallback(drain_method_not_allowed)
        .fallback(drain_not_found)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_HTTP_BODY))
        .layer(axum::middleware::from_fn_with_state(
            shared.clone(),
            require_valid_host,
        ))
        .with_state(shared)
}

fn is_loopback_host(h: &str) -> bool {
    let h = h.trim().trim_matches(|c| c == '[' || c == ']');
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
}

fn host_only(host_port: &str) -> &str {
    let s = host_port.trim();
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((h, _)) = rest.split_once(']') {
            return h;
        }
    }
    if s.matches(':').count() == 1 {
        if let Some((h, _)) = s.rsplit_once(':') {
            return h;
        }
    }
    s
}

/// Prevent DNS-rebinding reads on a loopback listener (`127.0.0.1` / `localhost` / `::1`).
///
/// A browser that rebinds `evil.example` to 127.0.0.1 still sends `Host: evil.example`,
/// which is denied. Tailscale Serve also connects to loopback, but sets `Host` to
/// this machine's MagicDNS name (`*.ts.net`). That one name, plus exact entries in
/// `allowed_hosts`, is accepted. The listener stays on loopback. `*` is never a pattern.
async fn require_valid_host(
    State(shared): State<Arc<Shared>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let (listen, allowed) = {
        let cfg = shared.config.read();
        (cfg.listen.clone(), cfg.allowed_hosts.clone())
    };
    if is_loopback_host(host_only(&listen)) {
        if let Some(raw_host) = req.headers().get("host").and_then(|v| v.to_str().ok()) {
            let ok = host_header_allowed(raw_host, &allowed, None)
                || host_header_allowed(raw_host, &allowed, tailscale_magic_dns().as_deref());
            if !ok {
                log_refused(req.uri().path(), "host header denied");
                drain_body(req).await;
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({"ok": false, "error": "host header denied"})),
                )
                    .into_response();
            }
        }
    }
    next.run(req).await
}

/// `true` when `raw_host` is loopback, an exact `allowed_hosts` entry, or this
/// machine's Tailscale MagicDNS name.
fn host_header_allowed(raw_host: &str, allowed: &[String], magic_dns: Option<&str>) -> bool {
    let got = host_only(raw_host);
    if is_loopback_host(got) {
        return true;
    }
    if allowed.iter().any(|a| host_names_eq(a, got)) {
        return true;
    }
    magic_dns.is_some_and(|m| host_names_eq(m, got))
}

fn host_names_eq(configured: &str, got: &str) -> bool {
    let a = host_only(configured).trim_matches('.');
    !a.is_empty()
        && !a.contains('*')
        && !a.contains('/')
        && a.eq_ignore_ascii_case(host_only(got).trim_matches('.'))
}

/// `Self.DNSName` from `tailscale status --json`, only when it is a single
/// `*.ts.net` hostname. Cached for the process. Missing CLI or a non-ts.net
/// name yields nothing (fail closed).
fn tailscale_magic_dns() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            for cli in [
                "tailscale",
                "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
            ] {
                let mut cmd = std::process::Command::new(cli);
                cmd.args(["status", "--json"])
                    .stdin(std::process::Stdio::null());
                let Ok(out) =
                    crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(5))
                else {
                    continue;
                };
                if !out.status.success() {
                    continue;
                }
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(name) =
                    magic_dns_from_status(crate::util::truncate_utf8(&text, 256 * 1024))
                {
                    return Some(name);
                }
            }
            None
        })
        .clone()
}

fn magic_dns_from_status(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let name = v
        .get("Self")?
        .get("DNSName")?
        .as_str()?
        .trim()
        .trim_matches('.');
    if name.is_empty()
        || name.contains('*')
        || name.contains('/')
        || name.contains(' ')
        || name.contains(':')
    {
        return None;
    }
    if !name.to_ascii_lowercase().ends_with(".ts.net") {
        return None;
    }
    Some(name.to_string())
}

/// State-changing routes: same bearer token and Origin check as `/mcp`.
fn write_routes(shared: Arc<Shared>) -> Router<Arc<Shared>> {
    Router::new()
        .route("/tasks", post(create_task))
        .route("/tasks/{key}/messages", post(post_message))
        .route("/tasks/{key}/cancel", post(cancel))
        .route("/tasks/{key}/retry", post(retry))
        .route("/intake/pause", post(intake_pause))
        .route("/intake/resume", post(intake_resume))
        .route("/hooks", post(plugin_hook))
        .route_layer(axum::middleware::from_fn_with_state(
            shared,
            require_write_auth,
        ))
}

/// Max request body read (and discarded) before a deny or unmatched-route 404.
const DENY_DRAIN_LIMIT: usize = 64 * 1024;

/// Closing a socket with unread request bytes makes the kernel send RST,
/// and the client can lose the response (macOS: `Invalid argument` on body
/// read; Linux often still delivers the status). Same as auth deny below.
async fn drain_body(req: axum::extract::Request) {
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(req.into_body(), DENY_DRAIN_LIMIT),
    )
    .await;
}

async fn drain_not_found(req: axum::extract::Request) -> Response {
    drain_body(req).await;
    StatusCode::NOT_FOUND.into_response()
}

/// A known route asked with a method it does not take (a POST with a body to
/// a GET route): 405, after the body is drained, like [`drain_not_found`].
async fn drain_method_not_allowed(req: axum::extract::Request) -> Response {
    drain_body(req).await;
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

async fn require_write_auth(
    State(shared): State<Arc<Shared>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let cfg = shared.config.snapshot();
    if let Some(deny) = auth_failure(&cfg, req.headers()) {
        log_refused(req.uri().path(), &refusal_reason(&deny));
        drain_body(req).await;
        return deny;
    }
    next.run(req).await
}

/// Why [`auth_failure`] refused, for the log (#555): its status code in
/// words, never the token.
fn refusal_reason(deny: &Response) -> String {
    match deny.status() {
        StatusCode::FORBIDDEN => "origin denied".into(),
        StatusCode::UNAUTHORIZED => "missing or invalid bearer token".into(),
        StatusCode::SERVICE_UNAVAILABLE => "no token configured".into(),
        other => format!("HTTP {}", other.as_u16()),
    }
}

fn deny(code: StatusCode, error: String) -> Option<Response> {
    Some((code, Json(json!({"ok": false, "error": error}))).into_response())
}

/// 401 with the RFC 6750 challenge. No `resource_metadata`, so static-token
/// clients are not steered into OAuth discovery.
fn unauthorized(error: &str) -> Option<Response> {
    let body = Json(json!({"ok": false, "error": error}));
    Some(
        (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", r#"Bearer realm="atr""#)],
            body,
        )
            .into_response(),
    )
}

/// Origin + bearer check shared by `/mcp` and the write routes.
/// 403 foreign browser Origin, 503 no token configured, 401 missing/bad token.
fn auth_failure(cfg: &crate::config::Config, headers: &HeaderMap) -> Option<Response> {
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    if !crate::mcp::origin_allowed(origin, &cfg.listen) {
        return deny(StatusCode::FORBIDDEN, "origin denied".into());
    }
    let Some(want) = crate::mcp::read_token(&cfg.mcp) else {
        return deny(
            StatusCode::SERVICE_UNAVAILABLE,
            crate::mcp::token_missing_error(&cfg.mcp),
        );
    };
    let got = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(crate::mcp::bearer_token);
    let Some(got) = got else {
        return unauthorized("missing bearer token");
    };
    if !crate::mcp::tokens_equal(&got, &want) {
        return unauthorized("invalid bearer token");
    }
    None
}

/// The TCP peer, when the listener records it (`serve_app`; a test that
/// serves a bare `Router` has none).
/// axum 0.8 has no optional `ConnectInfo` extractor; the connect info is a
/// request extension, so read it through `Option<Extension<_>>`.
type Peer = Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>;

fn is_local(headers: &HeaderMap, peer: Peer) -> bool {
    crate::dashboard::is_local(headers, peer.map(|p| p.0 .0))
}

/// Serve `app` so that its handlers see who connected: a local-only page
/// then checks the connection, not only the `Host` header.
pub async fn serve_app(listener: tokio::net::TcpListener, app: Router) -> std::io::Result<()> {
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
}

async fn dashboard_page(
    State(shared): State<Arc<Shared>>,
    uri: axum::http::Uri,
    peer: Peer,
    headers: HeaderMap,
) -> impl IntoResponse {
    let local = is_local(&headers, peer);
    crate::dashboard::page(shared, uri.query(), local).await
}

async fn machine_page(
    State(shared): State<Arc<Shared>>,
    peer: Peer,
    headers: HeaderMap,
) -> impl IntoResponse {
    crate::dashboard::machine(&shared, is_local(&headers, peer)).await
}

async fn roster_page(
    State(shared): State<Arc<Shared>>,
    uri: axum::http::Uri,
    peer: Peer,
    headers: HeaderMap,
) -> impl IntoResponse {
    crate::dashboard::roster(shared, None, uri.query(), is_local(&headers, peer)).await
}

async fn roster_thread(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    peer: Peer,
    headers: HeaderMap,
    req: axum::extract::Request,
) -> Response {
    // Not a number: no such page.
    let Ok(id) = id.parse::<i64>() else {
        return drain_not_found(req).await;
    };
    crate::dashboard::roster(shared, Some(id), None, is_local(&headers, peer)).await
}

async fn hub_json(State(shared): State<Arc<Shared>>, uri: axum::http::Uri) -> impl IntoResponse {
    crate::dashboard::hub_json(shared, uri.query()).await
}

async fn dashboard_json(
    State(shared): State<Arc<Shared>>,
    uri: axum::http::Uri,
    peer: Peer,
    headers: HeaderMap,
) -> impl IntoResponse {
    let local = is_local(&headers, peer);
    crate::dashboard::json(shared, uri.query(), local).await
}

async fn health(State(shared): State<Arc<Shared>>) -> impl IntoResponse {
    let running = crate::util::lock_or_recover(&shared.run.inflight).len();
    Json(json!({
        "ok": true,
        "running": running,
        "service": "atr",
        // #418: the follow-hub upgrade checks the restarted worker by it.
        "version": crate::VERSION,
    }))
}

async fn status(State(shared): State<Arc<Shared>>) -> Response {
    // Keeps `plan_usage` fresh for a hub that reads this; never waits for it.
    crate::plan_usage::refresh_in_background(shared.clone());
    // Held pool slots need `git` per parked tree: read off the request path.
    crate::poolslots::refresh_held_in_background(shared.clone());
    // Blocking DB/host work runs on the blocking pool, not the async workers.
    let built = tokio::task::spawn_blocking(move || {
        let raw = shared.status_json();
        let cfg = shared.config.snapshot();
        let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config.path));
        crate::dashboard::redact_secret_values(&raw.to_string(), &secrets)
    })
    .await;
    match built {
        Ok(body) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("status: {e}")})),
        )
            .into_response(),
    }
}

async fn usage_daily(State(shared): State<Arc<Shared>>, uri: axum::http::Uri) -> Response {
    // `?hours=N` (#338): hourly rows for the hub's "Last 24 hours".
    let hours = match crate::usage::hourly_hours_from_query(uri.query()) {
        Ok(h) => h,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": msg})),
            )
                .into_response();
        }
    };
    let days = match crate::usage::daily_days_from_query(uri.query()) {
        Ok(d) => d,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": msg})),
            )
                .into_response();
        }
    };
    let built = tokio::task::spawn_blocking(move || {
        let cfg = shared.config.snapshot();
        let now = jiff::Timestamp::now();
        let raw = match hours {
            Some(h) => crate::usage::hourly_json(&shared.db, &cfg, h, now)?,
            None => crate::usage::daily_json(&shared.db, &cfg, days, now)?,
        };
        let secrets = crate::dashboard::collect_secrets_with_path(&cfg, Some(&shared.config.path));
        Ok::<String, anyhow::Error>(crate::dashboard::redact_secret_values(
            &raw.to_string(),
            &secrets,
        ))
    })
    .await;
    match built {
        Ok(Ok(body)) => (
            StatusCode::OK,
            [
                (axum::http::header::CONTENT_TYPE, "application/json"),
                (axum::http::header::CACHE_CONTROL, "no-store"),
            ],
            body,
        )
            .into_response(),
        Ok(Err(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("usage daily: {e}")})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("usage daily: {e}")})),
        )
            .into_response(),
    }
}

/// Hub only (`[shared_config] serve = true`): the class lists and repo list
/// workers follow. Read-only; holds no paths, tokens or other secrets.
async fn shared_config(State(shared): State<Arc<Shared>>) -> Response {
    let built = tokio::task::spawn_blocking(move || {
        let cfg = shared.config.snapshot();
        cfg.shared_config.serve.then(|| {
            let mut doc = crate::shared_config::Published::from_config(&cfg);
            crate::shared_config::stamp(&shared.db, &mut doc, true);
            doc
        })
    })
    .await;
    match built {
        Ok(Some(doc)) => (StatusCode::OK, Json(doc)).into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "this atr does not serve a shared config ([shared_config] serve is off)"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("shared config: {e}")})),
        )
            .into_response(),
    }
}

/// Hub only: a worker's pushed task report or heartbeat (`[hub_report]` on
/// the worker). No token, like `/status`: the report stores a heartbeat,
/// makes the hub read that worker's `/status` now and, for a needs_attention
/// left to the hub (#424), queues one line for an agent the hub's own config
/// names as a `[[repo]] owner` and, on a hub whose chat bot is on, queues the
/// task alert cards it carries for that bot (#447); it never decides a lane.
/// A browser page
/// cannot post here (foreign `Origin` is refused).
async fn hub_report(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let listen = shared.config.read().listen.clone();
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    if !crate::mcp::origin_allowed(origin, &listen) {
        log_refused(crate::hub_report::ROUTE, "origin denied");
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "origin denied"})),
        )
            .into_response();
    }
    if body.len() > crate::hub_report::MAX_BODY {
        log_refused(crate::hub_report::ROUTE, "report too large");
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"ok": false, "error": "report too large"})),
        )
            .into_response();
    }
    let report: crate::hub_report::Report = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("bad report: {e}")})),
            )
                .into_response()
        }
    };
    // #447 part 3: a report with the hub's key keeps the buttons of its
    // chat messages; without it, only a task card's own.
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match tokio::task::spawn_blocking(move || {
        let keyed = {
            let cfg = shared.config.read();
            crate::hub_report::report_keyed(&cfg, auth.as_deref())
        };
        crate::hub_report::receive_keyed(&shared, report, keyed)
    })
    .await
    {
        Ok(reply) => (
            StatusCode::from_u16(reply.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.body),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("hub report: {e}")})),
        )
            .into_response(),
    }
}

/// The key file a hub route checks (`[hub] command_token_file`).
fn hub_key(cfg: &crate::config::Config) -> Option<std::path::PathBuf> {
    cfg.hub.command_token_file.clone()
}

/// The key file a worker route checks (`[hub_report] command_token_file`).
fn worker_key(cfg: &crate::config::Config) -> Option<std::path::PathBuf> {
    cfg.hub_report.command_token_file.clone()
}

/// A keyed POST route (#555): refuse a foreign `Origin`, and a missing or
/// wrong bearer key when the key file is set and readable, from the headers
/// alone, before the body is read; then read at most `limit` bytes. Every
/// refusal is logged (never the key). The route's own `receive` checks the
/// key again and answers the cases left (no key file: 503). Returns the
/// `Authorization` header and the body.
async fn keyed_body(
    shared: &Arc<Shared>,
    req: axum::extract::Request,
    limit: usize,
    key_file: fn(&crate::config::Config) -> Option<std::path::PathBuf>,
    route: &'static str,
) -> std::result::Result<(Option<String>, Bytes), Box<Response>> {
    let (listen, path) = {
        let cfg = shared.config.read();
        (cfg.listen.clone(), key_file(&cfg))
    };
    let refuse = |code: StatusCode, why: &str| {
        Box::new((code, Json(json!({"ok": false, "error": why}))).into_response())
    };
    let origin = req.headers().get("origin").and_then(|v| v.to_str().ok());
    if !crate::mcp::origin_allowed(origin, &listen) {
        log_refused(route, "origin denied");
        drain_body(req).await;
        return Err(refuse(StatusCode::FORBIDDEN, "origin denied"));
    }
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(want) = path.as_deref().and_then(crate::hub_command::read_key) {
        let why = match auth.as_deref().and_then(crate::mcp::bearer_token) {
            None => Some("missing key"),
            Some(got) if !crate::mcp::tokens_equal(&got, &want) => Some("invalid key"),
            Some(_) => None,
        };
        if let Some(why) = why {
            log_refused(route, why);
            drain_body(req).await;
            return Err(refuse(StatusCode::UNAUTHORIZED, why));
        }
    }
    match axum::body::to_bytes(req.into_body(), limit).await {
        Ok(body) => Ok((auth, body)),
        Err(_) => {
            log_refused(route, "request too large");
            Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "request too large"))
        }
    }
}

/// #555: one log line per refused request: the route and why, never a key
/// or token.
fn log_refused(route: &str, why: &str) {
    tracing::warn!(route, why, "http: refused a request");
}

/// Hub only: `/drain`, `/undrain` and `/hosts` from a chat bot that runs
/// in another process (`[hub_report] command_token_file` on its side). Needs
/// the key in `[hub] command_token_file`; off while that is empty. A browser
/// page cannot post here (foreign `Origin` is refused).
async fn hub_command(State(shared): State<Arc<Shared>>, req: axum::extract::Request) -> Response {
    let (auth, body) = match keyed_body(
        &shared,
        req,
        crate::hub_command::MAX_BODY,
        hub_key,
        crate::hub_command::ROUTE,
    )
    .await
    {
        Ok(got) => got,
        Err(deny) => return *deny,
    };
    match tokio::task::spawn_blocking(move || {
        crate::hub_command::receive(&shared, auth.as_deref(), &body)
    })
    .await
    {
        Ok(reply) => (
            StatusCode::from_u16(reply.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.body),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("hub command: {e}")})),
        )
            .into_response(),
    }
}

/// Worker only: a task command from the chat bot in the hub service (#447).
/// Needs the key in `[hub_report] command_token_file`; off while that is
/// empty. A browser page cannot post here (foreign `Origin` is refused).
async fn worker_chat(State(shared): State<Arc<Shared>>, req: axum::extract::Request) -> Response {
    let (auth, body) = match keyed_body(
        &shared,
        req,
        crate::hub_chat::MAX_BODY,
        worker_key,
        crate::hub_chat::ROUTE,
    )
    .await
    {
        Ok(got) => got,
        Err(deny) => return *deny,
    };
    match tokio::task::spawn_blocking(move || {
        crate::hub_chat::receive(&shared, auth.as_deref(), &body)
    })
    .await
    {
        Ok(reply) => (
            StatusCode::from_u16(reply.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.body),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("worker chat: {e}")})),
        )
            .into_response(),
    }
}

/// Worker only: a same-branch task queued by the hub's per-PR watch (#511).
/// Needs the key in `[hub_report] command_token_file`; off while that is
/// empty. A browser page cannot post here (foreign `Origin` is refused).
async fn worker_task(State(shared): State<Arc<Shared>>, req: axum::extract::Request) -> Response {
    let (auth, body) = match keyed_body(
        &shared,
        req,
        crate::hub_task::MAX_BODY,
        worker_key,
        crate::hub_task::ROUTE,
    )
    .await
    {
        Ok(got) => got,
        Err(deny) => return *deny,
    };
    match tokio::task::spawn_blocking(move || {
        crate::hub_task::receive(&shared, auth.as_deref(), &body)
    })
    .await
    {
        Ok(reply) => (
            StatusCode::from_u16(reply.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(reply.body),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("worker task: {e}")})),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize, Default)]
struct TaskIn {
    #[serde(default, alias = "text", alias = "message", alias = "prompt")]
    body: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    webhook: Option<String>,
    #[serde(default)]
    patch: Option<String>,
    #[serde(default, alias = "triage_spec")]
    triage: Option<String>,
    #[serde(default)]
    issue: Option<i64>,
    #[serde(default)]
    shadow: bool,
    #[serde(default)]
    tests_ok: bool,
    #[serde(default)]
    check_only: bool,
    #[serde(default)]
    provider: Option<String>,
    /// Model for `provider` (needs `provider`).
    #[serde(default)]
    model: Option<String>,
    /// Required capabilities: `"browser"`, `"desktop"`, or a list.
    #[serde(default, deserialize_with = "crate::task::de_needs")]
    needs: Vec<String>,
    /// Task keys this one waits for.
    #[serde(default, deserialize_with = "crate::deps::de_after")]
    after: Vec<String>,
    /// Optional; the `Idempotency-Key` header wins when both are set.
    #[serde(default, alias = "idempotencyKey")]
    idempotency_key: Option<String>,
    #[serde(default, alias = "attachments")]
    files: Vec<crate::intake::FileIn>,
    #[serde(default, deserialize_with = "de_labels")]
    labels: String,
    #[serde(default)]
    run_timeout: Option<String>,
    #[serde(default)]
    stall_resumes: Option<u32>,
    #[serde(default)]
    overflow_on_cap: Option<bool>,
    /// Per-task kill-switch (#665): `max_tokens`, `max_cost_usd`,
    /// `max_turns_total`, `max_repeated_failures`.
    #[serde(default, flatten)]
    kill_switch: crate::kill_switch::Limits,
    /// Touched Dev Client flows (`customer.smoke,provider.smoke`). Alias `loop-flows`.
    #[serde(default, alias = "loop-flows")]
    loop_flows: Option<String>,
    /// Pull request number used when deriving touched flows.
    #[serde(default)]
    pr: Option<u64>,
    #[serde(default)]
    liveness_paths: Option<Vec<String>>,
    /// Existing branch of origin to commit on (#302).
    #[serde(default)]
    branch: Option<String>,
    /// Base of a pull request opened for `branch` when it has none.
    #[serde(default)]
    base: Option<String>,
}

fn de_labels<'de, D>(d: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(d)? {
        None => String::new(),
        Some(OneOrMany::One(s)) => s,
        Some(OneOrMany::Many(v)) => v.join(","),
    })
}

#[derive(Debug, Deserialize, Default)]
struct MessageIn {
    #[serde(default, alias = "text", alias = "message")]
    body: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    issue: Option<i64>,
    #[serde(default)]
    shadow: bool,
    #[serde(default)]
    tests_ok: bool,
    #[serde(default)]
    check_only: bool,
    /// Stop the live turn and resume its session with this message.
    #[serde(default)]
    interrupt: bool,
    #[serde(default)]
    labels: Option<String>,
    #[serde(default)]
    run_timeout: Option<String>,
    #[serde(default)]
    stall_resumes: Option<u32>,
    #[serde(default)]
    overflow_on_cap: Option<bool>,
    /// Per-task kill-switch (#665).
    #[serde(default, flatten)]
    kill_switch: crate::kill_switch::Limits,
    #[serde(default)]
    liveness_paths: Option<Vec<String>>,
}

async fn create_task(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    Json(payload): Json<TaskIn>,
) -> impl IntoResponse {
    let Some(body) = payload.body.filter(|s| !s.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "missing body"})),
        );
    };
    let cfg = shared.config.snapshot();
    let files = match crate::intake::parse_files(payload.files, cfg.max_prompt_bytes) {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    let header_key = headers.get("idempotency-key").and_then(|v| v.to_str().ok());
    let idempotency_key =
        crate::intake::pick_idempotency_key(header_key, payload.idempotency_key.as_deref());
    let source = payload.source.clone();
    match crate::util::blocking_here(|| {
        crate::intake::create(
            &shared,
            crate::intake::CreateIn {
                body,
                title: payload.title,
                key: payload.key,
                repo: payload.repo,
                dir: payload.dir,
                workspace: payload.workspace,
                output: payload.output,
                webhook: payload.webhook,
                patch: payload.patch,
                triage: payload.triage,
                provider: payload.provider,
                model: payload.model,
                needs: payload.needs,
                after: payload.after,
                source: source.clone().unwrap_or_else(|| "http".into()),
                source_kind: source
                    .as_deref()
                    .and_then(|s| crate::task::SourceKind::parse(s).ok())
                    .unwrap_or(crate::task::SourceKind::Http)
                    .as_str()
                    .into(),
                issue: payload.issue,
                shadow: payload.shadow,
                tests_ok: payload.tests_ok,
                check_only: payload.check_only,
                labels: payload.labels,
                run_timeout: payload.run_timeout.unwrap_or_default(),
                stall_resumes: payload.stall_resumes,
                overflow_on_cap: payload.overflow_on_cap,
                kill_switch: payload.kill_switch.normalized(),
                loop_flows: payload.loop_flows,
                pr: payload.pr,
                liveness_paths: payload.liveness_paths,
                branch: payload.branch,
                branch_verbatim: false,
                base: payload.base,
                expected_head: None,
                files,
                idempotency_key,
                repo_named_prefix: false,
            },
        )
    }) {
        Ok(out) => {
            let code = if out.status == "queued" {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            (code, Json(out.to_json()))
        }
        Err(crate::intake::CreateError::BadRequest(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
        Err(crate::intake::CreateError::Conflict(e)) => {
            (StatusCode::CONFLICT, Json(json!({"ok": false, "error": e})))
        }
        Err(crate::intake::CreateError::Internal(e)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn get_task(State(shared): State<Arc<Shared>>, Path(key): Path<String>) -> impl IntoResponse {
    match shared.db.get_task(&key) {
        Ok(Some(t)) => {
            let cfg = shared.config.snapshot();
            let files = crate::intake::list_attachment_names(&cfg.state_db, &t.key);
            let mut body = json!({
                "ok": true,
                "key": t.key,
                "status": t.status,
                "workspace": t.workspace_kind,
                "output": t.output_kind,
                "source": t.source_kind,
                "repo": t.repo,
                "issue": t.issue,
                "title": t.title,
                "loop_flows": t.loop_flows,
                "loop_flows_note": t.loop_flows_note,
            });
            if !files.is_empty() {
                body["files"] = json!(files);
            }
            (StatusCode::OK, Json(body))
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("unknown task {key}")})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

/// A task's result and diff. Needs the bearer token (as `/mcp`), unless
/// the request is local (#555): a diff can hold code and data that the open
/// `/status` and dashboard never show.
async fn get_result(
    State(shared): State<Arc<Shared>>,
    Path(key): Path<String>,
    peer: Peer,
    headers: HeaderMap,
) -> Response {
    if !is_local(&headers, peer) {
        let cfg = shared.config.snapshot();
        if let Some(deny) = auth_failure(&cfg, &headers) {
            log_refused("/tasks/:key/result", &refusal_reason(&deny));
            return deny;
        }
    }
    result_of(&shared, &key).await.into_response()
}

async fn result_of(shared: &Arc<Shared>, key: &str) -> impl IntoResponse {
    match shared.db.get_task(key) {
        Ok(Some(t)) => {
            let sh = Arc::clone(shared);
            let mut payload = tokio::task::spawn_blocking(move || {
                crate::output::result_payload(&sh.config, &sh.db, &t)
            })
            .await
            .unwrap_or_else(|_| json!({}));
            payload["ok"] = json!(true);
            (StatusCode::OK, Json(payload))
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("unknown task {key}")})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn post_message(
    State(shared): State<Arc<Shared>>,
    Path(key): Path<String>,
    Json(payload): Json<MessageIn>,
) -> impl IntoResponse {
    let Some(body) = payload.body.filter(|s| !s.trim().is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "missing body"})),
        );
    };
    match shared.submit_with(
        &key,
        &body,
        payload.source.as_deref().unwrap_or("http"),
        payload.repo.as_deref(),
        payload.issue,
        payload.shadow,
        payload.tests_ok,
        crate::app::SubmitOpts {
            check_only: payload.check_only,
            labels: payload.labels.unwrap_or_default(),
            run_timeout: payload.run_timeout.unwrap_or_default(),
            stall_resumes: payload.stall_resumes,
            overflow_on_cap: payload.overflow_on_cap,
            kill_switch: payload.kill_switch.normalized(),
            liveness_paths: payload.liveness_paths,
            ..crate::app::SubmitOpts::default()
        },
    ) {
        Ok(SubmitOutcome::Accepted) => (
            StatusCode::OK,
            Json(json!({"ok": true, "status": "accepted", "key": key})),
        ),
        Ok(SubmitOutcome::Queued) => {
            let mut out = json!({"ok": true, "status": "queued", "key": key});
            if payload.interrupt {
                match shared.interrupt_live(&key) {
                    Ok(i) => out["interrupt"] = json!(i.as_str()),
                    Err(e) => out["interrupt_error"] = json!(e.to_string()),
                }
            }
            (StatusCode::ACCEPTED, Json(out))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Debug, Deserialize, Default)]
struct CancelIn {
    #[serde(default)]
    force: bool,
}

async fn cancel(
    State(shared): State<Arc<Shared>>,
    Path(key): Path<String>,
    body: Bytes,
) -> impl IntoResponse {
    let force = if body.iter().all(|b| b.is_ascii_whitespace()) {
        false
    } else {
        match serde_json::from_slice::<CancelIn>(&body) {
            Ok(c) => c.force,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"ok": false, "error": format!("invalid json: {e}")})),
                );
            }
        }
    };
    match shared.cancel(&key, force) {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "key": key}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn retry(
    State(shared): State<Arc<Shared>>,
    Path(key): Path<String>,
    // Consume leftover POST bytes so the kernel does not RST (macOS EINVAL).
    _body: Bytes,
) -> impl IntoResponse {
    match shared.retry(&key) {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "key": key}))),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn intake_pause(State(shared): State<Arc<Shared>>, _body: Bytes) -> impl IntoResponse {
    shared.set_intake_paused(true);
    Json(json!({"ok": true, "intake_paused": true}))
}

async fn intake_resume(State(shared): State<Arc<Shared>>, _body: Bytes) -> impl IntoResponse {
    shared.set_intake_paused(false);
    Json(json!({"ok": true, "intake_paused": false}))
}

async fn plugin_hook(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    // Claude's own hook payload has no task key; its hook script sends one.
    let task = payload
        .get("task")
        .or_else(|| payload.get("task_key"))
        .and_then(|v| v.as_str())
        .or_else(|| headers.get("x-atr-task").and_then(|v| v.to_str().ok()))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let kind = payload
        .get("hook_event_name")
        .or_else(|| payload.get("event"))
        .or_else(|| payload.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("hook");
    let run_id = if !task.is_empty() {
        shared
            .db
            .open_run_for_task(&task)
            .ok()
            .flatten()
            .or_else(|| {
                shared
                    .db
                    .list_runs(Some(&task))
                    .ok()
                    .and_then(|r| r.into_iter().last().map(|x| x.id))
            })
    } else {
        None
    };
    if let Some(id) = run_id {
        let raw = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
        shared
            .db
            .insert_event(id, kind, &raw)
            .or_log("db.insert_event");
    }
    if crate::live_state::hook_means_waiting(kind) {
        // Only a live run can wait; an unknown task or run is accepted and ignored.
        if let (Some(id), false) = (run_id, task.is_empty()) {
            let cfg = shared.config.snapshot();
            let shared = shared.clone();
            let task = task.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if crate::live_state::mark_waiting(&shared.db, &task, id) {
                    let row = shared.db.get_task(&task).ok().flatten();
                    crate::live_state::emit_waiting(&cfg, row.as_ref(), &task);
                }
            })
            .await;
        }
    } else if matches!(kind, "Stop" | "StopFailure" | "SubagentStop")
        && !task.is_empty()
        && !crate::telegram::is_assistant_key(&task)
    {
        let cfg = shared.config.snapshot();
        let row = shared.db.get_task(&task).ok().flatten();
        let shadow = row.as_ref().is_some_and(|t| t.shadow);
        let msg = format!("hook {kind} {task}");
        let _ = tokio::task::spawn_blocking(move || {
            crate::notify::emit(&cfg, crate::notify::Event::Hook, &msg, shadow, row.as_ref());
        })
        .await;
    }
    (StatusCode::OK, Json(json!({"ok": true})))
}

async fn mcp_get() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [("allow", "POST")],
        "POST JSON-RPC to /mcp",
    )
}

async fn mcp_post(State(shared): State<Arc<Shared>>, req: axum::extract::Request) -> Response {
    let cfg = shared.config.snapshot();
    if !cfg.mcp.enabled {
        drain_body(req).await;
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "mcp disabled"})),
        )
            .into_response();
    }
    if let Some(deny) = auth_failure(&cfg, req.headers()) {
        log_refused("/mcp", &refusal_reason(&deny));
        drain_body(req).await;
        return deny;
    }
    let accept = req
        .headers()
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let Ok(body) = axum::body::to_bytes(req.into_body(), MAX_HTTP_BODY).await else {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"ok": false, "error": "request body too large"})),
        )
            .into_response();
    };
    let raw = String::from_utf8_lossy(&body);
    let Some(payload) = crate::mcp::handle_message(&shared, &raw).await else {
        return StatusCode::ACCEPTED.into_response();
    };
    if accept.contains("text/event-stream") && !accept.contains("application/json") {
        let data = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
        return (
            StatusCode::OK,
            [
                ("content-type", "text/event-stream"),
                ("cache-control", "no-cache"),
            ],
            format!("event: message\ndata: {data}\n\n"),
        )
            .into_response();
    }
    (StatusCode::OK, Json(payload)).into_response()
}

/// GET-only router for an extra `[dashboard] bind` (Tailscale IP).
pub fn dashboard_only(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/", get(dashboard_page))
        .route("/hub.json", get(hub_json))
        .route("/dashboard.json", get(dashboard_json))
        .route("/roster", get(roster_page))
        .route("/roster/thread/{id}", get(roster_thread))
        .route("/health", get(health))
        .route("/tasks/{key}/result", get(get_result))
        .method_not_allowed_fallback(drain_method_not_allowed)
        .fallback(drain_not_found)
        .layer(axum::middleware::from_fn_with_state(
            shared.clone(),
            require_dashboard_host,
        ))
        .with_state(shared)
}

/// The `Host` guard of the extra `[dashboard] bind` listener (#555): the
/// same DNS-rebinding defence as [`require_valid_host`] on loopback. A page
/// on another site that rebinds its name to the bind address still sends
/// its own name as `Host`, which is refused. Accepted: the bind address or
/// name itself, loopback, an exact `allowed_hosts` entry and this machine's
/// Tailscale MagicDNS name. A request without `Host` (HTTP/1.0) passes, as
/// on the main listener.
async fn require_dashboard_host(
    State(shared): State<Arc<Shared>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let (bind, allowed) = {
        let cfg = shared.config.read();
        (cfg.dashboard.bind.clone(), cfg.allowed_hosts.clone())
    };
    if let Some(raw_host) = req.headers().get("host").and_then(|v| v.to_str().ok()) {
        let ok = dashboard_host_allowed(raw_host, &bind, &allowed)
            || host_header_allowed(raw_host, &allowed, tailscale_magic_dns().as_deref());
        if !ok {
            log_refused("dashboard bind", "host header denied");
            drain_body(req).await;
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"ok": false, "error": "host header denied"})),
            )
                .into_response();
        }
    }
    next.run(req).await
}

/// `raw_host` is the `[dashboard] bind` host, loopback or an
/// `allowed_hosts` entry.
fn dashboard_host_allowed(raw_host: &str, bind: &str, allowed: &[String]) -> bool {
    host_header_allowed(raw_host, allowed, None) || host_names_eq(bind, raw_host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;
    use crate::mcp::write_token_file;

    const TEST_TOKEN: &str = "http-write-test-token";

    /// Test config; adds an `[mcp]` token file unless `extra` sets its own.
    fn shared(dir: &std::path::Path, extra: &str) -> Arc<Shared> {
        let tok = dir.join("write.token");
        crate::mcp::write_token_file(&tok, TEST_TOKEN).unwrap();
        let owned;
        let extra = if extra.contains("[mcp]") {
            extra
        } else {
            owned = format!(
                "{extra}\n[mcp]\nenabled = true\ntoken_env = \"ATR_HTTP_WRITE_TEST_UNSET\"\ntoken_file = \"{}\"\n",
                tok.display()
            );
            owned.as_str()
        };
        let cfg_path = dir.join("config.toml");
        let prompt = dir.join("p.md");
        std::fs::write(&prompt, "p\n").unwrap();
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{db}"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{prompt}"
display_timezone = "UTC"
{extra}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("s.db").display(),
                root = dir.display(),
                prompt = prompt.display(),
            ),
        )
        .unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        Shared::from_config(cfg_path, cfg).unwrap()
    }

    async fn listen(shared: Arc<Shared>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // As `atr serve` does: handlers see who connected.
        tokio::spawn(async move {
            serve_app(listener, router(shared)).await.ok();
        });
        format!("http://{addr}")
    }

    fn status(err: ureq::Error) -> u16 {
        status_body(err).0
    }

    fn status_body(err: ureq::Error) -> (u16, String) {
        match err {
            ureq::Error::Status(code, resp) => {
                (code, resp.into_string().expect("read response body"))
            }
            other => panic!("{other}"),
        }
    }

    /// A POST with a body to a GET-only route is refused with 405, and the
    /// client reads that answer: the body is drained first. Unread request
    /// bytes make the kernel reset the connection, and on macOS the client
    /// then fails to read the response (`Invalid argument`), as
    /// `usage_daily_returns_per_provider_day_rows_caps_days_and_redacts_secrets`
    /// did on CI.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_post_with_a_body_to_a_get_route_gets_a_readable_405() {
        let dir = tempfile::tempdir().unwrap();
        let base = listen(shared(dir.path(), "")).await;
        let body = "x".repeat(48 * 1024);
        for route in ["status", "usage/daily", "health", "hub.json"] {
            for _ in 0..5 {
                let url = format!("{base}/{route}");
                let b = body.clone();
                let err = tokio::task::spawn_blocking(move || {
                    ureq::post(&url).send_string(&b).unwrap_err()
                })
                .await
                .unwrap();
                assert_eq!(status(err), 405, "{route}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_http_auth_origin_and_json() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("mcp.token");
        write_token_file(&token_path, "http-mcp-test-token").unwrap();
        let extra = format!(
            r#"
[mcp]
enabled = true
token_env = "ATR_MCP_HTTP_TEST_UNSET"
token_file = "{token}"
"#,
            token = token_path.display()
        );
        let s = shared(dir.path(), &extra);
        let base = listen(s).await;
        let url = format!("{base}/mcp");
        let get = ureq::get(&url).call().unwrap_err();
        assert_eq!(status(get), 405);
        let missing = ureq::post(&url)
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .unwrap_err();
        assert_eq!(status(missing), 401);
        let bad = ureq::post(&url)
            .set("Authorization", "Bearer wrong-token")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .unwrap_err();
        assert_eq!(status(bad), 401);
        let origin = ureq::post(&url)
            .set("Authorization", "Bearer http-mcp-test-token")
            .set("Origin", "https://evil.example")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .unwrap_err();
        assert_eq!(status(origin), 403);
        let ok = ureq::post(&url)
            .set("Authorization", "Bearer http-mcp-test-token")
            .set("Accept", "application/json")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .unwrap();
        assert_eq!(ok.status(), 200);
        let body = ok.into_string().unwrap();
        assert!(body.contains("\"atr\""), "{body}");
        assert!(!body.contains("http-mcp-test-token"), "{body}");
        let note = ureq::post(&url)
            .set("Authorization", "Bearer http-mcp-test-token")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .unwrap();
        assert_eq!(note.status(), 202);
        let sse = ureq::post(&url)
            .set("Authorization", "Bearer http-mcp-test-token")
            .set("Accept", "text/event-stream")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#)
            .unwrap();
        assert_eq!(sse.status(), 200);
        assert!(sse
            .header("content-type")
            .unwrap_or("")
            .contains("text/event-stream"));
        let sse_body = sse.into_string().unwrap();
        assert!(sse_body.contains("event: message"), "{sse_body}");
        assert!(!sse_body.contains("http-mcp-test-token"), "{sse_body}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_http_streamable_compliance_for_remote_clients() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("mcp.token");
        write_token_file(&token_path, "http-mcp-compat-token").unwrap();
        let extra = format!(
            "\n[mcp]\nenabled = true\ntoken_env = \"ATR_MCP_HTTP_TEST_UNSET\"\ntoken_file = \"{}\"\n",
            token_path.display()
        );
        let s = shared(dir.path(), &extra);
        let base = listen(s).await;
        let url = format!("{base}/mcp");
        let post = |body: &str| {
            ureq::post(&url)
                .set("Authorization", "Bearer http-mcp-compat-token")
                .set("Accept", "application/json, text/event-stream")
                .set("Content-Type", "application/json")
                .send_string(body)
                .unwrap()
        };
        // 401 carries a Bearer challenge without OAuth resource metadata.
        let missing = ureq::post(&url)
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .unwrap_err();
        let ureq::Error::Status(401, resp) = missing else {
            panic!("expected 401");
        };
        let challenge = resp.header("www-authenticate").unwrap_or("").to_string();
        assert!(challenge.starts_with("Bearer"), "{challenge}");
        assert!(!challenge.contains("resource_metadata"), "{challenge}");
        // A batch is answered with an array, even with a single reply left.
        let batch = post(
            r#"[{"jsonrpc":"2.0","id":7,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        );
        assert_eq!(batch.status(), 200);
        let v: serde_json::Value = serde_json::from_str(&batch.into_string().unwrap()).unwrap();
        assert_eq!(v.as_array().map(|a| a.len()), Some(1), "{v}");
        assert_eq!(v[0]["id"], 7);
        // A client's JSON-RPC response needs no reply: 202, no body.
        let reply = post(r#"{"jsonrpc":"2.0","id":9,"result":{}}"#);
        assert_eq!(reply.status(), 202);
        let only = post(r#"[{"jsonrpc":"2.0","id":9,"error":{"code":-1,"message":"x"}}]"#);
        assert_eq!(only.status(), 202);
        // An empty batch is an invalid request.
        let empty = post("[]");
        let v: serde_json::Value = serde_json::from_str(&empty.into_string().unwrap()).unwrap();
        assert_eq!(v["error"]["code"], -32600, "{v}");
        // No OAuth discovery documents: a static-token client must not be pushed into OAuth.
        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server",
        ] {
            let err = ureq::get(&format!("{base}{path}")).call().unwrap_err();
            assert_eq!(status(err), 404, "{path}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_http_disabled_is_404_and_no_token_is_503() {
        let dir = tempfile::tempdir().unwrap();
        let off = shared(
            dir.path(),
            &format!(
                "\n[mcp]\nenabled = false\ntoken_env = \"ATR_MCP_HTTP_TEST_UNSET\"\ntoken_file = \"{}\"\n",
                dir.path().join("missing.token").display()
            ),
        );
        let base = listen(off).await;
        let disabled = ureq::post(&format!("{base}/mcp"))
            .set("Authorization", "Bearer x")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .unwrap_err();
        assert_eq!(status(disabled), 404);

        let dir2 = tempfile::tempdir().unwrap();
        let on = shared(
            dir2.path(),
            &format!(
                "\n[mcp]\nenabled = true\ntoken_env = \"ATR_MCP_HTTP_TEST_UNSET\"\ntoken_file = \"{}\"\n",
                dir2.path().join("missing.token").display()
            ),
        );
        let base = listen(on).await;
        let missing = ureq::post(&format!("{base}/mcp"))
            .set("Authorization", "Bearer x")
            .set("Content-Type", "application/json")
            .send_string(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .unwrap_err();
        let (code, body) = status_body(missing);
        assert_eq!(code, 503);
        assert!(body.contains("mcp token not configured"), "{body}");
        assert!(body.contains("atr init"), "{body}");
        assert!(
            body.contains("token file") || body.contains("mcp.token"),
            "{body}"
        );
    }

    /// A stand-in worker: answers `/status` with `body`.
    async fn fake_worker(body: serde_json::Value) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/status",
            get(move || {
                let b = body.clone();
                async move { Json(b) }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        format!("http://{addr}/status")
    }

    fn get_text(url: &str) -> String {
        ureq::get(url).call().unwrap().into_string().unwrap()
    }

    /// Status code of the same GET as it arrives through Tailscale Serve or any proxy.
    fn proxied(url: &str) -> u16 {
        match ureq::get(url).set("X-Forwarded-For", "100.64.0.9").call() {
            Ok(r) => r.status(),
            Err(e) => status(e),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hub_serves_one_dashboard_built_from_worker_status() {
        let dir = tempfile::tempdir().unwrap();
        let up = fake_worker(json!({
            "version": "9.9.9",
            "github_auth": {"level": "ok"},
            "intake_paused": false,
            "running": ["acme-7"],
            "providers": [{"name": "claude", "kind": "claude", "enabled": true, "inflight": 1}],
            "host": {
                "waiting": null,
                "slots": {"testing": {"inflight": 0, "max": 1}, "coding": {"inflight": 1, "max": 3},
                          "research": {"inflight": 0, "max": 3}, "total": {"inflight": 1, "max": 3}},
                "compute": {"cores": 8, "load1": 2.0, "available_memory_mb": 16384, "total_memory_mb": 32768},
            },
            "runner_lock": {"held": false},
            "capabilities": {"ios": true, "android": false},
            "plan_usage": [{"provider": "claude", "metric": "five_hour", "pct": 33.0,
                            "resets_at": "2999-01-01T00:00:00Z", "status": "ok", "source": "t", "read_at": ""}],
            "tasks": [{"key": "acme-7", "status": "running", "title": "Add the widget", "repo": "acme",
                       "issue": 7, "provider": "claude", "updated": "2026-12-03T10:00:00Z",
                       "issue_url": "https://github.com/acme/acme/issues/7"}],
        }))
        .await;
        // Port 1: nothing listens and no test can bind it (a freed
        // ephemeral port could be taken by another test meanwhile).
        let gone = "http://127.0.0.1:1/status";
        let extra = format!(
            "[hub]\nenabled = true\n[[worker]]\nname = \"up\"\nstatus_url = \"{up}\"\n[[worker]]\nname = \"gone\"\nstatus_url = \"{gone}\"\n"
        );
        let s = shared(dir.path(), &extra);
        let base = listen(s.clone()).await;
        let (page, hub, machine_local, machine_far, dash) = tokio::task::spawn_blocking({
            let base = base.clone();
            move || {
                let page = get_text(&format!("{base}/"));
                let hub: serde_json::Value = ureq::get(&format!("{base}/hub.json"))
                    .call()
                    .unwrap()
                    .into_json()
                    .unwrap();
                let machine_local = get_text(&format!("{base}/machine"));
                let machine_far = proxied(&format!("{base}/machine"));
                let dash = ureq::get(&format!("{base}/dashboard.json"))
                    .call()
                    .unwrap()
                    .status();
                (page, hub, machine_local, machine_far, dash)
            }
        })
        .await
        .unwrap();
        // `/` is the hub dashboard, not this machine's page.
        assert!(page.contains("<title>atr hub</title>"), "{page}");
        assert!(page.contains("hub.json") && !page.contains("Token savings"));
        let card = |name: &str| {
            hub["workers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|w| w["name"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(card("up")["word"], "Up", "{hub}");
        assert_eq!(card("up")["slots"]["text"], "2 of 3 slots free");
        assert_eq!(card("up")["running"][0]["title"], "Add the widget");
        assert!(card("up")["heartbeat"]["text"].is_string());
        assert_eq!(card("gone")["word"], "Down");
        assert!(card("gone")["heartbeat"].is_null());
        assert_eq!(hub["overall"]["level"], "attention");
        assert_eq!(
            hub["overall"]["problems"][0]["text"],
            "gone has not answered the hub yet"
        );
        assert_eq!(hub["tasks"]["running"]["rows"][0]["machine"], "up");
        assert_eq!(hub["usage"]["rows"][0]["provider"], "claude");
        assert_eq!(hub["usage"]["rows"][0]["bars"][0]["pct"], 33);
        assert_eq!(hub["version"], crate::VERSION);
        assert!(hub["logs"].is_array());
        // The usage range (#338): `?period=` picks the history the hub sends.
        // This fake worker has no `/usage/daily`, so it has no hourly data.
        // No `period` is the last 24 hours (#403).
        assert_eq!(hub["history"]["period"], "24h");
        let (h24, week, bad) = tokio::task::spawn_blocking({
            let base = base.clone();
            move || {
                let get = |q: &str| -> serde_json::Value {
                    ureq::get(&format!("{base}/hub.json?{q}"))
                        .call()
                        .unwrap()
                        .into_json()
                        .unwrap()
                };
                (get("period=24h"), get("period=7d"), get("period=1y"))
            }
        })
        .await
        .unwrap();
        assert_eq!(h24["history"]["unit"], "hour", "{h24}");
        assert_eq!(h24["history"]["days"].as_array().unwrap().len(), 24);
        assert_eq!(h24["history"]["missing"][0], "no hourly data from up");
        assert_eq!(week["history"]["label"], "last 7 days");
        assert_eq!(week["history"]["days"].as_array().unwrap().len(), 7);
        assert_eq!(bad["history"]["period"], "24h");
        assert!(bad["history"]["error"]
            .as_str()
            .unwrap()
            .contains("unknown period"));
        // This machine's own page moved to /machine and stays on the machine.
        assert!(machine_local.contains("Token savings"), "{machine_local}");
        assert_eq!(machine_far, 404);
        assert_eq!(dash, 200);
        // The read was cached as the worker's heartbeat.
        assert!(s.fleet.hub_view.snapshot()["up"].ok_at.is_some());
        assert!(s.fleet.hub_view.snapshot()["gone"]
            .error
            .contains("GET http://"));
    }

    /// A worker whose `/status` answers after `delay`, counting the reads.
    async fn slow_worker(
        delay: std::time::Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/status",
            get({
                let reads = reads.clone();
                move || {
                    reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        tokio::time::sleep(delay).await;
                        Json(json!({"version": "9.9.9", "intake_paused": false, "running": []}))
                    }
                }
            }),
        );
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        (format!("http://{addr}/status"), reads)
    }

    /// A worker slower than the page waits is not cut off: the page answers
    /// with what it has ("checking"), the read goes on and lands, and no
    /// second read of it is started meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn hub_page_does_not_cut_off_a_slow_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (url, reads) = slow_worker(std::time::Duration::from_millis(1500)).await;
        let extra =
            format!("[hub]\nenabled = true\n[[worker]]\nname = \"slow\"\nstatus_url = \"{url}\"\n");
        let s = shared(dir.path(), &extra);
        let cfg = s.config.snapshot();
        let short = std::time::Duration::from_millis(200);
        let snap = tokio::task::spawn_blocking({
            let (s, cfg) = (s.clone(), cfg.clone());
            move || {
                crate::hub::dash::refresh_waiting(&s, &cfg, std::time::Duration::ZERO, short);
                // Again while the first read runs: no second read.
                crate::hub::dash::refresh_waiting(&s, &cfg, std::time::Duration::ZERO, short);
                s.fleet.hub_view.snapshot()["slow"].clone()
            }
        })
        .await
        .unwrap();
        assert!(snap.reading_since.is_some());
        assert_eq!(snap.misses, 0);
        assert!(snap.ok_at.is_none());
        let range = crate::hub::history::Range::from_query(None, jiff::Timestamp::now()).unwrap();
        let v = crate::hub::dash::snapshot(&s, &cfg, &range);
        let card = v["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == "slow")
            .unwrap()
            .clone();
        assert_eq!(card["word"], "Checking", "{card}");
        // The read ends on its own and is recorded.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let done = loop {
            let s = s.fleet.hub_view.snapshot()["slow"].clone();
            let ended = s.ok_at.is_some() && s.reading_since.is_none();
            if ended || std::time::Instant::now() > deadline {
                break s;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        };
        assert!(done.ok_at.is_some(), "{done:?}");
        assert!(done.reading_since.is_none());
        assert!(done.took.unwrap() >= std::time::Duration::from_millis(1400));
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        let v = crate::hub::dash::snapshot(&s, &cfg, &range);
        let card = &v["workers"][0];
        assert_eq!(card["word"], "Up", "{card}");
    }

    #[test]
    fn hub_json_has_items_only_while_they_are_on() {
        // Port 1: nothing listens; the snapshot reads only the cache.
        const HUB: &str = "[hub]\nenabled = true\n[[worker]]\nname = \"w1\"\nstatus_url = \"http://127.0.0.1:1/status\"\n";
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), HUB);
        let range = crate::hub::history::Range::from_query(None, jiff::Timestamp::now()).unwrap();
        let cfg = s.config.snapshot();
        let v = crate::hub::dash::snapshot(&s, &cfg, &range);
        assert!(v.get("items").is_none(), "items off: no key");
        let dir2 = tempfile::tempdir().unwrap();
        let s = shared(
            dir2.path(),
            &format!("{HUB}[telegram.items]\nenabled = true\n"),
        );
        s.db.item_create("Cut the release", "tag pushed", "tg:1")
            .unwrap();
        let cfg = s.config.snapshot();
        let v = crate::hub::dash::snapshot(&s, &cfg, &range);
        assert_eq!(v["items"]["open"], 1, "{}", v["items"]);
        let row = &v["items"]["rows"][0];
        assert_eq!(row["title"], "Cut the release");
        assert!(row["changed"].as_str().unwrap().contains("UTC"), "{row}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hub_json_falls_back_to_hub_heartbeats_for_unreachable_worker() {
        let dir = tempfile::tempdir().unwrap();
        // Port 1: nothing listens and no test can bind it, so the read is
        // refused at once. A freed ephemeral port could be taken by another
        // test meanwhile and hold the read open ("Checking", not "Down").
        let gone = "http://127.0.0.1:1/status";
        let extra = format!(
            "[hub]\nenabled = true\n[[worker]]\nname = \"rhost\"\nstatus_url = \"{gone}\"\nwindow = \"05:00-17:00\"\ndrain = true\n"
        );
        let s = shared(dir.path(), &extra);
        s.db.hub_record_heartbeat(&crate::db::HubHeartbeat {
            worker: "rhost".into(),
            at: "2026-12-05T16:50:00Z".into(),
            version: "0.1.77".into(),
            interval_secs: 30,
            running: 0,
            queued: 0,
            detail: json!({
                "slots": {
                    "coding": {"inflight": 0, "max": 1},
                    "testing": {"inflight": 0, "max": 1},
                    "total": {"inflight": 0, "max": 1},
                }
            })
            .to_string(),
            last_event: String::new(),
            last_event_at: String::new(),
            reports: 1,
        })
        .unwrap();
        let base = listen(s).await;
        let hub: serde_json::Value = tokio::task::spawn_blocking(move || {
            ureq::get(&format!("{base}/hub.json"))
                .call()
                .unwrap()
                .into_json()
                .unwrap()
        })
        .await
        .unwrap();
        let rhost = hub["workers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["name"] == "rhost")
            .unwrap();
        assert_eq!(rhost["word"], "Down");
        assert_eq!(rhost["heartbeat"]["source"], "push");
        assert!(rhost["push_heartbeat"]["text"].is_string());
        assert!(rhost["status_read"].is_null());
        assert_eq!(rhost["version"], "0.1.77");
        assert_eq!(rhost["drain"], true);
        assert_eq!(rhost["window"], "05:00-17:00");
        assert_eq!(rhost["slots"]["last_known"], true);
        assert_eq!(rhost["slots"]["rows"][0]["name"], "coding");
    }

    /// #242: a worker serves its own small page to this machine, 404s the
    /// full page, and keeps what the hub reads.
    #[tokio::test(flavor = "multi_thread")]
    async fn worker_role_serves_its_small_page_locally_and_no_full_dashboard() {
        let dir = tempfile::tempdir().unwrap();
        // No host gate: under a loaded test run the page would say `Busy`.
        // GitHub intake on, as on a worker a hub hands work to: with it off
        // the page says `Limited` (#245).
        let s = shared(
            dir.path(),
            "[host]\nenabled = false\n[github]\nenabled = true\n",
        );
        s.serve.role.set(crate::app::Role::Worker).unwrap();
        s.config.write().display_timezone = crate::tz::DisplayTz::parse("Asia/Dubai").unwrap();
        s.db.upsert_task("app-8", "app", Some(8)).unwrap();
        crate::dashboard::mark_started();
        let base = listen(s.clone()).await;

        // The small page, on loopback.
        let r = ureq::get(&format!("{base}/")).call().unwrap();
        assert_eq!(r.status(), 200);
        assert!(r.content_type().starts_with("text/html"));
        assert_eq!(r.header("cache-control"), Some("no-store"));
        let csp = r.header("content-security-policy").unwrap().to_string();
        assert!(csp.starts_with("default-src 'none'"), "{csp}");
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        let page = r.into_string().unwrap();
        crate::dashboard::tests::assert_no_fast_meta_refresh(&page);
        assert!(!page.contains("http-equiv=\"refresh\""), "{page}");
        for want in [
            "<title>atr worker ",
            "<span class=\"pill ok\">Up</span>",
            "<span class=\"note\">idle</span>",
            " UTC (",
            " Dubai)",
            &format!("<dt>atr version</dt><dd>{}</dd>", crate::VERSION),
            "<dt>Running since</dt>",
            "<dt>Load</dt>",
            "<dt>Memory</dt>",
            "<dt>Slots</dt>",
            "<dt>Last heartbeat to the hub</dt><dd class=\"muted\">this machine does not report to a hub</dd>",
            "<h2>Running now</h2>",
            "Nothing is running.",
            "1 task is waiting to start.",
            "The queue, usage and logs are on the hub dashboard.",
            "<a href=\"./\">Refresh</a>",
            "visibilitychange",
        ] {
            assert!(page.contains(want), "missing {want:?} in\n{page}");
        }
        // No queue, no task names, no JSON, no way to the full page.
        for banned in ["app-8", "queued", "{\"", "/machine", "dashboard.json"] {
            assert!(!page.contains(banned), "{banned:?} in\n{page}");
        }

        // The in-place fragment endpoint returns only the body content, locally.
        let fr = ureq::get(&format!("{base}/?fragment=1")).call().unwrap();
        assert_eq!(fr.status(), 200);
        assert!(fr.content_type().starts_with("text/html"));
        assert_eq!(fr.header("cache-control"), Some("no-store"));
        assert_eq!(fr.header("x-atr-fragment"), Some("1"));
        assert_eq!(
            fr.header("content-security-policy"),
            Some("default-src 'none'; frame-ancestors 'none'")
        );
        let frag = fr.into_string().unwrap();
        assert!(frag.contains("<span class=\"pill ok\">Up</span>"), "{frag}");
        assert!(frag.contains("1 task is waiting to start."), "{frag}");
        assert!(
            !frag.contains("<script") && !frag.contains("<!DOCTYPE"),
            "{frag}"
        );
        assert_eq!(proxied(&format!("{base}/?fragment=1")), 404);
        let err = ureq::post(&format!("{base}/?fragment=1"))
            .send_string("{}")
            .unwrap_err();
        assert_eq!(status(err), 405);

        // Through Tailscale Serve (or any proxy) there is no page at all.
        let (code, body) = status_body(
            ureq::get(&format!("{base}/"))
                .set("X-Forwarded-For", "100.64.0.9")
                .call()
                .unwrap_err(),
        );
        assert_eq!(code, 404);
        assert!(body.contains("on the machine itself only"), "{body}");
        assert!(!body.contains("<html"), "{body}");
        let err = ureq::get(&format!("{base}/"))
            .set("Tailscale-User-Login", "a@example.com")
            .call()
            .unwrap_err();
        assert_eq!(status(err), 404);

        // The full page and its data: 404, on loopback too.
        for path in ["machine", "dashboard.json", "hub.json"] {
            let (code, body) =
                status_body(ureq::get(&format!("{base}/{path}")).call().unwrap_err());
            assert_eq!(code, 404, "{path}");
            if path == "machine" {
                assert!(body.contains("open the hub dashboard"), "{body}");
            }
            assert_eq!(proxied(&format!("{base}/{path}")), 404, "proxied {path}");
        }

        // What the hub reads stays: version, tasks, compute, slots.
        let st: serde_json::Value = ureq::get(&format!("{base}/status"))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        assert_eq!(st["version"], crate::VERSION);
        assert!(st["tasks"].is_array() && st["running"].is_array());
        assert!(st["host"]["compute"]["load1"].is_number(), "{}", st["host"]);
        assert!(st["host"]["slots"]["total"]["max"].is_number());
        assert_eq!(proxied(&format!("{base}/status")), 200);
        assert_eq!(
            ureq::get(&format!("{base}/health"))
                .call()
                .unwrap()
                .status(),
            200
        );

        // Opt in: the full page comes back at /machine, on the machine itself
        // only. `/` stays the small page, now with a way to the full one.
        s.config.write().dashboard.worker_page = true;
        for path in ["", "machine", "dashboard.json"] {
            let r = ureq::get(&format!("{base}/{path}")).call().unwrap();
            assert_eq!(r.status(), 200, "{path}");
            assert_eq!(proxied(&format!("{base}/{path}")), 404, "proxied {path}");
        }
        let small = ureq::get(&format!("{base}/"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert!(small.contains("<title>atr worker ") && small.contains("href=\"/machine\""));
        let full = ureq::get(&format!("{base}/machine"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert!(full.contains("dashboard.json") && !full.contains("<title>atr worker "));
        let err = ureq::get(&format!("{base}/hub.json")).call().unwrap_err();
        assert_eq!(status(err), 404);

        // `[dashboard] enabled = false` turns the small page off as well.
        s.config.write().dashboard.enabled = false;
        for path in ["", "?fragment=1", "machine", "dashboard.json"] {
            let err = ureq::get(&format!("{base}/{path}")).call().unwrap_err();
            assert_eq!(status(err), 404, "{path}");
        }
        assert_eq!(
            ureq::get(&format!("{base}/status"))
                .call()
                .unwrap()
                .status(),
            200
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plain_atr_keeps_its_page_and_has_no_hub_json() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s).await;
        for path in ["", "machine"] {
            let page = get_text(&format!("{base}/{path}"));
            assert!(page.contains("Token savings"), "{path}");
            // Unchanged for a single host: still readable through a proxy.
            assert_eq!(proxied(&format!("{base}/{path}")), 200);
        }
        let err = ureq::get(&format!("{base}/hub.json")).call().unwrap_err();
        assert_eq!(status(err), 404);
    }

    const ROSTER: &str = "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\n";

    /// A hub whose one worker nothing answers for (port 1).
    const HUB: &str = "[hub]\nenabled = true\n[[worker]]\nname = \"gone\"\nstatus_url = \"http://127.0.0.1:1/status\"\n";

    fn send_to_beta(s: &Shared, body: &str) {
        s.db.bot_message_send(
            &crate::db::NewBotMessage {
                kind: crate::bot_mail::Kind::Question,
                from: "alpha",
                to: "beta",
                body,
                from_session: "tg7",
                to_session: "tg8",
                reply_to: None,
                item: None,
            },
            4,
            8,
        )
        .unwrap();
    }

    /// #673, the off-by-default lock: with no roster there is no roster page
    /// on any listener, and the pages of every role are the built-in files,
    /// byte for byte.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_roster_there_is_no_roster_page_and_the_rest_is_unchanged() {
        let machine = include_str!("dashboard.html");
        let hub = include_str!("hub_dashboard.html");
        for (extra, front) in [("", machine), (HUB, hub)] {
            let dir = tempfile::tempdir().unwrap();
            let s = shared(dir.path(), extra);
            let extra_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let extra_base = format!("http://{}", extra_l.local_addr().unwrap());
            let dash = s.clone();
            tokio::spawn(async move {
                serve_app(extra_l, dashboard_only(dash)).await.ok();
            });
            let base = listen(s.clone()).await;
            for b in [&base, &extra_base] {
                assert!(get_text(&format!("{b}/")) == front, "{extra}: / changed");
                for path in ["roster", "roster/thread/1"] {
                    let err = ureq::get(&format!("{b}/{path}")).call().unwrap_err();
                    let (code, body) = status_body(err);
                    assert_eq!(code, 404, "{extra} {path}");
                    assert!(body.contains("no assistant roster"), "{path}: {body}");
                }
            }
            assert!(get_text(&format!("{base}/machine")) == machine);
            let data = get_text(&format!("{base}/dashboard.json"));
            assert!(!data.contains("\"roster"), "{data}");
            assert!(!s.db.bot_mail_tables_exist());
        }
    }

    /// With a roster: the page and its threads answer on the main listener
    /// and the `[dashboard] bind` one, through a proxy too (as `/` does), and
    /// both dashboards link to it. Nothing there takes a write.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_roster_page_follows_the_dashboard() {
        for extra in [ROSTER.to_string(), format!("{ROSTER}{HUB}")] {
            let dir = tempfile::tempdir().unwrap();
            let s = shared(dir.path(), &extra);
            send_to_beta(&s, "Is it up?");
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let bind = format!("http://{}", l.local_addr().unwrap());
            let dash = s.clone();
            tokio::spawn(async move {
                serve_app(l, dashboard_only(dash)).await.ok();
            });
            let base = listen(s.clone()).await;
            for b in [&base, &bind] {
                assert!(get_text(&format!("{b}/")).contains("<a href=\"roster\""));
                let r = ureq::get(&format!("{b}/roster")).call().unwrap();
                assert_eq!(r.header("cache-control"), Some("no-store"));
                let csp = r.header("content-security-policy").unwrap().to_string();
                assert!(csp.starts_with("default-src 'none'"), "{csp}");
                let page = r.into_string().unwrap();
                crate::dashboard::tests::assert_no_fast_meta_refresh(&page);
                assert!(!page.contains("http-equiv"), "{page}");
                assert!(page.contains("visibilitychange"), "{page}");
                assert!(page.contains("<h2>alpha</h2>") && page.contains("<h2>beta</h2>"));
                assert!(page.contains("href=\"roster/thread/1\""), "{page}");
                let fr = ureq::get(&format!("{b}/roster?fragment=1")).call().unwrap();
                assert_eq!(fr.status(), 200);
                assert_eq!(fr.header("cache-control"), Some("no-store"));
                assert_eq!(fr.header("x-atr-fragment"), Some("1"));
                assert_eq!(
                    fr.header("content-security-policy"),
                    Some("default-src 'none'; frame-ancestors 'none'")
                );
                let frag = fr.into_string().unwrap();
                assert!(frag.contains("<h2>alpha</h2>") && frag.contains("<h2>beta</h2>"));
                assert!(frag.contains("href=\"roster/thread/1\""), "{frag}");
                assert!(
                    !frag.contains("<script") && !frag.contains("<!DOCTYPE"),
                    "{frag}"
                );
                let thread = get_text(&format!("{b}/roster/thread/1"));
                assert!(thread.contains("Is it up?"), "{thread}");
                assert!(!thread.contains("http-equiv"), "{thread}");
                assert_eq!(proxied(&format!("{b}/roster")), 200);
                assert_eq!(proxied(&format!("{b}/roster?fragment=1")), 200);
                for path in ["roster/thread/2", "roster/thread/x"] {
                    let err = ureq::get(&format!("{b}/{path}")).call().unwrap_err();
                    assert_eq!(status(err), 404, "{path}");
                }
                for path in ["roster", "roster/thread/1"] {
                    let err = ureq::post(&format!("{b}/{path}"))
                        .send_string("{}")
                        .unwrap_err();
                    assert_eq!(status(err), 405, "{path}");
                }
            }
            // The same Host guard as every page.
            let err = ureq::get(&format!("{base}/roster"))
                .set("Host", "evil.example")
                .call()
                .unwrap_err();
            assert_eq!(status(err), 403);
            s.config.write().dashboard.enabled = false;
            let err = ureq::get(&format!("{base}/roster")).call().unwrap_err();
            assert_eq!(status(err), 404);
        }
    }

    /// A vendor key from `shadow.env` that a bot wrote out, bare, is on
    /// neither page.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_roster_pages_blank_a_vendor_key() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), ROSTER);
        let value = "disposable-roster-value";
        std::fs::write(
            crate::telegram_setup::shadow_env_path(&s.config.path),
            format!("GEMINI_API_KEY={value}\n"),
        )
        .unwrap();
        send_to_beta(&s, &format!("It is {value} here"));
        let base = listen(s).await;
        for path in ["roster", "roster?fragment=1", "roster/thread/1"] {
            let page = get_text(&format!("{base}/{path}"));
            assert!(page.contains("It is *** here"), "{path}: {page}");
            assert!(!page.contains(value), "{path}");
        }
    }

    /// A worker shows its roster only as it shows its full page: opted in,
    /// and on the machine itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_keeps_its_roster_page_local() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), ROSTER);
        s.serve.role.set(crate::app::Role::Worker).unwrap();
        let base = listen(s.clone()).await;
        let url = format!("{base}/roster");
        let frag_url = format!("{base}/roster?fragment=1");
        assert_eq!(status(ureq::get(&url).call().unwrap_err()), 404);
        assert_eq!(status(ureq::get(&frag_url).call().unwrap_err()), 404);
        s.config.write().dashboard.worker_page = true;
        assert_eq!(ureq::get(&url).call().unwrap().status(), 200);
        assert_eq!(ureq::get(&frag_url).call().unwrap().status(), 200);
        assert_eq!(proxied(&url), 404);
        assert_eq!(proxied(&frag_url), 404);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboard_bind_has_no_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, dashboard_only(s)).await.ok();
        });
        // POST a real body: unmatched routes must drain it before 404, or the
        // kernel RSTs and ureq fails to read the response (macOS os error 22).
        let err = ureq::post(&format!("http://{addr}/mcp"))
            .send_string("{}")
            .unwrap_err();
        assert_eq!(status(err), 404);
        let err = ureq::post(&format!("http://{addr}/tasks"))
            .send_string("{}")
            .unwrap_err();
        assert_eq!(status(err), 404, "dashboard bind stays read-only");
        let err = ureq::get(&format!("http://{addr}/tasks/nope/result"))
            .call()
            .unwrap_err();
        assert_eq!(status(err), 404, "result view exists but task is unknown");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn intake_pause_resume_and_retry_routes() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let post = |path: &str| -> (u16, String) {
            match ureq::post(&format!("{base}/{path}"))
                .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .set("Content-Type", "application/json")
                .send_string("{}")
            {
                Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                Err(e) => status_body(e),
            }
        };
        assert_eq!(post("intake/pause").0, 200);
        assert!(s.intake.paused.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(
            s.db.meta_get("intake_paused").unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(post("intake/resume").0, 200);
        assert!(!s.intake.paused.load(std::sync::atomic::Ordering::Relaxed));
        let (code, body) = post("tasks/nope-1/retry");
        assert_eq!(code, 400);
        assert!(body.contains("unknown task"), "{body}");
        s.db.upsert_task("retry-1", "/repo", None).unwrap();
        s.db.set_status("retry-1", "failed").unwrap();
        assert_eq!(post("tasks/retry-1/retry").0, 200);
        assert_eq!(s.db.get_task("retry-1").unwrap().unwrap().status, "queued");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_without_issue() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let resp = ureq::post(&format!("{base}/tasks"))
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .send_string(r#"{"body":"what is 2+2?","workspace":"none","output":"text"}"#)
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.into_string().unwrap();
        assert!(body.contains("\"ok\":true"), "{body}");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        let key = v["key"].as_str().unwrap();
        let t = s.db.get_task(key).unwrap().unwrap();
        assert_eq!(t.issue, None);
        assert_eq!(t.workspace_kind, "none");
        let got = ureq::get(&format!("{base}/tasks/{key}/result"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert!(got.contains(key), "{got}");

        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let resp = ureq::post(&format!("{base}/tasks"))
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .send_string(&format!(
                r#"{{"body":"fix the typo","dir":"{}"}}"#,
                notes.display()
            ))
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let t = s.db.get_task(v["key"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!(t.workspace_kind, "dir");
        assert_eq!(t.issue, None);
        assert_eq!(t.source_kind, "http");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_repo_plus_workspace_dir() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let notes = dir.path().join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let resp = ureq::post(&format!("{base}/tasks"))
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .send_string(&format!(
                r#"{{"body":"fix the typo","repo":"{}","workspace":"dir"}}"#,
                notes.display()
            ))
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let t = s.db.get_task(v["key"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!(t.workspace_kind, "dir");
        let repo = t.repo.unwrap();
        assert!(
            repo.contains("notes") || std::path::Path::new(&repo) == notes.as_path(),
            "{repo}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_rejects_oversized_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), r#"max_prompt_bytes = "32""#);
        let base = listen(s).await;
        let err = ureq::post(&format!("{base}/tasks"))
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .send_string(r#"{"body":"this prompt is definitely over thirty two bytes"}"#)
            .unwrap_err();
        let (code, body) = status_body(err);
        assert_eq!(code, 400);
        assert!(body.contains("bytes"), "{body}");
    }
    #[allow(clippy::result_large_err)]
    fn post_json(url: &str, body: &str) -> Result<ureq::Response, ureq::Error> {
        ureq::post(url)
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .send_string(body)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_rejects_two_class_labels() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(
            dir.path(),
            r#"
[labels."atr:code"]
providers = ["claude"]
[labels."atr:test"]
providers = ["claude"]
"#,
        );
        let base = listen(s.clone()).await;
        let (code, text) = status_body(
            ureq::post(&format!("{base}/tasks"))
                .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .set("Content-Type", "application/json")
                .send_string(
                    r#"{"body":"do both","workspace":"none","output":"text","labels":"atr:code,atr:test"}"#,
                )
                .unwrap_err(),
        );
        assert_eq!(code, 400, "{text}");
        assert!(
            text.contains("more than one class label: atr:code, atr:test (one allowed)"),
            "{text}"
        );
        assert!(s.db.list_tasks().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_rejects_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let url = format!("{base}/tasks");
        for (body, want) in [
            (r#"{"body":"   "}"#, "missing body"),
            (r#"{"title":"no body"}"#, "missing body"),
            (r#"{"body":"x","output":"carrier-pigeon"}"#, ""),
            (r#"{"body":"x","dir":"/"}"#, "refusing"),
            (r#"{"body":"x","dir":"/definitely/not/here"}"#, ""),
        ] {
            let (code, text) = status_body(post_json(&url, body).unwrap_err());
            assert_eq!(code, 400, "{body} -> {text}");
            assert!(text.contains(want), "{body} -> {text}");
        }
        assert!(s.db.list_tasks().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_rejects_unknown_loop_flows_and_stores_a_non_proof_list() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let url = format!("{base}/tasks");
        let (code, text) = status_body(
            post_json(
                &url,
                r#"{"body":"prove","workspace":"none","output":"text","loop_flows":"nope"}"#,
            )
            .unwrap_err(),
        );
        assert_eq!(code, 400, "{text}");
        assert!(text.contains("unknown loop-flows"), "{text}");
        assert!(s.db.list_tasks().unwrap().is_empty());
        let (code, text) = status_body(
            post_json(
                &url,
                r#"{"body":"prove","workspace":"none","output":"text","loop-flows":" , "}"#,
            )
            .unwrap_err(),
        );
        assert_eq!(code, 400, "{text}");
        assert!(text.contains("loop-flows is empty"), "{text}");
        let resp = post_json(
            &url,
            r#"{"body":"prove","title":"Stored","workspace":"none","output":"text","loop_flows":"customer.smoke,provider.smoke","labels":"proof"}"#,
        )
        .unwrap();
        assert!(
            resp.status() == 200 || resp.status() == 202,
            "{}",
            resp.status()
        );
        let tasks = s.db.list_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].loop_flows, "customer.smoke,provider.smoke");
        assert_eq!(tasks[0].loop_flows_note, crate::proof_scope::NOTE_IGNORED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn task_lifecycle_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        assert_eq!(
            ureq::get(&format!("{base}/health"))
                .call()
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            ureq::get(&format!("{base}/status"))
                .call()
                .unwrap()
                .status(),
            200
        );

        let resp = post_json(
            &format!("{base}/tasks"),
            r#"{"key":"http-life","title":"Life","body":"answer me","workspace":"none","output":"text","provider":"claude"}"#,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        assert_eq!(v["key"], "http-life");
        assert_eq!(v["output"], "text");
        let t = s.db.get_task("http-life").unwrap().unwrap();
        assert_eq!(t.provider_hint, "claude");
        assert_eq!(t.needs, "");
        post_json(
            &format!("{base}/tasks"),
            r#"{"key":"http-web","body":"browse","workspace":"none","needs":"browser"}"#,
        )
        .unwrap();
        assert_eq!(s.db.get_task("http-web").unwrap().unwrap().needs, "browser");
        assert_eq!(t.title, "Life");

        let got: serde_json::Value = serde_json::from_str(
            &ureq::get(&format!("{base}/tasks/http-life"))
                .call()
                .unwrap()
                .into_string()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(got["status"], "queued");
        assert_eq!(got["workspace"], "none");

        for path in ["tasks/nope", "tasks/nope/result"] {
            let err = ureq::get(&format!("{base}/{path}")).call().unwrap_err();
            assert_eq!(status(err), 404, "{path}");
        }

        let (code, text) =
            status_body(post_json(&format!("{base}/tasks/http-life/messages"), "{}").unwrap_err());
        assert_eq!(code, 400, "{text}");
        let ok = post_json(
            &format!("{base}/tasks/http-life/messages"),
            r#"{"text":"one more thing"}"#,
        )
        .unwrap();
        assert_eq!(ok.status(), 200);
        let msgs = s.db.all_messages("http-life").unwrap();
        assert!(msgs.len() >= 2, "{msgs:?}");

        let c = post_json(&format!("{base}/tasks/http-life/cancel"), "{}").unwrap();
        assert_eq!(c.status(), 200);
        let t = s.db.get_task("http-life").unwrap().unwrap();
        assert_ne!(t.status, "queued");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_idempotency_key_replays_and_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let url = format!("{base}/tasks");
        let body = r#"{"body":"what is 2+2?","workspace":"none","output":"text"}"#;
        let first = ureq::post(&url)
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .set("Idempotency-Key", "http-idem-1")
            .send_string(body)
            .unwrap();
        assert_eq!(first.status(), 200);
        let a: serde_json::Value = serde_json::from_str(&first.into_string().unwrap()).unwrap();
        let key = a["key"].as_str().unwrap().to_string();
        assert_ne!(a["replayed"], true);

        let second = ureq::post(&url)
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .set("Idempotency-Key", "http-idem-1")
            .send_string(body)
            .unwrap();
        assert_eq!(second.status(), 200);
        let b: serde_json::Value = serde_json::from_str(&second.into_string().unwrap()).unwrap();
        assert_eq!(b["key"], key);
        assert_eq!(b["replayed"], true);
        assert_eq!(s.db.list_tasks().unwrap().len(), 1);
        assert_eq!(s.db.all_messages(&key).unwrap().len(), 1);

        let (code, text) = status_body(
            ureq::post(&url)
                .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .set("Content-Type", "application/json")
                .set("Idempotency-Key", "http-idem-1")
                .send_string(r#"{"body":"a different prompt","workspace":"none","output":"text"}"#)
                .unwrap_err(),
        );
        assert_eq!(code, 409);
        assert!(text.contains("different request"), "{text}");
        assert_eq!(s.db.list_tasks().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_task_files_land_in_worktree_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let resp = ureq::post(&format!("{base}/tasks"))
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .set("Content-Type", "application/json")
            .send_string(
                r#"{"body":"read brief.md","workspace":"none","output":"text","files":[{"name":"brief.md","text":"hello attach"}]}"#,
            )
            .unwrap();
        assert_eq!(resp.status(), 200);
        let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let key = v["key"].as_str().unwrap();
        let cfg = s.config.snapshot();
        let got = ureq::get(&format!("{base}/tasks/{key}"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert!(got.contains("brief.md"), "{got}");
        let wt = crate::worktree::ensure_none_workspace(&cfg.worktree_root, key).unwrap();
        crate::intake::materialize_attachments(&cfg.state_db, key, &wt).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("brief.md")).unwrap(),
            "hello attach"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn plugin_hook_records_event_on_latest_run() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        s.db.upsert_task("hook-1", "", None).unwrap();
        let run = s.db.start_run("hook-1", "claude", "m").unwrap();
        post_json(
            &format!("{base}/hooks"),
            r#"{"task":"hook-1","hook_event_name":"PostToolUse","tool":"Edit"}"#,
        )
        .unwrap();
        // No task: accepted and ignored.
        post_json(&format!("{base}/hooks"), r#"{"event":"Stop"}"#).unwrap();
        let ev = s.db.events_for_run(run).unwrap();
        assert_eq!(ev.len(), 1, "{ev:?}");
        assert!(ev[0].raw.contains("PostToolUse"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn waiting_hook_marks_once_header_task_and_ignores_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        s.db.upsert_task("w-1", "", None).unwrap();
        s.db.set_status("w-1", "running").unwrap();
        let run = s.db.start_run("w-1", "claude", "m").unwrap();
        let row = |s: &Shared| s.db.run_by_id(run).unwrap().unwrap();
        // Unknown task and unknown run: accepted, nothing marked.
        post_json(
            &format!("{base}/hooks"),
            r#"{"task":"nope","hook_event_name":"PermissionRequest"}"#,
        )
        .unwrap();
        assert!(!crate::live_state::is_waiting(&s.db, &row(&s)));
        // Claude's payload has no task; the script sends it in a header.
        let send = || {
            ureq::post(&format!("{base}/hooks"))
                .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .set("X-Atr-Task", "w-1")
                .set("Content-Type", "application/json")
                .send_string(r#"{"hook_event_name":"Notification","message":"needs input"}"#)
                .unwrap();
        };
        send();
        assert!(crate::live_state::is_waiting(&s.db, &row(&s)));
        let marked = s.db.meta_get("live_wait:w-1").unwrap();
        send();
        assert_eq!(s.db.meta_get("live_wait:w-1").unwrap(), marked, "deduped");
        let st = s.status_json();
        let t = st["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "w-1")
            .unwrap();
        assert_eq!(t["live_state"], "waiting_for_input", "{t}");
        assert!(t["last_output_age_secs"].is_u64(), "{t}");
        // Output clears it.
        std::thread::sleep(std::time::Duration::from_millis(5));
        s.db.touch_run(run).unwrap();
        let st = s.status_json();
        let t = st["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "w-1")
            .unwrap();
        assert_eq!(t["live_state"], "working", "{t}");
        s.db.finish_run(run, "ok", Some(0)).unwrap();
        s.db.set_status("w-1", "done").unwrap();
        let st = s.status_json();
        let t = st["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["key"] == "w-1")
            .unwrap();
        assert_eq!(t["live_state"], "done", "{t}");
    }

    const WRITE_ROUTES: [&str; 7] = [
        "tasks",
        "tasks/auth-1/messages",
        "tasks/auth-1/cancel",
        "tasks/auth-1/retry",
        "intake/pause",
        "intake/resume",
        "hooks",
    ];

    #[tokio::test(flavor = "multi_thread")]
    async fn write_routes_need_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        post_json(
            &format!("{base}/tasks"),
            r#"{"key":"auth-1","body":"hi","workspace":"none","output":"text"}"#,
        )
        .unwrap();
        for path in WRITE_ROUTES {
            let url = format!("{base}/{path}");
            let missing = ureq::post(&url)
                .set("Content-Type", "application/json")
                .send_string("{}")
                .unwrap_err();
            assert_eq!(status(missing), 401, "{path} missing");
            let bad = ureq::post(&url)
                .set("Authorization", "Bearer wrong")
                .set("Content-Type", "application/json")
                .send_string("{}")
                .unwrap_err();
            assert_eq!(status(bad), 401, "{path} bad");
            let origin = ureq::post(&url)
                .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
                .set("Origin", "https://evil.example")
                .set("Content-Type", "application/json")
                .send_string("{}")
                .unwrap_err();
            assert_eq!(status(origin), 403, "{path} origin");
        }
        let ok = [
            (
                "tasks",
                r#"{"key":"auth-2","body":"x","workspace":"none","output":"text"}"#,
            ),
            ("tasks/auth-1/messages", r#"{"text":"more"}"#),
            ("hooks", r#"{"task":"auth-1","event":"PostToolUse"}"#),
            ("tasks/auth-1/cancel", "{}"),
        ];
        for (path, body) in ok {
            let r = post_json(&format!("{base}/{path}"), body).unwrap();
            assert_eq!(r.status(), 200, "{path}");
        }
        // Reads stay open.
        for path in [
            "",
            "dashboard.json",
            "health",
            "status",
            "usage/daily",
            "tasks/auth-1",
        ] {
            let r = ureq::get(&format!("{base}/{path}")).call().unwrap();
            assert_eq!(r.status(), 200, "{path}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn write_routes_503_without_token() {
        let dir = tempfile::tempdir().unwrap();
        // Missing token file inside this test's own temp dir (no shared /tmp path).
        let cfg = format!(
            "\n[mcp]\nenabled = false\ntoken_env = \"ATR_HTTP_WRITE_TEST_UNSET\"\ntoken_file = \"{}\"\n",
            dir.path().join("missing.token").display()
        );
        let s = shared(dir.path(), &cfg);
        let base = listen(s).await;
        for path in WRITE_ROUTES {
            let err = ureq::post(&format!("{base}/{path}"))
                .set("Authorization", "Bearer x")
                .set("Content-Type", "application/json")
                .send_string("{}")
                .unwrap_err();
            let (code, body) = status_body(err);
            assert_eq!(code, 503, "{path}");
            assert!(body.contains("token not configured"), "{body}");
        }
    }

    fn mcp_cfg(token_path: &std::path::Path, env: &str) -> String {
        format!(
            r#"
[mcp]
enabled = true
token_env = "{env}"
token_file = "{token}"
"#,
            token = token_path.display()
        )
    }

    #[allow(clippy::result_large_err)]
    fn rpc(url: &str, auth: Option<&str>, body: &str) -> Result<ureq::Response, ureq::Error> {
        let mut req = ureq::post(url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json");
        if let Some(a) = auth {
            req = req.set("Authorization", a);
        }
        req.send_string(body)
    }

    fn tool_json(resp: ureq::Response) -> serde_json::Value {
        let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        assert_eq!(v["result"]["isError"], false, "{v}");
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_http_tools_over_bearer_token() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("mcp.token");
        let token = crate::mcp::generate_token();
        write_token_file(&token_path, &token).unwrap();
        let s = shared(
            dir.path(),
            &mcp_cfg(&token_path, "ATR_MCP_HTTP_TOOLS_TEST_UNSET"),
        );
        let url = format!("{}/mcp", listen(s.clone()).await);
        let auth = format!("Bearer {token}");

        let listed = rpc(
            &url,
            Some(&auth),
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        )
        .unwrap();
        assert_eq!(listed.status(), 200);
        let body = listed.into_string().unwrap();
        assert!(!body.contains(&token), "token leaked in tools/list");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 14, "{v}");

        let empty = tool_json(
            rpc(
                &url,
                Some(&auth),
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}"#,
            )
            .unwrap(),
        );
        assert_eq!(empty["tasks"].as_array().unwrap().len(), 0, "{empty}");

        let added = tool_json(
            rpc(
                &url,
                Some(&auth),
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Sum","body":"what is 2+2?","workspace":"none","output":"text"}}}"#,
            )
            .unwrap(),
        );
        let key = added["key"].as_str().unwrap().to_string();
        assert_eq!(added["workspace"], "none", "{added}");
        let t = s.db.get_task(&key).unwrap().unwrap();
        assert_eq!(t.source_kind, "mcp");

        let st = tool_json(
            rpc(
                &url,
                Some(&auth),
                &format!(
                    r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"task_status","arguments":{{"key":"{key}"}}}}}}"#
                ),
            )
            .unwrap(),
        );
        assert_eq!(st["key"], key.as_str(), "{st}");

        let cfg = rpc(
            &url,
            Some(&auth),
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"config_get","arguments":{}}}"#,
        )
        .unwrap()
        .into_string()
        .unwrap();
        assert!(
            !cfg.contains(&token),
            "config_get must not reveal the token"
        );

        // Tool calls are refused without the token.
        let denied = rpc(
            &url,
            None,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_tasks","arguments":{}}}"#,
        )
        .unwrap_err();
        assert_eq!(status(denied), 401);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_http_token_rotation_without_restart() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("mcp.token");
        write_token_file(&token_path, "old-rotation-token").unwrap();
        let s = shared(
            dir.path(),
            &mcp_cfg(&token_path, "ATR_MCP_HTTP_ROTATE_TEST_UNSET"),
        );
        let url = format!("{}/mcp", listen(s).await);
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        assert_eq!(
            rpc(&url, Some("Bearer old-rotation-token"), ping)
                .unwrap()
                .status(),
            200
        );
        write_token_file(&token_path, "new-rotation-token").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let old = rpc(&url, Some("Bearer old-rotation-token"), ping).unwrap_err();
        assert_eq!(
            status(old),
            401,
            "old token must be rejected after rotation"
        );
        assert_eq!(
            rpc(&url, Some("Bearer new-rotation-token"), ping)
                .unwrap()
                .status(),
            200
        );
        // Emptying the file disables HTTP MCP (503), it does not open it.
        std::fs::write(&token_path, "\n").unwrap();
        let empty = rpc(&url, Some("Bearer new-rotation-token"), ping).unwrap_err();
        assert_eq!(status(empty), 503);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_http_env_token_wins_and_bad_headers_401() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("mcp.token");
        write_token_file(&token_path, "file-token").unwrap();
        let env = "ATR_MCP_HTTP_ENV_PRECEDENCE_TEST";
        std::env::set_var(env, "env-token");
        let s = shared(dir.path(), &mcp_cfg(&token_path, env));
        let url = format!("{}/mcp", listen(s).await);
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        assert_eq!(
            rpc(&url, Some("Bearer env-token"), ping).unwrap().status(),
            200
        );
        let file = rpc(&url, Some("Bearer file-token"), ping).unwrap_err();
        assert_eq!(status(file), 401, "env token takes precedence over file");
        for bad in [
            "env-token",
            "Token env-token",
            "Bearer",
            "Bearer ",
            "Bearer env-token-extra",
            "Bearer env-toke",
        ] {
            let e = rpc(&url, Some(bad), ping).unwrap_err();
            assert_eq!(status(e), 401, "header {bad:?} must be 401");
        }
        std::env::remove_var(env);
    }

    #[test]
    fn write_token_file_tightens_existing_mode() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/mcp.token");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "loose\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_token_file(&p, "  tight  ").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "tight\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let a = crate::mcp::generate_token();
        let b = crate::mcp::generate_token();
        assert_ne!(a, b);
        assert!(a.len() >= 32, "token too short");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn post_tasks_takes_a_model_and_rejects_invalid_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        let url = format!("{base}/tasks");
        post_json(
            &url,
            r#"{"key":"ov-http","body":"x","workspace":"none","provider":"claude","model":"claude-opus-5-5"}"#,
        )
        .unwrap();
        let t = s.db.get_task("ov-http").unwrap().unwrap();
        assert_eq!(t.provider_hint, "claude");
        assert_eq!(t.model_override, "claude-opus-5-5");

        let cases = [
            (
                r#""provider":"nope""#,
                "unknown provider nope; configured: claude",
            ),
            (r#""model":"claude-opus-5-5""#, "model requires a provider"),
            (
                r#""provider":"claude","model":"opus""#,
                "not valid for provider claude",
            ),
            (
                r#""provider":"claude","needs":"browser""#,
                "lacks capability browser",
            ),
        ];
        for (fields, want) in cases {
            let body = format!(r#"{{"key":"ov-bad","body":"x","workspace":"none",{fields}}}"#);
            let (code, text) = status_body(post_json(&url, &body).unwrap_err());
            assert_eq!(code, 400, "{fields}: {text}");
            assert!(text.contains(want), "{fields}: {text}");
        }
        assert!(s.db.get_task("ov-bad").unwrap().is_none());
    }

    /// #555: a keyed route refuses a missing or wrong key from the headers,
    /// before it reads the body: a body over the route's limit still gets
    /// 401, not 413. With the key, the limit applies.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_keyed_route_refuses_a_bad_key_before_it_reads_the_body() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("hub.key");
        std::fs::write(&key, "hub-route-key\n").unwrap();
        let s = shared(
            dir.path(),
            &format!("[hub_report]\ncommand_token_file = \"{}\"\n", key.display()),
        );
        let base = listen(s).await;
        // (status, body); 0 = the connection failed (a reset on macOS).
        let post = |route: &'static str, auth: Option<&'static str>, body: String| {
            let url = format!("{base}{route}");
            tokio::task::spawn_blocking(move || {
                let mut r = ureq::post(&url);
                if let Some(a) = auth {
                    r = r.set("Authorization", a);
                }
                match r.send_string(&body) {
                    Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
                    Err(ureq::Error::Status(c, r)) => (c, r.into_string().unwrap_or_default()),
                    Err(ureq::Error::Transport(_)) => (0, String::new()),
                }
            })
        };
        // Over the 16 KiB chat limit, under what a refusal drains.
        let big = "x".repeat(2 * crate::hub_chat::MAX_BODY);
        let route = crate::hub_chat::ROUTE;
        assert_eq!(
            post(route, None, big.clone()).await.unwrap(),
            (401, r#"{"error":"missing key","ok":false}"#.into())
        );
        let wrong = post(route, Some("Bearer not-the-key"), big.clone())
            .await
            .unwrap();
        assert_eq!(wrong.0, 401);
        // With the key the body is read, up to the limit: refused, never run
        // (a reset connection on macOS, else 413).
        let (code, _) = post(route, Some("Bearer hub-route-key"), big)
            .await
            .unwrap();
        assert!(
            code == 413 || code == 0,
            "an oversized body was taken: {code}"
        );
        // A small body with the key reaches the route's own checks.
        for route in [crate::hub_task::ROUTE, crate::hub_chat::ROUTE] {
            let bad = post(route, Some("Bearer hub-route-key"), "not json".into())
                .await
                .unwrap();
            assert_eq!(bad.0, 400, "{route}");
            let wrong = post(route, Some("Bearer nope"), "{}".into()).await.unwrap();
            assert_eq!(wrong.0, 401, "{route}");
        }
    }

    /// #555: `/tasks/<key>/result` (the diff) needs the token unless the
    /// request is local; a request through a proxy is not local.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_result_needs_the_token_unless_the_request_is_local() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        s.db.upsert_task("res-1", "app-repo", None).unwrap();
        let base = listen(s).await;
        let url = format!("{base}/tasks/res-1/result");
        let local = ureq::get(&url).call().unwrap();
        assert_eq!(local.status(), 200);
        let proxied = ureq::get(&url)
            .set("X-Forwarded-For", "192.0.2.7")
            .call()
            .unwrap_err();
        assert_eq!(status(proxied), 401);
        let wrong = ureq::get(&url)
            .set("X-Forwarded-For", "192.0.2.7")
            .set("Authorization", "Bearer wrong")
            .call()
            .unwrap_err();
        assert_eq!(status(wrong), 401);
        let keyed = ureq::get(&url)
            .set("X-Forwarded-For", "192.0.2.7")
            .set("Authorization", &format!("Bearer {TEST_TOKEN}"))
            .call()
            .unwrap();
        assert_eq!(keyed.status(), 200);
        let body: serde_json::Value = keyed.into_json().unwrap();
        assert_eq!(body["key"], "res-1");
    }

    /// #555: the extra `[dashboard] bind` listener has a `Host` guard too.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_dashboard_bind_listener_refuses_a_foreign_host_header() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(
            dir.path(),
            "allowed_hosts = [\"dash.example\"]\n[dashboard]\nbind = \"192.0.2.10\"\n",
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            serve_app(listener, dashboard_only(s)).await.ok();
        });
        let url = format!("http://{addr}/health");
        let foreign = ureq::get(&url)
            .set("Host", "evil.example:7420")
            .call()
            .unwrap_err();
        assert_eq!(status(foreign), 403);
        for host in ["192.0.2.10:7420", "dash.example", "127.0.0.1:7420"] {
            let ok = ureq::get(&url).set("Host", host).call().unwrap();
            assert_eq!(ok.status(), 200, "{host}");
        }
        assert!(dashboard_host_allowed("[::1]:7420", "192.0.2.10", &[]));
        assert!(!dashboard_host_allowed("192.0.2.11", "192.0.2.10", &[]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn loopback_rejects_foreign_host_header_and_redacts_result() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s.clone()).await;
        // DNS rebinding Host header must be denied on loopback listener.
        let err = ureq::get(&format!("{base}/status"))
            .set("Host", "evil.example.com:7420")
            .call()
            .unwrap_err();
        let (code, body) = status_body(err);
        assert_eq!(code, 403, "{body}");

        // An explicit allowlist name is accepted; a wildcard is not a pattern.
        let dir = tempfile::tempdir().unwrap();
        let s = shared(
            dir.path(),
            "allowed_hosts = [\"host-c.tail0000.ts.net\", \"*.ts.net\"]\n",
        );
        assert_eq!(
            s.config.read().allowed_hosts,
            vec!["host-c.tail0000.ts.net".to_string()]
        );
        let base = listen(s.clone()).await;
        let ok = ureq::get(&format!("{base}/status"))
            .set("Host", "host-c.tail0000.ts.net")
            .call()
            .unwrap();
        assert_eq!(ok.status(), 200);
        let err = ureq::get(&format!("{base}/status"))
            .set("Host", "other.tail0000.ts.net")
            .call()
            .unwrap_err();
        assert_eq!(status_body(err).0, 403);

        // Result endpoint redacts token-shaped secrets.
        s.db.upsert_task("t-sec", "o/r", Some(1)).unwrap();
        s.db.set_task_result(
            "t-sec",
            "leaked ghp_1234567890abcdefghijklmnopqrstuvwx token",
            "diff with ghp_1234567890abcdefghijklmnopqrstuvwx",
            None,
        )
        .unwrap();
        let resp = ureq::get(&format!("{base}/tasks/t-sec/result"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert!(!resp.contains("ghp_1234567890"), "{resp}");
    }

    #[test]
    fn host_allow_is_exact_and_magic_dns_must_be_this_machine() {
        assert!(host_header_allowed("127.0.0.1:7420", &[], None));
        assert!(host_header_allowed("[::1]:7420", &[], None));
        assert!(!host_header_allowed("evil.example:7420", &[], None));
        let allow = vec!["Worker.Example.ts.net".into()];
        assert!(host_header_allowed("worker.example.ts.net", &allow, None));
        assert!(!host_header_allowed("evil.ts.net", &allow, None));
        assert!(!host_header_allowed(
            "not-this.tail0000.ts.net",
            &[],
            Some("host-c.tail0000.ts.net")
        ));
        assert!(host_header_allowed(
            "host-c.tail0000.ts.net:443",
            &[],
            Some("host-c.tail0000.ts.net.")
        ));
        // A wildcard entry never matches.
        assert!(!host_header_allowed("a.ts.net", &["*.ts.net".into()], None));
        let ok = r#"{"Self":{"DNSName":"host-c.tail0000.ts.net."}}"#;
        assert_eq!(
            magic_dns_from_status(ok).as_deref(),
            Some("host-c.tail0000.ts.net")
        );
        assert!(magic_dns_from_status(r#"{"Self":{"DNSName":"evil.example."}}"#).is_none());
        assert!(magic_dns_from_status(r#"{"Self":{"DNSName":"*.ts.net."}}"#).is_none());
        assert!(magic_dns_from_status("{}").is_none());
    }

    /// #185: `/`, `/dashboard.json`, and `/status` stay well under 2 s while
    /// many clients poll at once and every core is busy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dashboard_and_status_respond_fast_under_concurrent_load() {
        struct Burners {
            stop: Arc<std::sync::atomic::AtomicBool>,
            threads: Vec<std::thread::JoinHandle<u64>>,
        }
        impl Drop for Burners {
            fn drop(&mut self) {
                self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                for b in self.threads.drain(..) {
                    let _ = b.join();
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        for i in 0..200 {
            s.db.upsert_task(&format!("load-{i}"), "", Some(i)).unwrap();
        }
        let base = listen(s).await;
        // Warm up every endpoint once before saturating CPU so one-time cold
        // probes (DB open, plan-usage cache, pmset, xcrun capabilities) are not
        // counted inside the steady-state latency budget.
        let warm = base.clone();
        tokio::task::spawn_blocking(move || {
            for path in ["/", "/dashboard.json", "/status"] {
                let resp = ureq::get(&format!("{warm}{path}"))
                    .timeout(std::time::Duration::from_secs(10))
                    .call()
                    .unwrap_or_else(|e| panic!("warm-up {path}: {e}"));
                assert_eq!(resp.status(), 200);
                let _ = resp.into_string();
            }
        })
        .await
        .unwrap();
        // Saturate every core for the length of the measurement, yielding
        // periodically so equal-priority spin loops do not starve the HTTP
        // server's SQLite mutex holder on small shared CI runners.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        let _burners = Burners {
            stop: stop.clone(),
            threads: (0..cores)
                .map(|_| {
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        let mut x = 0u64;
                        let mut n = 0u32;
                        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                            n = n.wrapping_add(1);
                            if n & 0xfff == 0 {
                                std::thread::yield_now();
                            }
                        }
                        x
                    })
                })
                .collect(),
        };
        let limit = std::time::Duration::from_secs(2);
        // Bounded retry absorbs an isolated host/hypervisor pause on shared CI
        // runners while still failing every time on a genuine handler regression.
        let mut last_failure: Option<String> = None;
        for _attempt in 0..3 {
            let mut handles = Vec::new();
            for i in 0..24 {
                let path = ["/dashboard.json", "/", "/status"][i % 3];
                let url = format!("{base}{path}");
                handles.push(tokio::task::spawn_blocking(move || {
                    let t = std::time::Instant::now();
                    let resp = ureq::get(&url)
                        .timeout(std::time::Duration::from_secs(10))
                        .call()
                        .expect("request");
                    assert_eq!(resp.status(), 200);
                    let _ = resp.into_string();
                    (path, t.elapsed())
                }));
            }
            let mut slow: Option<(&str, std::time::Duration)> = None;
            for h in handles {
                let (path, took) = h.await.unwrap();
                if took >= limit && slow.is_none_or(|(_, w)| took > w) {
                    slow = Some((path, took));
                }
            }
            match slow {
                None => {
                    last_failure = None;
                    break;
                }
                Some((path, took)) => {
                    last_failure = Some(format!("{path} took {took:?}"));
                }
            }
        }
        if let Some(msg) = last_failure {
            panic!("{msg}");
        }
    }

    /// #147 / #214: with `max_coding` full, one more coding task stays
    /// queued and every surface names why. Research still has room.
    #[tokio::test(flavor = "multi_thread")]
    async fn full_coding_slot_keeps_the_next_coding_task_queued_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let extra = "[host]\nenabled = true\nmax_load = 0\nmin_memory_mb = 0\nsettle = \"0s\"\nmax_coding = 1\nmax_total = 1\nmax_research = 1\n";
        let s = shared(dir.path(), extra);
        // One coding task is live.
        s.db.upsert_task_spec("code-1", "", Some(1), Some("git"), Some("pr"), None, None)
            .unwrap();
        s.db.start_run("code-1", "claude", "m").unwrap();
        s.db.set_status("code-1", "running").unwrap();
        // The next coding task has no slot.
        s.db.upsert_task_spec("code-2", "", Some(2), Some("git"), Some("pr"), None, None)
            .unwrap();
        crate::scheduler::dispatch_available(&s).await.unwrap();
        let t = s.db.get_task("code-2").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        let st = s.status_json();
        let text = st.to_string();
        assert!(
            text.contains("waiting for a coding slot: 1 of 1 in use by code-1"),
            "{text}"
        );
        assert_eq!(st["host"]["slots"]["coding"]["inflight"], 1);
        assert_eq!(st["host"]["slots"]["coding"]["max"], 1);
        assert_eq!(st["host"]["slots"]["research"]["max"], 1);
        let dash = crate::dashboard::snapshot(&s);
        let reason = dash["queued"][0]["reason"].as_str().unwrap_or("");
        assert_eq!(
            reason, "waiting for a coding slot: 1 of 1 in use by code-1",
            "{dash}"
        );
        let table = crate::app::format_status_table(&s, None);
        assert!(
            table.contains("slots testing 0, coding 1/1, research 0/1, total 1/1"),
            "{table}"
        );
        // Research does not count against the coding or total cap.
        let counts = crate::slots::live_counts(&s.config.read(), &s.db, []);
        assert_eq!(
            crate::slots::wait_reason(
                &s.config.read().host,
                crate::slots::TaskSlot::Research,
                &counts
            ),
            None
        );
    }

    /// #185: with the heavy-run cap filled by an external marker, a further
    /// coding task stays queued and every surface names why.
    #[tokio::test(flavor = "multi_thread")]
    async fn heavy_cap_with_external_marker_keeps_task_queued_with_reason() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(
            jobs.join("grok-cargo-test"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();
        let extra = format!(
            "[host]\nenabled = true\nmax_load = 0\nmin_memory_mb = 0\nsettle = \"0s\"\nmax_heavy = 1\nexternal_jobs_dir = \"{}\"\n",
            jobs.display()
        );
        let s = shared(dir.path(), &extra);
        s.db.upsert_task_spec("heavy-1", "", Some(1), Some("git"), Some("pr"), None, None)
            .unwrap();
        crate::scheduler::dispatch_available(&s).await.unwrap();
        let t = s.db.get_task("heavy-1").unwrap().unwrap();
        assert_eq!(t.status, "queued");
        let st = s.status_json().to_string();
        assert!(
            st.contains("waiting: heavy runs full (1/1: 0 atr, 1 external)"),
            "{st}"
        );
        let host = &s.status_json()["host"];
        assert_eq!(host["heavy"]["external"], 1);
        assert_eq!(host["heavy"]["max"], 1);
        assert!(host["compute"]["cores"].as_u64().unwrap() >= 1);
        let dash = crate::dashboard::snapshot(&s);
        let reason = dash["queued"][0]["reason"].as_str().unwrap_or("");
        assert!(reason.contains("heavy runs full"), "{dash}");
        let text = crate::app::format_status_table(&s, None);
        assert!(text.contains("heavy 1/1 (1 external)"), "{text}");
        // The marker's process is gone: the task may start.
        std::fs::write(jobs.join("grok-cargo-test"), "2147483000\n").unwrap();
        let st = s.status_json().to_string();
        assert!(!st.contains("heavy runs full"), "{st}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn usage_daily_returns_per_provider_day_rows_caps_days_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "[dashboard]\nenabled = false\n");
        s.serve.role.set(crate::app::Role::Worker).unwrap();
        let base = listen(s.clone()).await;

        // Default query (no ?days) uses 30 days and returns empty rows.
        let def: serde_json::Value = ureq::get(&format!("{base}/usage/daily"))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        assert_eq!(def["ok"], true);
        assert_eq!(def["days"], 30);
        assert_eq!(def["timezone"], "UTC");
        assert_eq!(def["rows"].as_array().unwrap().len(), 0);

        // Seed today, 2 days ago, and 40 days ago (relative to now so the test never ages out).
        let now = jiff::Timestamp::now();
        let utc = crate::tz::DisplayTz::parse("UTC").unwrap();
        let today_ts = now;
        let two_days_ts = now - jiff::SignedDuration::from_hours(48);
        let old_ts = now - jiff::SignedDuration::from_hours(40 * 24);
        let today_day = utc.day(today_ts);
        let two_days_day = utc.day(two_days_ts);

        s.db.upsert_task("ud-1", dir.path().to_str().unwrap(), None)
            .unwrap();

        let r1 = s.db.start_run("ud-1", "claude", "m").unwrap();
        s.db.finish_run(r1, "success", Some(0)).unwrap();
        s.db.set_run_times(
            r1,
            &crate::rfc3339::secs(today_ts),
            &crate::rfc3339::secs(today_ts),
        )
        .unwrap();
        s.db.insert_usage_at(
            r1,
            None,
            "claude",
            120,
            30,
            900,
            15,
            Some(1.5),
            Some("est"),
            "{}",
            &crate::rfc3339::secs(today_ts),
        )
        .unwrap();

        // Second run today for claude: failed, no usage row.
        let r2 = s.db.start_run("ud-1", "claude", "m").unwrap();
        s.db.finish_run(r2, "failed", Some(1)).unwrap();
        s.db.set_run_times(
            r2,
            &crate::rfc3339::secs(today_ts),
            &crate::rfc3339::secs(today_ts),
        )
        .unwrap();

        // 2 days ago: secret-bearing provider name and None cost_usd.
        let secret_prov = format!("prov-ghp_1234567890abcdefghijklmnopqrstuvwx-{TEST_TOKEN}");
        let r3 = s.db.start_run("ud-1", &secret_prov, "m").unwrap();
        s.db.finish_run(r3, "success", Some(0)).unwrap();
        s.db.set_run_times(
            r3,
            &crate::rfc3339::secs(two_days_ts),
            &crate::rfc3339::secs(two_days_ts),
        )
        .unwrap();
        s.db.insert_usage_at(
            r3,
            None,
            &secret_prov,
            50,
            10,
            200,
            0,
            None,
            Some("plan"),
            "{}",
            &crate::rfc3339::secs(two_days_ts),
        )
        .unwrap();

        // 40 days ago: outside the 30-day and 35-day caps.
        let r4 = s.db.start_run("ud-1", "claude", "m").unwrap();
        s.db.finish_run(r4, "success", Some(0)).unwrap();
        s.db.set_run_times(
            r4,
            &crate::rfc3339::secs(old_ts),
            &crate::rfc3339::secs(old_ts),
        )
        .unwrap();
        s.db.insert_usage_at(
            r4,
            None,
            "claude",
            999,
            88,
            0,
            0,
            Some(9.0),
            Some("est"),
            "{}",
            &crate::rfc3339::secs(old_ts),
        )
        .unwrap();

        // Proxied worker request with [dashboard] enabled = false must succeed like /status.
        let resp = ureq::get(&format!("{base}/usage/daily?days=30"))
            .set("X-Forwarded-For", "100.64.0.9")
            .call()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let raw_body = resp.into_string().unwrap();
        assert!(!raw_body.contains("ghp_1234567890"), "{raw_body}");
        assert!(!raw_body.contains(TEST_TOKEN), "{raw_body}");

        let body: serde_json::Value = serde_json::from_str(&raw_body).unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["days"], 30);
        let rows = body["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{body}");

        assert_eq!(rows[0]["day"], two_days_day);
        assert_eq!(rows[0]["runs"], 1);
        assert_eq!(rows[0]["successes"], 1);
        assert_eq!(rows[0]["input"], 50);
        assert_eq!(rows[0]["cached"], 200);
        assert_eq!(rows[0]["cache_write"], 0);
        assert_eq!(rows[0]["output"], 10);
        assert_eq!(rows[0]["cost_usd"], serde_json::Value::Null);

        assert_eq!(rows[1]["day"], today_day);
        assert_eq!(rows[1]["provider"], "claude");
        assert_eq!(rows[1]["kind"], "claude");
        assert_eq!(rows[1]["runs"], 2);
        assert_eq!(rows[1]["successes"], 1);
        assert_eq!(rows[1]["input"], 120);
        assert_eq!(rows[1]["cached"], 900);
        assert_eq!(rows[1]["cache_write"], 15);
        assert_eq!(rows[1]["output"], 30);
        assert!((rows[1]["cost_usd"].as_f64().unwrap() - 1.5).abs() < 1e-9);

        // days=1 returns today only; days=35 is allowed.
        let d1: serde_json::Value = ureq::get(&format!("{base}/usage/daily?days=1"))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        assert_eq!(d1["days"], 1);
        assert_eq!(d1["rows"].as_array().unwrap().len(), 1);
        assert_eq!(d1["rows"][0]["day"], today_day);

        let d35: serde_json::Value = ureq::get(&format!("{base}/usage/daily?days=35"))
            .call()
            .unwrap()
            .into_json()
            .unwrap();
        assert_eq!(d35["days"], 35);
        assert_eq!(d35["rows"].as_array().unwrap().len(), 2);

        // `?hours=24` (#338): this hour's runs by UTC hour, redacted the same way.
        let raw_hours = ureq::get(&format!("{base}/usage/daily?hours=24"))
            .call()
            .unwrap()
            .into_string()
            .unwrap();
        assert!(!raw_hours.contains(TEST_TOKEN), "{raw_hours}");
        let h: serde_json::Value = serde_json::from_str(&raw_hours).unwrap();
        assert_eq!(h["hours"], 24);
        let hrows = h["rows"].as_array().unwrap();
        assert_eq!(hrows.len(), 1, "{h}");
        assert_eq!(hrows[0]["hour"], crate::db::hour_of(today_ts));
        assert_eq!(hrows[0]["provider"], "claude");
        assert_eq!(hrows[0]["runs"], 2);
        assert_eq!(hrows[0]["input"], 120);
        for bad in ["hours=0", "hours=49", "hours=abc"] {
            let err = ureq::get(&format!("{base}/usage/daily?{bad}"))
                .call()
                .unwrap_err();
            assert_eq!(status_body(err).0, 400, "{bad}");
        }

        // Invalid days queries return 400.
        for bad in ["days=36", "days=0", "days=-1", "days=abc", "days=", "days"] {
            let err = ureq::get(&format!("{base}/usage/daily?{bad}"))
                .call()
                .unwrap_err();
            let (code, text) = status_body(err);
            assert_eq!(code, 400, "{bad}: {text}");
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v["ok"], false, "{bad}: {text}");
        }

        // Endpoint is read-only.
        let post_err = ureq::post(&format!("{base}/usage/daily"))
            .send_string("{}")
            .unwrap_err();
        assert_eq!(status(post_err), 405);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn usage_daily_enforces_host_header_guard() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let base = listen(s).await;
        let err = ureq::get(&format!("{base}/usage/daily?days=7"))
            .set("Host", "evil.example.com:7420")
            .call()
            .unwrap_err();
        let (code, body) = status_body(err);
        assert_eq!(code, 403, "{body}");
        assert!(body.contains("host header denied"), "{body}");

        let dir2 = tempfile::tempdir().unwrap();
        let s2 = shared(
            dir2.path(),
            "allowed_hosts = [\"host-c.tail0000.ts.net\", \"*.ts.net\"]\n",
        );
        let base2 = listen(s2).await;
        let ok = ureq::get(&format!("{base2}/usage/daily?days=7"))
            .set("Host", "host-c.tail0000.ts.net")
            .call()
            .unwrap();
        assert_eq!(ok.status(), 200);
        let denied = ureq::get(&format!("{base2}/usage/daily?days=7"))
            .set("Host", "other.tail0000.ts.net")
            .call()
            .unwrap_err();
        assert_eq!(status_body(denied).0, 403);
    }

    /// #594: a `POST /hub/report` refused for a foreign `Origin` returns 403
    /// and logs a `log_refused` warning with the route and reason.
    #[tokio::test]
    async fn hub_report_origin_denial_is_logged() {
        use tracing_subscriber::fmt::MakeWriter;
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        struct W(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for W {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = W;
            fn make_writer(&'a self) -> W {
                W(self.0.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(buf.clone())
            .finish();
        let _guard = crate::test_trace::set_default(subscriber);

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::ORIGIN,
            axum::http::HeaderValue::from_static("https://evil.example"),
        );
        let resp = hub_report(State(s), headers, Bytes::from_static(b"{}")).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("http: refused a request")
                && logged.contains(crate::hub_report::ROUTE)
                && logged.contains("origin denied"),
            "expected log_refused line for /hub/report origin denial, got: {logged}"
        );
    }

    /// #594: an oversized `POST /hub/report` returns 413 and logs `log_refused`
    /// with `/hub/report` and `"report too large"`.
    #[tokio::test]
    async fn hub_report_too_large_is_logged() {
        use tracing_subscriber::fmt::MakeWriter;
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        struct W(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for W {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = W;
            fn make_writer(&'a self) -> W {
                W(self.0.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(buf.clone())
            .finish();
        let _guard = crate::test_trace::set_default(subscriber);

        let oversized = Bytes::from(vec![b'x'; crate::hub_report::MAX_BODY + 1]);
        let resp = hub_report(State(s), HeaderMap::new(), oversized).await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("http: refused a request")
                && logged.contains(crate::hub_report::ROUTE)
                && logged.contains("report too large"),
            "expected log_refused line for /hub/report report too large, got: {logged}"
        );
    }

    /// #594: keyed route refusals log the request path (`/hub/command`,
    /// `/worker/chat`, `/worker/task`) rather than a generic label.
    #[tokio::test]
    async fn keyed_refusals_log_route_path() {
        use tracing_subscriber::fmt::MakeWriter;
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        struct W(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for W {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for Buf {
            type Writer = W;
            fn make_writer(&'a self) -> W {
                W(self.0.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path(), "");
        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(buf.clone())
            .finish();
        let _guard = crate::test_trace::set_default(subscriber);

        let make_req = |route: &str| {
            axum::http::Request::builder()
                .method("POST")
                .uri(route)
                .header(axum::http::header::ORIGIN, "https://evil.example")
                .body(axum::body::Body::from("{}"))
                .unwrap()
        };
        assert_eq!(
            hub_command(State(s.clone()), make_req(crate::hub_command::ROUTE))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            worker_chat(State(s.clone()), make_req(crate::hub_chat::ROUTE))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            worker_task(State(s), make_req(crate::hub_task::ROUTE))
                .await
                .status(),
            StatusCode::FORBIDDEN
        );

        let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        for route in [
            crate::hub_command::ROUTE,
            crate::hub_chat::ROUTE,
            crate::hub_task::ROUTE,
        ] {
            assert!(
                logged.lines().any(|l| l.contains("http: refused a request")
                    && l.contains(route)
                    && l.contains("origin denied")),
                "expected refusal log for {route}, got:\n{logged}"
            );
        }
    }
}

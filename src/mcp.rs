//! Built-in MCP server: stdio (`atr mcp`) and Streamable HTTP (`/mcp`).
//! HTTP requires a bearer token. atr never prints that token.

use crate::app::{ConfigHandle, ServeState, Shared};
use crate::config::McpConfig;
use crate::db::Db;
use crate::github_auth::redact_secrets;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub const PROTOCOL_VERSION: &str = "2025-03-26";

const TOOLS: &[(&str, &str)] = &[
    (
        "add_task",
        "Enqueue a new atr task. Optional workspace (git repo, local dir, or none), output, key, provider/driver hint, model (for that provider), after (task keys that must succeed first), check_only (verification: no file changes is success), idempotency_key (replay the same create), and files (name + content_base64 or text; land in the worktree by filename).",
    ),
    (
        "list_tasks",
        "List tasks. Optional filters: repo, status, role, parent.",
    ),
    (
        "task_status",
        "One task: status, parent/children, timeline, last output.",
    ),
    (
        "steer_task",
        "Send a follow-up message to a running or idle (stored waiting) task. interrupt=true stops the live turn and resumes the same session with the message (then the unfinished task).",
    ),
    (
        "message_task",
        "Swarm awareness ([swarm_awareness] enabled): from a running task (from = its key; inside a run use $ATR_TASK_KEY) send a message to one running task on the same repo (to) or to all of them (broadcast=true). Queued for the recipient's next turn (never interrupts a live turn) and logged on both tasks.",
    ),
    ("cancel_task", "Cancel a task. force=true kills a live run."),
    (
        "wait_task",
        "Block until a task finishes (idle/waiting, done, failed) or timeout_seconds elapses. JSON status stays waiting for parked sessions.",
    ),
    (
        "get_result",
        "Return a task's output text, diff, and PR URL (if any).",
    ),
    ("list_repos", "List watch targets (shorthand or [[repo]])."),
    (
        "list_providers",
        "Providers with order, enabled, cooldown, and recent usage.",
    ),
    (
        "usage_summary",
        "Token usage and cache savings. period: 24h (the default), 7d, 30d, or YYYY-MM-DD..YYYY-MM-DD for custom dates.",
    ),
    (
        "plan_usage",
        "Read-only vendor plan meters (Claude, Cursor, Codex, Grok Build, Antigravity, OpenCode and local presets). Allow-listed GET endpoints (plus Cursor OAuth token refresh). One provider failing does not fail the rest. No session token is returned.",
    ),
    ("doctor", "Run atr doctor (ok/warn/FAIL). Secrets redacted."),
    (
        "config_get",
        "Read-only config snapshot. Secrets are redacted. Cannot change config.",
    ),
];

pub fn generate_token() -> String {
    crate::new_session_uuid().replace('-', "") + &crate::new_session_uuid().replace('-', "")
}

pub fn write_token_file(path: &Path, token: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 {}", path.display()))?;
    }
    f.write_all(token.trim().as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

/// How to create a bearer token. Never includes the token value.
pub fn token_missing_hint(cfg: &McpConfig) -> String {
    let env = if cfg.token_env.trim().is_empty() {
        "ATR_MCP_TOKEN"
    } else {
        cfg.token_env.as_str()
    };
    format!(
        "run `atr init`, or write a 0600 token file at {}, or set {env}",
        cfg.token_file.display()
    )
}

/// HTTP/doctor error when `/mcp` is on but no token is configured.
pub fn token_missing_error(cfg: &McpConfig) -> String {
    format!("mcp token not configured; {}", token_missing_hint(cfg))
}

/// Env named by `token_env`, then `token_file`. Never logs the value.
pub fn read_token(cfg: &McpConfig) -> Option<String> {
    if !cfg.token_env.is_empty() {
        if let Ok(v) = std::env::var(&cfg.token_env) {
            let t = v.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    let text = std::fs::read_to_string(&cfg.token_file).ok()?;
    let t = text.trim().to_string();
    if t.is_empty() {
        None
    } else {
        Some(t)
    }
}

/// `Authorization` header value for local HTTP callers (CLI), from the same
/// token `/mcp` and the write routes check. Never logged.
pub fn auth_header(cfg: &McpConfig) -> Option<String> {
    read_token(cfg).map(|t| format!("Bearer {t}"))
}

/// Env for hook scripts so they can authenticate to `POST /hooks`: the value
/// when the token comes from the env var, otherwise the token file path.
pub fn hook_env(cfg: &McpConfig) -> Vec<(String, String)> {
    if !cfg.token_env.is_empty() {
        if let Ok(v) = std::env::var(&cfg.token_env) {
            if !v.trim().is_empty() {
                return vec![("ATR_HOOK_TOKEN".into(), v.trim().to_string())];
            }
        }
    }
    vec![(
        "ATR_HOOK_TOKEN_FILE".into(),
        cfg.token_file.display().to_string(),
    )]
}

/// Create a 0600 token file when no token is configured, so local write
/// callers keep working after an upgrade. Returns true when one was written.
pub fn ensure_token(cfg: &McpConfig) -> Result<bool> {
    if read_token(cfg).is_some() || cfg.token_file.exists() {
        return Ok(false);
    }
    write_token_file(&cfg.token_file, &generate_token())?;
    Ok(true)
}

pub fn tokens_equal(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut d = 0u8;
    for (x, y) in a.bytes().zip(b.bytes()) {
        d |= x ^ y;
    }
    d == 0
}

pub fn bearer_token(header: &str) -> Option<String> {
    let h = header.trim();
    let (scheme, rest) = h.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let t = rest.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// DNS-rebinding guard. Missing Origin is allowed (CLI clients).
pub fn origin_allowed(origin: Option<&str>, listen: &str) -> bool {
    let Some(raw) = origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let host = origin_host(raw);
    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]") {
        return true;
    }
    listen_host(listen).is_some_and(|h| h == host)
}

fn origin_host(origin: &str) -> String {
    let rest = origin.split("://").nth(1).unwrap_or(origin);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.contains('@') {
        return String::new();
    }
    if let Some(h) = authority.strip_prefix('[') {
        return format!("[{}]", h.split(']').next().unwrap_or(h));
    }
    authority.split(':').next().unwrap_or(authority).to_string()
}

fn listen_host(listen: &str) -> Option<String> {
    let listen = listen.trim();
    if let Some(rest) = listen.strip_prefix('[') {
        let h = rest.split(']').next()?;
        return Some(format!("[{h}]"));
    }
    Some(listen.rsplit_once(':')?.0.to_string())
}

const MAX_MCP_STDIO_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdioFraming {
    ContentLength,
    Newline,
}

pub async fn serve_stdio(shared: Arc<Shared>) -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut reader = BufReader::new(stdin);
    let mut stdout = tokio::io::stdout();
    loop {
        let Some((framing, raw)) = read_stdio_message(&mut reader).await? else {
            break;
        };
        if raw.trim().is_empty() {
            continue;
        }
        if let Some(resp) = handle_message(&shared, &raw).await {
            let line = serde_json::to_string(&resp)?;
            match framing {
                StdioFraming::ContentLength => {
                    let frame = format!("Content-Length: {}\r\n\r\n{}", line.len(), line);
                    stdout.write_all(frame.as_bytes()).await?;
                }
                StdioFraming::Newline => {
                    let mut out = line;
                    out.push('\n');
                    stdout.write_all(out.as_bytes()).await?;
                }
            }
            stdout.flush().await?;
        }
    }
    Ok(())
}

async fn read_stdio_message<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<(StdioFraming, String)>> {
    let mut first = String::new();
    let n = reader.read_line(&mut first).await?;
    if n == 0 {
        return Ok(None);
    }
    if first.to_ascii_lowercase().starts_with("content-length:") {
        let len: usize = first
            .split(':')
            .nth(1)
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid Content-Length header"))?;
        if len > MAX_MCP_STDIO_BYTES {
            anyhow::bail!("Content-Length {len} exceeds {MAX_MCP_STDIO_BYTES} byte limit");
        }
        loop {
            let mut hdr = String::new();
            let n = reader.read_line(&mut hdr).await?;
            if n == 0 || hdr.trim().is_empty() {
                break;
            }
        }
        let mut buf = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut buf).await?;
        }
        Ok(Some((
            StdioFraming::ContentLength,
            String::from_utf8_lossy(&buf).into_owned(),
        )))
    } else {
        Ok(Some((StdioFraming::Newline, first)))
    }
}

/// Handle one wire message (an object or a JSON-RPC batch array) and return
/// the wire reply: an object for a single request, an array for a batch, or
/// `None` when the input held only notifications or client responses
/// (Streamable HTTP answers that case with 202 Accepted).
pub async fn handle_message(shared: &Shared, raw: &str) -> Option<Value> {
    let Ok(v) = serde_json::from_str::<Value>(raw.trim()) else {
        return Some(rpc_error(Value::Null, -32700, "parse error"));
    };
    let Some(arr) = v.as_array() else {
        return dispatch(shared, &v).await;
    };
    if arr.is_empty() {
        return Some(rpc_error(Value::Null, -32600, "invalid request"));
    }
    let mut out = Vec::new();
    for item in arr {
        if let Some(r) = dispatch(shared, item).await {
            out.push(r);
        }
    }
    // A batch is answered with an array, even when only one reply remains.
    (!out.is_empty()).then_some(Value::Array(out))
}

/// Replies as a flat list (batch arrays unwrapped). Empty = nothing to send.
pub async fn handle_raw(shared: &Shared, raw: &str) -> Vec<Value> {
    match handle_message(shared, raw).await {
        Some(Value::Array(items)) => items,
        Some(one) => vec![one],
        None => Vec::new(),
    }
}

async fn dispatch(shared: &Shared, msg: &Value) -> Option<Value> {
    if !msg.is_object() {
        return Some(rpc_error(Value::Null, -32600, "invalid request"));
    }
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    if method.is_empty() {
        // A client's JSON-RPC response (to a server request) needs no reply.
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return None;
        }
        return Some(rpc_error(
            msg.get("id").cloned().unwrap_or(Value::Null),
            -32600,
            "invalid request",
        ));
    }
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let id = id?;
    let result = match method {
        "initialize" => Ok(initialize()),
        "ping" | "initialized" | "notifications/initialized" => Ok(json!({})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => call_tool(shared, &params).await,
        "resources/list" => Ok(resources_list()),
        "resources/read" => read_resource(shared, &params),
        "resources/templates/list" => Ok(json!({"resourceTemplates": []})),
        "prompts/list" => Ok(json!({"prompts": []})),
        "" => Err((-32600, "invalid request".into())),
        other => Err((-32601, format!("method not found: {other}"))),
    };
    Some(match result {
        Ok(v) => json!({"jsonrpc":"2.0","id": id, "result": v}),
        Err((code, msg)) => rpc_error(id, code, &msg),
    })
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id": id, "error": {"code": code, "message": redact_secrets(message)}})
}

fn initialize() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {
            "tools": {"listChanged": false},
            "resources": {"subscribe": false, "listChanged": false}
        },
        "serverInfo": {
            "name": "atr",
            "version": crate::VERSION,
        },
        "instructions": "Drive atr tasks. Serve must be running for work to dispatch. Use add_task, wait_task, get_result, steer_task, task_status. A task is a prompt plus an optional workspace (git, dir, or none). Config is read-only."
    })
}

fn tools_list() -> Value {
    let tools: Vec<Value> = TOOLS
        .iter()
        .map(|(name, desc)| {
            json!({
                "name": name,
                "description": desc,
                "inputSchema": tool_schema(name),
            })
        })
        .collect();
    json!({"tools": tools})
}

/// The per-task kill-switch keys of `add_task` (#665).
fn with_kill_switch_props(mut schema: Value) -> Value {
    if let Some(props) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
        props.insert("max_tokens".into(), json!({"type": "integer", "description": "Kill-switch: stop the task once its input + output tokens, summed over all runs, resumes and failovers, reach this. Omit to inherit label/provider (off by default)."}));
        props.insert("max_cost_usd".into(), json!({"type": "number", "description": "Kill-switch: stop the task once its reported cost in USD, summed over all runs, reaches this."}));
        props.insert("max_turns_total".into(), json!({"type": "integer", "description": "Kill-switch: stop the task once its agent turns, summed over all runs, reach this."}));
        props.insert("max_repeated_failures".into(), json!({"type": "integer", "description": "Loop cutoff: stop the task when the same failure ends this many runs in a row."}));
    }
    schema
}

fn tool_schema(name: &str) -> Value {
    match name {
        "add_task" => with_kill_switch_props(json!({
            "type": "object",
            "properties": {
                "title": {"type": "string"},
                "body": {"type": "string"},
                "repo": {"type": "string", "description": "Git workspace: watch repo name, owner/name, or path"},
                "dir": {"type": "string", "description": "Local directory workspace (edit in place, stay inside)"},
                "workspace": {"type": "string", "description": "git, dir, or none"},
                "output": {"type": "string", "description": "reply, pr, issue_comment, branch, patch, text, webhook"},
                "issue": {"type": "integer", "description": "GitHub issue number (needed for output issue_comment)"},
                "webhook": {"type": "string"},
                "patch": {"type": "string"},
                "key": {"type": "string"},
                "provider": {"type": "string", "description": "Provider or driver hint"},
                "model": {"type": "string", "description": "Model id (requires `provider`). Pins the task strictly to `provider`: no fallback or failover"},
                "needs": {"type": "array", "items": {"type": "string", "enum": ["browser", "desktop"]}, "description": "Required provider capabilities; desktop tasks wait for a logged-in, unlocked graphical session"},
                "after": {"type": "array", "items": {"type": "string"}, "description": "Task keys that must succeed before this one starts"},
                "check_only": {"type": "boolean", "description": "Verification/proof run: success with no file changes is checked (done), not no-op. File changes go to needs_attention and are not pushed."},
                "labels": {"type": "string", "description": "Comma-separated labels for [labels.<name>] overrides (e.g. proof)"},
                "run_timeout": {"type": "string", "description": "Per-task run wall-clock cap (90m, 3h). Empty inherits provider/label/default."},
                "stall_resumes": {"type": "integer", "description": "Per-task same-session resume budget after a cap or stall"},
                "overflow_on_cap": {"type": "boolean", "description": "Overflow to another provider when the run cap is exhausted"},
                "loop_flows": {"type": "string", "description": "Comma-separated Dev Client flow ids for an app proof lane ([proof] app_repos), e.g. customer.smoke,provider.smoke. Unknown or empty tokens are an error. Stored and ignored when the task is not an app proof lane."},
                "pr": {"type": "integer", "description": "Pull request number used to derive touched flows when loop_flows is omitted"},
                "liveness_paths": {"type": "array", "items": {"type": "string"}, "description": "Extra directories whose recent file writes count as heartbeat liveness. Omit to inherit label/global."},
                "branch": {"type": "string", "description": "Existing branch on origin to commit on and push to, instead of a new task branch. Needs a git repo and output branch or pr. The task fails if the branch is not on origin when it starts."},
                "base": {"type": "string", "description": "With branch and output pr: open a pull request against this base when the branch has none."},
                "hint": {"type": "string"},
                "idempotency_key": {"type": "string", "description": "Optional. Same key + same request returns the existing task; same key + different body/files is a conflict."},
                "files": {
                    "type": "array",
                    "description": "Files to place in the task worktree by filename when the worktree is ready.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string"},
                            "content_base64": {"type": "string"},
                            "text": {"type": "string"}
                        }
                    }
                }
            },
            "required": ["body"]
        })),
        "wait_task" => json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"},
                "timeout_seconds": {"type": "number", "description": "Default 120, max 3600"}
            },
            "required": ["key"]
        }),
        "get_result" => json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"}
            },
            "required": ["key"]
        }),
        "list_tasks" => json!({
            "type": "object",
            "properties": {
                "repo": {"type": "string"},
                "status": {"type": "string"},
                "role": {"type": "string"},
                "parent": {"type": "string"}
            }
        }),
        "task_status" => json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"}
            },
            "required": ["key"]
        }),
        "steer_task" => json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"},
                "message": {"type": "string"},
                "interrupt": {"type": "boolean"}
            },
            "required": ["key", "message"]
        }),
        "message_task" => json!({
            "type": "object",
            "properties": {
                "from": {"type": "string", "description": "Sender task key (a running task on the repo)"},
                "to": {"type": "string", "description": "Recipient task key (running, same repo); omit with broadcast=true"},
                "broadcast": {"type": "boolean", "description": "Send to every running task on the sender's repo"},
                "message": {"type": "string"}
            },
            "required": ["from", "message"]
        }),
        "cancel_task" => json!({
            "type": "object",
            "properties": {
                "key": {"type": "string"},
                "force": {"type": "boolean"}
            },
            "required": ["key"]
        }),
        "usage_summary" => json!({
            "type": "object",
            "properties": {
                "period": {"type": "string", "description": crate::period::cli_help()},
                "repo": {"type": "string"}
            }
        }),
        "plan_usage" => json!({"type": "object", "properties": {}}),
        "doctor" => json!({"type": "object", "properties": {
            "cache": {"type": "boolean"}
        }}),
        _ => json!({"type": "object", "properties": {}}),
    }
}

fn resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": "atr://status",
                "name": "status",
                "description": "atr status snapshot (JSON)",
                "mimeType": "application/json"
            },
            {
                "uri": "atr://dashboard",
                "name": "dashboard",
                "description": "Dashboard snapshot (JSON)",
                "mimeType": "application/json"
            }
        ]
    })
}

fn read_resource(shared: &Shared, params: &Value) -> Result<Value, (i64, String)> {
    let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
    let (name, body) = match uri {
        "atr://status" => ("status", shared.status_json()),
        "atr://dashboard" => ("dashboard", crate::dashboard::snapshot(shared)),
        _ => return Err((-32602, format!("unknown resource {uri}"))),
    };
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "application/json",
            "text": redact_secrets(&body.to_string()),
            "name": name
        }]
    }))
}

async fn call_tool(shared: &Shared, params: &Value) -> Result<Value, (i64, String)> {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let out = match name {
        "add_task" => crate::util::blocking_here(|| add_task(shared, &args)),
        "wait_task" => wait_task(&shared.config, &shared.db, &args).await,
        "get_result" => get_result(&shared.config, &shared.db, &args).await,
        "list_tasks" => list_tasks(&shared.config, &shared.db, &args),
        "task_status" => task_status(&shared.config, &shared.db, &args),
        "steer_task" => steer_task(shared, &args),
        "message_task" => message_task(shared, &args),
        "cancel_task" => cancel_task(shared, &args),
        "list_repos" => list_repos(&shared.config),
        "list_providers" => list_providers(shared),
        "usage_summary" => usage_summary(&shared.config, &shared.db, &args),
        "plan_usage" => plan_usage(&shared.config, &shared.db).await,
        "doctor" => doctor(&shared.config, &shared.serve, &args).await,
        "config_get" => config_get(&shared.config),
        "" => return Err((-32602, "missing tool name".into())),
        other => return Err((-32602, format!("unknown tool {other}"))),
    };
    match out {
        Ok(v) => Ok(tool_text(&v)),
        Err(e) => Ok(json!({
            "content": [{"type": "text", "text": redact_secrets(&e)}],
            "isError": true
        })),
    }
}

fn tool_text(v: &Value) -> Value {
    json!({
        "content": [{"type": "text", "text": redact_secrets(&pretty(v))}],
        "isError": false
    })
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string())
}

/// Present even when the string is empty, so an explicit empty list is rejected.
fn arg_loop_flows(args: &Value) -> Option<String> {
    for k in ["loop_flows", "loop-flows"] {
        if let Some(v) = args.get(k) {
            if v.is_null() {
                continue;
            }
            if let Some(s) = v.as_str() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn arg_str(args: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = args.get(*k).and_then(|v| v.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// `needs` as a string (`"browser,desktop"`) or an array of strings.
fn arg_needs(args: &Value) -> Result<Vec<String>, String> {
    let items: Vec<String> = match args.get("needs") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or("needs must be strings")
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("needs must be a string or array".into()),
    };
    crate::task::parse_needs(&items).map_err(|e| e.to_string())
}

fn arg_after(args: &Value) -> Result<Vec<String>, String> {
    let items: Vec<String> = match args.get("after") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or("after must be strings")
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("after must be a string or array".into()),
    };
    Ok(items)
}

/// `issue`: a positive number (or numeric string), like HTTP `POST /tasks`.
fn arg_issue(args: &Value) -> Result<Option<i64>, String> {
    match args.get("issue") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| "issue must be a positive integer".into()),
        Some(Value::String(s)) => s
            .trim()
            .trim_start_matches('#')
            .parse::<i64>()
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| "issue must be a positive integer".into()),
        Some(_) => Err("issue must be a positive integer".into()),
    }
}

fn add_task(shared: &Shared, args: &Value) -> Result<Value, String> {
    let body = arg_str(args, &["body", "prompt", "text", "message"]).ok_or("missing body")?;
    let cfg = shared.config.snapshot();
    let files = crate::intake::files_from_args(args, cfg.max_prompt_bytes)?;
    let out = crate::intake::create(
        shared,
        crate::intake::CreateIn {
            body,
            title: arg_str(args, &["title"]),
            key: arg_str(args, &["key"]),
            repo: arg_str(args, &["repo"]),
            dir: arg_str(args, &["dir", "path"]),
            workspace: arg_str(args, &["workspace"]),
            output: arg_str(args, &["output"]),
            webhook: arg_str(args, &["webhook"]),
            patch: arg_str(args, &["patch"]),
            triage: arg_str(args, &["triage", "triage_spec"]),
            provider: arg_str(args, &["provider", "hint", "driver"]),
            model: arg_str(args, &["model"]),
            needs: arg_needs(args)?,
            after: crate::deps::parse_after(&arg_after(args)?),
            source: "mcp".into(),
            source_kind: "mcp".into(),
            issue: arg_issue(args)?,
            shadow: false,
            tests_ok: false,
            check_only: args
                .get("check_only")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            labels: arg_str(args, &["labels"]).unwrap_or_default(),
            run_timeout: arg_str(args, &["run_timeout"]).unwrap_or_default(),
            stall_resumes: args
                .get("stall_resumes")
                .and_then(|v| v.as_u64())
                .and_then(|n| u32::try_from(n).ok()),
            overflow_on_cap: args.get("overflow_on_cap").and_then(|v| v.as_bool()),
            kill_switch: crate::kill_switch::Limits {
                max_tokens: args.get("max_tokens").and_then(|v| v.as_u64()),
                max_cost_usd: args.get("max_cost_usd").and_then(|v| v.as_f64()),
                max_turns_total: args.get("max_turns_total").and_then(|v| v.as_u64()),
                max_repeated_failures: args
                    .get("max_repeated_failures")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok()),
            }
            .normalized(),
            loop_flows: arg_loop_flows(args),
            pr: args.get("pr").and_then(|v| v.as_u64()).filter(|n| *n > 0),
            liveness_paths: args.get("liveness_paths").and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
            }),
            branch: arg_str(args, &["branch"]),
            branch_verbatim: false,
            base: arg_str(args, &["base"]),
            expected_head: None,
            files,
            idempotency_key: arg_str(args, &["idempotency_key", "idempotencyKey"]),
            repo_named_prefix: true,
        },
    )
    .map_err(|e| e.as_str())?;
    Ok(out.to_json())
}

pub fn slugify(title: &str) -> String {
    crate::task::slugify(title)
}

fn terminal_status(status: &str) -> bool {
    matches!(
        status,
        "waiting" | "done" | "failed" | "needs_attention" | "cancelled" | "held"
    )
}

async fn wait_task(config: &ConfigHandle, db: &Db, args: &Value) -> Result<Value, String> {
    let key = arg_str(args, &["key"]).ok_or("missing key")?;
    let timeout = args
        .get("timeout_seconds")
        .and_then(|v| v.as_f64().or_else(|| v.as_u64().map(|n| n as f64)))
        .unwrap_or(120.0)
        .clamp(1.0, 3600.0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(timeout);
    loop {
        let t = db
            .get_task(&key)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown task {key}"))?;
        if terminal_status(&t.status) {
            return get_result(config, db, args).await;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Ok(json!({
                "ok": false,
                "key": key,
                "status": t.status,
                "timed_out": true,
            }));
        }
        let slice = deadline
            .saturating_duration_since(now)
            .min(std::time::Duration::from_millis(200));
        tokio::time::sleep(slice).await;
    }
}

async fn get_result(config: &ConfigHandle, db: &Db, args: &Value) -> Result<Value, String> {
    let key = arg_str(args, &["key"]).ok_or("missing key")?;
    let t = db
        .get_task(&key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("unknown task {key}"))?;
    let mut payload = crate::output::result_payload_async(config, db, &t).await;
    payload["ok"] = json!(true);
    payload["timed_out"] = json!(false);
    Ok(payload)
}

fn list_tasks(config: &ConfigHandle, db: &Db, args: &Value) -> Result<Value, String> {
    let cfg = config.snapshot();
    let repo = arg_str(args, &["repo"]);
    let status = arg_str(args, &["status"]);
    let role = arg_str(args, &["role"]);
    let parent = arg_str(args, &["parent"]);
    let tasks: Vec<Value> = db
        .list_tasks()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|t| repo.as_deref().is_none_or(|f| cfg.task_matches_repo(t, f)))
        .filter(|t| {
            status
                .as_deref()
                .is_none_or(|s| t.status == s || (s == "idle" && t.status == "waiting"))
        })
        .filter(|t| role.as_deref().is_none_or(|r| t.role == r))
        .filter(|t| match parent.as_deref() {
            None => true,
            Some("-") | Some("") => t.parent_key.is_none(),
            Some(p) => t.parent_key.as_deref() == Some(p),
        })
        .map(|t| {
            let mut view = json!({
                "key": t.key,
                "status": t.status,
                "role": t.role,
                "parent": t.parent_key,
                "title": t.title,
                "provider": t.provider,
                "hint": t.provider_hint,
                "repo": cfg.task_repo_name(&t),
                "issue": t.issue,
                "workspace": t.workspace_kind,
                "output": t.output_kind,
                "source": t.source_kind,
                "updated": t.updated,
                "finished_at": t.finished_time(),
                "after": t.deps,
                "hold_reason": t.hold_reason,
                "retry_reason": t.retry_reason,
            });
            // #424: the repo owner a needs_attention task went back to.
            if let Some(o) = crate::notify::task_sent_back_to(&cfg, db, &t) {
                view["sent_back_to"] = json!(o);
            }
            crate::output::with_task_model(view, &t)
        })
        .collect();
    Ok(json!({"tasks": tasks}))
}

fn task_status(config: &ConfigHandle, db: &Db, args: &Value) -> Result<Value, String> {
    let key = arg_str(args, &["key"]).ok_or("missing key")?;
    let cfg = config.snapshot();
    let t = db
        .get_task(&key)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("unknown task {key}"))?;
    let runs = db.list_runs(Some(&key)).map_err(|e| e.to_string())?;
    let last_id = runs.last().map(|r| r.id);
    let events = if let Some(id) = last_id {
        db.events_for_run(id).unwrap_or_default()
    } else {
        Vec::new()
    };
    let last_output = crate::handoff::last_assistant_text(&events).unwrap_or_default();
    let timeline: Vec<Value> = events
        .iter()
        .rev()
        .take(80)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|e| {
            json!({
                "kind": e.kind,
                "text": clip(&e.raw, 400),
            })
        })
        .collect();
    let kids = db.children_of(&key).unwrap_or_default();
    let mut view = json!({
        "key": t.key,
        "status": t.status,
        "role": t.role,
        "parent": t.parent_key,
        "title": t.title,
        "provider": t.provider,
        "hint": t.provider_hint,
        "repo": cfg.task_repo_name(&t),
        "issue": t.issue,
        "workspace": t.workspace_kind,
        "output": t.output_kind,
        "source": t.source_kind,
        "after": t.deps,
        "hold_reason": t.hold_reason,
        "retry_attempt": t.retry_attempt,
        "retry_next_at": t.retry_next_at,
        "retry_reason": t.retry_reason,
        "session_id": t.session_id,
        "updated": t.updated,
        "finished_at": t.finished_time(),
        "children": kids.iter().map(|c| json!({"key": c.key, "status": c.status, "title": c.title})).collect::<Vec<_>>(),
        "last_output": clip(&last_output, 4000),
        "timeline": timeline,
        "last_run": runs.last().map(|r| json!({
            "id": r.id,
            "provider": r.provider,
            "outcome": r.outcome,
            "started": r.started,
            "ended": r.ended,
        })),
    });
    // #424: the repo owner a needs_attention task went back to.
    if let Some(o) = crate::notify::task_sent_back_to(&cfg, db, &t) {
        view["sent_back_to"] = json!(o);
    }
    Ok(crate::output::with_task_model(view, &t))
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn steer_task(shared: &Shared, args: &Value) -> Result<Value, String> {
    let key = arg_str(args, &["key"]).ok_or("missing key")?;
    let message = arg_str(args, &["message", "body", "text"]).ok_or("missing message")?;
    if shared
        .db
        .get_task(&key)
        .map_err(|e| e.to_string())?
        .is_none()
    {
        return Err(format!("unknown task {key}"));
    }
    let interrupt = args
        .get("interrupt")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let outcome = shared
        .submit(&key, &message, "mcp", None, None, false, false)
        .map_err(|e| e.to_string())?;
    let mut out = json!({
        "ok": true,
        "key": key,
        "status": match outcome {
            crate::SubmitOutcome::Accepted => "accepted",
            crate::SubmitOutcome::Queued => "queued",
        },
    });
    if interrupt && outcome == crate::SubmitOutcome::Queued {
        let i = shared.interrupt_live(&key).map_err(|e| e.to_string())?;
        out["interrupt"] = json!(i.as_str());
        if i == crate::InterruptOutcome::NotResumable {
            out["note"] = json!(
                "provider cannot resume a session; the message waits for the live turn to finish"
            );
        }
    }
    Ok(out)
}

fn message_task(shared: &Shared, args: &Value) -> Result<Value, String> {
    let from = arg_str(args, &["from", "from_key", "sender"]).ok_or("missing from")?;
    let message = arg_str(args, &["message", "body", "text"]).ok_or("missing message")?;
    let receipt = crate::swarm::send_task_message(
        shared,
        crate::swarm::TaskMessageRequest {
            from_key: from,
            to_key: arg_str(args, &["to", "key", "to_key"]),
            broadcast: args
                .get("broadcast")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            message,
        },
    )
    .map_err(|e| format!("{e:#}"))?;
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

fn cancel_task(shared: &Shared, args: &Value) -> Result<Value, String> {
    let key = arg_str(args, &["key"]).ok_or("missing key")?;
    let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    shared.cancel(&key, force).map_err(|e| e.to_string())?;
    Ok(json!({"ok": true, "key": key, "force": force}))
}

fn list_repos(config: &ConfigHandle) -> Result<Value, String> {
    let cfg = config.snapshot();
    let repos: Vec<Value> = cfg
        .effective_repos()
        .iter()
        .map(|r| {
            json!({
                "name": r.name,
                "enabled": r.enabled,
                "github": r.github,
                "label": r.label,
                "path": r.path.display().to_string(),
                "max_parallel": r.max_parallel,
                "shorthand": r.shorthand,
            })
        })
        .collect();
    Ok(json!({"repos": repos}))
}

fn list_providers(shared: &Shared) -> Result<Value, String> {
    let status = shared.status_json();
    Ok(json!({
        "driver": status.get("driver"),
        "providers": status.get("providers"),
    }))
}

async fn plan_usage(config: &ConfigHandle, db: &Db) -> Result<Value, String> {
    let cfg = config.snapshot();
    let rows = crate::plan_usage::refresh(&cfg.providers, db).await;
    let text = serde_json::to_string(&rows).unwrap_or_default();
    if text.contains("\"accessToken\":")
        || text.to_ascii_lowercase().contains("bearer ")
        || text.contains("session_rt_")
        || crate::github_auth::redact_secrets(&text) != text
    {
        return Err("plan_usage output looked like a secret; dropped".into());
    }
    Ok(crate::plan_usage::rows_json(&rows))
}

fn usage_summary(config: &ConfigHandle, db: &Db, args: &Value) -> Result<Value, String> {
    let period = match arg_str(args, &["period"]) {
        Some(spec) => crate::usage::parse_period(&spec).map_err(|e| e.to_string())?,
        None => crate::usage::default_period(),
    };
    let repo = arg_str(args, &["repo"]);
    let report = crate::usage::report_filtered(config, db, &period, repo.as_deref())
        .map_err(|e| e.to_string())?;
    Ok(report.to_json())
}

async fn doctor(config: &ConfigHandle, serve: &ServeState, args: &Value) -> Result<Value, String> {
    let cfg = config.snapshot();
    let cache = args.get("cache").and_then(|v| v.as_bool()).unwrap_or(false);
    let listen = crate::doctor::ListenCheck::held_if(serve.http_bound.load(Ordering::Relaxed));
    let report = crate::doctor::run_with_listen(&cfg, &config.path, cache, None, listen).await;
    let parsed: Value = serde_json::from_str(&report.to_json()).unwrap_or(json!({}));
    Ok(parsed)
}

fn config_get(config: &ConfigHandle) -> Result<Value, String> {
    let cfg = config.snapshot();
    let token_configured = read_token(&cfg.mcp).is_some();
    Ok(json!({
        "file": config.path.display().to_string(),
        "listen": cfg.listen,
        "driver": cfg.driver_name(),
        "planner": cfg.planner.mode.as_str(),
        "review": cfg.review.enabled,
        "task_key_prefix": cfg.task_key_prefix,
        "display_timezone": cfg.display_timezone.label,
        "repos": cfg.effective_repos().iter().map(|r| json!({
            "name": r.name,
            "enabled": r.enabled,
            "github": r.github,
            "label": r.label,
            "path": r.path.display().to_string(),
            "shorthand": r.shorthand,
        })).collect::<Vec<_>>(),
        "providers": cfg.providers.iter().map(|p| json!({
            "name": p.name,
            "kind": p.kind,
            "enabled": p.enabled,
            "model": p.model,
            "preset": p.preset,
        })).collect::<Vec<_>>(),
        "mcp": {
            "enabled": cfg.mcp.enabled,
            "token_env": cfg.mcp.token_env,
            "token_file": cfg.mcp.token_file.display().to_string(),
            "token_configured": token_configured,
        },
        "telegram": {
            "enabled": cfg.telegram.enabled,
            "assistant": cfg.telegram.assistant.enabled,
        },
        "github": {
            "enabled": cfg.github.enabled,
            "repo": cfg.github.repo,
            "label": cfg.github.label,
        },
        "sources": cfg.sources.iter().map(|s| json!({
            "kind": s.kind.as_str(),
            "enabled": s.enabled,
            "dir": s.dir.display().to_string(),
        })).collect::<Vec<_>>(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;

    fn shared(dir: &std::path::Path) -> Arc<Shared> {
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
[mcp]
enabled = true
token_env = "ATR_MCP_TOKEN_TEST_UNSET"
token_file = "{token}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.join("s.db").display(),
                root = dir.display(),
                prompt = prompt.display(),
                token = dir.join("mcp.token").display(),
            ),
        )
        .unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        Shared::from_config(cfg_path, cfg).unwrap()
    }

    #[tokio::test]
    async fn add_task_saves_provider_hint_before_queueing() {
        // Regression (#5 item 7): the hint was stored after queueing, so
        // serve could dispatch to the default provider first.
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Hinted","body":"x","provider":" grok "}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        let t = s.db.get_task("task-hinted").unwrap().unwrap();
        assert_eq!(t.provider_hint, "grok");
        assert_eq!(t.status, "queued");
    }

    #[tokio::test]
    async fn add_task_accepts_loop_flows_and_rejects_unknown_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let bad = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Bad","body":"x","loop_flows":"nope"}}}"#,
        )
        .await;
        assert_eq!(bad[0]["result"]["isError"], true, "{}", bad[0]);
        let text = bad[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(text.contains("unknown loop-flows"), "{text}");
        assert!(s.db.list_tasks().unwrap().is_empty());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Flows","body":"x","loop_flows":"customer.smoke, provider.smoke","pr":347}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        let tasks = s.db.list_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].loop_flows, "customer.smoke,provider.smoke");
        assert_eq!(tasks[0].loop_flows_note, crate::proof_scope::NOTE_IGNORED);
    }

    #[tokio::test]
    async fn add_task_saves_issue_number() {
        // Like HTTP POST /tasks: `issue` is what issue_comment output posts to.
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Ask","body":"x","issue":3}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        assert_eq!(s.db.get_task("task-ask").unwrap().unwrap().issue, Some(3));
        let add = handle_raw(
            &s,
            r##"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Ask2","body":"x","issue":"#7"}}}"##,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        assert_eq!(s.db.get_task("task-ask2").unwrap().unwrap().issue, Some(7));
        let bad = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Bad","body":"x","issue":-1}}}"#,
        )
        .await;
        assert_eq!(bad[0]["result"]["isError"], true, "{}", bad[0]);
    }

    #[tokio::test]
    async fn add_task_saves_needs() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Web","body":"x","needs":["Browser","desktop"]}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        let t = s.db.get_task("task-web").unwrap().unwrap();
        assert_eq!(t.needs, "browser,desktop");
        let bad = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Gpu","body":"x","needs":"gpu"}}}"#,
        )
        .await;
        assert_eq!(bad[0]["result"]["isError"], true, "{}", bad[0]);
    }

    #[tokio::test]
    async fn message_shapes_batch_and_client_responses() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let one = handle_message(&s, r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .await
            .unwrap();
        assert!(one.is_object(), "{one}");
        let batch = handle_message(
            &s,
            r#"[{"jsonrpc":"2.0","id":2,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"}]"#,
        )
        .await
        .unwrap();
        assert_eq!(batch.as_array().map(|a| a.len()), Some(1), "{batch}");
        assert!(
            handle_message(&s, r#"{"jsonrpc":"2.0","id":3,"result":{}}"#)
                .await
                .is_none()
        );
        assert!(handle_message(
            &s,
            r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#
        )
        .await
        .is_none());
        let empty = handle_message(&s, "[]").await.unwrap();
        assert_eq!(empty["error"]["code"], -32600, "{empty}");
        let no_method = handle_message(&s, r#"{"jsonrpc":"2.0","id":4}"#)
            .await
            .unwrap();
        assert_eq!(no_method["error"]["code"], -32600, "{no_method}");
    }

    #[tokio::test]
    async fn initialize_and_tools() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let init = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        )
        .await;
        assert_eq!(init.len(), 1);
        assert_eq!(init[0]["result"]["serverInfo"]["name"], "atr");
        let listed = handle_raw(&s, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await;
        let names: Vec<_> = listed[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for want in [
            "add_task",
            "wait_task",
            "get_result",
            "list_tasks",
            "task_status",
            "steer_task",
            "message_task",
            "cancel_task",
            "list_repos",
            "list_providers",
            "usage_summary",
            "plan_usage",
            "doctor",
            "config_get",
        ] {
            assert!(names.contains(&want), "{names:?} missing {want}");
        }
    }

    #[tokio::test]
    async fn add_list_steer_cancel_and_resources() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Fix login","body":"do it","provider":"claude"}}}"#,
        )
        .await;
        let text = add[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("task-fix-login"), "{text}");
        assert!(text.contains("\"workspace\": \"none\""), "{text}");
        assert!(!text.to_ascii_lowercase().contains("secret"), "{text}");
        let list = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_tasks","arguments":{"status":"queued"}}}"#,
        )
        .await;
        let listed = list[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(listed.contains("task-fix-login"), "{listed}");
        let steer = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"steer_task","arguments":{"key":"task-fix-login","message":"also tests"}}}"#,
        )
        .await;
        let steered = steer[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            steered.contains("accepted") || steered.contains("queued"),
            "{steered}"
        );
        let st = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"task_status","arguments":{"key":"task-fix-login"}}}"#,
        )
        .await;
        let body = st[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(body.contains("timeline"), "{body}");
        let res = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"atr://status"}}"#,
        )
        .await;
        assert!(res[0]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("tasks"));
        let cancel = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"cancel_task","arguments":{"key":"task-fix-login","force":false}}}"#,
        )
        .await;
        assert_eq!(cancel[0]["result"]["isError"], false);
    }

    #[tokio::test]
    async fn add_task_defaults_none_and_title_from_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"body":"Derive a title from this prompt"}}}"#,
        )
        .await;
        let text = add[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("task-derive-a-title"), "{text}");
        assert!(text.contains("\"workspace\": \"none\""), "{text}");
        let t =
            s.db.get_task("task-derive-a-title-from-this-prompt")
                .unwrap()
                .or_else(|| {
                    s.db.list_tasks()
                        .unwrap()
                        .into_iter()
                        .find(|t| t.title.contains("Derive a title"))
                })
                .unwrap();
        assert_eq!(t.workspace_kind, "none");
        assert_eq!(t.title, "Derive a title from this prompt");
        assert_eq!(t.issue, None);
    }

    #[tokio::test]
    async fn add_task_rejects_two_class_labels() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        {
            let mut cfg = s.config.write();
            for name in ["atr:code", "atr:test"] {
                cfg.labels.insert(
                    name.into(),
                    crate::config::LabelPolicy {
                        providers: Some(vec!["claude".into()]),
                        ..crate::config::LabelPolicy::default()
                    },
                );
            }
        }
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"body":"x","labels":"atr:test,atr:code"}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], true, "{}", add[0]);
        let text = add[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("more than one class label: atr:test, atr:code (one allowed)"),
            "{text}"
        );
        assert!(s.db.list_tasks().unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_task_rejects_oversized_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let prompt = dir.path().join("p.md");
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
max_prompt_bytes = "32"
[mcp]
enabled = true
token_env = "ATR_MCP_TOKEN_TEST_UNSET"
token_file = "{token}"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
                db = dir.path().join("s.db").display(),
                root = dir.path().display(),
                prompt = prompt.display(),
                token = dir.path().join("mcp.token").display(),
            ),
        )
        .unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        let s = Shared::from_config(cfg_path, cfg).unwrap();
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"body":"this prompt is definitely over thirty two bytes"}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], true);
        let text = add[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("bytes"), "{text}");
    }

    #[tokio::test]
    async fn add_task_idempotency_key_replays_same_task() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"body":"what is 2+2?","workspace":"none","output":"text","idempotency_key":"mcp-idem-1"}}}"#;
        let a = handle_raw(&s, req).await;
        assert_eq!(a[0]["result"]["isError"], false, "{}", a[0]);
        let first: serde_json::Value =
            serde_json::from_str(a[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let key = first["key"].as_str().unwrap().to_string();
        let b = handle_raw(&s, req).await;
        let second: serde_json::Value =
            serde_json::from_str(b[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(second["key"], key);
        assert_eq!(second["replayed"], true);
        assert_eq!(s.db.list_tasks().unwrap().len(), 1);
        assert_eq!(s.db.all_messages(&key).unwrap().len(), 1);

        let conflict = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_task","arguments":{"body":"nope","workspace":"none","output":"text","idempotency_key":"mcp-idem-1"}}}"#,
        )
        .await;
        assert_eq!(conflict[0]["result"]["isError"], true);
        let text = conflict[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(text.contains("different request"), "{text}");
    }

    #[tokio::test]
    async fn add_task_files_land_in_worktree_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Attach","body":"read notes.txt","workspace":"none","output":"text","files":[{"name":"notes.txt","text":"from mcp"}]}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        let v: serde_json::Value =
            serde_json::from_str(add[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let key = v["key"].as_str().unwrap();
        let cfg = s.config.snapshot();
        let wt = crate::worktree::ensure_none_workspace(&cfg.worktree_root, key).unwrap();
        crate::intake::materialize_attachments(&cfg.state_db, key, &wt).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("notes.txt")).unwrap(),
            "from mcp"
        );
    }

    #[tokio::test]
    async fn add_task_none_workspace_wait_and_get_result() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Math","body":"what is 2+2?","workspace":"none","output":"text"}}}"#,
        )
        .await;
        let text = add[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("task-math"), "{text}");
        assert!(text.contains("none"), "{text}");
        let t = s.db.get_task("task-math").unwrap().unwrap();
        assert_eq!(t.issue, None);
        assert_eq!(t.workspace_kind, "none");
        assert_eq!(t.output_kind, "text");
        s.db.set_status("task-math", "waiting").unwrap();
        s.db.set_task_result("task-math", "4", "", None).unwrap();
        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle_raw(
                &s,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wait_task","arguments":{"key":"task-math","timeout_seconds":2}}}"#,
            ),
        )
        .await
        .expect("wait_task exceeded test budget");
        let body = waited[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(body.contains("\"text\""), "{body}");
        assert!(body.contains("4"), "{body}");
        let got = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_result","arguments":{"key":"task-math"}}}"#,
        )
        .await;
        let g = got[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(g.contains("4"), "{g}");
        assert!(!g.to_ascii_lowercase().contains("secret"), "{g}");
    }

    #[tokio::test]
    async fn wait_task_times_out_when_still_queued() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        s.db.upsert_task("task-slow", dir.path().to_str().unwrap(), None)
            .unwrap();
        s.db.set_status("task-slow", "queued").unwrap();
        let waited = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            handle_raw(
                &s,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"wait_task","arguments":{"key":"task-slow","timeout_seconds":1}}}"#,
            ),
        )
        .await
        .expect("wait_task timeout path exceeded test budget");
        let body = waited[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(body.contains("timed_out"), "{body}");
        assert!(body.contains("queued"), "{body}");
    }

    #[tokio::test]
    async fn config_get_redacts_and_omits_token() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("mcp.token");
        write_token_file(&token_path, "super-secret-mcp-token-value").unwrap();
        let s = shared(dir.path());
        let out = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"config_get","arguments":{}}}"#,
        )
        .await;
        let text = out[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!text.contains("super-secret-mcp-token-value"), "{text}");
        assert!(text.contains("token_configured"), "{text}");
        assert!(text.contains("true"), "{text}");
        let repos = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_repos"}}"#,
        )
        .await;
        assert!(repos[0]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("repos"));
        let usage = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"usage_summary","arguments":{"period":"7d"}}}"#,
        )
        .await;
        assert_eq!(usage[0]["result"]["isError"], false);
        let dash = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"atr://dashboard"}}"#,
        )
        .await;
        assert_eq!(dash[0]["jsonrpc"], "2.0");
        assert!(dash[0]["result"]["contents"][0]["text"].is_string());
    }

    #[test]
    fn cli_auth_header_and_hook_env_from_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("mcp.token");
        let mut cfg = McpConfig {
            enabled: false,
            token_env: "ATR_CLI_AUTH_TEST_UNSET".into(),
            token_file: p.clone(),
        };
        assert_eq!(auth_header(&cfg), None);
        assert!(ensure_token(&cfg).unwrap());
        assert!(!ensure_token(&cfg).unwrap());
        let tok = read_token(&cfg).unwrap();
        assert_eq!(auth_header(&cfg), Some(format!("Bearer {tok}")));
        assert_eq!(
            hook_env(&cfg),
            vec![("ATR_HOOK_TOKEN_FILE".to_string(), p.display().to_string())]
        );
        std::env::set_var("ATR_CLI_AUTH_TEST_SET", "env-tok");
        cfg.token_env = "ATR_CLI_AUTH_TEST_SET".into();
        assert_eq!(auth_header(&cfg).as_deref(), Some("Bearer env-tok"));
        assert_eq!(hook_env(&cfg)[0].0, "ATR_HOOK_TOKEN");
    }

    #[test]
    fn slug_and_auth_helpers() {
        assert_eq!(slugify("Fix Login!"), "fix-login");
        assert_eq!(slugify("..."), "task");
        assert!(tokens_equal("abc", "abc"));
        assert!(!tokens_equal("abc", "abd"));
        assert!(!tokens_equal("abc", "ab"));
        assert_eq!(bearer_token("Bearer tok").as_deref(), Some("tok"));
        assert!(bearer_token("Basic x").is_none());
        assert!(origin_allowed(None, "127.0.0.1:7420"));
        assert!(origin_allowed(
            Some("http://127.0.0.1:7420"),
            "127.0.0.1:7420"
        ));
        assert!(!origin_allowed(
            Some("https://evil.example"),
            "127.0.0.1:7420"
        ));
        assert!(origin_allowed(
            Some("http://100.64.0.10:7420"),
            "100.64.0.10:7420"
        ));
    }

    #[test]
    fn token_file_is_0600_and_unread_value_stays_private() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("mcp.token");
        write_token_file(&p, "hidden-token").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let cfg = McpConfig {
            enabled: true,
            token_env: "ATR_MCP_TOKEN_TEST_UNSET".into(),
            token_file: p,
        };
        assert_eq!(read_token(&cfg).as_deref(), Some("hidden-token"));
    }

    #[test]
    fn token_missing_error_explains_init_and_file() {
        let cfg = McpConfig {
            enabled: true,
            token_env: "ATR_MCP_TOKEN".into(),
            token_file: std::path::PathBuf::from("/tmp/atr-mcp.token"),
        };
        let err = token_missing_error(&cfg);
        assert!(err.contains("mcp token not configured"), "{err}");
        assert!(err.contains("atr init"), "{err}");
        assert!(err.contains("/tmp/atr-mcp.token"), "{err}");
        assert!(err.contains("ATR_MCP_TOKEN"), "{err}");
        assert!(!err.contains("hidden-token"), "{err}");
    }

    #[test]
    fn notification_has_no_reply() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let out = rt.block_on(handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ));
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn add_task_takes_a_model_and_views_show_it() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let add = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Pinned","body":"x","provider":"claude","model":"claude-opus-5-5"}}}"#,
        )
        .await;
        assert_eq!(add[0]["result"]["isError"], false, "{}", add[0]);
        let t = s.db.get_task("task-pinned").unwrap().unwrap();
        assert_eq!(t.model_override, "claude-opus-5-5");
        let status = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"task_status","arguments":{"key":"task-pinned"}}}"#,
        )
        .await;
        let text = status[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"model\": \"claude-opus-5-5\""), "{text}");

        let bad = handle_raw(
            &s,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_task","arguments":{"title":"Bad","body":"x","provider":"claude","model":"opus"}}}"#,
        )
        .await;
        assert_eq!(bad[0]["result"]["isError"], true, "{}", bad[0]);
        assert!(s.db.get_task("task-bad").unwrap().is_none());
    }

    #[tokio::test]
    async fn mcp_hardening_bearer_origin_empty_object_and_stdio_limit() {
        assert_eq!(bearer_token("Bearer abc").as_deref(), Some("abc"));
        assert_eq!(bearer_token("bearer abc").as_deref(), Some("abc"));
        assert_eq!(bearer_token("BEARER  xyz ").as_deref(), Some("xyz"));
        assert_eq!(bearer_token("Basic abc"), None);

        assert!(!origin_allowed(
            Some("http://127.0.0.1@evil.com:3000"),
            "127.0.0.1:4100"
        ));
        assert!(!origin_allowed(
            Some("http://user@localhost"),
            "127.0.0.1:4100"
        ));

        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let empty = handle_message(&s, "{}").await.unwrap();
        assert_eq!(empty["error"]["code"], -32600, "{empty}");

        let framed = b"Content-Length: 2\r\n\r\n{}";
        let mut rd = tokio::io::BufReader::new(&framed[..]);
        let (f, body) = read_stdio_message(&mut rd).await.unwrap().unwrap();
        assert_eq!(f, StdioFraming::ContentLength);
        assert_eq!(body, "{}");

        let huge = b"Content-Length: 99999999\r\n\r\n{}";
        let mut rd_huge = tokio::io::BufReader::new(&huge[..]);
        assert!(read_stdio_message(&mut rd_huge).await.is_err());
    }
}

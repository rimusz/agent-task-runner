//! Hub-to-worker task submission (`POST /worker/task`, #511).
//!
//! Used by the hub's per-PR watch to queue a same-branch coding task on a
//! worker (`atr add --branch` path via [`crate::intake::create_task`]).
//!
//! Authentication uses the same shared key as `POST /worker/chat` and
//! `POST /hub/command`: `[hub] command_token_file` on the hub and
//! `[hub_report] command_token_file` on the worker, sent only over `https` or
//! loopback. A `local = true` worker submits in process without HTTP.

use crate::app::Shared;
use crate::config::Config;
use crate::hub_config::WorkerEntry;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// Worker HTTP route that accepts hub-queued tasks.
pub const ROUTE: &str = "/worker/task";
/// Largest request body accepted on [`ROUTE`].
pub const MAX_BODY: usize = 64 * 1024;
/// HTTP timeout for queueing one task on a remote worker.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Task request sent from the hub to a worker (or executed locally).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerTaskRequest {
    /// Repo identifier: GitHub `owner/repo` slug or `[[repo]]` name.
    pub repo: String,
    /// Optional explicit task key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub title: String,
    pub body: String,
    /// Existing branch on `origin` to commit and push to (no rebase/force-push).
    pub branch: String,
    /// Expected commit SHA on `origin/<branch>` (#511): worker refuses create,
    /// fetch, and push unless `origin/<branch>` points to this commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_head: Option<String>,
    /// Pull request number for context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Comma-separated labels (e.g. coding class label).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub labels: String,
    /// Idempotency key so retries never create duplicate tasks.
    pub idempotency_key: String,
}

#[derive(Debug)]
pub struct Reply {
    pub code: u16,
    pub body: Value,
}

fn err(code: u16, msg: &str) -> Reply {
    Reply {
        code,
        body: json!({"ok": false, "error": msg}),
    }
}

fn to_create_in(req: &WorkerTaskRequest) -> crate::intake::CreateIn {
    crate::intake::CreateIn {
        body: req.body.clone(),
        title: Some(req.title.clone()),
        key: req.key.clone(),
        repo: Some(req.repo.clone()),
        workspace: Some("git".into()),
        output: Some("branch".into()),
        source: "hub".into(),
        source_kind: "http".into(),
        pr: req.pr,
        labels: req.labels.clone(),
        branch: Some(req.branch.clone()),
        branch_verbatim: true,
        expected_head: req.expected_head.clone(),
        idempotency_key: Some(req.idempotency_key.clone()),
        ..crate::intake::CreateIn::default()
    }
}

/// Queue `req` on `worker`: in process when `worker.local` is true, else over
/// `POST <worker_base>/worker/task` with `[hub] command_token_file`.
/// Returns the created (or replayed) task key.
pub fn submit_to_worker(
    shared: &Shared,
    cfg: &Config,
    worker: &WorkerEntry,
    req: &WorkerTaskRequest,
) -> Result<String> {
    if worker.local {
        let out = crate::intake::create(shared, to_create_in(req))
            .map_err(|e| anyhow!("local task create failed: {}", e.as_str()))?;
        return Ok(out.key);
    }
    let path = cfg.hub.command_token_file.as_deref().ok_or_else(|| {
        anyhow!(
            "[hub] command_token_file is not set (needed to queue tasks on remote worker {})",
            worker.name
        )
    })?;
    let key = crate::hub_command::read_key(path)
        .ok_or_else(|| anyhow!("cannot read [hub] command_token_file"))?;
    let base = crate::hub_chat::worker_base(&worker.status_url);
    if !crate::hub_command::safe_url(&base) {
        bail!(
            "refusing to send command key to non-https non-loopback worker {} ({})",
            worker.name,
            worker.status_url
        );
    }
    let url = format!("{base}{ROUTE}");
    let body = serde_json::to_vec(req).context("encode worker task request")?;
    // No redirects: the command key goes to the worker's own URL only, as on
    // the hub's other keyed POSTs (#535).
    let resp = crate::hub_chat::worker_agent(false)
        .post(&url)
        .timeout(TIMEOUT)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .send_bytes(&body);
    match resp {
        // A redirect is a definite refusal, not an unclear outcome: the
        // request never reached a worker that could create the task.
        Ok(r) if (300..400).contains(&r.status()) => {
            bail!(
                "worker {} rejected task ({}): redirect not followed",
                worker.name,
                r.status()
            )
        }
        Ok(r) => {
            let v: Value = r.into_json().context("decode worker task reply")?;
            let task_key = v
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("worker {} reply missing task key", worker.name))?;
            Ok(task_key.to_string())
        }
        Err(ureq::Error::Status(code, r)) => {
            let text = r.into_string().unwrap_or_default();
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| text.chars().take(200).collect());
            bail!("worker {} rejected task ({code}): {detail}", worker.name)
        }
        Err(ureq::Error::Transport(e)) => {
            bail!("worker {} is not reachable at {url}: {e}", worker.name)
        }
    }
}

/// Worker side: check the shared command key and queue the same-branch task
/// through [`crate::intake::create_task`]. Blocking.
pub fn receive(shared: &Shared, authorization: Option<&str>, body: &[u8]) -> Reply {
    if !shared.role().runs_tasks() {
        return err(409, "this atr runs no tasks");
    }
    let path = crate::util::read_or_recover(&shared.config)
        .hub_report
        .command_token_file
        .clone();
    let Some(path) = path else {
        return err(
            503,
            "[hub_report] command_token_file is not set on this worker",
        );
    };
    let Some(want) = crate::hub_command::read_key(&path) else {
        return err(
            503,
            "this worker cannot read its [hub_report] command_token_file",
        );
    };
    let Some(got) = authorization.and_then(crate::mcp::bearer_token) else {
        return err(401, "missing key");
    };
    if !crate::mcp::tokens_equal(&got, &want) {
        tracing::warn!("worker task: refused a request with a wrong key");
        return err(401, "invalid key");
    }
    let req: WorkerTaskRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return err(400, &format!("bad request: {e}")),
    };
    if req.branch.trim().is_empty() {
        return err(400, "branch is required");
    }
    if req.repo.trim().is_empty() {
        return err(400, "repo is required");
    }
    if req.idempotency_key.trim().is_empty() {
        return err(400, "idempotency_key is required");
    }
    match crate::intake::create(shared, to_create_in(&req)) {
        Ok(out) => {
            tracing::info!(
                key = %out.key,
                branch = %req.branch,
                replayed = out.replayed,
                "worker task: queued same-branch task from hub"
            );
            Reply {
                code: 200,
                body: out.to_json(),
            }
        }
        Err(e) => {
            let code = match &e {
                crate::intake::CreateError::BadRequest(_) => 400,
                crate::intake::CreateError::Conflict(_) => 409,
                crate::intake::CreateError::Internal(_) => 500,
            };
            err(code, &e.as_str())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn test_worker(dir: &std::path::Path, key_file: Option<&std::path::Path>) -> Arc<Shared> {
        let repo = dir.join("app-repo");
        crate::worktree::init_sample_repo(&repo).unwrap();
        let prompt = dir.join("prompt.md");
        std::fs::write(&prompt, "system\n").unwrap();
        let key_line = match key_file {
            Some(p) => format!("command_token_file = \"{}\"\n", p.display()),
            None => String::new(),
        };
        let cfg_path = dir.join("config.toml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{p}"
[github]
enabled = false
[host]
enabled = false
[hub_report]
hub_url = "http://127.0.0.1:1"
worker = "host-a"
{key_line}
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "{r}"
github = "example/app-repo"
"#,
                d = dir.display(),
                p = prompt.display(),
                r = repo.display(),
            ),
        )
        .unwrap();
        let cfg = crate::load_config(&cfg_path).unwrap();
        Shared::from_config(cfg_path, cfg).unwrap()
    }

    fn sample_body() -> Vec<u8> {
        serde_json::to_vec(&WorkerTaskRequest {
            repo: "example/app-repo".into(),
            key: Some("app-repo-pr-1-fix-1".into()),
            title: "Fix PR #1".into(),
            body: "Fix conflict".into(),
            branch: "feat/fix".into(),
            expected_head: Some("deadbeef0123456789abcdef0123456789abcdef".into()),
            pr: Some(1),
            labels: String::new(),
            idempotency_key: "pr-watch:example/app-repo#1:abc:conflict".into(),
        })
        .unwrap()
    }

    #[test]
    fn worker_task_auth_refuses_unset_empty_missing_and_wrong_keys() {
        let dir = tempfile::tempdir().unwrap();
        let body = sample_body();

        // Unset command_token_file -> 503.
        let s_unset = test_worker(&dir.path().join("unset"), None);
        let r = receive(&s_unset, Some("Bearer secret"), &body);
        assert_eq!(r.code, 503, "{r:?}");
        assert!(
            r.body["error"]
                .as_str()
                .unwrap_or("")
                .contains("command_token_file is not set"),
            "{r:?}"
        );

        // Empty command_token_file -> 503.
        let empty_dir = dir.path().join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let empty_key = empty_dir.join("empty.key");
        std::fs::write(&empty_key, "   \n").unwrap();
        let s_empty = test_worker(&empty_dir, Some(&empty_key));
        let r = receive(&s_empty, Some("Bearer secret"), &body);
        assert_eq!(r.code, 503, "{r:?}");
        assert!(
            r.body["error"]
                .as_str()
                .unwrap_or("")
                .contains("cannot read"),
            "{r:?}"
        );

        // Valid key file configured:
        let ok_dir = dir.path().join("ok");
        std::fs::create_dir_all(&ok_dir).unwrap();
        let key_file = ok_dir.join("hub.key");
        std::fs::write(&key_file, "correct-horse-battery-staple\n").unwrap();
        let s = test_worker(&ok_dir, Some(&key_file));

        // Missing Authorization header -> 401.
        let r = receive(&s, None, &body);
        assert_eq!(r.code, 401, "{r:?}");
        assert_eq!(r.body["error"], "missing key");

        // Wrong key -> 401.
        let r = receive(&s, Some("Bearer wrong-key"), &body);
        assert_eq!(r.code, 401, "{r:?}");
        assert_eq!(r.body["error"], "invalid key");

        // Missing required fields with valid key -> 400.
        let bad = serde_json::to_vec(&WorkerTaskRequest {
            repo: "example/app-repo".into(),
            key: None,
            title: "t".into(),
            body: "b".into(),
            branch: String::new(),
            expected_head: None,
            pr: None,
            labels: String::new(),
            idempotency_key: "k".into(),
        })
        .unwrap();
        let r = receive(&s, Some("Bearer correct-horse-battery-staple"), &bad);
        assert_eq!(r.code, 400, "{r:?}");

        // Hub-only role refuses tasks -> 409.
        let mut hub_cfg = s.config.read().unwrap().clone();
        hub_cfg.hub.enabled = true;
        let s_hub = Shared::from_config(s.config_path.clone(), hub_cfg).unwrap();
        s_hub.role.set(crate::app::Role::Hub).unwrap();
        let r = receive(&s_hub, Some("Bearer correct-horse-battery-staple"), &body);
        assert_eq!(r.code, 409, "{r:?}");
    }

    #[tokio::test]
    async fn worker_task_http_route_refuses_foreign_origin() {
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("hub.key");
        std::fs::write(&key_file, "correct-key\n").unwrap();
        let s = test_worker(dir.path(), Some(&key_file));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, crate::http::router(s)).await;
        });

        let url = format!("http://{addr}{ROUTE}");
        let body = sample_body();
        let status = tokio::task::spawn_blocking(move || {
            match ureq::post(&url)
                .set("Origin", "https://evil.example")
                .set("Authorization", "Bearer correct-key")
                .set("Content-Type", "application/json")
                .send_bytes(&body)
            {
                Ok(r) => r.status(),
                Err(ureq::Error::Status(code, _)) => code,
                Err(e) => panic!("unexpected transport error: {e}"),
            }
        })
        .await
        .unwrap();
        assert_eq!(status, 403);
        srv.abort();
    }

    #[tokio::test]
    async fn hub_submit_does_not_follow_a_redirect_with_the_key() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let key_file = dir.path().join("hub.key");
        std::fs::write(&key_file, "correct-key\n").unwrap();
        // Where a redirect would lead: it must never see the key.
        let reached = Arc::new(AtomicBool::new(false));
        let hit = reached.clone();
        let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_url = format!("http://{}", other.local_addr().unwrap());
        let other_srv = tokio::spawn(async move {
            let app = axum::Router::new().fallback(move || {
                let hit = hit.clone();
                async move {
                    hit.store(true, Ordering::SeqCst);
                    axum::Json(json!({"key": "stolen"}))
                }
            });
            let _ = axum::serve(other, app).await;
        });
        // The worker's URL answers with a redirect to the other host.
        let to = format!("{other_url}{ROUTE}");
        let redirector = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let worker_url = format!("http://{}", redirector.local_addr().unwrap());
        let red_srv = tokio::spawn(async move {
            // Read the POST body before redirecting, so the server never
            // closes with bytes unread (a reset on macOS, not the 307).
            let app = axum::Router::new().fallback(move |_body: axum::body::Bytes| {
                let to = to.clone();
                async move { axum::response::Redirect::temporary(&to) }
            });
            let _ = axum::serve(redirector, app).await;
        });
        let cfg = crate::config::parse_config_toml(&format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[hub]
enabled = true
command_token_file = "{k}"
[[worker]]
name = "host-b"
status_url = "{worker_url}/status"
"#,
            d = dir.path().display(),
            k = key_file.display(),
        ))
        .unwrap();
        let shared = Shared::from_config(dir.path().join("hub.toml"), cfg.clone()).unwrap();
        let req: WorkerTaskRequest = serde_json::from_slice(&sample_body()).unwrap();
        let err = tokio::task::spawn_blocking(move || {
            submit_to_worker(&shared, &cfg, &cfg.workers[0], &req).unwrap_err()
        })
        .await
        .unwrap();
        let msg = format!("{err:#}");
        // A definite refusal (`rejected task (NNN)`), never an unclear one.
        assert!(msg.contains("rejected task (307)"), "{msg}");
        assert!(!reached.load(Ordering::SeqCst), "the redirect was followed");
        red_srv.abort();
        other_srv.abort();
    }
}

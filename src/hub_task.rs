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
    let resp = crate::hub_chat::worker_agent(TIMEOUT)
        .build()
        .post(&url)
        .set("Authorization", &format!("Bearer {key}"))
        .set("Content-Type", "application/json")
        .send_bytes(&body);
    match resp {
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
    let path = shared
        .config
        .read()
        .unwrap()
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

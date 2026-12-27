//! Shared HTTP/MCP intake: idempotent create and worktree file attach.
//!
//! These are additive on the existing `add_task` / `POST /tasks` path. atr
//! still does not hold vendor API keys; callers sign into CLIs themselves.

use crate::app::{Shared, SubmitOpts, SubmitOutcome};
use crate::db::Db;
use crate::task::{self, OutputKind, WorkspaceKind};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Max files on one create. Small on purpose — this is a prompt companion,
/// not a blob store.
pub const MAX_FILES: usize = 16;
const MAX_IDEM_KEY: usize = 256;
const MAX_NAME: usize = 255;
const ABSOLUTE_FILE_CAP: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct AttachFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Deserialize, Default)]
pub struct FileIn {
    #[serde(default, alias = "filename")]
    pub name: Option<String>,
    #[serde(default, alias = "content", alias = "contentBase64")]
    pub content_base64: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct CreateIn {
    pub body: String,
    pub title: Option<String>,
    pub key: Option<String>,
    pub repo: Option<String>,
    pub dir: Option<String>,
    pub workspace: Option<String>,
    pub output: Option<String>,
    pub webhook: Option<String>,
    pub patch: Option<String>,
    /// `triage:<owner/name>#<issue>:<labels>` for `output = "triage"`.
    pub triage: Option<String>,
    pub provider: Option<String>,
    /// Model for `provider`; needs a provider.
    pub model: Option<String>,
    pub needs: Vec<String>,
    pub after: Vec<String>,
    pub source: String,
    pub source_kind: String,
    pub issue: Option<i64>,
    pub shadow: bool,
    pub tests_ok: bool,
    pub check_only: bool,
    /// Comma-separated labels (`proof`). Empty = none.
    pub labels: String,
    /// Per-task `run_timeout` override. Empty = inherit.
    pub run_timeout: String,
    pub stall_resumes: Option<u32>,
    pub overflow_on_cap: Option<bool>,
    /// Per-task kill-switch limits (#665). Unset keys inherit.
    pub kill_switch: crate::kill_switch::Limits,
    /// Explicit loop-flows list. `None` = absent. `Some` wins over the brief.
    pub loop_flows: Option<String>,
    /// Pull request number used when deriving touched flows.
    pub pr: Option<u64>,
    pub liveness_paths: Option<Vec<String>>,
    /// Existing branch of origin to commit on (`atr add --branch`, #302).
    pub branch: Option<String>,
    /// Keep `branch` verbatim (validate with `is_valid_ref` instead of stripping
    /// `origin/` / `refs/heads/`). Used for GitHub `headRefName` from PR watch (#511).
    pub branch_verbatim: bool,
    /// Base of a pull request atr opens for `branch` when it has none.
    pub base: Option<String>,
    /// Expected commit SHA on `origin/<branch>` (#511): create, fetch, and push
    /// refuse to proceed if `origin/<branch>` does not match.
    pub expected_head: Option<String>,
    pub files: Vec<AttachFile>,
    pub idempotency_key: Option<String>,
    /// MCP uses the watch-repo name as the allocated-key prefix when that
    /// repo is not the shorthand `repo_path` target.
    pub repo_named_prefix: bool,
}

#[derive(Debug, Clone)]
pub struct CreateOut {
    pub key: String,
    pub title: String,
    pub workspace: String,
    pub output: String,
    pub status: &'static str,
    pub replayed: bool,
}

impl CreateOut {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "ok": true,
            "key": self.key,
            "status": self.status,
            "title": self.title,
            "workspace": self.workspace,
            "output": self.output,
        });
        if self.replayed {
            v["replayed"] = json!(true);
        }
        v
    }
}

#[derive(Debug)]
pub enum CreateError {
    BadRequest(String),
    Conflict(String),
    Internal(anyhow::Error),
}

impl CreateError {
    pub fn as_str(&self) -> String {
        match self {
            Self::BadRequest(s) | Self::Conflict(s) => s.clone(),
            Self::Internal(e) => e.to_string(),
        }
    }
}

impl From<anyhow::Error> for CreateError {
    fn from(e: anyhow::Error) -> Self {
        Self::Internal(e)
    }
}

/// Header `Idempotency-Key` wins; otherwise the JSON/MCP field.
pub fn pick_idempotency_key(header: Option<&str>, field: Option<&str>) -> Option<String> {
    header
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            field
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

pub fn validate_idempotency_key(raw: &str) -> Result<(), CreateError> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(CreateError::BadRequest("idempotency key is empty".into()));
    }
    if t.len() > MAX_IDEM_KEY {
        return Err(CreateError::BadRequest(format!(
            "idempotency key is {} bytes; max is {MAX_IDEM_KEY}",
            t.len()
        )));
    }
    if t.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(CreateError::BadRequest(
            "idempotency key must be a single line of printable text".into(),
        ));
    }
    Ok(())
}

pub fn parse_files(files: Vec<FileIn>, max_prompt_bytes: u64) -> Result<Vec<AttachFile>, String> {
    if files.len() > MAX_FILES {
        return Err(format!(
            "too many files ({}); max is {MAX_FILES}",
            files.len()
        ));
    }
    let per = file_byte_cap(max_prompt_bytes);
    let total_cap = if max_prompt_bytes == 0 {
        ABSOLUTE_FILE_CAP
    } else {
        max_prompt_bytes.saturating_mul(4).min(ABSOLUTE_FILE_CAP)
    };
    let mut out = Vec::with_capacity(files.len());
    let mut total = 0u64;
    let mut seen = std::collections::BTreeSet::new();
    for f in files {
        let name = sanitize_filename(f.name.as_deref().unwrap_or(""))?;
        if !seen.insert(name.clone()) {
            return Err(format!("duplicate file name {name}"));
        }
        let has_b64 = f
            .content_base64
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_text = f.text.is_some();
        if has_b64 && has_text {
            return Err(format!(
                "file {name} must set content_base64 or text, not both"
            ));
        }
        let bytes = if has_text {
            f.text.unwrap_or_default().into_bytes()
        } else if has_b64 {
            decode_base64(f.content_base64.as_deref().unwrap_or(""))
                .map_err(|e| format!("file {name}: {e}"))?
        } else {
            return Err(format!("file {name} missing content_base64 or text"));
        };
        let n = bytes.len() as u64;
        if n > per {
            return Err(format!("file {name} is {n} bytes; max is {per}"));
        }
        total = total.saturating_add(n);
        if total > total_cap {
            return Err(format!("files total {total} bytes; max is {total_cap}"));
        }
        out.push(AttachFile { name, bytes });
    }
    Ok(out)
}

pub fn files_from_args(args: &Value, max_prompt_bytes: u64) -> Result<Vec<AttachFile>, String> {
    let v = match args.get("files").or_else(|| args.get("attachments")) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(v) => v,
    };
    let parsed: Vec<FileIn> = serde_json::from_value(v.clone())
        .map_err(|e| format!("files must be an array of {{name, content_base64|text}}: {e}"))?;
    parse_files(parsed, max_prompt_bytes)
}

pub fn sanitize_filename(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("file name is empty".into());
    }
    if name.len() > MAX_NAME {
        return Err(format!(
            "file name is {} bytes; max is {MAX_NAME}",
            name.len()
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err("file name must be a single path component (no directories)".into());
    }
    if name == "." || name == ".." {
        return Err("file name must be a single path component (no directories)".into());
    }
    if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".atr") {
        return Err(format!("refusing reserved file name {name}"));
    }
    Ok(name.to_string())
}

pub const MAX_TASK_KEY: usize = 128;

pub fn validate_task_key(raw: &str) -> Result<String, String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err("task key is empty".into());
    }
    if key.len() > MAX_TASK_KEY {
        return Err(format!(
            "task key is {} bytes; max is {MAX_TASK_KEY}",
            key.len()
        ));
    }
    if key == "." || key == ".." || key.starts_with('.') || key.contains("..") {
        return Err(format!("invalid task key `{key}`"));
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'#'))
    {
        return Err(format!("invalid task key `{key}`: disallowed character"));
    }
    Ok(key.to_string())
}

pub fn attachments_dir(state_db: &Path, key: &str) -> PathBuf {
    state_db
        .parent()
        .unwrap_or(state_db)
        .join("attachments")
        .join(key)
}

pub fn store_attachments(state_db: &Path, key: &str, files: &[AttachFile]) -> Result<()> {
    validate_task_key(key).map_err(|e| anyhow::anyhow!("{e}"))?;
    let dir = attachments_dir(state_db, key);
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    if files.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    for f in files {
        let dest = dir.join(&f.name);
        std::fs::write(&dest, &f.bytes)
            .with_context(|| format!("write attachment {}", dest.display()))?;
    }
    Ok(())
}

pub fn list_attachment_names(state_db: &Path, key: &str) -> Vec<String> {
    let dir = attachments_dir(state_db, key);
    let rd = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Copy stored files into the ready worktree, each under its filename.
pub fn materialize_attachments(state_db: &Path, key: &str, worktree: &Path) -> Result<()> {
    let src = attachments_dir(state_db, key);
    if !src.is_dir() {
        return Ok(());
    }
    for ent in std::fs::read_dir(&src).with_context(|| format!("read {}", src.display()))? {
        let ent = ent?;
        if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = ent.file_name();
        let name = name.to_string_lossy();
        let name = sanitize_filename(&name).map_err(|e| anyhow::anyhow!("{e}"))?;
        let dest = worktree.join(&name);
        if dest.exists() && dest.is_dir() {
            bail!("cannot attach {name}: {} is a directory", dest.display());
        }
        std::fs::copy(ent.path(), &dest)
            .with_context(|| format!("copy attachment {name} into {}", dest.display()))?;
    }
    Ok(())
}

pub fn remove_attachments(state_db: &Path, key: &str) {
    if validate_task_key(key).is_err() {
        return;
    }
    let dir = attachments_dir(state_db, key);
    let _ = std::fs::remove_dir_all(dir);
}

pub fn create(shared: &Shared, spec: CreateIn) -> Result<CreateOut, CreateError> {
    let body = spec.body.trim();
    if body.is_empty() {
        return Err(CreateError::BadRequest("missing body".into()));
    }
    let cfg = shared.config.snapshot();
    task::check_prompt_bytes(body, cfg.max_prompt_bytes)
        .map_err(|e| CreateError::BadRequest(e.to_string()))?;
    let title = spec
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| task::title_from_prompt(body));
    // A key that names a stored task makes this a follow-up (#337): what the
    // request does not name (output, workspace) stays as the task has it.
    let existing = match spec.key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) => shared.db.get_task(k).map_err(CreateError::Internal)?,
        None => None,
    };
    let named = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
    let keeps_workspace =
        existing.is_some() && !named(&spec.dir) && !named(&spec.repo) && !named(&spec.workspace);
    let keeps_output = existing.is_some() && !named(&spec.output);
    let (workspace_kind, repo_path, allow_empty) =
        match existing.as_ref().filter(|_| keeps_workspace) {
            Some(t) => (
                WorkspaceKind::parse(&t.workspace_kind).unwrap_or(WorkspaceKind::None),
                None,
                false,
            ),
            None => task::resolve_intake_workspace(
                spec.dir.as_deref(),
                spec.repo.as_deref(),
                spec.workspace.as_deref(),
                |r| {
                    cfg.resolve_repo_filter(r)
                        .map(|e| e.path.display().to_string())
                },
            )
            .map_err(|e| CreateError::BadRequest(e.to_string()))?,
        };
    let names_branch = spec.branch.as_deref().is_some_and(|b| !b.trim().is_empty());
    let output_kind = match spec.output.as_deref() {
        _ if keeps_output => existing
            .as_ref()
            .and_then(|t| OutputKind::parse(&t.output_kind).ok())
            .unwrap_or(OutputKind::Reply),
        Some(o) => OutputKind::parse(o).map_err(|e| CreateError::BadRequest(e.to_string()))?,
        // Like `atr add --branch`: a named branch is pushed to.
        None if names_branch => OutputKind::Branch,
        None => OutputKind::Reply,
    };
    // Checked on the pair the task ends up with, a kept output too: a `pr`
    // task moved to a dir or no workspace must not push from there.
    if output_kind.needs_git() && workspace_kind != WorkspaceKind::Git {
        let hint = if keeps_output {
            " (the task's stored output; name an output to change it)"
        } else {
            ""
        };
        return Err(CreateError::BadRequest(format!(
            "output {} needs a git workspace{hint}",
            output_kind.as_str()
        )));
    }
    let target_branch = target_branch_of(&spec, workspace_kind, output_kind)?;
    if let Err(e) = cfg.ensure_one_class_label(&spec.labels) {
        return Err(CreateError::BadRequest(e.to_string()));
    }
    if let Err(e) = task::validate_overrides(
        &cfg,
        spec.provider.as_deref(),
        spec.model.as_deref(),
        &spec.needs,
    ) {
        // MCP `provider` also carries the free-form `hint` / `driver` aliases: a
        // bare unknown name stays a soft preference the scheduler skips.
        let has_model = spec.model.as_deref().is_some_and(|m| !m.trim().is_empty());
        if spec.source_kind != "mcp" || has_model || !spec.needs.is_empty() {
            return Err(CreateError::BadRequest(e.to_string()));
        }
        tracing::warn!("add_task provider hint not validated: {e:#}");
    }
    if let Some(k) = spec.idempotency_key.as_deref() {
        validate_idempotency_key(k)?;
    }
    let hash = request_hash(&spec, &title);
    if let Some(id_key) = spec.idempotency_key.as_deref() {
        if let Some(out) = replay_if_ready(&shared.db, id_key, &hash)? {
            return Ok(out);
        }
    }
    if let Some(t) = target_branch.as_ref() {
        // The same refusals as `atr add --branch` (#302).
        // A follow-up that keeps its workspace checks the task's own repo.
        let repo = repo_path
            .as_deref()
            .filter(|r| !r.is_empty())
            .or_else(|| existing.as_ref().and_then(|t| t.repo.as_deref()))
            .filter(|r| !r.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| cfg.repo_path.clone());
        let gh_repo = cfg
            .repo_for_path(&repo)
            .map(|e| e.github)
            .filter(|g| !g.is_empty());
        crate::target_branch::check_on_origin(
            &cfg,
            &shared.config.path,
            &repo,
            gh_repo.as_deref(),
            &t.branch,
            (!t.base.is_empty()).then_some(t.base.as_str()),
            (!t.expected_head.is_empty()).then_some(t.expected_head.as_str()),
            output_kind == OutputKind::PullRequest,
        )
        .map_err(|e| CreateError::BadRequest(format!("{e:#}")))?;
    }

    let mut claim_guard = None;
    let proposed_key = match spec.key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(k) => validate_task_key(k).map_err(CreateError::BadRequest)?,
        None => {
            let k = allocate_create_key(&shared.db, &cfg, &spec, &title)
                .map_err(CreateError::Internal)?;
            claim_guard = Some(crate::db::KeyClaimGuard::new(&shared.db, k.clone()));
            k
        }
    };

    let key = if let Some(id_key) = spec.idempotency_key.as_deref() {
        match shared
            .db
            .insert_idempotency(id_key, &hash, &proposed_key)
            .map_err(CreateError::Internal)?
        {
            None => proposed_key,
            Some(row) => {
                if let Some(g) = claim_guard.as_mut() {
                    g.release();
                }
                if row.request_hash != hash {
                    return Err(conflict_err());
                }
                if let Some(out) = create_out_from_task(&shared.db, &row.task_key, &row.outcome)? {
                    return Ok(out);
                }
                row.task_key
            }
        }
    } else {
        proposed_key
    };

    if let Err(e) = store_attachments(&cfg.state_db, &key, &spec.files) {
        if let Some(id_key) = spec.idempotency_key.as_deref() {
            forget_idempotency(&shared.db, id_key, &key);
        }
        return Err(CreateError::BadRequest(e.to_string()));
    }

    let text = format!("# {title}\n\n{body}");
    let output_spec = spec
        .webhook
        .clone()
        .or(spec.patch.clone())
        .or(spec.triage.clone());
    let outcome = match shared.submit_with_model(
        &key,
        &text,
        &spec.source,
        repo_path.as_deref(),
        spec.issue,
        spec.shadow,
        spec.tests_ok,
        SubmitOpts {
            workspace_kind: (!keeps_workspace).then(|| workspace_kind.as_str().into()),
            output_kind: (!keeps_output).then(|| output_kind.as_str().into()),
            output_spec,
            source_kind: Some(spec.source_kind.clone()),
            title: Some(title.clone()),
            allow_empty_repo: allow_empty,
            provider_hint: spec.provider.clone(),
            needs: spec.needs.clone(),
            after: spec.after.clone(),
            agent: None,
            check_only: spec.check_only,
            labels: spec.labels.clone(),
            run_timeout: spec.run_timeout.clone(),
            stall_resumes: spec.stall_resumes,
            overflow_on_cap: spec.overflow_on_cap,
            kill_switch: spec.kill_switch,
            loop_flows: spec.loop_flows.clone(),
            pr: spec.pr,
            changed_files: None,
            liveness_paths: spec.liveness_paths.clone(),
            target_branch,
            soft_model: None,
            clear_provider_hint: false,
        },
        spec.model.as_deref(),
    ) {
        Ok(o) => o,
        Err(e) => {
            remove_attachments(&cfg.state_db, &key);
            if let Some(id_key) = spec.idempotency_key.as_deref() {
                forget_idempotency(&shared.db, id_key, &key);
            }
            let msg = e.to_string();
            if msg.contains("loop-flows") {
                return Err(CreateError::BadRequest(msg));
            }
            return Err(CreateError::Internal(e));
        }
    };
    let status = match outcome {
        SubmitOutcome::Accepted => "accepted",
        SubmitOutcome::Queued => "queued",
    };
    if let Some(g) = claim_guard.as_mut() {
        g.keep();
    }
    if let Some(id_key) = spec.idempotency_key.as_deref() {
        record_idempotency(&shared.db, id_key, &key, status);
    }
    Ok(CreateOut {
        key,
        title,
        workspace: workspace_kind.as_str().into(),
        output: output_kind.as_str().into(),
        status,
        replayed: false,
    })
}

/// Drop the idempotency row of a create that failed, so a retry with the
/// same key starts again. A failed delete is logged (#349): until the row is
/// gone a retry with that key gets the in-progress answer.
fn forget_idempotency(db: &crate::db::Db, id_key: &str, key: &str) {
    if let Err(e) = db.delete_idempotency(id_key) {
        tracing::warn!(
            idempotency_key = %id_key,
            key = %key,
            "intake could not delete the idempotency row of a failed create; a retry with this key is blocked until it is gone: {e:#}"
        );
    }
}

/// Store the outcome of an accepted create on its idempotency row. A failed
/// write is logged (#349): the row stays pending, so a retry with the same
/// key gets the in-progress answer for a task that was accepted.
fn record_idempotency(db: &crate::db::Db, id_key: &str, key: &str, status: &str) {
    if let Err(e) = db.complete_idempotency(id_key, status) {
        tracing::warn!(
            idempotency_key = %id_key,
            key = %key,
            status = %status,
            "intake could not record the outcome on the idempotency row; a retry with this key may get the in-progress answer: {e:#}"
        );
    }
}

fn replay_if_ready(db: &Db, id_key: &str, hash: &str) -> Result<Option<CreateOut>, CreateError> {
    let Some(row) = db.get_idempotency(id_key).map_err(CreateError::Internal)? else {
        return Ok(None);
    };
    if row.request_hash != hash {
        return Err(conflict_err());
    }
    if row.outcome.is_empty() {
        return Ok(None);
    }
    create_out_from_task(db, &row.task_key, &row.outcome)
}

fn create_out_from_task(
    db: &Db,
    key: &str,
    outcome: &str,
) -> Result<Option<CreateOut>, CreateError> {
    let Some(t) = db.get_task(key).map_err(CreateError::Internal)? else {
        return Ok(None);
    };
    let status = if outcome == "queued" {
        "queued"
    } else {
        "accepted"
    };
    Ok(Some(CreateOut {
        key: t.key,
        title: t.title,
        workspace: t.workspace_kind,
        output: t.output_kind,
        status,
        replayed: true,
    }))
}

fn conflict_err() -> CreateError {
    CreateError::Conflict(
        "idempotency key reused with a different request (same key requires the same body, workspace, output, and files)"
            .into(),
    )
}

fn allocate_create_key(
    db: &Db,
    cfg: &crate::config::Config,
    spec: &CreateIn,
    title: &str,
) -> Result<String> {
    let prefix = if spec.repo_named_prefix {
        spec.repo
            .as_deref()
            .and_then(|f| cfg.resolve_repo_filter(f))
            .map(|e| {
                if e.shorthand {
                    cfg.task_key_prefix.clone()
                } else {
                    e.name.clone()
                }
            })
            .unwrap_or_else(|| cfg.task_key_prefix.clone())
    } else {
        cfg.task_key_prefix.clone()
    };
    task::allocate_key(db, &prefix, title)
}

fn request_hash(spec: &CreateIn, title: &str) -> String {
    let mut h = ring::digest::Context::new(&ring::digest::SHA256);
    h.update(b"atr-create-v1");
    put(&mut h, b"body", spec.body.trim().as_bytes());
    put(&mut h, b"title", title.as_bytes());
    put(
        &mut h,
        b"key",
        spec.key.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"repo",
        spec.repo.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"dir",
        spec.dir.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"workspace",
        spec.workspace.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"output",
        spec.output.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"webhook",
        spec.webhook.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"patch",
        spec.patch.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"triage",
        spec.triage.as_deref().unwrap_or("").trim().as_bytes(),
    );
    put(
        &mut h,
        b"provider",
        spec.provider.as_deref().unwrap_or("").trim().as_bytes(),
    );
    // Only when set, so idempotency keys stored before this field keep matching.
    if let Some(m) = spec
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put(&mut h, b"model", m.as_bytes());
    }
    put(&mut h, b"needs", spec.needs.join(",").as_bytes());
    put(&mut h, b"after", spec.after.join(",").as_bytes());
    put(
        &mut h,
        b"issue",
        spec.issue
            .map(|n| n.to_string())
            .unwrap_or_default()
            .as_bytes(),
    );
    put(&mut h, b"shadow", if spec.shadow { b"1" } else { b"0" });
    put(&mut h, b"tests_ok", if spec.tests_ok { b"1" } else { b"0" });
    if spec.check_only {
        put(&mut h, b"check_only", b"1");
    }
    if !spec.labels.trim().is_empty() {
        put(&mut h, b"labels", spec.labels.trim().as_bytes());
    }
    if !spec.run_timeout.trim().is_empty() {
        put(&mut h, b"run_timeout", spec.run_timeout.trim().as_bytes());
    }
    if let Some(n) = spec.stall_resumes {
        put(&mut h, b"stall_resumes", n.to_string().as_bytes());
    }
    if let Some(v) = spec.overflow_on_cap {
        put(&mut h, b"overflow_on_cap", if v { b"1" } else { b"0" });
    }
    let kill = spec.kill_switch.normalized();
    if !kill.is_off() {
        put(&mut h, b"kill_switch", kill.to_column().as_bytes());
    }
    if let Some(v) = spec
        .loop_flows
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put(&mut h, b"loop_flows", v.as_bytes());
    }
    if let Some(n) = spec.pr {
        put(&mut h, b"pr", n.to_string().as_bytes());
    }
    if let Some(paths) = &spec.liveness_paths {
        put(&mut h, b"liveness_paths", paths.join("\n").as_bytes());
    }
    if let Some(b) = spec
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put(&mut h, b"branch", b.as_bytes());
    }
    if spec.branch_verbatim {
        put(&mut h, b"branch_verbatim", b"1");
    }
    if let Some(b) = spec
        .base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put(&mut h, b"base", b.as_bytes());
    }
    if let Some(sha) = spec
        .expected_head
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        put(&mut h, b"expected_head", sha.as_bytes());
    }
    for f in &spec.files {
        put(&mut h, b"file.name", f.name.as_bytes());
        put(
            &mut h,
            b"file.sha256",
            crate::util::sha256_hex(&f.bytes).as_bytes(),
        );
    }
    crate::util::sha256_digest_hex(&h.finish())
}

/// The named branch of a create request (#302). Only a git task that pushes
/// (`branch` or `pr` output) can name one; `base` needs a branch. The branch
/// on origin and its pull request are checked by
/// [`crate::target_branch::check_on_origin`] before the task is made.
fn target_branch_of(
    spec: &CreateIn,
    workspace: WorkspaceKind,
    output: OutputKind,
) -> Result<Option<crate::target_branch::Target>, CreateError> {
    let named = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let (branch, base, expected_head) = (
        named(&spec.branch),
        named(&spec.base),
        named(&spec.expected_head),
    );
    let Some(branch) = branch else {
        if base.is_some() {
            return Err(CreateError::BadRequest("base needs a branch".into()));
        }
        if expected_head.is_some() {
            return Err(CreateError::BadRequest(
                "expected_head needs a branch".into(),
            ));
        }
        return Ok(None);
    };
    if workspace != WorkspaceKind::Git {
        return Err(CreateError::BadRequest("branch needs a git repo".into()));
    }
    if !matches!(output, OutputKind::Branch | OutputKind::PullRequest) {
        return Err(CreateError::BadRequest(format!(
            "branch needs output branch or pr, not {}",
            output.as_str()
        )));
    }
    let bad = |e: anyhow::Error| CreateError::BadRequest(e.to_string());
    let checked_branch = if spec.branch_verbatim {
        crate::target_branch::check_verbatim_name(&branch).map_err(bad)?
    } else {
        crate::target_branch::check_name(&branch).map_err(bad)?
    };
    Ok(Some(crate::target_branch::Target {
        branch: checked_branch,
        base: base
            .map(|b| crate::target_branch::check_name(&b))
            .transpose()
            .map_err(bad)?
            .unwrap_or_default(),
        expected_head: expected_head
            .map(|sha| crate::target_branch::check_head_sha(&sha))
            .transpose()
            .map_err(bad)?
            .unwrap_or_default(),
        ..Default::default()
    }))
}

fn put(h: &mut ring::digest::Context, label: &[u8], value: &[u8]) {
    h.update(label);
    h.update(&(value.len() as u64).to_be_bytes());
    h.update(value);
}

fn file_byte_cap(max_prompt_bytes: u64) -> u64 {
    if max_prompt_bytes == 0 {
        ABSOLUTE_FILE_CAP
    } else {
        max_prompt_bytes
    }
}

/// Standard or URL-safe base64, padding optional.
pub fn decode_base64(input: &str) -> Result<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'=' {
        end -= 1;
    }
    let data = &bytes[..end];
    if data.is_empty() {
        return Ok(Vec::new());
    }
    if data.iter().any(|b| val(*b).is_none()) {
        bail!("invalid base64");
    }
    if data.len() % 4 == 1 {
        bail!("invalid base64");
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    let mut i = 0;
    while i < data.len() {
        let n = (data.len() - i).min(4);
        let a = val(data[i]).unwrap() as u32;
        let b = if n > 1 { val(data[i + 1]).unwrap() } else { 0 } as u32;
        let c = if n > 2 { val(data[i + 2]).unwrap() } else { 0 } as u32;
        let d = if n > 3 { val(data[i + 3]).unwrap() } else { 0 } as u32;
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if n > 2 {
            out.push((triple >> 8) as u8);
        }
        if n > 3 {
            out.push(triple as u8);
        }
        i += 4;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Shared;
    use crate::config::load_config;
    use std::sync::Arc;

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

    fn spec(body: &str) -> CreateIn {
        CreateIn {
            body: body.into(),
            source: "http".into(),
            source_kind: "http".into(),
            workspace: Some("none".into()),
            output: Some("text".into()),
            ..CreateIn::default()
        }
    }

    #[test]
    fn a_named_branch_needs_a_git_task_that_pushes() {
        let with = |workspace: WorkspaceKind, output: OutputKind, branch: &str, base: &str| {
            let named = |v: &str| (!v.is_empty()).then(|| v.to_string());
            let spec = CreateIn {
                branch: named(branch),
                base: named(base),
                ..spec("x")
            };
            target_branch_of(&spec, workspace, output).map_err(|e| match e {
                CreateError::BadRequest(m) => m,
                other => panic!("{other:?}"),
            })
        };
        let git = WorkspaceKind::Git;
        assert_eq!(with(git, OutputKind::PullRequest, "", ""), Ok(None));
        assert_eq!(
            with(git, OutputKind::PullRequest, " origin/feature/x ", "main"),
            Ok(Some(crate::target_branch::Target {
                branch: "feature/x".into(),
                base: "main".into(),
                expected_head: String::new(),
                ..Default::default()
            }))
        );
        assert!(with(git, OutputKind::Branch, "feature/x", "")
            .unwrap()
            .is_some());
        assert_eq!(
            with(git, OutputKind::Reply, "feature/x", ""),
            Err("branch needs output branch or pr, not reply".into())
        );
        assert_eq!(
            with(WorkspaceKind::None, OutputKind::Branch, "feature/x", ""),
            Err("branch needs a git repo".into())
        );
        assert_eq!(
            with(git, OutputKind::Branch, "", "main"),
            Err("base needs a branch".into())
        );
        // Verbatim GitHub headRefName keeps literal `origin/` prefix intact.
        let verbatim = CreateIn {
            branch: Some("origin/release".into()),
            branch_verbatim: true,
            ..spec("x")
        };
        assert_eq!(
            target_branch_of(&verbatim, git, OutputKind::Branch).unwrap(),
            Some(crate::target_branch::Target {
                branch: "origin/release".into(),
                ..Default::default()
            })
        );
        assert!(with(git, OutputKind::Branch, "a..b", "").is_err());
    }

    #[test]
    fn decode_base64_round_trip_padding_and_url_safe() {
        assert_eq!(decode_base64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(decode_base64("SGVsbG8").unwrap(), b"Hello");
        assert_eq!(decode_base64("aGVsbG8h").unwrap(), b"hello!");
        assert_eq!(decode_base64("QQ==").unwrap(), b"A");
        assert!(decode_base64("!!!!").is_err());
    }

    #[test]
    fn sanitize_filename_rejects_paths_and_reserved() {
        assert_eq!(sanitize_filename("notes.md").unwrap(), "notes.md");
        assert!(sanitize_filename("../x").is_err());
        assert!(sanitize_filename("a/b").is_err());
        assert!(sanitize_filename("a\\b").is_err());
        assert!(sanitize_filename(".git").is_err());
        assert!(sanitize_filename(".atr").is_err());
        assert!(sanitize_filename("").is_err());
    }

    #[test]
    fn parse_files_text_and_base64() {
        let files = parse_files(
            vec![
                FileIn {
                    name: Some("a.txt".into()),
                    text: Some("hi".into()),
                    ..FileIn::default()
                },
                FileIn {
                    name: Some("b.bin".into()),
                    content_base64: Some("QQ==".into()),
                    ..FileIn::default()
                },
            ],
            1024,
        )
        .unwrap();
        assert_eq!(files[0].bytes, b"hi");
        assert_eq!(files[1].bytes, b"A");
        assert!(parse_files(
            vec![FileIn {
                name: Some("x.txt".into()),
                text: Some("a".into()),
                content_base64: Some("YQ==".into()),
            }],
            1024
        )
        .is_err());
        assert!(parse_files(
            vec![
                FileIn {
                    name: Some("dup.txt".into()),
                    text: Some("a".into()),
                    ..FileIn::default()
                },
                FileIn {
                    name: Some("dup.txt".into()),
                    text: Some("b".into()),
                    ..FileIn::default()
                },
            ],
            1024
        )
        .is_err());
    }

    #[test]
    fn materialize_writes_basename_into_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        store_attachments(
            &db,
            "t1",
            &[AttachFile {
                name: "brief.md".into(),
                bytes: b"hello attach".to_vec(),
            }],
        )
        .unwrap();
        materialize_attachments(&db, "t1", &wt).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("brief.md")).unwrap(),
            "hello attach"
        );
        assert_eq!(list_attachment_names(&db, "t1"), vec!["brief.md"]);
    }

    #[test]
    fn create_replays_same_idempotency_key_and_conflicts_on_new_body() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let mut first = spec("what is 2+2?");
        first.idempotency_key = Some("k-1".into());
        let a = create(&s, first.clone()).unwrap();
        assert!(!a.replayed);
        let b = create(&s, first).unwrap();
        assert!(b.replayed);
        assert_eq!(a.key, b.key);
        assert_eq!(s.db.list_tasks().unwrap().len(), 1);
        assert_eq!(s.db.all_messages(&a.key).unwrap().len(), 1);

        let mut other = spec("a different prompt");
        other.idempotency_key = Some("k-1".into());
        match create(&s, other) {
            Err(CreateError::Conflict(msg)) => {
                assert!(msg.contains("different request"), "{msg}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.db.list_tasks().unwrap().len(), 1);
    }

    #[test]
    fn create_on_an_existing_key_keeps_its_output_unless_named() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let mut first = spec("fix it");
        first.key = Some("lane-1".into());
        first.workspace = Some("git".into());
        first.output = Some("pr".into());
        create(&s, first).unwrap();

        let mut follow_up = spec("one more thing");
        follow_up.key = Some("lane-1".into());
        follow_up.workspace = None;
        follow_up.output = None;
        let out = create(&s, follow_up).unwrap();
        assert_eq!(out.output, "pr");
        assert_eq!(out.workspace, "git");
        let t = s.db.get_task("lane-1").unwrap().unwrap();
        assert_eq!(t.output_kind, "pr");
        assert_eq!(t.workspace_kind, "git");

        let mut switch = spec("push a branch instead");
        switch.key = Some("lane-1".into());
        switch.workspace = None;
        switch.output = Some("branch".into());
        assert_eq!(create(&s, switch).unwrap().output, "branch");
        assert_eq!(
            s.db.get_task("lane-1").unwrap().unwrap().output_kind,
            "branch"
        );

        // A kept `pr` / `branch` on no workspace would push from nowhere.
        let mut off_git = spec("no repo now");
        off_git.key = Some("lane-1".into());
        off_git.output = None;
        match create(&s, off_git) {
            Err(CreateError::BadRequest(e)) => assert!(e.contains("needs a git workspace"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            s.db.get_task("lane-1").unwrap().unwrap().workspace_kind,
            "git"
        );
        let mut to_reply = spec("no repo now");
        to_reply.key = Some("lane-1".into());
        to_reply.output = Some("reply".into());
        assert_eq!(create(&s, to_reply).unwrap().workspace, "none");

        let mut fresh = spec("what is 2+2?");
        fresh.key = Some("q-1".into());
        fresh.workspace = None;
        fresh.output = None;
        assert_eq!(create(&s, fresh).unwrap().output, "reply");
    }

    #[test]
    fn create_keeps_the_triage_spec() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let mut t = spec("triage issue 3");
        t.output = Some("triage".into());
        t.triage = Some("triage:o/r#3:bug,duplicate".into());
        let out = create(&s, t).unwrap();
        let task = s.db.get_task(&out.key).unwrap().unwrap();
        assert_eq!(task.output_kind, "triage");
        assert_eq!(task.output_spec, "triage:o/r#3:bug,duplicate");
    }

    #[test]
    fn create_stores_files_then_materialize_matches_name() {
        let dir = tempfile::tempdir().unwrap();
        let s = shared(dir.path());
        let mut req = spec("use the attached file");
        req.files = vec![AttachFile {
            name: "notes.txt".into(),
            bytes: b"pay attention".to_vec(),
        }];
        let out = create(&s, req).unwrap();
        let cfg = s.config.snapshot();
        let wt = crate::worktree::ensure_none_workspace(&cfg.worktree_root, &out.key).unwrap();
        materialize_attachments(&cfg.state_db, &out.key, &wt).unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("notes.txt")).unwrap(),
            "pay attention"
        );
    }

    fn override_shared(dir: &Path) -> std::sync::Arc<Shared> {
        std::fs::write(dir.join("p.md"), "p\n").unwrap();
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{root}/s.db"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "codex"
kind = "codex"
cli = "/bin/true"
"#,
            root = dir.display(),
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        Shared::from_config(dir.join("c.toml"), cfg).unwrap()
    }

    fn bad_request(r: Result<CreateOut, CreateError>) -> String {
        match r {
            Err(CreateError::BadRequest(e)) => e,
            other => panic!("want BadRequest, got {other:?}"),
        }
    }

    #[test]
    fn create_stores_a_valid_override_before_queueing() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let out = create(
            &s,
            CreateIn {
                provider: Some(" codex ".into()),
                model: Some(" gpt-5.6-sol ".into()),
                ..spec("x")
            },
        )
        .unwrap();
        let t = s.db.get_task(&out.key).unwrap().unwrap();
        assert_eq!(t.provider_hint, "codex");
        assert_eq!(t.model_override, "gpt-5.6-sol");
        assert_eq!(t.status, "queued");
    }

    #[test]
    fn create_rejects_invalid_overrides_and_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let with = |p: Option<&str>, m: Option<&str>, n: &[&str]| CreateIn {
            provider: p.map(str::to_string),
            model: m.map(str::to_string),
            needs: n.iter().map(|x| x.to_string()).collect(),
            ..spec("x")
        };
        assert!(bad_request(create(&s, with(Some("nope"), None, &[])))
            .contains("unknown provider nope; configured: codex"));
        assert!(
            bad_request(create(&s, with(Some("codex"), Some("--x1"), &[]))).contains("not valid")
        );
        assert_eq!(
            bad_request(create(&s, with(None, Some("gpt-5.6-sol"), &[]))),
            "model requires a provider"
        );
        assert!(
            bad_request(create(&s, with(Some("codex"), None, &["browser"])))
                .contains("lacks capability browser")
        );
        assert!(s.db.list_tasks().unwrap().is_empty());
    }

    #[test]
    fn mcp_bare_unknown_provider_stays_a_hint_only_when_bare() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let mcp = |p: &str, m: Option<&str>, n: &[&str]| CreateIn {
            provider: Some(p.into()),
            model: m.map(str::to_string),
            needs: n.iter().map(|x| x.to_string()).collect(),
            source: "mcp".into(),
            source_kind: "mcp".into(),
            ..spec("x")
        };
        let out = create(&s, mcp("driver-name", None, &[])).unwrap();
        assert_eq!(
            s.db.get_task(&out.key).unwrap().unwrap().provider_hint,
            "driver-name"
        );
        assert!(
            bad_request(create(&s, mcp("nope", Some("gpt-5.6-sol"), &[])))
                .contains("unknown provider")
        );
        assert!(
            bad_request(create(&s, mcp("nope", None, &["browser"]))).contains("unknown provider")
        );
    }

    #[test]
    fn idempotency_hash_covers_model_and_ignores_it_when_unset() {
        let with = |m: Option<&str>| CreateIn {
            provider: Some("codex".into()),
            model: m.map(str::to_string),
            ..spec("x")
        };
        let base = request_hash(&with(None), "t");
        assert_eq!(base, request_hash(&with(Some("  ")), "t"));
        assert_ne!(base, request_hash(&with(Some("gpt-5.6-sol")), "t"));
    }

    #[test]
    fn create_rejects_two_class_labels() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        {
            let mut cfg = s.config.write();
            let policy = |name: &str| {
                (
                    name.to_string(),
                    crate::config::LabelPolicy {
                        providers: Some(vec!["codex".into()]),
                        ..crate::config::LabelPolicy::default()
                    },
                )
            };
            cfg.labels.extend([policy("atr:code"), policy("atr:test")]);
        }
        let err = bad_request(create(
            &s,
            CreateIn {
                labels: "atr:test, atr:code".into(),
                ..spec("x")
            },
        ));
        assert_eq!(
            err,
            "more than one class label: atr:test, atr:code (one allowed)"
        );
        assert!(s.db.list_tasks().unwrap().is_empty());
        let out = create(
            &s,
            CreateIn {
                labels: "atr:test".into(),
                ..spec("only one")
            },
        )
        .unwrap();
        assert_eq!(s.db.get_task(&out.key).unwrap().unwrap().labels, "atr:test");
    }

    #[test]
    fn check_only_is_stored_and_changes_idempotency_hash() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let on = CreateIn {
            check_only: true,
            ..spec("x")
        };
        let off = spec("x");
        assert_ne!(request_hash(&on, "t"), request_hash(&off, "t"));
        let out = create(&s, on).unwrap();
        assert!(s.db.get_task(&out.key).unwrap().unwrap().check_only);
        let out = create(&s, off).unwrap();
        assert!(!s.db.get_task(&out.key).unwrap().unwrap().check_only);
    }

    #[test]
    fn loop_flows_changes_idempotency_hash_only_when_set() {
        let with = CreateIn {
            loop_flows: Some("customer.smoke".into()),
            ..spec("x")
        };
        let blank = CreateIn {
            loop_flows: Some("  ".into()),
            ..spec("x")
        };
        let none = spec("x");
        let pr = CreateIn {
            pr: Some(12),
            ..spec("x")
        };
        assert_ne!(request_hash(&with, "t"), request_hash(&none, "t"));
        assert_eq!(request_hash(&blank, "t"), request_hash(&none, "t"));
        assert_ne!(request_hash(&pr, "t"), request_hash(&none, "t"));
    }

    #[test]
    fn unknown_loop_flows_is_a_bad_request_and_writes_no_task() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let err = create(
            &s,
            CreateIn {
                loop_flows: Some("nope".into()),
                ..spec("x")
            },
        )
        .unwrap_err();
        match err {
            CreateError::BadRequest(msg) => assert!(msg.contains("unknown loop-flows"), "{msg}"),
            other => panic!("expected bad request, got {other:?}"),
        }
        assert!(s.db.list_tasks().unwrap().is_empty());
    }

    #[test]
    fn task_key_rejects_path_traversal_and_preserves_target_dir() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::write(victim.join("keep.txt"), "safe").unwrap();
        let s = override_shared(dir.path());
        for bad in [
            victim.to_string_lossy().into_owned(),
            "../victim".into(),
            "../../etc".into(),
            "..".into(),
            ".hidden".into(),
            "foo/bar".into(),
            "foo\\bar".into(),
        ] {
            let err = bad_request(create(
                &s,
                CreateIn {
                    key: Some(bad.clone()),
                    ..spec("x")
                },
            ));
            assert!(
                err.contains("invalid task key"),
                "expected invalid task key for {bad:?}, got {err}"
            );
        }
        assert!(
            victim.join("keep.txt").exists(),
            "victim directory must not be deleted by invalid task key"
        );
    }

    #[test]
    fn logs_warning_when_complete_idempotency_fails() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let db_path = s.config.read().state_db.clone();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_complete_idem
             BEFORE UPDATE ON idempotency
             BEGIN
               SELECT RAISE(ABORT, 'injected complete_idempotency failure');
             END;",
        )
        .unwrap();

        let (res, logs) = crate::util::warn_logs_of(|| {
            create(
                &s,
                CreateIn {
                    idempotency_key: Some("idem-complete-err".into()),
                    ..spec("do the thing")
                },
            )
        });
        let out = res.expect("create still succeeds even if complete_idempotency fails");
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("idem-complete-err"), "{logs}");
        assert!(logs.contains(&out.key), "{logs}");
        assert!(
            logs.contains("injected complete_idempotency failure"),
            "{logs}"
        );
    }

    #[test]
    fn logs_warning_when_delete_idempotency_fails_on_error_paths() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());
        let db_path = s.config.read().state_db.clone();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_delete_idem
             BEFORE DELETE ON idempotency
             BEGIN
               SELECT RAISE(ABORT, 'injected delete_idempotency failure');
             END;",
        )
        .unwrap();

        // Error path 1: submit_with_model fails (unknown loop-flows).
        let (res1, logs1) = crate::util::warn_logs_of(|| {
            create(
                &s,
                CreateIn {
                    idempotency_key: Some("idem-submit-err".into()),
                    loop_flows: Some("nope".into()),
                    ..spec("x")
                },
            )
        });
        assert!(res1.is_err());
        assert!(logs1.contains("WARN"), "{logs1}");
        assert!(logs1.contains("idem-submit-err"), "{logs1}");
        assert!(
            logs1.contains("injected delete_idempotency failure"),
            "{logs1}"
        );

        // Error path 2: store_attachments fails (attachments path blocked by a regular file).
        let attach_root = db_path.parent().unwrap().join("attachments");
        std::fs::write(&attach_root, b"not a dir").unwrap();
        let (res2, logs2) = crate::util::warn_logs_of(|| {
            create(
                &s,
                CreateIn {
                    idempotency_key: Some("idem-attach-err".into()),
                    files: vec![AttachFile {
                        name: "note.txt".into(),
                        bytes: b"hello".to_vec(),
                    }],
                    ..spec("x")
                },
            )
        });
        assert!(res2.is_err());
        assert!(logs2.contains("WARN"), "{logs2}");
        assert!(logs2.contains("idem-attach-err"), "{logs2}");
        assert!(
            logs2.contains("injected delete_idempotency failure"),
            "{logs2}"
        );
    }

    #[test]
    fn failed_create_releases_allocated_key() {
        let dir = tempfile::tempdir().unwrap();
        let s = override_shared(dir.path());

        // Submit fails after allocate_create_key succeeds (unknown loop-flows).
        let err = create(
            &s,
            CreateIn {
                title: Some("Reusable create title".into()),
                loop_flows: Some("nope".into()),
                ..spec("do the thing")
            },
        );
        assert!(err.is_err());

        // The next create with the same title gets the exact first key (no -2).
        let out = create(
            &s,
            CreateIn {
                title: Some("Reusable create title".into()),
                ..spec("do the thing")
            },
        )
        .unwrap();
        assert!(
            out.key.ends_with("-reusable-create-title"),
            "expected base key after failed create, got {}",
            out.key
        );
        assert_eq!(s.db.meta_get(&format!("alloc:{}", out.key)).unwrap(), None);
    }
}

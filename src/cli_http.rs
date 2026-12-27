use anyhow::{bail, Result};
use std::time::Duration;

pub(crate) struct HttpSubmitReq<'a> {
    pub(crate) listen: &'a str,
    pub(crate) auth: Option<&'a str>,
    pub(crate) key: &'a str,
    pub(crate) body: &'a str,
    pub(crate) source: &'a str,
    pub(crate) repo: Option<&'a str>,
    pub(crate) issue: Option<i64>,
    pub(crate) shadow: bool,
    pub(crate) tests_ok: bool,
    pub(crate) interrupt: bool,
    pub(crate) check_only: bool,
    pub(crate) labels: &'a [String],
    pub(crate) run_timeout: Option<&'a str>,
    pub(crate) stall_resumes: Option<u32>,
    pub(crate) overflow_on_cap: Option<bool>,
    pub(crate) kill_switch: atr::kill_switch::Limits,
    pub(crate) liveness_paths: Option<&'a [String]>,
}

pub(crate) struct HttpCreateReq<'a> {
    pub(crate) listen: &'a str,
    pub(crate) auth: Option<&'a str>,
    pub(crate) key: &'a str,
    pub(crate) body: &'a str,
    pub(crate) repo: Option<&'a str>,
    /// `None`: not named, so a follow-up keeps the task's own (#337).
    pub(crate) workspace: Option<&'a str>,
    /// `None`: not named, so a follow-up keeps the task's own (#337).
    pub(crate) output: Option<&'a str>,
    pub(crate) output_spec: Option<&'a str>,
    pub(crate) title: &'a str,
    pub(crate) provider: Option<&'a str>,
    pub(crate) model: Option<&'a str>,
    pub(crate) as_dir: bool,
    pub(crate) needs: &'a [String],
    pub(crate) after: &'a [String],
    pub(crate) check_only: bool,
    pub(crate) labels: &'a [String],
    pub(crate) run_timeout: Option<&'a str>,
    pub(crate) stall_resumes: Option<u32>,
    pub(crate) overflow_on_cap: Option<bool>,
    pub(crate) kill_switch: atr::kill_switch::Limits,
    pub(crate) loop_flows: Option<&'a str>,
    pub(crate) pr: Option<u64>,
    pub(crate) liveness_paths: Option<&'a [String]>,
    pub(crate) target_branch: Option<&'a atr::target_branch::Target>,
}

pub(crate) enum PostErr {
    /// Could not connect (service not running / wrong listen).
    Unreachable(anyhow::Error),
    /// The service answered with an error (auth, unknown task, running task…).
    Refused(anyhow::Error),
}

fn encode_path_seg(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn post_json(
    url: &str,
    auth: Option<&str>,
    idempotency_key: Option<&str>,
    payload: serde_json::Value,
) -> std::result::Result<ureq::Response, Box<ureq::Error>> {
    let agent = atr::util::ureq_agent(Duration::from_secs(15));
    let mut req = agent.post(url);
    if let Some(a) = auth {
        req = req.set("Authorization", a);
    }
    if let Some(k) = idempotency_key {
        req = req.set("Idempotency-Key", k);
    }
    req.send_json(payload).map_err(Box::new)
}

/// A new key for one `atr add` create. The server already takes
/// `Idempotency-Key` on `POST /tasks`; sending one means a repeated create
/// of this same request is one task.
fn fresh_idempotency_key() -> String {
    let mut bytes = [0u8; 16];
    let rng = ring::rand::SystemRandom::new();
    if ring::rand::SecureRandom::fill(&rng, &mut bytes).is_err() {
        bytes = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos().to_le_bytes())
            .unwrap_or([0u8; 16]);
    }
    let mut s = String::from("cli-");
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn extract_error_field(resp: ureq::Response) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(&atr::util::read_text(resp))
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
}

pub(crate) fn http_submit(r: HttpSubmitReq<'_>) -> Result<u16> {
    let url = format!(
        "http://{}/tasks/{}/messages",
        r.listen,
        encode_path_seg(r.key)
    );
    let mut payload = serde_json::json!({
            "body": r.body,
            "source": r.source,
            "repo": r.repo,
            "issue": r.issue,
            "shadow": r.shadow,
            "tests_ok": r.tests_ok,
            "interrupt": r.interrupt,
            "check_only": r.check_only,
            "labels": r.labels.join(","),
            "run_timeout": r.run_timeout,
            "stall_resumes": r.stall_resumes,
            "overflow_on_cap": r.overflow_on_cap,
            "liveness_paths": r.liveness_paths,
    });
    put_kill_switch(&mut payload, &r.kill_switch);
    let resp = post_json(&url, r.auth, None, payload)?;
    Ok(resp.status())
}

/// The per-task kill-switch keys (#665), only the ones that are set.
fn put_kill_switch(payload: &mut serde_json::Value, limits: &atr::kill_switch::Limits) {
    if let (Some(obj), Ok(serde_json::Value::Object(set))) =
        (payload.as_object_mut(), serde_json::to_value(limits))
    {
        obj.extend(set);
    }
}

pub(crate) fn http_create(r: HttpCreateReq<'_>) -> Result<u16> {
    let url = format!("http://{}/tasks", r.listen);
    let mut payload = serde_json::json!({
        "key": r.key,
        "body": r.body,
        "title": r.title,
        "source": "cli",
    });
    if let Some(w) = r.workspace {
        payload["workspace"] = serde_json::Value::String(w.into());
    }
    if let Some(o) = r.output {
        payload["output"] = serde_json::Value::String(o.into());
    }
    if r.as_dir {
        if let Some(d) = r.repo {
            payload["dir"] = serde_json::Value::String(d.into());
        }
    } else if let Some(repo) = r.repo {
        payload["repo"] = serde_json::Value::String(repo.into());
    }
    if let Some(p) = r.provider {
        payload["provider"] = serde_json::Value::String(p.into());
    }
    if let Some(m) = r.model {
        payload["model"] = serde_json::Value::String(m.into());
    }
    if !r.needs.is_empty() {
        payload["needs"] = serde_json::json!(r.needs);
    }
    if !r.after.is_empty() {
        payload["after"] = serde_json::json!(r.after);
    }
    if r.check_only {
        payload["check_only"] = serde_json::Value::Bool(true);
    }
    if !r.labels.is_empty() {
        payload["labels"] = serde_json::json!(r.labels.join(","));
    }
    if let Some(d) = r.run_timeout.map(str::trim).filter(|s| !s.is_empty()) {
        payload["run_timeout"] = serde_json::Value::String(d.into());
    }
    if let Some(n) = r.stall_resumes {
        payload["stall_resumes"] = serde_json::json!(n);
    }
    if let Some(v) = r.overflow_on_cap {
        payload["overflow_on_cap"] = serde_json::Value::Bool(v);
    }
    put_kill_switch(&mut payload, &r.kill_switch);
    if let Some(flows) = r.loop_flows {
        payload["loop_flows"] = serde_json::Value::String(flows.into());
    }
    if let Some(n) = r.pr {
        payload["pr"] = serde_json::json!(n);
    }
    if let Some(paths) = r.liveness_paths {
        payload["liveness_paths"] = serde_json::json!(paths);
    }
    if let Some(t) = r.target_branch {
        payload["branch"] = serde_json::Value::String(t.branch.clone());
        if !t.base.is_empty() {
            payload["base"] = serde_json::Value::String(t.base.clone());
        }
    }
    if let Some(spec) = r.output_spec {
        if r.output == Some("webhook") {
            payload["webhook"] = serde_json::Value::String(spec.into());
        } else if r.output == Some("patch") {
            payload["patch"] = serde_json::Value::String(spec.into());
        } else if r.output == Some("triage") {
            payload["triage"] = serde_json::Value::String(spec.into());
        }
    }
    let idem = fresh_idempotency_key();
    let resp = post_json(&url, r.auth, Some(&idem), payload)?;
    Ok(resp.status())
}

/// POST `{}` to a write route on the running `atr serve`, with the MCP bearer token.
pub(crate) fn http_post_json(
    cfg: &atr::config::Config,
    route: &str,
) -> Result<serde_json::Value, PostErr> {
    let url = format!("http://{}/{route}", cfg.listen);
    let auth = atr::mcp::auth_header(&cfg.mcp);
    match post_json(&url, auth.as_deref(), None, serde_json::json!({})) {
        Ok(resp) => Ok(atr::util::read_json(resp).unwrap_or(serde_json::Value::Null)),
        Err(err) => match *err {
            ureq::Error::Status(code, resp) => {
                let msg = extract_error_field(resp).unwrap_or_else(|| format!("HTTP {code}"));
                Err(PostErr::Refused(anyhow::anyhow!("{msg}")))
            }
            other => Err(PostErr::Unreachable(anyhow::anyhow!("{other}"))),
        },
    }
}

pub(crate) fn http_cancel(listen: &str, auth: Option<&str>, key: &str, force: bool) -> Result<()> {
    let url = format!("http://{listen}/tasks/{}/cancel", encode_path_seg(key));
    match post_json(&url, auth, None, serde_json::json!({ "force": force })) {
        Ok(_) => Ok(()),
        Err(err) => match *err {
            ureq::Error::Status(_, resp) => {
                let msg = extract_error_field(resp).unwrap_or_else(|| "cancel failed".to_string());
                bail!("{msg}");
            }
            other => Err(anyhow::anyhow!("{other}")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_create_sends_an_idempotency_key() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let serve = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                match sock.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                let end = pos + 4;
                                header_end = Some(end);
                                let headers = String::from_utf8_lossy(&buf[..end]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buf.len() >= end + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = sock.write_all(
                b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            let _ = sock.flush();
            let _ = sock.shutdown(std::net::Shutdown::Write);
            while matches!(sock.read(&mut tmp), Ok(n) if n > 0) {}
            String::from_utf8_lossy(&buf).to_string()
        });
        let status = http_create(HttpCreateReq {
            listen: &addr.to_string(),
            auth: None,
            key: "task-one",
            body: "do the thing",
            repo: None,
            workspace: Some("none"),
            output: Some("reply"),
            output_spec: None,
            title: "One",
            provider: None,
            model: None,
            as_dir: false,
            needs: &[],
            after: &[],
            check_only: false,
            labels: &[],
            run_timeout: None,
            stall_resumes: None,
            overflow_on_cap: None,
            kill_switch: Default::default(),
            loop_flows: None,
            pr: None,
            liveness_paths: None,
            target_branch: None,
        })
        .unwrap();
        assert_eq!(status, 202);
        let raw = serve.join().unwrap();
        let low = raw.to_ascii_lowercase();
        assert!(low.contains("idempotency-key: cli-"), "{raw}");
    }
}

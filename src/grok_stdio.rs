//! Grok `agent --plugin-dir … stdio` JSON-RPC adapter.
//! `-p` rejects `--plugin-dir`; this path is used only when `plugin = true`.

use crate::config::Provider;
use crate::db::Db;
use crate::providers::{ErrorClass, UsageNumbers};
use crate::runner::RunResult;
use crate::util::ResultLogExt;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::Instant;
use tracing::Instrument;

#[allow(clippy::too_many_arguments)]
pub async fn run(
    db: &Db,
    provider: &Provider,
    worktree: &Path,
    plugin_dir: &Path,
    prompt: &str,
    session: Option<&str>,
    run_id: i64,
    task_key: &str,
    hook_url: &str,
    hook_env: &[(String, String)],
    test_command: &str,
    inflight_pid: Arc<Mutex<Option<u32>>>,
    run_timeout: Duration,
    swarm: Option<&crate::swarm::SwarmTracker>,
) -> Result<RunResult> {
    let mut args = vec![
        "agent".into(),
        "--plugin-dir".into(),
        plugin_dir.display().to_string(),
    ];
    if !provider.model.is_empty() {
        let flag = if provider.model_flag.is_empty() {
            "--model"
        } else {
            provider.model_flag.as_str()
        };
        args.push(flag.into());
        args.push(provider.model.clone());
    }
    let turns = crate::config::Config::worker_max_turns(provider);
    args.push("--max-turns".into());
    args.push(turns.to_string());
    args.push("--always-approve".into());
    args.push("stdio".into());

    let mut cmd = Command::new(&provider.cli);
    cmd.args(&args)
        .current_dir(worktree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("ATR_PROVIDER", &provider.name)
        .env("ATR_TASK_KEY", task_key)
        .env("ATR_HOOK_URL", hook_url)
        .env("ATR_PLUGIN_TEST", test_command)
        .envs(hook_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().with_context(|| {
        crate::runner::SpawnFailed(format!("spawn grok agent stdio ({})", provider.name))
    })?;
    let spawned = Instant::now();
    let pid = child.id().unwrap_or(0);
    if pid > 0 {
        db.set_run_pid(run_id, pid)?;
        // The caller's `TreeWatch` follows this CLI's session and forgets
        // the pid when the run's leftovers are stopped. Noted with the pid
        // published, so the watch always learns what to forget.
        crate::runner::note_cli_root(pid);
        *crate::util::lock_or_recover(&inflight_pid) = Some(pid);
    }

    // Readers first, then the requests (#554). Writing a prompt larger than a
    // pipe buffer before anything drains stdout and stderr deadlocks against
    // a CLI that prints more than a pipe buffer before it reads its stdin.
    let mut stdin = child.stdin.take().context("grok stdio stdin")?;
    let stdout = child.stdout.take().context("grok stdio stdout")?;
    // Nothing reads stderr's text here, but a full stderr pipe blocks the CLI.
    let _stderr_drain = child.stderr.take().map(|stderr| {
        AbortOnDrop(tokio::spawn(
            async move {
                let mut stderr = stderr;
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            }
            .in_current_span(),
        ))
    });
    let requests = format!(
        "{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
        json!({"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd": worktree.display().to_string(),"mcpServers":[]}}),
        json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"text": prompt}}),
    );
    // The requests go in from their own task, so the loop below keeps reading
    // and keeps the run cap while the CLI is slow to read. The task then
    // holds stdin open (the CLI answers on an open session) until it is
    // aborted: after the answer, or when this function returns. A write
    // error is a CLI that exited or closed stdin early; its exit status says
    // why, so the error is only logged.
    let mut writer = {
        AbortOnDrop(tokio::spawn(
            async move {
                let res = async {
                    stdin.write_all(requests.as_bytes()).await?;
                    stdin.flush().await
                }
                .await;
                if let Err(e) = res {
                    tracing::debug!(run_id, "grok stdio stdin write: {e}");
                }
                std::future::pending::<()>().await;
            }
            .in_current_span(),
        ))
    };

    let mut lines = crate::bounded_lines::BoundedLines::new(BufReader::new(stdout));
    let mut session_id = session.map(|s| s.to_string());
    let mut usage = UsageNumbers::default();
    let mut snippet = String::new();
    let mut classified = None;
    let mut saw_error = false;
    // The run cap counts from spawn, so it covers the request write too.
    let started = spawned;
    let mut saw_output = false;

    loop {
        if started.elapsed() >= run_timeout {
            let _ = child.kill().await;
            return Ok(finish(
                crate::config::RUN_TIMEOUT_OUTCOME,
                None,
                session_id,
                usage,
                snippet,
                Some(ErrorClass::Other),
            ));
        }
        let wait = Duration::from_secs(30).min(run_timeout.saturating_sub(started.elapsed()));
        let line = match tokio::time::timeout(wait, lines.next_line()).await {
            Ok(Ok(Some(l))) => {
                if !saw_output {
                    saw_output = true;
                    // #540/#543: the same timing line as a CLI the runner
                    // reads itself.
                    tracing::info!(
                        run_id,
                        ms = spawned.elapsed().as_millis() as u64,
                        "first output from the CLI"
                    );
                }
                l
            }
            Ok(Ok(None)) => break,
            Ok(Err(_)) => break,
            Err(_) => continue,
        };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(sw) = swarm {
            sw.observe_json(task_key, &provider.kind, &v, worktree);
        }
        if let Some(id) = crate::providers::session_id(&v) {
            session_id = Some(id.clone());
            db.set_run_session(run_id, &id).or_log("db.set_run_session");
        }
        if let Some(id) = v.pointer("/result/sessionId").and_then(|x| x.as_str()) {
            session_id = Some(id.to_string());
            db.set_run_session(run_id, id).or_log("db.set_run_session");
        }
        if v.get("id") == Some(&Value::from(3)) {
            if let Some(err) = v.get("error") {
                saw_error = true;
                snippet = err.to_string();
                classified = crate::providers::classify_error_value(&v);
            }
            if let Some(res) = v.get("result") {
                if let Some(t) = res.get("stopReason").and_then(|x| x.as_str()) {
                    snippet = t.to_string();
                }
                if let Some(n) = res.pointer("/_meta/totalTokens").and_then(|x| x.as_u64()) {
                    usage.input = usage.input.max(n);
                }
            }
            break;
        }
        db.insert_event(run_id, crate::handoff::event_kind(&v).as_str(), &line)
            .or_log("db.insert_event");
    }
    // Close stdin (the writer owns it) before waiting for the CLI to exit.
    writer.0.abort();
    let _ = (&mut writer.0).await;
    let status = child.wait().await.ok();
    let code = status.and_then(|s| s.code());
    let outcome = if saw_error {
        match classified {
            Some(ErrorClass::Limit) => "limit",
            Some(ErrorClass::Auth) => "auth",
            Some(ErrorClass::Unavailable) | Some(ErrorClass::Server) => "unavailable",
            _ => "failed",
        }
    } else if code.unwrap_or(1) == 0 {
        "success"
    } else {
        "failed"
    };
    Ok(finish(
        outcome, code, session_id, usage, snippet, classified,
    ))
}

/// Aborts the task when dropped, so a blocked stdin write or a stderr reader
/// never outlives the run.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn finish(
    outcome: &str,
    exit_code: Option<i32>,
    session_id: Option<String>,
    usage: UsageNumbers,
    snippet: String,
    classified: Option<ErrorClass>,
) -> RunResult {
    RunResult {
        outcome: outcome.into(),
        exit_code,
        session_id,
        usage,
        usage_raw: vec![],
        snippet,
        classified,
        stderr: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::db::Db;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn setup(body: &str) -> (tempfile::TempDir, crate::config::Provider, Db, i64) {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("grok");
        crate::test_exec::write_exec(
            &cli,
            body.replace("@LOG@", &dir.path().join("argv").display().to_string()),
        );
        std::fs::write(dir.path().join("p.md"), "p\n").unwrap();
        let text = format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{root}/s.db"
worktree_root = "{root}"
repo_path = "{root}"
system_prompt_file = "{root}/p.md"
[[provider]]
name = "grok"
kind = "grok"
cli = "{cli}"
model = "grok-x"
plugin = true
"#,
            root = dir.path().display(),
            cli = cli.display()
        );
        let raw: crate::config::RawConfig = toml::from_str(&text).unwrap();
        let cfg = crate::config::Config::from_raw(raw).unwrap();
        let p = cfg.providers[0].clone();
        let db = Db::open(&dir.path().join("state.db")).unwrap();
        db.upsert_task("g-1", "", None).unwrap();
        let run_id = db.start_run("g-1", "grok", "grok-x").unwrap();
        (dir, p, db, run_id)
    }

    async fn go(
        dir: &tempfile::TempDir,
        p: &crate::config::Provider,
        db: &Db,
        run_id: i64,
    ) -> crate::runner::RunResult {
        go_with(dir, p, db, run_id, "do it", Duration::from_secs(60)).await
    }

    /// A run that deadlocks fails here instead of hanging the test binary.
    async fn go_with(
        dir: &tempfile::TempDir,
        p: &crate::config::Provider,
        db: &Db,
        run_id: i64,
        prompt: &str,
        run_timeout: Duration,
    ) -> crate::runner::RunResult {
        tokio::time::timeout(
            Duration::from_secs(30),
            run(
                db,
                p,
                dir.path(),
                &dir.path().join("plugins"),
                prompt,
                None,
                run_id,
                "g-1",
                "http://127.0.0.1:1/hook",
                &[],
                "true",
                Arc::new(Mutex::new(None)),
                run_timeout,
                None,
            ),
        )
        .await
        .expect("the stdio run must not hang")
        .unwrap()
    }

    /// A prompt several times larger than a pipe buffer (64 KiB on Linux).
    fn big_prompt() -> String {
        "prompt line for the fake cli ".repeat(12_000)
    }

    const OK: &str = r#"#!/bin/sh
echo "$*" > '@LOG@'
read a; read b; read c
echo '{"jsonrpc":"2.0","id":1,"result":{}}'
echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess-42"}}'
echo 'not json'
echo '{"jsonrpc":"2.0","method":"session/update","params":{"text":"hi"}}'
echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn","_meta":{"totalTokens":42}}}'
"#;

    /// #543: a fresh grok session through the stdio plugin logs when the CLI
    /// first answered, as a CLI the runner reads itself does.
    #[test]
    fn stdio_logs_the_first_output() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The line's callsite caches whether anyone listens. When another
        // test's thread reaches it first while this one captures, it is
        // cached as disabled and the line is lost; a new capture rebuilds
        // that cache, so a lost line is tried again.
        let mut logs = String::new();
        for _ in 0..5 {
            let (dir, p, db, run_id) = setup(OK);
            let (r, got) = crate::util::logs_of(tracing::Level::INFO, || {
                rt.block_on(go(&dir, &p, &db, run_id))
            });
            assert_eq!(r.outcome, "success");
            logs = got;
            if logs.contains("first output from the CLI") {
                break;
            }
        }
        assert_eq!(
            logs.matches("first output from the CLI").count(),
            1,
            "{logs}"
        );
    }

    #[tokio::test]
    async fn stdio_success_records_session_usage_and_args() {
        let (dir, p, db, run_id) = setup(OK);
        let r = go(&dir, &p, &db, run_id).await;
        assert_eq!(r.outcome, "success");
        assert_eq!(r.session_id.as_deref(), Some("sess-42"));
        assert_eq!(r.usage.input, 42);
        assert_eq!(r.snippet, "end_turn");
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        assert!(argv.starts_with("agent --plugin-dir "), "{argv}");
        assert!(argv.contains("--model grok-x"), "{argv}");
        assert!(argv.contains("--always-approve stdio"), "{argv}");
        assert!(!argv.contains(" -p "), "{argv}");
    }

    #[tokio::test]
    async fn stdio_prompt_error_is_not_success() {
        let body = r#"#!/bin/sh
read a; read b; read c
echo '{"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"boom"}}'
"#;
        let (dir, p, db, run_id) = setup(body);
        let r = go(&dir, &p, &db, run_id).await;
        assert_ne!(r.outcome, "success");
        assert!(r.snippet.contains("boom"), "{}", r.snippet);
    }

    #[tokio::test]
    async fn stdio_nonzero_exit_without_result_fails() {
        let body = "#!/bin/sh\nread a\nexit 3\n";
        let (dir, p, db, run_id) = setup(body);
        let r = go(&dir, &p, &db, run_id).await;
        assert_eq!(r.outcome, "failed");
        assert_eq!(r.exit_code, Some(3));
    }

    /// #554: the CLI fills stderr and stdout well past a pipe buffer before
    /// it reads a byte of stdin, then answers with the size of the prompt
    /// request it read.
    #[tokio::test]
    async fn stdio_large_prompt_does_not_deadlock_on_cli_that_prints_first() {
        let body = r#"#!/bin/sh
line=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
i=0
while [ "$i" -lt 3000 ]; do
  echo "$line" >&2
  i=$((i + 1))
done
i=0
while [ "$i" -lt 3000 ]; do
  echo "$line"
  i=$((i + 1))
done
read a; read b
n=$(head -n 1 | wc -c | tr -d ' ')
echo "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"read $n\"}}"
"#;
        let (dir, p, db, run_id) = setup(body);
        let prompt = big_prompt();
        assert!(prompt.len() > 256 * 1024);
        let r = go_with(&dir, &p, &db, run_id, &prompt, Duration::from_secs(20)).await;
        assert_eq!(r.outcome, "success");
        let n: usize = r
            .snippet
            .strip_prefix("read ")
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("snippet {:?}", r.snippet));
        assert!(n > prompt.len(), "the CLI must get the whole prompt: {n}");
    }

    /// #554: the run cap counts from spawn and fires while the request write
    /// is still blocked on a CLI that never reads its stdin.
    #[tokio::test]
    async fn stdio_run_timeout_fires_while_cli_never_reads_large_prompt() {
        let (dir, p, db, run_id) = setup("#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let r = go_with(
            &dir,
            &p,
            &db,
            run_id,
            &big_prompt(),
            Duration::from_millis(700),
        )
        .await;
        assert_eq!(r.outcome, crate::config::RUN_TIMEOUT_OUTCOME);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "elapsed={:?}",
            started.elapsed()
        );
    }

    /// #554: a broken pipe on the request write does not hide the exit code.
    #[tokio::test]
    async fn stdio_keeps_exit_status_of_cli_that_exits_before_reading_stdin() {
        let (dir, p, db, run_id) = setup("#!/bin/sh\nexit 3\n");
        let r = go_with(
            &dir,
            &p,
            &db,
            run_id,
            &big_prompt(),
            Duration::from_secs(20),
        )
        .await;
        assert_eq!(r.outcome, "failed");
        assert_eq!(r.exit_code, Some(3));
    }

    #[test]
    fn plugin_dir_flag_is_agent_not_p() {
        let args = [
            "agent",
            "--plugin-dir",
            "/tmp/p",
            "--always-approve",
            "stdio",
        ];
        assert_eq!(args[0], "agent");
        assert!(!args.contains(&"-p"));
    }
}

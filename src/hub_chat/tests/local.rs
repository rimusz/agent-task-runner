//! #549: `[hub] assistant_worker = "local"`: the hub service runs the chat
//! assistant itself (Telegram and Slack), with its own providers, while task
//! commands, listings and `/watch` still go to worker `m1` over real HTTP.
//! Also the one retry of `POST /worker/chat` on a connection reset.

use super::layouts::texts;
use super::*;

const ASSISTANT: &str = "[telegram.assistant]\nenabled = true\nprovider = \"claude\"\n\
                         [telegram.watch]\nenabled = true\n";

/// A mesh whose hub runs the assistant itself, on its `claude`.
fn local_mesh() -> Mesh {
    let m = mesh_with(ASSISTANT);
    {
        let mut cfg = m.hub.config.write().unwrap();
        cfg.hub.assistant_worker = "local".into();
        cfg.telegram.assistant.enabled = true;
        cfg.telegram.assistant.provider = "claude".into();
    }
    m
}

fn on_worker(outs: &[Outgoing]) -> bool {
    let t = texts(outs);
    t.contains("on worker") || t.contains("runs on worker")
}

#[test]
fn the_setting_and_its_other_name() {
    let m = local_mesh();
    assert!(crate::hub_chat::assistant::runs_here(&m.hub));
    m.hub.config.write().unwrap().hub.assistant_worker = " Hub ".into();
    assert!(crate::hub_chat::assistant::runs_here(&m.hub));
    // Not on a worker, and not on the hub without the setting.
    assert!(!crate::hub_chat::assistant::runs_here(&m.worker));
    for other in ["", "m1", "hub-host"] {
        m.hub.config.write().unwrap().hub.assistant_worker = other.into();
        assert!(!crate::hub_chat::assistant::runs_here(&m.hub), "{other:?}");
    }
    // A [[worker]] with that name keeps the older meaning.
    let mut cfg = m.hub.config.read().unwrap().clone();
    cfg.hub.assistant_worker = "local".into();
    assert!(crate::hub_chat::assistant::local_mode(&cfg));
    cfg.workers[0].name = "local".into();
    assert!(!crate::hub_chat::assistant::local_mode(&cfg));
    // `/watch` still goes to the workers.
    m.hub.config.write().unwrap().hub.assistant_worker = "local".into();
    assert!(crate::hub_chat::assistant::answers_here(&m.hub, "hello"));
    assert!(crate::hub_chat::assistant::answers_here(&m.hub, "/new"));
    assert!(!crate::hub_chat::assistant::answers_here(
        &m.hub,
        "/watch on"
    ));
}

#[test]
fn telegram_chat_runs_on_the_hub_and_never_on_a_worker() {
    let m = local_mesh();
    let outs = say(&m.hub, &tg_msg("hello there"));
    assert!(
        outs[0].text.starts_with(crate::telegram::INTERIM_PREFIX),
        "{outs:?}"
    );
    assert!(!on_worker(&outs), "{outs:?}");
    // The turn is queued on the hub, in the hub's own workspace.
    let t = m
        .hub
        .db
        .get_task("tg42")
        .unwrap()
        .expect("queued on the hub");
    let ws = m.hub.config.read().unwrap().worktree_root.join("_src");
    assert!(
        std::path::Path::new(t.repo.as_deref().unwrap_or("")).starts_with(&ws),
        "{:?} not under {}",
        t.repo,
        ws.display()
    );
    assert!(m.worker.db.get_task("tg42").unwrap().is_none());
    // The assistant's commands are answered here too.
    let outs = say(&m.hub, &tg_msg("/new"));
    assert!(!on_worker(&outs), "{outs:?}");
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
}

#[test]
fn slack_chat_runs_on_the_hub_and_never_on_a_worker() {
    let m = local_mesh();
    m.hub.config.write().unwrap().slack.enabled = true;
    let outs =
        crate::telegram::handle_slack_message(&m.hub, "D123", None, "U1", "hi from slack").unwrap();
    assert!(!outs.is_empty());
    assert!(!on_worker(&outs), "{outs:?}");
    let t = m
        .hub
        .db
        .get_task("sl_D123")
        .unwrap()
        .expect("queued on the hub");
    assert_eq!(t.source_kind, "slack");
    assert!(m.worker.db.get_task("sl_D123").unwrap().is_none());
}

#[test]
fn hub_commands_task_commands_and_watch_still_work() {
    let m = local_mesh();
    report_once(&m);
    let no_tasks = "runs no tasks";
    // The hub's own commands.
    for cmd in ["/status", "/hosts"] {
        let outs = say(&m.hub, &tg_msg(cmd));
        assert!(!outs.is_empty(), "{cmd}");
        assert!(!texts(&outs).contains(no_tasks), "{cmd}: {outs:?}");
    }
    // A task command goes to m1: its Confirm card, kept on the hub for m1.
    let outs = say(&m.hub, &tg_msg("/code app fix the build"));
    let kept: Vec<String> = buttons(&outs[0]);
    assert!(
        !kept.is_empty() && kept.iter().all(|d| d.starts_with(CB_PREFIX)),
        "{outs:?}"
    );
    assert_eq!(kept_callback(&m.hub.db, &kept[0]).unwrap().0, "m1");
    // `/watch` is about the workers' tasks: each worker answers.
    let out = say(&m.hub, &tg_msg("/watch on")).remove(0).text;
    assert!(out.contains("worker m1"), "{out}");
    assert!(m.hub.db.meta_get("watch.target").unwrap().is_none());
}

#[test]
fn a_task_command_the_assistant_proposes_goes_to_the_worker() {
    let m = local_mesh();
    report_once(&m);
    say(&m.hub, &tg_msg("please fix the build in app"));
    let run = m.hub.db.start_run("tg42", "claude", "opus").unwrap();
    m.hub
        .db
        .insert_event(
            run,
            "assistant",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"MARK-LOCAL on it.\nATR: /code app fix the build"}]}}"#,
        )
        .unwrap();
    m.hub.db.finish_run(run, "success", Some(0)).unwrap();
    let outs = crate::telegram::assistant_reply(&m.hub, "tg42", run, "success");
    assert!(outs[0].text.contains("MARK-LOCAL"), "{outs:?}");
    // m1's Confirm card for the `/code`, kept on the hub for m1: nothing is
    // queued on the hub, where no task runs.
    let card = outs
        .iter()
        .find(|o| !buttons(o).is_empty())
        .unwrap_or_else(|| panic!("a Confirm card: {outs:?}"));
    let kept = buttons(card);
    assert!(kept.iter().all(|d| d.starts_with(CB_PREFIX)), "{kept:?}");
    assert_eq!(kept_callback(&m.hub.db, &kept[0]).unwrap().0, "m1");
}

#[test]
fn providers_on_a_local_hub_says_the_hubs_own_chat_order() {
    let m = local_mesh();
    m.hub.config.write().unwrap().telegram.assistant.provider = String::new();
    m.hub.config.write().unwrap().telegram.assistant.providers = vec!["claude".into()];
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(outs[0].text, "Chat (hub service): claude", "{outs:#?}");
    // The hub's own list comes first, then each worker's.
    let all = texts(&outs);
    let hub_at = all
        .find("hub service</b>")
        .or_else(|| all.find("[hub service]"));
    let m1_at = all
        .find("worker m1</b>")
        .or_else(|| all.find("[worker m1]"));
    assert!(
        hub_at.is_some() && m1_at.is_some() && hub_at < m1_at,
        "{outs:#?}"
    );
    // Forwarded again: the order of the worker that runs it.
    m.hub.config.write().unwrap().hub.assistant_worker = "m1".into();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert!(outs[0].text.starts_with("Chat (worker m1): "), "{outs:#?}");
    assert!(!texts(&outs).contains("hub service</b>"), "{outs:#?}");
}

#[test]
fn the_hub_dispatches_its_assistant_turns_and_nothing_else() {
    let m = local_mesh();
    // A CLI that is there (the mesh's `/bin/true` is not on every host).
    let cli = m._dirs.0.path().join("claude.sh");
    std::fs::write(&cli, "#!/bin/sh\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    m.hub.config.write().unwrap().providers[0].cli = cli;
    say(&m.hub, &tg_msg("hello"));
    m.hub.db.upsert_task("app-1", "/repo", None).unwrap();
    m.hub.db.enqueue_message("app-1", "do it", "test").unwrap();
    m.hub.db.set_status("app-1", "queued").unwrap();
    let status = |k: &str| m.hub.db.get_task(k).unwrap().unwrap().status;
    assert_eq!(status("tg42"), "queued");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Forwarded mode: the hub service starts nothing.
    m.hub.config.write().unwrap().hub.assistant_worker = "m1".into();
    rt.block_on(crate::scheduler::dispatch_available(&m.hub))
        .unwrap();
    assert_eq!(status("tg42"), "queued");
    assert_eq!(status("app-1"), "queued");
    // Local: the assistant's turn starts; the task stays where it is.
    m.hub.config.write().unwrap().hub.assistant_worker = "local".into();
    rt.block_on(crate::scheduler::dispatch_available(&m.hub))
        .unwrap();
    assert_ne!(status("tg42"), "queued");
    assert_eq!(status("app-1"), "queued");
    assert!(m.hub.db.list_runs(Some("app-1")).unwrap().is_empty());
}

/// A fake worker whose first connection is reset after the request
/// arrived; the next one answers. The count of connections it took.
fn resetting_worker() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s = seen.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { return };
            let n = s.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // Read the whole request (headers and body).
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(k) = c.read(&mut buf) {
                if k == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..k]);
                let text = String::from_utf8_lossy(&got);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        break;
                    }
                }
            }
            if n == 0 {
                // RST instead of FIN: linger on, zero seconds.
                use std::os::fd::AsRawFd;
                let lg = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                unsafe {
                    libc::setsockopt(
                        c.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        &lg as *const libc::linger as *const libc::c_void,
                        std::mem::size_of::<libc::linger>() as libc::socklen_t,
                    );
                }
                drop(c);
                continue;
            }
            let body = r#"{"ok":true,"outgoing":[{"text":"MARK-RETRIED"}]}"#;
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (format!("http://{addr}"), seen)
}

#[test]
fn a_forwarded_request_is_sent_once_more_after_a_connection_reset() {
    let m = mesh();
    let (url, seen) = resetting_worker();
    let mut w = m.hub.config.read().unwrap().workers[0].clone();
    w.status_url = format!("{url}/status");
    let req = request(Kind::Chat, 42, "hello");
    let outs = send(&m.hub, &w, &req).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outs[0].text, "MARK-RETRIED");
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn a_reset_on_the_retry_too_is_reported_and_not_tried_a_third_time() {
    use std::io::Read;
    let m = mesh();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s = seen.clone();
    std::thread::spawn(move || {
        for conn in l.incoming() {
            let Ok(mut c) = conn else { return };
            s.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 256];
            let _ = c.read(&mut buf);
            use std::os::fd::AsRawFd;
            let lg = libc::linger {
                l_onoff: 1,
                l_linger: 0,
            };
            unsafe {
                libc::setsockopt(
                    c.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_LINGER,
                    &lg as *const libc::linger as *const libc::c_void,
                    std::mem::size_of::<libc::linger>() as libc::socklen_t,
                );
            }
        }
    });
    let mut w = m.hub.config.read().unwrap().workers[0].clone();
    w.status_url = format!("http://{addr}/status");
    let req = request(Kind::Chat, 42, "hello");
    let why = send(&m.hub, &w, &req).unwrap_err();
    assert!(why.contains("worker m1"), "{why}");
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
    // A task command is never sent twice: a reset after the worker read it
    // could queue it twice.
    let req = request(Kind::Message, 42, "/code app fix it");
    assert!(send(&m.hub, &w, &req).is_err());
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
}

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
        let mut cfg = m.hub.config.write();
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
    assert!(crate::hub_chat::assistant::runs_here(
        &m.hub.config,
        &m.hub.serve
    ));
    m.hub.config.write().hub.assistant_worker = " Hub ".into();
    assert!(crate::hub_chat::assistant::runs_here(
        &m.hub.config,
        &m.hub.serve
    ));
    // Not on a worker, and not on the hub without the setting.
    assert!(!crate::hub_chat::assistant::runs_here(
        &m.worker.config,
        &m.worker.serve
    ));
    for other in ["", "m1", "hub-host"] {
        m.hub.config.write().hub.assistant_worker = other.into();
        assert!(
            !crate::hub_chat::assistant::runs_here(&m.hub.config, &m.hub.serve),
            "{other:?}"
        );
    }
    // A [[worker]] with that name keeps the older meaning.
    let mut cfg = m.hub.config.snapshot();
    cfg.hub.assistant_worker = "local".into();
    assert!(crate::hub_chat::assistant::local_mode(&cfg));
    cfg.workers[0].name = "local".into();
    assert!(!crate::hub_chat::assistant::local_mode(&cfg));
    // `/watch` still goes to the workers.
    m.hub.config.write().hub.assistant_worker = "local".into();
    assert!(crate::hub_chat::assistant::answers_here(
        &m.hub.config,
        &m.hub.serve,
        "hello"
    ));
    assert!(crate::hub_chat::assistant::answers_here(
        &m.hub.config,
        &m.hub.serve,
        "/new"
    ));
    assert!(!crate::hub_chat::assistant::answers_here(
        &m.hub.config,
        &m.hub.serve,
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
    let ws = m.hub.config.read().worktree_root.join("_src");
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
    m.hub.config.write().slack.enabled = true;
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
    m.hub.config.write().telegram.assistant.provider = String::new();
    m.hub.config.write().telegram.assistant.providers = vec!["claude".into()];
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
    // No worker to ask: the hub's own answer, with no "no [[worker]]" line.
    m.hub.config.write().workers[0].enabled = false;
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(outs[0].text, "Chat (hub service): claude", "{outs:#?}");
    assert!(!texts(&outs).contains("has no [[worker]]"), "{outs:#?}");
    m.hub.config.write().workers[0].enabled = true;
    // Forwarded again: the order of the worker that runs it.
    m.hub.config.write().hub.assistant_worker = "m1".into();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert!(outs[0].text.starts_with("Chat (worker m1): "), "{outs:#?}");
    assert!(!texts(&outs).contains("hub service</b>"), "{outs:#?}");
}

#[test]
fn the_hub_dispatches_its_assistant_turns_and_nothing_else() {
    let m = local_mesh();
    // A CLI that is there (the mesh's `/bin/true` is not on every host).
    let cli = m._dirs.0.path().join("claude.sh");
    crate::test_exec::write_exec(&cli, "#!/bin/sh\nexit 0\n");
    m.hub.config.write().providers[0].cli = cli;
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
    m.hub.config.write().hub.assistant_worker = "m1".into();
    rt.block_on(crate::scheduler::dispatch_available(&m.hub))
        .unwrap();
    assert_eq!(status("tg42"), "queued");
    assert_eq!(status("app-1"), "queued");
    // Local: the assistant's turn starts; the task stays where it is.
    m.hub.config.write().hub.assistant_worker = "local".into();
    rt.block_on(crate::scheduler::dispatch_available(&m.hub))
        .unwrap();
    assert_ne!(status("tg42"), "queued");
    assert_eq!(status("app-1"), "queued");
    assert!(m.hub.db.list_runs(Some("app-1")).unwrap().is_empty());
}

/// A fake worker that resets its first `resets` connections after the whole
/// request arrived; the next one answers. The count of connections it took.
fn resetting_worker(resets: usize) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    dropping_worker(resets, true)
}

/// [`resetting_worker`]; `rst` false: the connection is closed with no
/// answer (a FIN, as a kept connection the worker closed).
fn dropping_worker(resets: usize, rst: bool) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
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
            if n < resets && !rst {
                drop(c);
                continue;
            }
            if n < resets {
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
    let (url, seen) = resetting_worker(1);
    let mut w = m.hub.config.read().workers[0].clone();
    w.status_url = format!("{url}/status");
    let req = request(Kind::Chat, 42, "hello");
    let outs = send(&m.hub.config, &w, &req).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outs[0].text, "MARK-RETRIED");
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// On macOS a reset can come back as EINVAL from the read timeout ureq sets
/// before each read: that is a reset there too, and only there.
#[test]
fn einval_from_a_reset_socket_is_a_reset_on_macos_and_the_bsds() {
    let transport = |e: std::io::Error| match ureq::Error::from(e) {
        ureq::Error::Transport(t) => t,
        other => panic!("{other}"),
    };
    let einval = transport(std::io::Error::from_raw_os_error(libc::EINVAL));
    let bsd = cfg!(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ));
    assert_eq!(connection_reset(&einval), bsd);
    let reset = transport(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
    assert!(connection_reset(&reset));
    let other = transport(std::io::Error::from(std::io::ErrorKind::InvalidData));
    assert!(!connection_reset(&other));
}

#[test]
fn a_connection_closed_without_an_answer_is_tried_once_more() {
    let m = mesh();
    let (url, seen) = dropping_worker(1, false);
    let mut w = m.hub.config.read().workers[0].clone();
    w.status_url = format!("{url}/status");
    let req = request(Kind::Chat, 42, "hello");
    let outs = send(&m.hub.config, &w, &req).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(outs[0].text, "MARK-RETRIED");
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn a_reset_on_the_retry_too_is_reported_and_not_tried_a_third_time() {
    let m = mesh();
    let (url, seen) = resetting_worker(usize::MAX);
    let mut w = m.hub.config.read().workers[0].clone();
    w.status_url = format!("{url}/status");
    let req = request(Kind::Chat, 42, "hello");
    let why = send(&m.hub.config, &w, &req).unwrap_err();
    assert!(why.contains("worker m1"), "{why}");
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
    // A task command is never sent twice: a reset after the worker read it
    // could queue it twice.
    let req = request(Kind::Message, 42, "/code app fix it");
    assert!(send(&m.hub.config, &w, &req).is_err());
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 3);
}

/// Read one HTTP request from `c`: its head and body.
fn read_request(c: &mut std::net::TcpStream) -> (String, Vec<u8>) {
    use std::io::Read;
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(k) = c.read(&mut buf) {
        if k == 0 {
            break;
        }
        got.extend_from_slice(&buf[..k]);
        let Some(at) = got.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&got[..at]).to_string();
        let len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        if got.len() >= at + 4 + len {
            return (head, got[at + 4..at + 4 + len].to_vec());
        }
    }
    (String::from_utf8_lossy(&got).to_string(), Vec::new())
}

/// A worker in front of the real `worker`: every request is applied there
/// (its own `receive`), then the first connection is reset before the
/// answer goes back. The ids the requests carried.
fn applying_then_resetting(worker: Arc<Shared>) -> (String, Arc<Mutex<Vec<String>>>) {
    use std::io::Write;
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let ids = Arc::new(Mutex::new(Vec::new()));
    let seen = ids.clone();
    std::thread::spawn(move || {
        for (n, conn) in l.incoming().enumerate() {
            let Ok(mut c) = conn else { return };
            let (head, body) = read_request(&mut c);
            let auth = head.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("authorization")
                    .then(|| v.trim().to_string())
            });
            let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            seen.lock()
                .unwrap()
                .push(req["id"].as_str().unwrap_or("").to_string());
            let reply = receive(&worker, auth.as_deref(), &body);
            if n == 0 {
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
            let body = reply.body.to_string();
            let _ = write!(
                c,
                "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                reply.code,
                body.len()
            );
        }
    });
    (format!("http://{addr}"), ids)
}

/// #549 review: the worker queued the turn, then the connection was reset:
/// the retry carries the same id and the worker takes it as a repeat, so
/// the chat has one turn with one message.
#[test]
fn a_retry_after_the_worker_took_the_turn_queues_nothing_twice() {
    let m = mesh_with(ASSISTANT);
    let (url, ids) = applying_then_resetting(m.worker.clone());
    let mut w = m.hub.config.read().workers[0].clone();
    w.status_url = format!("{url}/status");
    let req = request(Kind::Chat, 42, "hello once");
    let outs = send(&m.hub.config, &w, &req).unwrap_or_else(|e| panic!("{e}"));
    let ids = ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 2, "sent once more after the reset: {ids:?}");
    assert!(!ids[0].is_empty() && ids[0] == ids[1], "{ids:?}");
    let msgs = m.worker.db.pending_messages("tg42").unwrap();
    assert_eq!(msgs.len(), 1, "one message, taken once: {msgs:?}");
    // The repeat gets the answer of the first request (its "thinking"
    // message), not an empty one.
    assert!(
        outs.iter()
            .any(|o| o.text.starts_with(crate::telegram::INTERIM_PREFIX)),
        "{outs:?}"
    );
    // A command's reply exists only in that answer: it comes back too.
    let (url, _) = applying_then_resetting(m.worker.clone());
    w.status_url = format!("{url}/status");
    let first = send(&m.hub.config, &w, &request(Kind::Chat, 42, "/new"));
    let outs = first.unwrap_or_else(|e| panic!("{e}"));
    assert!(
        outs.iter().any(|o| !o.text.trim().is_empty()),
        "the /new reply: {outs:?}"
    );
}

/// #555 review: the hub's retry arrives while the first copy of the chat
/// message still runs on the worker. The retry waits for the first copy and
/// answers with its reply, so nothing that only rode on that answer is lost,
/// and the message is taken once.
#[test]
fn a_copy_that_comes_while_the_first_runs_gets_the_first_copys_answer() {
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    let m = mesh_with(ASSISTANT);
    let mut req = request(Kind::Chat, 42, "hello overlap");
    req.id = "overlap-555".into();
    let body = serde_json::to_vec(&req).unwrap();
    let auth = format!("Bearer {KEY}");
    let (claimed_tx, claimed_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    *crate::util::lock_or_recover(&crate::hub_chat::AFTER_CLAIM) = Some((
        req.id.clone(),
        Box::new(move || {
            let _ = claimed_tx.send(());
            let _ = go_rx.recv_timeout(Duration::from_secs(30));
        }),
    ));
    let call = |w: Arc<Shared>, auth: String, body: Vec<u8>| {
        std::thread::spawn(move || receive(&w, Some(&auth), &body))
    };
    let first = call(m.worker.clone(), auth.clone(), body.clone());
    claimed_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the first copy took the claim");
    let slot = crate::util::lock_or_recover(&crate::hub_chat::RUNNING_IDS)
        .get(&format!("{}{}", crate::hub_chat::META_REQ, req.id))
        .cloned()
        .expect("the first copy runs");
    let second = call(m.worker.clone(), auth, body);
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while slot.waiting.load(Ordering::SeqCst) == 0 {
        assert!(std::time::Instant::now() < until, "the second copy waits");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!second.is_finished(), "no answer while the first copy runs");
    go_tx.send(()).unwrap();
    let a = first.join().unwrap();
    let b = second.join().unwrap();
    assert_eq!(a.code, 200, "{:?}", a.body);
    assert_eq!(b.code, 200, "{:?}", b.body);
    let outs = a.body["outgoing"].as_array().cloned().unwrap_or_default();
    assert!(!outs.is_empty(), "{:?}", a.body);
    assert_eq!(a.body, b.body, "the retry gets the first copy's answer");
    let msgs = m.worker.db.pending_messages("tg42").unwrap();
    assert_eq!(msgs.len(), 1, "one message, taken once: {msgs:?}");
}

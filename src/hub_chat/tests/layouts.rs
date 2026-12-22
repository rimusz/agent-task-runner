//! #447 part 5: the chat bot only in the hub service, on the two layouts
//! the docs describe. One host split in two services is [`mesh`] (the hub
//! and worker `m1` on loopback). A hub with a worker on another host adds
//! worker `m2`: its own process, state db, repo and key file. A real remote
//! worker is reached over `https://` (the key rule is
//! `the_key_goes_only_to_a_plain_base_url`); here it listens on loopback.
//! Every command, alert and failure goes through real HTTP.

use super::*;

const WATCH: &str = "[telegram.assistant]\nenabled = true\nprovider = \"claude\"\n\
                     [telegram.watch]\nenabled = true\n";

/// A worker beside [`Mesh`]'s `m1`, listed in the hub's `[[worker]]`.
pub(super) struct Remote {
    pub(super) _dir: tempfile::TempDir,
    pub(super) shared: Arc<Shared>,
}

/// Worker `name` with repo `repo`, its bot off, reporting to the hub with
/// its own copy of the key.
pub(super) fn remote(m: &Mesh, name: &str, repo: &str, extra: &str) -> Remote {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("hub-command.token");
    std::fs::write(&key, format!("{KEY}\n")).unwrap();
    let hub_url = m.worker.config.read().unwrap().hub_report.hub_url.clone();
    let (api, _) = fake_telegram();
    let shared = shared_with(
        dir.path(),
        &format!(
            "{}[slack]\nenabled = false\n\
             [hub_report]\nhub_url = \"{hub_url}\"\nworker = \"{name}\"\ncommand_token_file = \"{k}\"\n\
             [[repo]]\nname = \"{repo}\"\npath = \"{d}\"\ngithub = \"example/{repo}-repo\"\nenabled = true\n{extra}",
            telegram(false, &api),
            k = key.display(),
            d = dir.path().display()
        ),
    );
    shared.role.set(Role::Worker).unwrap();
    let url = serve(crate::http::router(shared.clone()));
    let mut cfg = m.hub.config.write().unwrap();
    let mut w = cfg.workers[0].clone();
    w.name = name.into();
    w.label = format!("atr:{name}");
    w.status_url = format!("{url}/status");
    cfg.workers.push(w);
    Remote { _dir: dir, shared }
}

pub(super) fn queue(m: &Mesh, line: &str) -> Vec<Outgoing> {
    let outs = say(&m.hub, &tg_msg(line));
    let yes = button(&m.hub, &outs[0], "y:");
    say(&m.hub, &tg_tap(&yes))
}

pub(super) fn texts(outs: &[Outgoing]) -> String {
    outs.iter()
        .map(|o| o.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The answer came from the worker: none of the hub's own refusals.
pub(super) fn from_worker(cmd: &str, outs: &[Outgoing]) {
    let t = texts(outs);
    assert!(!outs.is_empty(), "{cmd}: no answer");
    for hub_side in [
        "runs no tasks",
        "Usage:",
        "which worker",
        "is not reachable",
        "command_token_file",
        "older atr",
    ] {
        assert!(!t.contains(hub_side), "{cmd}: {t}");
    }
}

/// Every task command the hub hands over reaches the worker that has the
/// task on a one-host split, and its buttons come back kept for it.
#[test]
fn every_task_command_from_a_hub_bot_reaches_the_tasks_worker() {
    let m = mesh();
    let outs = queue(&m, "/add app fix the flaky test");
    let key = m.worker.db.list_tasks().unwrap()[0].key.clone();
    assert!(texts(&outs).contains(&key), "{outs:?}");
    for cmd in [
        format!("/task {key}"),
        format!("/diff {key}"),
        format!("/steer {key} also check the docs"),
        format!("/cancel {key}"),
        format!("/retry {key}"),
        format!("/approve {key}"),
        format!("/pr {key}"),
        format!("/task m1/{key}"),
    ] {
        let outs = say(&m.hub, &tg_msg(&cmd));
        from_worker(&cmd, &outs);
        // The worker's own answer about its task (queued, no diff yet,
        // Confirm for cancel and retry, not needs_attention, no PR yet).
        assert!(texts(&outs).contains(&key), "{cmd}: {outs:?}");
        for o in &outs {
            for b in buttons(o) {
                assert!(b.starts_with(CB_PREFIX), "{cmd}: {b} not kept");
                assert_eq!(kept_callback(&m.hub.db, &b).unwrap().0, "m1");
            }
        }
    }
    // `/code` and `/test` by repo, like `/add`.
    for cmd in ["/code app fix the build", "/test app check login"] {
        let outs = say(&m.hub, &tg_msg(cmd));
        from_worker(cmd, &outs);
        assert!(!buttons(&outs[0]).is_empty(), "{cmd}: {outs:?}");
    }
    // Hub commands stay on the hub and need no worker.
    let out = texts(&say(&m.hub, &tg_msg("/hosts")));
    assert!(out.contains("Queue"), "{out}");
    assert!(
        m.hub.db.list_tasks().unwrap().is_empty(),
        "the hub runs none"
    );
}

/// A hub with the worker on its own host (`m1`) and one on another host
/// (`m2`): each command goes where its repo or task is, the assistant to
/// the worker named in `assistant_worker`, `/watch` to both, and `m2`'s
/// alert cards out through the hub's bot under its name.
#[test]
fn a_hub_with_a_remote_worker_hands_each_command_to_its_worker() {
    let m = mesh_with(WATCH);
    let m2 = remote(&m, "m2", "web", WATCH);

    // By repo.
    queue(&m, "/add web fix the header");
    queue(&m, "/add app fix the footer");
    let on = |s: &Shared| s.db.list_tasks().unwrap();
    assert_eq!(on(&m2.shared).len(), 1, "web is on m2");
    assert_eq!(on(&m.worker).len(), 1, "app is on m1");
    let web = on(&m2.shared)[0].key.clone();
    // By key, and with the worker named.
    for cmd in [format!("/task {web}"), format!("/retry m2/{web}")] {
        let outs = say(&m.hub, &tg_msg(&cmd));
        from_worker(&cmd, &outs);
        assert!(texts(&outs).contains(&web), "{cmd}: {outs:?}");
    }

    // The assistant runs where `assistant_worker` says, nowhere else.
    m.hub.config.write().unwrap().hub.assistant_worker = "m2".into();
    let outs = say(&m.hub, &tg_msg("hello"));
    let cancel = button(&m.hub, &outs[0], "");
    assert_eq!(kept_callback(&m.hub.db, &cancel).unwrap().0, "m2");
    assert!(m2.shared.db.get_task("tg42").unwrap().is_some());
    assert!(m.worker.db.get_task("tg42").unwrap().is_none());

    // `/watch` goes to both workers; each watches for this chat.
    let out = say(&m.hub, &tg_msg("/watch on")).remove(0).text;
    assert!(
        out.contains("worker m1") && out.contains("worker m2"),
        "{out}"
    );
    for w in [&m.worker, &m2.shared] {
        assert_eq!(
            w.db.meta_get("watch.target").unwrap().as_deref(),
            Some("tg:42")
        );
    }

    // m2's alert card: held there, carried by its report, sent by the
    // hub's bot with m2's name on its keys; m2 sends nothing itself.
    let cfg2 = m2.shared.config.read().unwrap().clone();
    let reply = crate::hub_report::report_now_for_test(&m2.shared, &cfg2).unwrap();
    assert_eq!(reply["chat_alerts"], json!(true), "{reply}");
    let card = crate::telegram::AlertCard {
        task_key: web.clone(),
        state_key: "failed".into(),
        chain_key: web.clone(),
        text: format!("MARK-LAYOUT-M2 {web} failed"),
        is_terminal_failure: true,
    };
    let t = crate::db::Task {
        key: web.clone(),
        ..crate::db::Task::default()
    };
    assert!(crate::hub_report::leave_alert_to_hub(
        &m2.shared,
        &cfg2,
        crate::notify::Event::Failed,
        &card,
        &t
    ));
    crate::hub_report::report_now_for_test(&m2.shared, &cfg2).unwrap();
    assert!(
        m2.shared
            .db
            .meta_with_prefix("hub_alert:")
            .unwrap()
            .is_empty(),
        "the hub stored it"
    );
    let hcfg = m.hub.config.read().unwrap().clone();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = m.hub.db.meta_with_prefix("chat_sent:").unwrap();
    assert!(
        sent.iter().any(|(k, _)| k.starts_with("m2|")),
        "sent for m2: {sent:?}"
    );
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
}

/// One worker down, or older, stops only what goes to that worker: the
/// other keeps taking commands, `/watch` says per worker, and nothing is
/// claimed for the one that did not take it.
#[test]
fn a_down_or_older_worker_stops_only_its_own_commands() {
    let m = mesh_with(WATCH);
    let m2 = remote(&m, "m2", "web", WATCH);
    // The hub has read both (it knows m2 has web), then m2 goes away.
    let _ = views(&m.hub);
    m.hub.config.write().unwrap().workers[1].status_url = "http://127.0.0.1:1/status".into();
    m.hub
        .fleet
        .hub_view
        .note("m2", Err("GET: connection refused"), jiff::Timestamp::now());

    let out = texts(&say(&m.hub, &tg_msg("/add web fix it")));
    assert!(out.contains("not reachable"), "{out}");
    assert!(m2.shared.db.list_tasks().unwrap().is_empty());
    queue(&m, "/add app fix it");
    assert_eq!(
        m.worker.db.list_tasks().unwrap().len(),
        1,
        "m1 still takes it"
    );
    let out = say(&m.hub, &tg_msg("/watch on")).remove(0).text;
    assert!(out.contains("worker m2"), "{out}");
    assert!(out.contains("not reachable"), "{out}");
    assert_eq!(
        m.worker.db.meta_get("watch.target").unwrap().as_deref(),
        Some("tg:42"),
        "m1 watches all the same"
    );
    assert!(m2.shared.db.meta_get("watch.target").unwrap().is_none());
    // A key on the worker that is down: nothing changed, and it says so.
    let out = texts(&say(&m.hub, &tg_msg("/cancel m2/web-1")));
    assert!(
        out.contains("worker m2 is not reachable") && out.contains("Nothing was sent"),
        "{out}"
    );

    // m2 is back, on an older atr without the hub's chat route.
    // Drain the POST body before replying 404 so macOS does not RST ureq mid-read.
    let old = serve(
        axum::Router::new()
            .fallback(|_body: axum::body::Bytes| async { axum::http::StatusCode::NOT_FOUND }),
    );
    m.hub.config.write().unwrap().workers[1].status_url = format!("{old}/status");
    let out = say(&m.hub, &tg_msg("/watch off")).remove(0).text;
    assert!(
        out.contains("worker m2") && out.contains("older atr"),
        "{out}"
    );
    let out = texts(&say(&m.hub, &tg_msg("/retry m2/web-1")));
    assert!(out.contains("older atr"), "{out}");
    m.hub.config.write().unwrap().hub.assistant_worker = "m2".into();
    let out = texts(&say(&m.hub, &tg_msg("hello")));
    assert!(out.contains("older atr"), "{out}");
    assert!(m2.shared.db.list_tasks().unwrap().is_empty());
}

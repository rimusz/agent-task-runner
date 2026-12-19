//! #494: the listings and provider switches from the chat bot in the hub
//! service, over real HTTP. The listings come from every worker under its
//! name (and the hub service's own part for `/repos`, `/doctor`, `/tokens`
//! and `/diag`); a provider switch goes to the worker it names.

use super::layouts::{from_worker, queue, remote, texts};
use super::*;

/// The message of `who`'s part (`hub service`, `worker m1`).
fn part<'a>(outs: &'a [Outgoing], who: &str) -> &'a Outgoing {
    outs.iter()
        .find(|o| has_label(o, who))
        .unwrap_or_else(|| panic!("no part of {who}: {outs:#?}"))
}

fn has_label(o: &Outgoing, who: &str) -> bool {
    let html = format!("{}<b>{who}</b>\n", crate::telegram::HTML_MARK);
    o.text.starts_with(&html) || o.text.starts_with(&format!("[{who}]"))
}

fn labels(outs: &[Outgoing]) -> Vec<&'static str> {
    ["hub service", "worker m1", "worker m2"]
        .into_iter()
        .filter(|w| outs.iter().any(|o| has_label(o, w)))
        .collect()
}

#[test]
fn reach_of_each_command() {
    use fanout::{reach_of, takes, Reach};
    for w in ["/tasks", "/usage", "/shadow"] {
        assert_eq!(reach_of(w, ""), Some(Reach::Everyone { hub: false }), "{w}");
    }
    assert_eq!(
        reach_of("/providers", ""),
        Some(Reach::Everyone { hub: false })
    );
    for w in ["/repos", "/doctor", "/tokens", "/diag"] {
        assert_eq!(reach_of(w, "x"), Some(Reach::Everyone { hub: true }), "{w}");
    }
    for (w, rest) in [
        ("/enable", "claude"),
        ("/disable", "m1/claude"),
        ("/providers", "move claude 1"),
    ] {
        assert_eq!(reach_of(w, rest), Some(Reach::One), "{w} {rest}");
    }
    for w in [
        "/config", "/pause", "/resume", "/status", "/workers", "/hosts", "/drain", "/help",
    ] {
        assert_eq!(reach_of(w, ""), None, "{w} stays on the hub");
        assert!(!takes(w), "{w}");
    }
    for w in [
        "/tasks",
        "/usage",
        "/shadow",
        "/repos",
        "/providers",
        "/enable",
        "/disable",
        "/doctor",
        "/tokens",
        "/diag",
    ] {
        assert!(takes(w), "{w}");
    }
}

/// Every listing reaches both workers (one on the hub's host, one on
/// another) and comes back under each worker's name, with the buttons kept
/// for that worker.
#[test]
fn the_listings_from_a_hub_bot_come_from_every_worker_under_its_name() {
    let m = mesh();
    let m2 = remote(&m, "m2", "web", "");
    queue(&m, "/add app fix the footer");
    queue(&m, "/add web fix the header");
    let k1 = m.worker.db.list_tasks().unwrap()[0].key.clone();
    let k2 = m2.shared.db.list_tasks().unwrap()[0].key.clone();

    let outs = say(&m.hub, &tg_msg("/tasks"));
    from_worker("/tasks", &outs);
    assert_eq!(labels(&outs), ["worker m1", "worker m2"], "{outs:#?}");
    let (p1, p2) = (part(&outs, "worker m1"), part(&outs, "worker m2"));
    assert!(p1.text.contains(&k1) && !p1.text.contains(&k2), "{p1:?}");
    assert!(p2.text.contains(&k2) && !p2.text.contains(&k1), "{p2:?}");
    for (o, w) in [(p1, "m1"), (p2, "m2")] {
        assert!(!buttons(o).is_empty(), "{o:?}");
        for b in buttons(o) {
            assert_eq!(kept_callback(&m.hub.db, &b).unwrap().0, w, "{b}");
        }
    }
    // A tab on m2's message pages on m2 and keeps its label.
    let tab = button(&m.hub, p2, "ts:");
    let page = say(&m.hub, &tg_tap(&tab));
    assert_eq!(page[0].edit_message_id, Some(77), "{page:?}");
    assert!(has_label(&page[0], "worker m2"), "{page:?}");
    // So does a task card opened from that page (a new message), and a
    // range of m2's `/usage`.
    let open = button(&m.hub, &page[0], "ti:");
    let card = say(&m.hub, &tg_tap(&open));
    assert!(has_label(&card[0], "worker m2"), "{card:?}");
    assert!(card[0].text.contains(&k2), "{card:?}");
    let outs = say(&m.hub, &tg_msg("/usage"));
    let range = button(&m.hub, part(&outs, "worker m2"), "us:");
    let page = say(&m.hub, &tg_tap(&range));
    assert_eq!(page[0].edit_message_id, Some(77), "{page:?}");
    assert!(has_label(&page[0], "worker m2"), "{page:?}");
    // A task command's own card is not a labelled part: its tap answers as
    // before.
    let added = say(&m.hub, &tg_msg("/add app another fix"));
    let yes = button(&m.hub, &added[0], "y:");
    assert!(labels(&say(&m.hub, &tg_tap(&yes))).is_empty());

    // The repos each worker can run, and the hub's own watched repos.
    let outs = say(&m.hub, &tg_msg("/repos"));
    from_worker("/repos", &outs);
    assert_eq!(labels(&outs), ["hub service", "worker m1", "worker m2"]);
    assert!(part(&outs, "worker m1").text.contains("app"), "{outs:#?}");
    assert!(part(&outs, "worker m2").text.contains("web"), "{outs:#?}");
    assert!(!part(&outs, "worker m1").text.contains("web"));

    for cmd in ["/usage", "/usage 7d", "/shadow", "/providers"] {
        let outs = say(&m.hub, &tg_msg(cmd));
        from_worker(cmd, &outs);
        assert_eq!(
            labels(&outs),
            ["worker m1", "worker m2"],
            "{cmd}: {outs:#?}"
        );
    }
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert!(
        part(&outs, "worker m2").text.contains("claude"),
        "{outs:#?}"
    );
    for cmd in ["/tokens", "/doctor", "/diag status"] {
        let outs = say(&m.hub, &tg_msg(cmd));
        from_worker(cmd, &outs);
        assert_eq!(
            labels(&outs),
            ["hub service", "worker m1", "worker m2"],
            "{cmd}: {outs:#?}"
        );
    }
    // A `/diag` of a hub command, or one the hub refuses, is the hub's alone.
    for cmd in ["/diag worker list", "/diag tasks rm x", "/diag"] {
        let outs = say(&m.hub, &tg_msg(cmd));
        assert_eq!(outs.len(), 1, "{cmd}: {outs:#?}");
        assert!(labels(&outs).is_empty(), "{cmd}: {outs:#?}");
    }
    // The listings changed nothing: m1 has the two `/add` tasks, m2 one,
    // the hub none.
    assert_eq!(m.worker.db.list_tasks().unwrap().len(), 2);
    assert_eq!(m2.shared.db.list_tasks().unwrap().len(), 1);
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
}

/// `/enable` and `/disable` change the worker they name (the only worker
/// needs no name) through that worker's own Confirm card; the hub's own
/// state is not touched.
#[test]
fn a_provider_switch_from_a_hub_bot_goes_to_the_worker_it_names() {
    let m = mesh();
    // A first part that is no worker is never sent on as a provider name,
    // also with one worker.
    let out = texts(&say(&m.hub, &tg_msg("/enable m9/claude")));
    assert!(
        out.contains("which worker? m9 is not an enabled [[worker]]") && out.contains("m1"),
        "{out}"
    );
    let outs = say(&m.hub, &tg_msg("/disable claude"));
    from_worker("/disable", &outs);
    assert!(has_label(&outs[0], "worker m1"), "{outs:#?}");
    let yes = button(&m.hub, &outs[0], "y:");
    assert_eq!(kept_callback(&m.hub.db, &yes).unwrap().0, "m1");
    // The Confirm card's result keeps the label.
    let done = say(&m.hub, &tg_tap(&yes));
    assert!(has_label(&done[0], "worker m1"), "{done:#?}");
    assert_eq!(m.worker.db.enabled_override("claude").unwrap(), Some(false));
    assert_eq!(m.hub.db.enabled_override("claude").unwrap(), None);

    let m2 = remote(&m, "m2", "web", "");
    for (cmd, how) in [
        ("/enable claude", "/enable <worker>/<provider>"),
        (
            "/providers disable claude",
            "/providers disable <worker>/<provider>",
        ),
    ] {
        let out = texts(&say(&m.hub, &tg_msg(cmd)));
        assert!(
            out.contains("which worker") && out.contains(how) && out.contains("m1, m2"),
            "{cmd}: {out}"
        );
    }
    let outs = say(&m.hub, &tg_msg("/enable m2/claude"));
    from_worker("/enable m2/claude", &outs);
    assert!(has_label(&outs[0], "worker m2"), "{outs:#?}");
    assert!(outs[0].text.contains("Enable claude?"), "{outs:#?}");
    let yes = button(&m.hub, &outs[0], "y:");
    say(&m.hub, &tg_tap(&yes));
    assert_eq!(m2.shared.db.enabled_override("claude").unwrap(), Some(true));
    assert_eq!(m.worker.db.enabled_override("claude").unwrap(), Some(false));
    // A `/providers` change goes the same way: m2 reads its own config
    // file (this test has none on disk, so m2 says so), not `hub.toml`.
    let outs = say(&m.hub, &tg_msg("/providers disable m2/claude"));
    from_worker("/providers disable m2/claude", &outs);
    assert!(has_label(&outs[0], "worker m2"), "{outs:#?}");
    let m2_config = m2.shared.config_path.display().to_string();
    assert!(outs[0].text.contains(&m2_config), "{outs:#?}");
    // An unknown worker name is not a worker: the hub asks which.
    let out = texts(&say(&m.hub, &tg_msg("/enable m9/claude")));
    assert!(out.contains("which worker"), "{out}");

    // The hub's owner list holds for a switch too.
    {
        let mut cfg = m.hub.config.write().unwrap();
        cfg.telegram.agent.enabled = true;
        cfg.telegram.agent.owners = vec![crate::config::Owner {
            name: "the owner".into(),
            telegram: 7,
            slack: String::new(),
        }];
    }
    let out = texts(&say(&m.hub, &tg_msg("/disable m2/claude")));
    assert!(out.contains("only an owner"), "{out}");
    // Reading is fine.
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(labels(&outs), ["worker m1", "worker m2"], "{outs:#?}");
}

/// A worker that is down or older stops only its own part of a listing.
#[test]
fn a_down_or_older_worker_leaves_only_its_part_out() {
    let m = mesh();
    let _m2 = remote(&m, "m2", "web", "");
    m.hub.config.write().unwrap().workers[1].status_url = "http://127.0.0.1:1/status".into();
    let outs = say(&m.hub, &tg_msg("/repos"));
    assert_eq!(labels(&outs), ["hub service", "worker m1"], "{outs:#?}");
    let last = &outs.last().unwrap().text;
    assert!(
        last.contains("No answer to /repos from") && last.contains("• worker m2 is not reachable"),
        "{last}"
    );
    assert!(!last.contains("worker m2: worker m2"), "{last}");

    // m2 runs an atr from before #494: it takes task commands only. Read
    // the POST body before replying: an answer with the body still unread
    // makes the server close with bytes pending, and macOS then resets the
    // connection under ureq (os error 22) on a busy machine.
    let older = axum::Router::new().route(
        ROUTE,
        axum::routing::post(|_body: axum::body::Bytes| async {
            (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(json!({"ok": false, "error": "not a task command"})),
            )
        }),
    );
    let old = serve(older);
    m.hub.config.write().unwrap().workers[1].status_url = format!("{old}/status");
    let outs = say(&m.hub, &tg_msg("/tasks"));
    assert_eq!(labels(&outs), ["worker m1"], "{outs:#?}");
    let last = &outs.last().unwrap().text;
    assert!(
        last.contains("worker m2 runs an older atr that does not take /tasks from the hub"),
        "{last}"
    );
    let out = texts(&say(&m.hub, &tg_msg("/enable m2/claude")));
    assert!(
        out.contains("older atr") && out.contains("Nothing was sent"),
        "{out}"
    );
}

/// #500: a hub bot's `/providers` starts with the chat assistant's order,
/// read from the worker that runs the assistant (`[hub] assistant_worker`,
/// else the hub's pick), never from the hub's own `[telegram.assistant]`.
#[test]
fn a_hub_bot_providers_starts_with_the_chat_order() {
    let m = mesh();
    let _m2 = remote(
        &m,
        "m2",
        "web",
        "[telegram.assistant]\nproviders = [\"claude\"]\n",
    );
    // The hub's own list is not what a turn uses.
    m.hub.config.write().unwrap().telegram.assistant.providers = vec!["grok".into(), "agy".into()];

    // Empty setting: the worker the hub would pick (on its host first, so
    // m1), and asking does not save a pick.
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(
        outs[0].text, "Chat (worker m1): first available (grok first)",
        "{outs:#?}"
    );
    assert!(!texts(&outs).contains("grok > agy"), "{outs:#?}");
    assert_eq!(m.hub.db.meta_get("hub_assistant_worker").unwrap(), None);
    assert_eq!(labels(&outs), ["worker m1", "worker m2"], "{outs:#?}");
    // The per-worker blocks keep their own lines.
    assert!(
        part(&outs, "worker m2").text.contains("\nChat: claude"),
        "{outs:#?}"
    );
    // The hub's earlier pick, still up, is the one it keeps.
    m.hub.db.meta_set("hub_assistant_worker", "m2").unwrap();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(outs[0].text, "Chat (worker m2): claude", "{outs:#?}");

    m.hub.config.write().unwrap().hub.assistant_worker = "m2".into();
    m.hub.db.meta_set("hub_assistant_worker", "m1").unwrap();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(outs[0].text, "Chat (worker m2): claude", "{outs:#?}");

    // `hub-host`: the worker on the hub's own host (both are on loopback
    // here; the first is m1).
    m.hub.config.write().unwrap().hub.assistant_worker = "hub-host".into();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(
        outs[0].text, "Chat (worker m1): first available (grok first)",
        "{outs:#?}"
    );

    m.hub.config.write().unwrap().hub.assistant_worker = "nope".into();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert!(
        outs[0]
            .text
            .contains("assistant_worker = \"nope\" is not an enabled [[worker]]"),
        "{outs:#?}"
    );

    m.hub.config.write().unwrap().hub.assistant_worker = "m2".into();
    m.hub.config.write().unwrap().workers[1].status_url = "http://127.0.0.1:1/status".into();
    let outs = say(&m.hub, &tg_msg("/providers"));
    assert_eq!(
        outs[0].text, "Chat: runs on worker m2 ([hub] assistant_worker), which did not answer.",
        "{outs:#?}"
    );
    // Other listings get no chat line.
    let outs = say(&m.hub, &tg_msg("/repos"));
    assert!(!texts(&outs).contains("Chat"), "{outs:#?}");
}

/// #500: `hub-host` with no worker on the hub's host says that, as a chat
/// turn would (no request is sent to name it).
#[test]
fn hub_host_with_no_worker_on_the_hub_host_says_so() {
    let m = mesh();
    {
        let mut cfg = m.hub.config.write().unwrap();
        cfg.hub.assistant_worker = "hub-host".into();
        cfg.workers[0].status_url = "https://host-a.example/status".into();
    }
    let why = match crate::hub_chat::assistant::choose(&m.hub, &[]) {
        Err(why) => why,
        Ok(c) => panic!("picked {}", c.worker().name),
    };
    assert!(
        why.contains("no enabled [[worker]] has a status_url on this host"),
        "{why}"
    );
}

/// A bot in a worker service, or a single process, answers for itself as
/// before: no worker labels.
#[test]
fn a_bot_that_runs_tasks_answers_the_listings_itself() {
    let m = mesh();
    for cmd in ["/repos", "/tasks", "/providers"] {
        let outs = say(&m.worker, &tg_msg(cmd));
        assert!(labels(&outs).is_empty(), "{cmd}: {outs:#?}");
    }
    let outs = say(&m.worker, &tg_msg("/providers"));
    assert!(
        texts(&outs).contains("\nChat: first available (grok first)"),
        "{outs:#?}"
    );
    let outs = say(&m.worker, &tg_msg("/repos"));
    assert!(texts(&outs).contains("app"), "{outs:#?}");
    let out = texts(&say(&m.worker, &tg_msg("/disable claude")));
    assert!(out.contains("Disable claude?"), "{out}");
}

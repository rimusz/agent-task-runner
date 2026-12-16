//! `/drain`, `/undrain` and `/hosts` from a bot whose hub runs in another
//! process: the bot forwards to the hub's `POST /hub/command` over real HTTP.

use super::*;
use crate::app::Role;

const KEY: &str = "hub-command-test-key";

/// Serve `router` on a loopback port from a background runtime.
/// A fake hub. Its handlers read the request body before they answer (the
/// fallbacks take `Bytes`): a reply sent before the POST body is read can
/// reach the client as a reset, which ureq reports as "Invalid argument"
/// in the status line (seen on macOS CI).
fn serve(router: axum::Router) -> String {
    let std_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_l.set_nonblocking(true).unwrap();
    let addr = std_l.local_addr().unwrap();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_l).unwrap();
                crate::http::serve_app(l, router).await.ok();
            });
    });
    format!("http://{addr}")
}

fn key_file(key: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("hub-command.token");
    std::fs::write(&p, format!("{key}\n")).unwrap();
    std::mem::forget(dir);
    p.display().to_string()
}

/// A hub process (role hub) with workers `m1` and `mini`, and its URL.
/// `key` = its `[hub] command_token_file` content; `None` = not set.
fn hub(key: Option<&str>) -> (Arc<Shared>, String) {
    let token = key
        .map(|k| format!("command_token_file = \"{}\"\n", key_file(k)))
        .unwrap_or_default();
    let shared = harness_shared_with(&format!(
        r#"
[hub]
enabled = true
{token}
[[worker]]
name = "m1"
aliases = ["macbook"]
status_url = "http://127.0.0.1:9/m1/status"
[[worker]]
name = "mini"
status_url = "http://127.0.0.1:9/status"
"#
    ));
    shared.role.set(Role::Hub).unwrap();
    let url = serve(crate::http::router(shared.clone()));
    (shared, url)
}

/// The bot's process (role worker) that reports to `hub_url`. `key` = its
/// `[hub_report] command_token_file` content; `None` = not set.
fn bot(hub_url: &str, key: Option<&str>, extra: &str) -> Arc<Shared> {
    let token = key
        .map(|k| format!("command_token_file = \"{}\"\n", key_file(k)))
        .unwrap_or_default();
    let shared = harness_shared_with(&format!(
        r#"
{extra}
[hub_report]
hub_url = "{hub_url}"
worker = "mini"
{token}
"#
    ));
    shared.role.set(Role::Worker).unwrap();
    shared
}

fn m1_held(hub: &Shared) -> bool {
    hub.config
        .read()
        .unwrap()
        .workers
        .iter()
        .any(|w| w.name == "m1" && w.hold && w.drain)
}

fn say(shared: &Shared, text: &str) -> String {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    handle_update(shared, &tg_msg(text)).unwrap().remove(0).text
}

#[test]
fn drain_and_undrain_are_sent_to_the_hub_and_applied_there() {
    let (hub, url) = hub(Some(KEY));
    let bot = bot(&url, Some(KEY), "");
    let out = say(&bot, "/drain macbook");
    assert!(out.contains("draining m1"), "{out}");
    assert!(out.contains("in flight: none"), "{out}");
    assert!(m1_held(&hub), "the hub's config holds m1");
    let on_disk = std::fs::read_to_string(&hub.config_path).unwrap();
    assert!(on_disk.contains("hold = true"), "{on_disk}");
    // The bot's own config is not touched.
    assert!(!bot.config.read().unwrap().workers.iter().any(|w| w.hold));

    let out = say(&bot, "/undrain m1");
    assert!(out.contains("takes new lanes"), "{out}");
    assert!(!m1_held(&hub));

    // /workers is gone: the bot answers one line itself, the old list is
    // not shown.
    let out = say(&bot, "/workers");
    assert!(out.contains("/hosts"), "{out}");
    assert!(!out.contains("mini"), "{out}");
    assert!(!out.contains(KEY), "{out}");
}

#[test]
fn plain_text_undrain_runs_the_command_instead_of_the_assistant() {
    let (hub, url) = hub(Some(KEY));
    let bot = bot(&url, Some(KEY), "");
    let out = say(&bot, "drain m1");
    assert!(out.contains("draining m1"), "{out}");
    assert!(m1_held(&hub));
    let out = say(&bot, "Undrain macbook");
    assert!(out.contains("takes new lanes"), "{out}");
    assert!(!m1_held(&hub));
}

#[test]
fn drain_cancel_is_forwarded() {
    let (hub, url) = hub(Some(KEY));
    hub.db
        .hub_replace_issue(
            "acme/app",
            12,
            &[crate::db::HubLane {
                repo: "acme/app".into(),
                issue: 12,
                lane: String::new(),
                intake: "atr:code".into(),
                kind: "coding".into(),
                worker: "m1".into(),
                label: "atr:m1".into(),
                state: "assigned".into(),
                task_key: "atr-12".into(),
                ..crate::db::HubLane::default()
            }],
        )
        .unwrap();
    let bot = bot(&url, Some(KEY), "");
    let out = say(&bot, "/drain m1 --cancel");
    assert!(out.contains("cancelled and moved"), "{out}");
    assert!(out.contains("acme/app#12"), "{out}");
    assert!(out.contains("cancel requested"), "{out}");
}

#[test]
fn a_wrong_key_changes_nothing_and_says_so() {
    let (hub, url) = hub(Some(KEY));
    let bot = bot(&url, Some("some-other-key"), "");
    let out = say(&bot, "/drain m1");
    assert!(out.contains("refused the key"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
    assert!(
        !out.contains(KEY) && !out.contains("some-other-key"),
        "{out}"
    );
    assert!(!m1_held(&hub));
}

#[test]
fn a_missing_key_on_either_side_changes_nothing_and_says_which() {
    // Bot side: no [hub_report] command_token_file. No request is sent.
    let (hub_a, url) = hub(Some(KEY));
    let out = say(&bot(&url, None, ""), "/drain m1");
    assert!(out.contains("[hub_report] command_token_file"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
    assert!(!m1_held(&hub_a));

    // Bot side: the key file is gone.
    let gone = bot(&url, Some(KEY), "");
    let path = gone
        .config
        .read()
        .unwrap()
        .hub_report
        .command_token_file
        .clone()
        .unwrap();
    std::fs::remove_file(path).unwrap();
    let out = say(&gone, "/drain m1");
    assert!(out.contains("cannot read the key"), "{out}");
    assert!(!m1_held(&hub_a));

    // Hub side: no [hub] command_token_file, so the route is off.
    let (hub_b, url) = hub(None);
    let out = say(&bot(&url, Some(KEY), ""), "/drain m1");
    assert!(out.contains("does not take chat commands"), "{out}");
    assert!(out.contains("[hub] command_token_file"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
    assert!(!m1_held(&hub_b));
}

#[test]
fn a_hub_that_is_down_or_older_is_reported_not_claimed() {
    // Nothing listens on this port.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let out = say(
        &bot(&format!("http://127.0.0.1:{port}"), Some(KEY), ""),
        "/undrain m1",
    );
    assert!(out.contains("hub not reachable"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
    assert!(!out.contains("takes new lanes"), "{out}");

    // An older hub has no /hub/command: a bare 404.
    let older = serve(
        axum::Router::new()
            .fallback(|_body: axum::body::Bytes| async { axum::http::StatusCode::NOT_FOUND }),
    );
    let out = say(&bot(&older, Some(KEY), ""), "/drain m1");
    assert!(out.contains("older atr"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
}

#[test]
fn a_chat_off_the_allow_list_sends_nothing() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let (hub, url) = hub(Some(KEY));
    let bot = bot(&url, Some(KEY), "");
    for text in ["/drain m1", "drain m1"] {
        let upd =
            json!({"message":{"chat":{"id":99,"type":"private"},"from":{"id":99},"text":text}});
        assert!(handle_update(&bot, &upd).unwrap().is_empty());
    }
    assert!(!m1_held(&hub));
}

#[test]
fn slack_word_command_is_forwarded() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let (hub, url) = hub(Some(KEY));
    let bot = bot(&url, Some(KEY), "[slack]\nword_commands = true\n");
    let outs = handle_slack_message(&bot, "D123", None, "U1", "Drain macbook").unwrap();
    assert!(outs[0].text.contains("draining m1"), "{}", outs[0].text);
    assert!(m1_held(&hub));
    let outs = handle_slack_message(&bot, "D123", None, "U1", "/undrain m1").unwrap();
    assert!(outs[0].text.contains("takes new lanes"), "{}", outs[0].text);
    assert!(!m1_held(&hub));
}

#[test]
fn a_hub_on_another_host_needs_https() {
    let out = say(
        &bot("http://hub-a.example.net:7421", Some(KEY), ""),
        "/drain m1",
    );
    assert!(out.contains("only sent over https"), "{out}");
    assert!(crate::hub_command::safe_url("https://hub-a.example.net"));
    assert!(crate::hub_command::safe_url("http://127.0.0.1:7421"));
    assert!(crate::hub_command::safe_url("http://localhost:7421"));
    assert!(crate::hub_command::safe_url("http://[::1]:7421"));
    assert!(!crate::hub_command::safe_url("http://10.0.0.2:7421"));
    assert!(!crate::hub_command::safe_url(
        "http://127.0.0.1.example.net"
    ));
}

#[test]
fn plain_drain_text_is_strict() {
    use super::super::commands::plain_drain_text as p;
    assert_eq!(p("undrain m1").as_deref(), Some("/undrain m1"));
    assert_eq!(
        p("Drain m1 --cancel").as_deref(),
        Some("/drain m1 --cancel")
    );
    assert_eq!(p("drain the queue first"), None);
    assert_eq!(p("undrain m1 --cancel"), None);
    assert_eq!(p("drain"), None);
    assert_eq!(p("drainage m1"), None);
    assert_eq!(p("drain m1?"), None);
}

#[test]
fn plain_drain_text_stays_chat_where_no_hub_is_reachable() {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    // A worker with no hub_url: "drain m1" is not turned into a command.
    let shared = harness_shared_with("");
    shared.role.set(Role::Worker).unwrap();
    assert!(super::super::commands::plain_drain(&shared, "drain m1").is_none());
}

#[test]
fn a_hub_error_after_the_request_is_not_called_unchanged() {
    // A 500 may come after the hub wrote its config: say it is unknown.
    let broken = serve(
        axum::Router::new().fallback(|_body: axum::body::Bytes| async {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }),
    );
    let out = say(&bot(&broken, Some(KEY), ""), "/drain m1");
    assert!(out.contains("may or may not have applied it"), "{out}");
    assert!(!out.contains("Nothing changed"), "{out}");
}

#[test]
fn drain_commands_run_off_the_poll_thread() {
    for text in ["/drain m1", "/undrain m1", "drain m1", "undrain m1"] {
        assert!(super::super::update_is_slow(&tg_msg(text)), "{text}");
    }
    assert!(!super::super::update_is_slow(&tg_msg(
        "drain the queue first"
    )));
    // `/workers` only says to use `/hosts`: nothing to wait for.
    assert!(!super::super::update_is_slow(&tg_msg("/workers")));
}

// /hosts and /hub cycles|reassign|reset from a bot whose hub runs in
// another process (part of #447).

fn lane(issue: i64, worker: &str) -> crate::db::HubLane {
    crate::db::HubLane {
        repo: "acme/app".into(),
        issue,
        lane: String::new(),
        intake: "atr:code".into(),
        kind: "coding".into(),
        worker: worker.into(),
        label: format!("atr:{worker}"),
        state: "assigned".into(),
        ..crate::db::HubLane::default()
    }
}

/// A port nothing listens on.
fn dead_url() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", l.local_addr().unwrap())
}

#[test]
fn hosts_shows_the_hub_view_not_the_bot_process_view() {
    let (hub, url) = hub(Some(KEY));
    hub.db.upsert_task("acme-9", "/repo", None).unwrap();
    hub.db.set_status("acme-9", "queued").unwrap();
    let bot = bot(&url, Some(KEY), "");
    for cmd in ["/hosts", "/hub", "/swarm"] {
        let out = say(&bot, cmd);
        assert!(out.contains("Hub: enabled"), "{cmd}: {out}");
        assert!(out.contains(&format!("from the hub at {url}")), "{out}");
        assert!(out.contains("Workers"), "{out}");
        // The queue as the hub sees it; the bot's own queue is empty.
        assert!(out.contains("Queue: 1 queued"), "{out}");
        assert!(!out.contains("not a hub"), "{out}");
        assert!(!out.contains(KEY), "{out}");
    }
    // The Refresh button asks the hub again.
    let out = tap(&bot, "ho:refresh").text;
    assert!(out.contains("Hub: enabled"), "{out}");
}

#[test]
fn hosts_falls_back_to_the_local_view_with_a_note() {
    // No key on the bot's side: nothing is sent.
    let (_hub, url) = hub(Some(KEY));
    let out = say(&bot(&url, None, ""), "/hosts");
    assert!(out.contains("hub view not available"), "{out}");
    assert!(out.contains("[hub_report] command_token_file"), "{out}");
    assert!(out.contains("this process's own view"), "{out}");
    // The local card names the hub instead of saying there is none.
    assert!(
        out.contains(&format!(
            "Hub: in another process (this one reports to {url})"
        )),
        "{out}"
    );
    assert!(!out.contains("not a hub"), "{out}");
    assert!(out.contains("Queue: 0 queued"), "{out}");

    // Wrong key.
    let out = say(&bot(&url, Some("some-other-key"), ""), "/hosts");
    assert!(out.contains("refused the key"), "{out}");
    assert!(
        !out.contains("some-other-key") && !out.contains(KEY),
        "{out}"
    );
    assert!(out.contains("this process's own view"), "{out}");

    // Hub down.
    let down = dead_url();
    let out = say(&bot(&down, Some(KEY), ""), "/hosts");
    assert!(out.contains("hub not reachable"), "{out}");
    assert!(out.contains("this process's own view"), "{out}");
    assert!(!out.contains("Nothing changed"), "{out}");

    // An older hub without /hub/command: a bare 404.
    let older = serve(
        axum::Router::new()
            .fallback(|_body: axum::body::Bytes| async { axum::http::StatusCode::NOT_FOUND }),
    );
    let out = say(&bot(&older, Some(KEY), ""), "/hosts");
    assert!(out.contains("older atr"), "{out}");
    assert!(out.contains("this process's own view"), "{out}");
}

/// A hub with /hub/command from before /hosts: serde refuses the command.
fn hub_without_hosts() -> String {
    serve(axum::Router::new().fallback(|_body: axum::body::Bytes| async {
        (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"ok": false, "error": "bad request: unknown variant `hosts`, expected one of `drain`, `undrain`, `workers` at line 1 column 16"})),
        )
    }))
}

#[test]
fn a_hub_that_only_takes_drain_is_called_older() {
    let older = hub_without_hosts();
    let bot = bot(&older, Some(KEY), "");
    let out = say(&bot, "/hosts");
    assert!(out.contains("an older atr"), "{out}");
    assert!(out.contains("this process's own view"), "{out}");
    let out = say(&bot, "/hub cycles");
    assert!(out.contains("an older atr"), "{out}");
    assert!(out.contains("no hub cycles recorded"), "{out}");
    let o = handle_update(&bot, &tg_msg("/hub reset acme/app 5"))
        .unwrap()
        .remove(0);
    let out = tap(&bot, &confirm_id(&o)).text;
    assert!(out.contains("an older atr"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
}

#[test]
fn hub_cycles_are_the_hub_cycles() {
    let (hub, url) = hub(Some(KEY));
    hub.db
        .hub_replace_issue("acme/app", 12, &[lane(12, "m1")])
        .unwrap();
    let b = bot(&url, Some(KEY), "");
    let out = say(&b, "/hub cycles");
    assert!(out.contains("acme/app#12 whole → m1: assigned"), "{out}");
    assert!(!out.contains("not available"), "{out}");

    // Hub down: the bot's own (empty) record, under a note.
    let out = say(&bot(&dead_url(), Some(KEY), ""), "/hub cycles");
    assert!(out.contains("hub view not available"), "{out}");
    assert!(out.contains("hub not reachable"), "{out}");
    assert!(out.contains("no hub cycles recorded"), "{out}");
}

#[test]
fn hub_reassign_and_reset_are_applied_on_the_hub_after_confirm() {
    let (hub, url) = hub(Some(KEY));
    hub.db
        .hub_replace_issue("acme/app", 5, &[lane(5, "m1")])
        .unwrap();
    let bot = bot(&url, Some(KEY), "");

    let o = handle_update(&bot, &tg_msg("/hub reassign acme/app 5"))
        .unwrap()
        .remove(0);
    assert!(o.markup.is_some(), "reassign needs Confirm");
    assert!(o.text.contains("sent to the hub at"), "{}", o.text);
    // Nothing is sent before the tap.
    let marked = |h: &Shared| {
        h.db.hub_lanes_for("acme/app", 5).unwrap()[0].detail == crate::db::HUB_REASSIGN_MARK
    };
    assert!(!marked(&hub));
    let out = tap(&bot, &confirm_id(&o)).text;
    assert!(out.contains("1 lane(s) will move"), "{out}");
    assert!(marked(&hub));

    let o = handle_update(&bot, &tg_msg("/hub reset acme/app#5"))
        .unwrap()
        .remove(0);
    let out = tap(&bot, &confirm_id(&o)).text;
    assert!(out.contains("dropped 1"), "{out}");
    assert!(hub.db.hub_lanes_for("acme/app", 5).unwrap().is_empty());
    let events = hub.db.hub_events_for("acme/app", 5).unwrap();
    assert!(events.iter().any(|e| e.kind == "cycle_reset"));
    // The bot's own state db is untouched.
    assert!(bot.db.hub_events_for("acme/app", 5).unwrap().is_empty());
}

#[test]
fn hub_changes_with_a_bad_key_or_a_hub_error_say_what_is_known() {
    let (hub, url) = hub(Some(KEY));
    hub.db
        .hub_replace_issue("acme/app", 5, &[lane(5, "m1")])
        .unwrap();
    let wrong = bot(&url, Some("some-other-key"), "");
    let o = handle_update(&wrong, &tg_msg("/hub reset acme/app 5"))
        .unwrap()
        .remove(0);
    let out = tap(&wrong, &confirm_id(&o)).text;
    assert!(out.contains("refused the key"), "{out}");
    assert!(out.contains("Nothing changed"), "{out}");
    assert_eq!(hub.db.hub_lanes_for("acme/app", 5).unwrap().len(), 1);

    // A 500 may come after the hub changed its state db.
    let broken = serve(
        axum::Router::new().fallback(|_body: axum::body::Bytes| async {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }),
    );
    let bot = bot(&broken, Some(KEY), "");
    let o = handle_update(&bot, &tg_msg("/hub reassign acme/app 5"))
        .unwrap()
        .remove(0);
    let out = tap(&bot, &confirm_id(&o)).text;
    assert!(out.contains("may or may not have applied it"), "{out}");
    assert!(out.contains("/hub cycles"), "{out}");
    assert!(!out.contains("Nothing changed"), "{out}");
}

#[test]
fn the_hub_refuses_a_bad_repo_or_issue() {
    let (shared, _url) = hub(Some(KEY));
    let auth = format!("Bearer {KEY}");
    for body in [
        json!({"command": "reset", "repo": "acme", "issue": 5}),
        json!({"command": "reset", "repo": "acme/app/x", "issue": 5}),
        json!({"command": "reassign", "repo": "acme/app", "issue": 0}),
        json!({"command": "reassign", "repo": "acme/a p", "issue": 5}),
    ] {
        let r = crate::hub_command::receive(&shared, Some(&auth), body.to_string().as_bytes());
        assert_eq!(r.code, 400, "{body}: {:?}", r.body);
    }
}

#[test]
fn single_process_and_hubless_hosts_are_unchanged() {
    // The bot in the hub process answers itself.
    let (hub, _url) = hub(None);
    let out = say(&hub, "/hosts");
    assert!(out.contains("Hub: enabled"), "{out}");
    assert!(!out.contains("from the hub at"), "{out}");
    assert!(!out.contains("not available"), "{out}");

    // A worker with no hub at all.
    let alone = harness_shared_with("");
    alone.role.set(Role::Worker).unwrap();
    let out = say(&alone, "/hosts");
    assert!(out.contains("Hub: off (this host is not a hub)"), "{out}");
    assert!(!out.contains("not available"), "{out}");
    let out = say(&alone, "/hub cycles");
    assert_eq!(out.trim(), "no hub cycles recorded");
}

#[test]
fn hosts_and_hub_commands_run_off_the_poll_thread() {
    for text in ["/hosts", "/hub", "/swarm", "/hub cycles"] {
        assert!(super::super::update_is_slow(&tg_msg(text)), "{text}");
    }
    let cb = json!({"callback_query":{"id":"1","from":{"id":42},"data":"ho:refresh","message":{"message_id":7,"chat":{"id":42,"type":"private"}}}});
    assert!(super::super::update_is_slow(&cb));
}

#[test]
fn a_hub_configured_elsewhere_is_named_not_denied() {
    let cfg = harness_shared_with(
        "[hub_report]\nhub_url = \"https://hub-a.example.net\"\nworker = \"mini\"\n",
    )
    .config
    .read()
    .unwrap()
    .clone();
    let s = crate::hub_command::not_hub_here(&cfg);
    assert!(s.contains("https://hub-a.example.net"), "{s}");
    assert!(!s.contains("not a hub"), "{s}");
}

//! `/drain`, `/undrain` and `/workers` from a bot whose hub runs in another
//! process: the bot forwards to the hub's `POST /hub/command` over real HTTP.

use super::*;
use crate::app::Role;

const KEY: &str = "hub-command-test-key";

/// Serve `router` on a loopback port from a background runtime.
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

    // /workers is the hub's view.
    let out = say(&bot, "/workers");
    assert!(out.contains("m1"), "{out}");
    assert!(out.contains("mini"), "{out}");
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
    let older = serve(axum::Router::new().fallback(|| async { axum::http::StatusCode::NOT_FOUND }));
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
        axum::Router::new().fallback(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }),
    );
    let out = say(&bot(&broken, Some(KEY), ""), "/drain m1");
    assert!(out.contains("may or may not have applied it"), "{out}");
    assert!(!out.contains("Nothing changed"), "{out}");
}

#[test]
fn drain_commands_run_off_the_poll_thread() {
    for text in [
        "/drain m1",
        "/undrain m1",
        "/workers",
        "drain m1",
        "undrain m1",
    ] {
        assert!(super::super::update_is_slow(&tg_msg(text)), "{text}");
    }
    assert!(!super::super::update_is_slow(&tg_msg(
        "drain the queue first"
    )));
}

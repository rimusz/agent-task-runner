//! The bot in the hub service (role `hub`, #447): hub commands run there,
//! task commands and the assistant go to a worker, and nothing that needs a
//! task runner is queued in a process that runs none.

use super::*;
use crate::app::Role;
use commands::{needs_task_runner, HUB_RUNS_NO_TASKS};

const HUB: &str = r#"
[hub]
enabled = true
[[worker]]
name = "m1"
status_url = "http://127.0.0.1:9/m1/status"
[[worker]]
name = "mini"
status_url = "http://127.0.0.1:9/status"
"#;

fn shared_as(role: Role, extra: &str) -> Arc<Shared> {
    std::env::set_var("ATR_TEST_TG_TOKEN", "tok-secret");
    let shared = harness_shared_with(extra);
    shared.role.set(role).unwrap();
    shared
}

fn say(shared: &Shared, text: &str) -> String {
    handle_update(shared, &tg_msg(text)).unwrap().remove(0).text
}

#[test]
fn what_needs_a_task_runner() {
    for t in [
        "/add fix the tests",
        "/code app --pr fix it",
        "/test app #12",
        "/cancel app-3",
        "/retry app-3",
        "/steer app-3 stop",
        "/new",
        "/model claude",
        "/assistant auto",
        "/watch on",
        "/add@mybot fix",
        "hello there",
        "@claude what is up",
        "drain m1",
    ] {
        assert!(needs_task_runner(t, false), "{t}");
    }
    for t in [
        "/workers",
        "/drain m1",
        "/undrain m1",
        "/hub cycles",
        "/hosts",
        "/status",
        "/dashboard",
        "/help",
        "/start",
        "/doctor",
        "/memory",
        "/nosuchcommand",
    ] {
        assert!(!needs_task_runner(t, false), "{t}");
    }
    // Plain text that runs a command is not chat.
    assert!(!needs_task_runner("drain m1", true));
}

#[test]
fn a_hub_bot_answers_task_commands_and_chat_without_queuing_anything() {
    let hub = shared_as(Role::Hub, HUB);
    // Chat and the assistant's commands go to a worker (#447 part 3); none
    // answers here, so nothing is sent and nothing queued.
    for t in ["hello", "@claude hi", "/new"] {
        let out = say(&hub, t);
        assert!(out.contains("your message was not sent"), "{t}: {out}");
        assert_ne!(out, HUB_RUNS_NO_TASKS, "{t}");
    }
    let out = say(&hub, "/watch on");
    assert!(
        out.contains("worker m1") && out.contains("worker mini"),
        "{out}"
    );
    // Task commands go to a worker (#447 part 2); none answers here.
    for t in ["/add fix the flaky test", "/code app fix it"] {
        let out = say(&hub, t);
        assert!(out.contains("nothing was queued"), "{t}: {out}");
    }
    assert!(
        hub.db.list_tasks().unwrap().is_empty(),
        "no task was queued in the hub's process"
    );
    // Slack goes through the same core.
    let outs = handle_slack_message(&hub, "D123", None, "U1", "fix the build").unwrap();
    assert!(
        outs[0].text.contains("your message was not sent"),
        "{}",
        outs[0].text
    );
    assert!(hub.db.list_tasks().unwrap().is_empty());
}

#[test]
fn a_hub_bot_runs_hub_commands_in_its_own_process() {
    let hub = shared_as(Role::Hub, HUB);
    // `/workers` is gone: one line that points to `/hosts`.
    let out = say(&hub, "/workers");
    assert_eq!(out, super::super::commands::WORKERS_GONE);
    // Drain is applied here: no forwarding, no key needed.
    let out = say(&hub, "/drain m1");
    assert!(out.contains("draining m1"), "{out}");
    assert!(hub
        .config
        .read()
        .unwrap()
        .workers
        .iter()
        .any(|w| w.name == "m1" && w.hold));
    // Plain words work too on Telegram.
    let out = say(&hub, "undrain m1");
    assert!(out.contains("takes new lanes"), "{out}");
    assert_ne!(say(&hub, "/help"), HUB_RUNS_NO_TASKS);
}

#[test]
fn single_host_and_worker_bots_are_unchanged() {
    for role in [Role::Both, Role::Worker] {
        let s = shared_as(role, "");
        for t in ["/add fix the flaky test", "hello"] {
            assert_ne!(say(&s, t), HUB_RUNS_NO_TASKS, "{role:?} {t}");
        }
    }
}

/// Telegram's 409 (another poller of this token anywhere, or a webhook) is
/// an error with a longer wait, not the usual quick retry.
#[test]
fn telegram_409_is_a_second_poller_and_waits_longer() {
    let std_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_l.set_nonblocking(true).unwrap();
    let addr = std_l.local_addr().unwrap();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let l = tokio::net::TcpListener::from_std(std_l).unwrap();
                let app = axum::Router::new().fallback(|_body: axum::body::Bytes| async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        axum::Json(json!({
                            "ok": false,
                            "error_code": 409,
                            "description": "Conflict: terminated by other getUpdates request; make sure that only one bot instance is running"
                        })),
                    )
                });
                axum::serve(l, app).await.ok();
            });
    });
    let s = shared_as(Role::Hub, "");
    s.config.write().unwrap().telegram.api_base = format!("http://{addr}");
    match poll_once(&s) {
        PollOutcome::Backoff(Some(secs)) => assert_eq!(secs, CONFLICT_BACKOFF_SECS),
        _ => panic!("409 must back off for CONFLICT_BACKOFF_SECS"),
    }
    let text = conflict_text("getUpdates status 409: Conflict");
    assert!(text.contains("one poller"), "{text}");
    assert!(text.contains("never both"), "{text}");
    assert!(!text.contains("tok-secret"), "{text}");
}

/// A 409 backoff stops once the bot is turned off in the config, so the
/// receiver lock goes well inside `atr service move-bot`'s wait (#477).
#[test]
fn a_backoff_ends_when_the_bot_is_turned_off() {
    let s = shared_as(Role::Worker, "");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // On: the whole (short) backoff is slept.
    assert!(!rt.block_on(backoff_while_on(&s, Duration::from_millis(50))));
    let s2 = s.clone();
    let off = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        s2.config.write().unwrap().telegram.enabled = false;
    });
    let t0 = std::time::Instant::now();
    let early = rt.block_on(backoff_while_on(
        &s,
        Duration::from_secs(CONFLICT_BACKOFF_SECS),
    ));
    off.join().unwrap();
    assert!(early);
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
}

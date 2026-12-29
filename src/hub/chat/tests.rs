//! Task commands from the chat bot in the hub service (#447 part 2), over
//! real HTTP: a hub process (role hub) with its Telegram bot on and worker
//! `m1` (role worker) with its bot off, which takes the commands on
//! `POST /worker/chat` with the same key.

use super::*;
use crate::app::Role;
use crate::db::Db;
use std::sync::{Arc, Mutex};

const TOKEN_ENV: &str = "ATR_TEST_HUB_CHAT_TG_TOKEN";
const KEY: &str = "hub-chat-test-key-0123456789";

fn shared_with(dir: &std::path::Path, extra: &str) -> Arc<Shared> {
    let cfg = crate::config::parse_config_toml(&format!(
        r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
display_timezone = "UTC"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{extra}
"#,
        d = dir.display()
    ))
    .unwrap();
    Shared::from_config(dir.join("config.toml"), cfg).unwrap()
}

/// Serve `router` on a loopback port from a background runtime.
fn serve(router: axum::Router) -> String {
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
                axum::serve(l, router).await.ok();
            });
    });
    format!("http://{addr}")
}

/// A fake Telegram: every request body it got.
fn fake_telegram() -> (String, Arc<Mutex<Vec<String>>>) {
    let got = Arc::new(Mutex::new(Vec::<String>::new()));
    let g = got.clone();
    let app = axum::Router::new().fallback(move |body: axum::body::Bytes| {
        let g = g.clone();
        async move {
            g.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).to_string());
            axum::Json(json!({"ok": true, "result": {"message_id": 501}}))
        }
    });
    (serve(app), got)
}

fn telegram(enabled: bool, api: &str) -> String {
    format!(
        "[telegram]\nenabled = {enabled}\nbot_token_env = \"{TOKEN_ENV}\"\n\
         allowed_chat_ids = [42]\nnotify_interval = \"1s\"\ndaily_summary = \"\"\n\
         report_back = true\napi_base = \"{api}\"\n"
    )
}

struct Mesh {
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    hub: Arc<Shared>,
    worker: Arc<Shared>,
    worker_url: String,
    /// What the hub's bot sent to Telegram.
    hub_tg: Arc<Mutex<Vec<String>>>,
    /// What the worker sent to Telegram itself.
    worker_tg: Arc<Mutex<Vec<String>>>,
}

/// A hub with its bot on and the key set, and worker `m1` with its bot off,
/// repo `app`, the same key, reporting to the hub.
fn mesh() -> Mesh {
    mesh_with("")
}

/// [`mesh`] with `worker_extra` at the end of the worker's config.
fn mesh_with(worker_extra: &str) -> Mesh {
    std::env::set_var(TOKEN_ENV, "tok-hub-chat");
    let (hd, wd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let key = hd.path().join("hub-command.token");
    std::fs::write(&key, format!("{KEY}\n")).unwrap();
    let (hub_api, hub_tg) = fake_telegram();
    let hub = shared_with(
        hd.path(),
        &format!(
            "{}[slack]\nenabled = false\n\
             [hub]\nenabled = true\ncommand_token_file = \"{k}\"\n\
             [[worker]]\nname = \"m1\"\nstatus_url = \"http://127.0.0.1:1/status\"\n",
            telegram(true, &hub_api),
            k = key.display()
        ),
    );
    hub.serve.role.set(Role::Hub).unwrap();
    let hub_url = serve(crate::http::router(hub.clone()));
    let (worker_api, worker_tg) = fake_telegram();
    let worker = shared_with(
        wd.path(),
        &format!(
            "{}[slack]\nenabled = false\n\
             [hub_report]\nhub_url = \"{hub_url}\"\nworker = \"m1\"\ncommand_token_file = \"{k}\"\n\
             [[repo]]\nname = \"app\"\npath = \"{d}\"\ngithub = \"example/app-repo\"\nenabled = true\n{worker_extra}",
            telegram(false, &worker_api),
            k = key.display(),
            d = wd.path().display()
        ),
    );
    worker.serve.role.set(Role::Worker).unwrap();
    let worker_url = serve(crate::http::router(worker.clone()));
    hub.config.write().workers[0].status_url = format!("{worker_url}/status");
    Mesh {
        _dirs: (hd, wd),
        hub,
        worker,
        worker_url,
        hub_tg,
        worker_tg,
    }
}

fn tg_msg(text: &str) -> Value {
    json!({"message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "text": text}})
}

fn tg_reply(text: &str, to: i64) -> Value {
    json!({"message": {"chat": {"id": 42, "type": "private"}, "from": {"id": 42}, "text": text,
        "reply_to_message": {"message_id": to}}})
}

fn tg_tap(data: &str) -> Value {
    json!({"callback_query": {"id": "cb1", "data": data, "from": {"id": 42},
        "message": {"message_id": 77, "chat": {"id": 42, "type": "private"}}}})
}

fn say(shared: &Shared, update: &Value) -> Vec<Outgoing> {
    crate::telegram::handle_update(shared, update).unwrap()
}

/// The `callback_data` of every button in `o`.
fn buttons(o: &Outgoing) -> Vec<String> {
    o.markup
        .as_ref()
        .and_then(|m| m.get("inline_keyboard"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|b| b.get("callback_data").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

/// The hub's button whose worker data starts with `prefix`.
fn button(db: &Db, o: &Outgoing, prefix: &str) -> String {
    buttons(o)
        .into_iter()
        .find(|d| kept_callback(db, d).is_some_and(|(_, w)| w.starts_with(prefix)))
        .unwrap_or_else(|| panic!("no {prefix} button in {o:?}"))
}

#[test]
fn a_hub_bot_queues_a_task_on_the_worker_through_a_confirm_card() {
    let m = mesh();
    let outs = say(&m.hub, &tg_msg("/add app fix the flaky test"));
    assert_eq!(outs.len(), 1, "{outs:?}");
    assert!(
        outs[0].text.contains("Queue this task?"),
        "{}",
        outs[0].text
    );
    assert!(outs[0].text.contains("repo app"), "{}", outs[0].text);
    // The worker's Confirm buttons are kept on the hub, for m1.
    let all = buttons(&outs[0]);
    assert!(
        !all.is_empty() && all.iter().all(|d| d.starts_with(CB_PREFIX)),
        "{all:?}"
    );
    let yes = button(&m.hub.db, &outs[0], "y:");
    assert_eq!(kept_callback(&m.hub.db, &yes).unwrap().0, "m1");
    // Nothing queued anywhere before the tap.
    assert!(m.worker.db.list_tasks().unwrap().is_empty());

    let outs = say(&m.hub, &tg_tap(&yes));
    assert!(outs[0].text.contains("queued"), "{outs:?}");
    assert_eq!(
        outs[0].edit_message_id,
        Some(77),
        "the card is edited in place"
    );
    let tasks = m.worker.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1, "queued on the worker");
    let t = &tasks[0];
    assert_eq!(t.source_kind, "telegram");
    assert_eq!(
        t.output_spec, "42",
        "the task answers the chat it came from"
    );
    assert!(
        m.hub.db.list_tasks().unwrap().is_empty(),
        "the hub runs no tasks"
    );

    // A key command finds the task's worker (the only one here) and the card
    // it sends back is bound to `m1/<key>` for replies.
    let outs = say(&m.hub, &tg_msg(&format!("/task {}", t.key)));
    assert!(outs[0].text.contains(&t.key), "{outs:?}");
    assert_eq!(
        outs[0].task_key.as_deref(),
        Some(format!("m1/{}", t.key).as_str())
    );
    // `<worker>/<key>` names the worker outright.
    let outs = say(&m.hub, &tg_msg(&format!("/retry m1/{}", t.key)));
    assert!(
        outs[0].text.contains(&format!("Retry {}", t.key)),
        "{outs:?}"
    );
    assert!(buttons(&outs[0]).iter().all(|d| d.starts_with(CB_PREFIX)));

    // A reply to a message the hub sent for that task goes to the worker.
    m.hub
        .db
        .meta_set("tg_msg_task:42:600", &format!("m1/{}", t.key))
        .unwrap();
    let outs = say(&m.hub, &tg_reply("also update the docs", 600));
    assert!(outs[0].text.contains("Follow-up queued"), "{outs:?}");
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
}

#[test]
fn slack_from_a_hub_bot_goes_to_the_worker_and_the_task_answers_that_dm() {
    let m = mesh();
    let outs = crate::telegram::handle_slack_message(
        &m.hub,
        "D123",
        None,
        "U1",
        "/code app fix the build",
    )
    .unwrap();
    assert!(!buttons(&outs[0]).is_empty(), "{outs:?}");
    let yes = button(&m.hub.db, &outs[0], "y:");
    let outs =
        crate::telegram::handle_slack_callback(&m.hub, "D123", None, "U1", &yes, true).unwrap();
    assert!(outs[0].text.contains("queued"), "{outs:?}");
    let tasks = m.worker.db.list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].source_kind, "slack");
    assert_eq!(tasks[0].output_spec, "D123");
}

#[test]
fn a_down_worker_queues_nothing_and_says_so() {
    let m = mesh();
    // The hub read m1 once (it has repo app), then m1 went away.
    let st = m.worker.status_json();
    m.hub
        .fleet
        .hub_view
        .note("m1", Ok(&st), jiff::Timestamp::now());
    m.hub.config.write().workers[0].status_url = "http://127.0.0.1:1/status".into();
    let outs = say(&m.hub, &tg_msg("/add app fix it"));
    assert!(
        outs[0].text.contains("worker m1 is not reachable"),
        "{}",
        outs[0].text
    );
    assert!(
        outs[0].text.contains("Nothing was queued"),
        "{}",
        outs[0].text
    );
    // A button for it: nothing changed, and the tap says so.
    let data = keep_callback(&m.hub.db, "m1", "y:1");
    let outs = say(&m.hub, &tg_tap(&data));
    assert!(outs[0].text.contains("Nothing changed"), "{}", outs[0].text);
    assert_eq!(outs[0].callback_toast.as_deref(), Some("Not sent"));
    // Once the hub knows it is down, a repo command names it before sending.
    let _ = views(&m.hub);
    m.hub
        .fleet
        .hub_view
        .note("m1", Err("GET: connection refused"), jiff::Timestamp::now());
    let outs = say(&m.hub, &tg_msg("/add app fix it"));
    assert!(
        outs[0].text.contains("is not reachable"),
        "{}",
        outs[0].text
    );
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
}

#[test]
fn key_trouble_and_an_older_worker_change_nothing() {
    let m = mesh();
    // No key on the hub.
    m.hub.config.write().hub.command_token_file = None;
    let out = say(&m.hub, &tg_msg("/retry app-1")).remove(0).text;
    assert!(out.contains("[hub] command_token_file"), "{out}");
    assert!(out.contains("Nothing was sent"), "{out}");
    // A different key on the worker.
    let other = m._dirs.1.path().join("other.token");
    std::fs::write(&other, "another-key").unwrap();
    let key = m._dirs.0.path().join("hub-command.token");
    m.hub.config.write().hub.command_token_file = Some(key);
    m.worker.config.write().hub_report.command_token_file = Some(other);
    let out = say(&m.hub, &tg_msg("/retry app-1")).remove(0).text;
    assert!(out.contains("refused the key"), "{out}");
    // An older worker has no /worker/chat. Drain the POST body before replying
    // 404 so macOS does not RST ureq mid-read.
    let old = serve(
        axum::Router::new()
            .fallback(|_body: axum::body::Bytes| async { axum::http::StatusCode::NOT_FOUND }),
    );
    m.hub.config.write().workers[0].status_url = format!("{old}/status");
    let out = say(&m.hub, &tg_msg("/retry app-1")).remove(0).text;
    assert!(out.contains("an older atr"), "{out}");
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
}

#[test]
fn the_worker_route_takes_only_task_commands_with_the_key() {
    let m = mesh();
    let post = |auth: Option<&str>, body: Value| -> (u16, Value) {
        let mut r = ureq::post(&format!("{}{ROUTE}", m.worker_url));
        if let Some(a) = auth {
            r = r.set("Authorization", a);
        }
        match r.send_json(body) {
            Ok(resp) => (resp.status(), resp.into_json().unwrap()),
            Err(ureq::Error::Status(c, resp)) => (c, resp.into_json().unwrap()),
            Err(e) => panic!("{e}"),
        }
    };
    let msg = |text: &str| json!({"kind": "message", "chat": 42, "text": text});
    let bearer = format!("Bearer {KEY}");
    assert_eq!(post(None, msg("/task x")).0, 401);
    assert_eq!(post(Some("Bearer nope"), msg("/task x")).0, 401);
    // Not a task command: a hub key does not change this worker's config.
    let (code, body) = post(Some(&bearer), msg("/config set telegram.enabled true"));
    assert_eq!(code, 400, "{body}");
    // A chat this worker does not know.
    let (code, body) = post(
        Some(&bearer),
        json!({"kind": "message", "chat": 7, "text": "/task x"}),
    );
    assert_eq!(code, 403, "{body}");
    assert!(body["error"].as_str().unwrap().contains("allowed_chat_ids"));
    let (code, body) = post(Some(&bearer), msg("/task nosuch-1"));
    assert_eq!(code, 200, "{body}");
    assert!(body["outgoing"][0]["text"]
        .as_str()
        .unwrap()
        .contains("unknown task"));
    // A worker without the key takes nothing.
    m.worker.config.write().hub_report.command_token_file = None;
    assert_eq!(post(Some(&bearer), msg("/task x")).0, 503);
}

/// One report from the worker to the hub; its answer.
fn report_once(m: &Mesh) -> Value {
    let cfg = m.worker.config.snapshot();
    crate::hub_report::report_now_for_test(&m.worker, &cfg).unwrap()
}

fn task(key: &str) -> crate::db::Task {
    crate::db::Task {
        key: key.into(),
        ..crate::db::Task::default()
    }
}

#[test]
fn a_task_reply_goes_back_through_the_hubs_bot_with_its_buttons() {
    let m = mesh();
    let reply = report_once(&m);
    assert_eq!(reply["chat_replies"], json!(["telegram"]), "{reply}");
    let wcfg = m.worker.config.snapshot();
    assert!(crate::hub_report::hub_sends_replies(
        &wcfg,
        &m.worker.db,
        "tg:42"
    ));
    // The hub's Slack bot is off: a Slack reply stays with the worker.
    assert!(!crate::hub_report::hub_sends_replies(
        &wcfg,
        &m.worker.db,
        "sl:D1"
    ));
    let markup = json!({"inline_keyboard": [[{"text": "Retry", "callback_data": "rt:app-7"}]]});
    assert!(crate::hub_report::leave_reply_to_hub(
        &m.worker.db,
        &m.worker.fleet,
        &wcfg,
        &task("app-7"),
        "tg:42",
        "MARK-REPLY app-7 finished",
        Some(&markup),
    ));
    let reply = report_once(&m);
    assert_eq!(
        reply["alerts_stored"].as_array().unwrap().len(),
        1,
        "{reply}"
    );
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = m.hub_tg.lock().unwrap().clone();
    let msg = sent
        .iter()
        .find(|b| b.contains("MARK-REPLY"))
        .unwrap_or_else(|| panic!("the hub's bot did not send it: {sent:?}"));
    assert!(
        msg.contains(CB_PREFIX) && !msg.contains("rt:app-7"),
        "{msg}"
    );
    // Bound to m1's task, so a reply to it goes back to m1.
    assert_eq!(
        m.hub.db.meta_get("tg_msg_task:42:501").unwrap().as_deref(),
        Some("m1/app-7")
    );
    assert!(!m
        .worker_tg
        .lock()
        .unwrap()
        .iter()
        .any(|b| b.contains("MARK-REPLY")));
    // `/retry app-7` now knows its worker without asking.
    assert_eq!(resolve_key(&m.hub, "app-7").unwrap().0.name, "m1");

    // A chat the hub's bot may not write to: refused, sent by the worker.
    assert!(crate::hub_report::leave_reply_to_hub(
        &m.worker.db,
        &m.worker.fleet,
        &wcfg,
        &task("app-8"),
        "tg:999",
        "MARK-ELSEWHERE",
        None,
    ));
    let reply = report_once(&m);
    assert_eq!(
        reply["alerts_refused"].as_array().unwrap().len(),
        1,
        "{reply}"
    );
}

#[test]
fn a_reply_the_hub_does_not_take_is_sent_by_the_worker_when_the_hub_is_down() {
    let m = mesh();
    report_once(&m);
    let wcfg = m.worker.config.snapshot();
    assert!(crate::hub_report::leave_reply_to_hub(
        &m.worker.db,
        &m.worker.fleet,
        &wcfg,
        &task("app-9"),
        "tg:42",
        "MARK-LATE app-9 finished",
        None,
    ));
    // The hub goes down and the reply waits past the fallback.
    crate::hub_report::age_held_for_test(&m.worker.db, 3600);
    m.worker.config.write().hub_report.hub_url = "http://127.0.0.1:1".into();
    let cfg = m.worker.config.snapshot();
    assert!(crate::hub_report::report_now_for_test(&m.worker, &cfg).is_err());
    let sent = m.worker_tg.lock().unwrap().clone();
    assert!(
        sent.iter().any(|b| b.contains("MARK-LATE")),
        "the worker sent it itself: {sent:?}"
    );
}

#[test]
fn single_host_and_worker_bots_do_not_hand_anything_over() {
    let m = mesh();
    // A worker's own process never routes.
    assert!(!routes_here(&m.worker.config, &m.worker.serve));
    let d = tempfile::tempdir().unwrap();
    let both = shared_with(
        d.path(),
        "[hub]\nenabled = true\n[[worker]]\nname = \"local\"\nlocal = true\n",
    );
    both.serve.role.set(Role::Both).unwrap();
    assert!(!routes_here(&both.config, &both.serve));
    assert!(routes_here(&m.hub.config, &m.hub.serve));
    // A worker without `[hub_report] command_token_file` keeps chat intake
    // tied to its own bot.
    let mut cfg = m.worker.config.snapshot();
    assert!(cfg.intake_allows(crate::task::SourceKind::Telegram));
    cfg.hub_report.command_token_file = None;
    assert!(!cfg.intake_allows(crate::task::SourceKind::Telegram));
}

#[test]
fn routing_pieces() {
    assert_eq!(route_of("/add"), Some(Route::Repo));
    assert_eq!(route_of("/approve"), Some(Route::Key));
    assert_eq!(route_of("/status"), None);
    assert_eq!(route_of("/watch"), None);
    assert_eq!(
        repo_word("/add", "--provider grok --check-only app do it"),
        Some("app".into())
    );
    assert_eq!(repo_word("/add", "\u{2014}pr app x"), Some("app".into()));
    assert_eq!(
        repo_word("/test", "https://github.com/example/app-repo/issues/4"),
        Some("example/app-repo".into())
    );
    assert_eq!(repo_word("/code", ""), None);
    assert_eq!(
        worker_base("https://m1.example.com/status"),
        "https://m1.example.com"
    );
    assert_eq!(
        worker_base("http://127.0.0.1:8080/x/status/"),
        "http://127.0.0.1:8080/x"
    );
    assert_eq!(worker_base("https://h:9/other"), "https://h:9");

    let w = |name: &str, hold: bool| WorkerEntry {
        name: name.into(),
        label: format!("atr:{name}"),
        status_url: String::new(),
        local: false,
        capabilities: vec![],
        preferred_capabilities: vec![],
        proof: true,
        daytime_only: false,
        window: None,
        window_raw: String::new(),
        runner_lock: false,
        enabled: true,
        drain: false,
        hold,
        aliases: vec![],
        timezone: String::new(),
        weekends: true,
    };
    let st = |repos: &[&str], running: usize| {
        json!({
            "repos": repos.iter().map(|r| json!({"name": r, "github": format!("example/{r}"), "enabled": true, "mode": "direct"})).collect::<Vec<_>>(),
            "tasks": (0..running).map(|i| json!({"key": format!("t{i}"), "status": "running"})).collect::<Vec<_>>(),
        })
    };
    let v = |name: &str, hold: bool, repos: &[&str], running: usize| View {
        worker: w(name, hold),
        status: Some(st(repos, running)),
        error: String::new(),
        misses: 0,
    };
    // The lighter of two workers with the repo; by GitHub slug too.
    let views = vec![
        v("a", false, &["app"], 3),
        v("b", false, &["app", "web"], 1),
    ];
    let name = |p: Pick| match p {
        Pick::Worker(w) => w.name,
        Pick::Picker(n) => format!("picker {n:?}"),
        Pick::Refuse(r) => format!("refused {r}"),
    };
    assert_eq!(name(pick_for_repo(&views, "/add", Some("app"), false)), "b");
    assert_eq!(
        name(pick_for_repo(&views, "/add", Some("example/web"), false)),
        "b"
    );
    // Answer-only `/add`: the lightest worker.
    assert_eq!(
        name(pick_for_repo(&views, "/add", Some("explain"), false)),
        "b"
    );
    // A bare `/code` with two workers is a picker over both.
    assert!(name(pick_for_repo(&views, "/code", None, true)).starts_with("picker"));
    assert!(name(pick_for_repo(&views, "/code", Some("nope"), false)).contains("No worker has"));
    // A repo only a held worker has: refused, never sent elsewhere.
    let views = vec![v("a", true, &["app"], 0), v("b", false, &["web"], 0)];
    let out = name(pick_for_repo(&views, "/add", Some("app"), false));
    assert!(
        out.starts_with("refused") && out.contains("drained or held"),
        "{out}"
    );
}

#[test]
fn status_on_a_hub_bot_lists_the_workers_tasks() {
    let m = mesh();
    let outs = say(&m.hub, &tg_msg("/add app fix the flaky test"));
    let yes = button(&m.hub.db, &outs[0], "y:");
    say(&m.hub, &tg_tap(&yes));
    let key = m.worker.db.list_tasks().unwrap()[0].key.clone();
    let text: String = say(&m.hub, &tg_msg("/status"))
        .iter()
        .map(|o| o.text.clone())
        .collect();
    assert!(
        text.contains("Other hosts") && text.contains("m1"),
        "{text}"
    );
    assert!(text.contains(&key), "{text}");
}

#[test]
fn the_hubs_owner_list_holds_for_what_it_hands_over() {
    let m = mesh();
    // A Confirm button the worker made, kept before the owner list is set.
    let outs = say(&m.hub, &tg_msg("/add app fix the flaky test"));
    let yes = button(&m.hub.db, &outs[0], "y:");
    {
        let mut cfg = m.hub.config.write();
        cfg.telegram.agent.enabled = true;
        cfg.telegram.agent.owners = vec![crate::config::Owner {
            name: "the owner".into(),
            telegram: 7,
            slack: String::new(),
        }];
    }
    // Chat 42 is allowed but not an owner: nothing that changes a task is sent.
    let out = say(&m.hub, &tg_msg("/add app fix it")).remove(0);
    assert!(out.text.contains("only an owner"), "{}", out.text);
    let out = say(&m.hub, &tg_tap(&yes)).remove(0);
    assert_eq!(
        out.callback_toast.as_deref(),
        Some(crate::telegram::OWNER_ONLY_TOAST)
    );
    m.hub.db.meta_set("tg_msg_task:42:601", "m1/app-1").unwrap();
    let out = say(&m.hub, &tg_reply("go on", 601)).remove(0);
    assert!(out.text.contains("only an owner"), "{}", out.text);
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
    // Reading is fine.
    let out = say(&m.hub, &tg_msg("/task nosuch-1")).remove(0);
    assert!(out.text.contains("unknown task"), "{}", out.text);
}

#[test]
fn test_with_an_issue_for_a_hub_repo_is_labelled_on_the_hub() {
    let m = mesh();
    {
        let dir = m._dirs.0.path().to_path_buf();
        let mut cfg = m.hub.config.write();
        let extra = crate::config::parse_config_toml(&format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/x.db"
worktree_root = "{d}/work"
[telegram.agent]
enabled = true
allow_issue_labels = true
[telegram.agent.memory]
enabled = false
[hub]
enabled = true
intake_labels = ["atr:go", "atr:test"]
proof_labels = ["atr:test"]
proof_class_label = "atr:test"
[[worker]]
name = "m1"
status_url = "http://127.0.0.1:1/status"
[[repo]]
name = "app"
path = "{d}"
github = "example/app-repo"
enabled = true
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
"#,
            d = dir.display()
        ))
        .unwrap();
        cfg.telegram.agent = extra.telegram.agent.clone();
        cfg.hub.intake_labels = extra.hub.intake_labels.clone();
        cfg.hub.proof_labels = extra.hub.proof_labels.clone();
        cfg.hub.proof_class_label = extra.hub.proof_class_label.clone();
        cfg.repos = extra.repos.clone();
    }
    for t in [
        "/test app #12",
        "/test example/app-repo #12",
        "/test https://github.com/example/app-repo/issues/12",
    ] {
        let out = say(&m.hub, &tg_msg(t)).remove(0);
        assert!(out.text.contains("Trigger hub proof?"), "{t}: {}", out.text);
        assert!(out.text.contains("example/app-repo#12"), "{}", out.text);
        // The hub's own Confirm card: not a worker's button.
        assert!(buttons(&out)
            .iter()
            .all(|d| d.starts_with("y:") || d.starts_with("n:")));
    }
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
    assert!(m.hub.db.list_tasks().unwrap().is_empty());
    // A repo the hub does not know still goes to the worker.
    let out = say(&m.hub, &tg_msg("/test web #3")).remove(0);
    assert!(!out.text.contains("Trigger hub proof?"), "{}", out.text);
}

#[test]
fn two_replies_of_one_task_held_at_once_both_reach_the_chat() {
    let m = mesh();
    report_once(&m);
    let wcfg = m.worker.config.snapshot();
    // The answer, then the report-back line, in the same millisecond.
    for text in ["MARK-TWO-A answer", "MARK-TWO-B failed"] {
        assert!(crate::hub_report::leave_reply_to_hub(
            &m.worker.db,
            &m.worker.fleet,
            &wcfg,
            &task("app-11"),
            "tg:42",
            text,
            None,
        ));
    }
    let reply = report_once(&m);
    assert_eq!(
        reply["alerts_stored"].as_array().unwrap().len(),
        2,
        "{reply}"
    );
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = m.hub_tg.lock().unwrap().clone();
    for mark in ["MARK-TWO-A", "MARK-TWO-B"] {
        assert!(sent.iter().any(|b| b.contains(mark)), "{mark}: {sent:?}");
    }
}

/// #673: an item question carries its bot; the hub sends it only while the
/// chat is still that bot's in the hub's config.
#[test]
fn an_item_question_for_a_chat_of_another_bot_is_not_sent_by_the_hub() {
    let m = mesh();
    report_once(&m);
    let wcfg = m.worker.config.snapshot();
    // Chat 42 is the default assistant's on the hub (no roster there).
    for (text, bot) in [("MARK-ITEM-KEEP", ""), ("MARK-ITEM-MOVED", "alpha")] {
        assert!(crate::hub_report::leave_item_question_to_hub(
            &m.worker, &wcfg, "tg:42", text, None, bot,
        ));
    }
    let reply = report_once(&m);
    assert_eq!(
        reply["alerts_stored"].as_array().unwrap().len(),
        2,
        "{reply}"
    );
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = m.hub_tg.lock().unwrap().clone();
    assert!(
        sent.iter().any(|b| b.contains("MARK-ITEM-KEEP")),
        "{sent:?}"
    );
    assert!(
        !sent.iter().any(|b| b.contains("MARK-ITEM-MOVED")),
        "{sent:?}"
    );
    // Dropped, not kept for another try.
    let left = m.hub.db.meta_with_prefix("chat_outbox:").unwrap();
    assert!(left.is_empty(), "{left:?}");
}

/// #673: a roster bot's reminder from a worker is held for the hub with its
/// bot; the hub sends it only while the chat is that bot's in its config.
#[test]
fn a_roster_bots_reminder_is_held_with_its_bot_and_dropped_if_the_chat_moved() {
    let m = mesh();
    report_once(&m);
    let alpha = crate::config::AssistantBot {
        name: "alpha".into(),
        telegram_chats: vec![42],
        ..Default::default()
    };
    m.worker.config.write().telegram.bots.push(alpha.clone());
    let remind = |text: &str| {
        let id = m
            .worker
            .db
            .automation_create_for(
                "alpha",
                crate::automations::Kind::Remind,
                "",
                "x",
                "tg:42",
                None,
            )
            .unwrap();
        let a = m.worker.db.automation_get(id).unwrap().unwrap();
        let wcfg = m.worker.config.snapshot();
        crate::telegram::send_automation(&m.worker, &wcfg, &a, text);
    };
    // Chat 42 is the default assistant's on the hub: dropped there.
    remind("MARK-AUTO-MOVED");
    assert_eq!(held_replies(&m), 1);
    report_once(&m);
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = m.hub_tg.lock().unwrap().clone();
    assert!(
        !sent.iter().any(|b| b.contains("MARK-AUTO-MOVED")),
        "{sent:?}"
    );
    // The hub has alpha on chat 42 too: sent.
    m.hub.config.write().telegram.bots.push(alpha);
    remind("MARK-AUTO-KEEP");
    report_once(&m);
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let sent = m.hub_tg.lock().unwrap().clone();
    assert!(
        sent.iter().any(|b| b.contains("MARK-AUTO-KEEP")),
        "{sent:?}"
    );
}

#[test]
fn a_report_keeps_only_the_task_cards_own_buttons_for_that_task() {
    let m = mesh();
    report_once(&m);
    let wcfg = m.worker.config.snapshot();
    let markup = json!({"inline_keyboard": [
        [{"text": "Retry", "callback_data": "rt:app-12"},
         {"text": "Confirm", "callback_data": "y:3"}],
        [{"text": "Stop", "callback_data": "ix:app-12"},
         {"text": "Other", "callback_data": "cn:app-99"}],
        [{"text": "PR", "url": "https://github.com/example/app-repo/pull/3"}],
    ]});
    assert!(crate::hub_report::leave_reply_to_hub(
        &m.worker.db,
        &m.worker.fleet,
        &wcfg,
        &task("app-12"),
        "tg:42",
        "MARK-BUTTONS",
        Some(&markup),
    ));
    report_once(&m);
    let hcfg = m.hub.config.snapshot();
    crate::hub_report::flush_chat_alerts(&m.hub, &hcfg);
    let kept: Vec<String> = m
        .hub
        .db
        .meta_with_prefix(META_CB)
        .unwrap()
        .into_iter()
        .filter_map(|(_, raw)| serde_json::from_str::<Value>(&raw).ok())
        .filter_map(|v| v["d"].as_str().map(str::to_string))
        .collect();
    assert_eq!(kept, vec!["rt:app-12".to_string()]);
    let sent = m.hub_tg.lock().unwrap().clone();
    let msg = sent.iter().find(|b| b.contains("MARK-BUTTONS")).unwrap();
    assert!(msg.contains("app-repo/pull/3"), "the link stays: {msg}");
    // A report never tells the hub which worker has a task.
    assert!(m
        .hub
        .db
        .meta_get(&format!("{META_TASK}app-12"))
        .unwrap()
        .is_none());

    // The filter itself: long keys use the task card's token form.
    let key = "a".repeat(80);
    let long = crate::hub_report::task_buttons_only_for_test(
        &json!({"inline_keyboard": [[{"text": "T", "callback_data": "tk:#0000000000000000"}]]}),
        &key,
    );
    assert!(long.is_none(), "a token for another key is dropped");
}

#[test]
fn a_workers_status_wins_over_a_note_for_a_task_key() {
    let m = mesh();
    // m1 lists the task; a stale note names another worker.
    m.worker.db.upsert_task("app-21", "/repo", None).unwrap();
    let m2 = WorkerEntry {
        name: "m2".into(),
        status_url: "http://127.0.0.1:1/status".into(),
        ..m.hub.config.read().workers[0].clone()
    };
    m.hub.config.write().workers.push(m2);
    note_task(&m.hub.db, "m2", "app-21");
    let (w, key) = resolve_key(&m.hub, "app-21").unwrap();
    assert_eq!((w.name.as_str(), key.as_str()), ("m1", "app-21"));
    // A key no /status lists: the note (from a worker's own answer) decides.
    note_task(&m.hub.db, "m2", "gone-1");
    assert_eq!(resolve_key(&m.hub, "gone-1").unwrap().0.name, "m2");
}

fn held_replies(m: &Mesh) -> usize {
    m.worker.db.meta_with_prefix("hub_alert:").unwrap().len()
}

#[test]
fn a_long_log_from_a_worker_is_sent_by_the_hubs_bot() {
    let m = mesh();
    m.worker.db.upsert_task("app-31", "/repo", None).unwrap();
    let long = format!("MARK-LOG-START\n{}", "line of output\n".repeat(400));
    m.worker
        .db
        .set_task_result("app-31", &long, "", None)
        .unwrap();
    let data = keep_callback(&m.hub.db, "m1", "dl:app-31");
    let outs = say(&m.hub, &tg_tap(&data));
    assert_eq!(outs[0].text, "📎 app-31.md attached", "{outs:?}");
    let hub = m.hub_tg.lock().unwrap().clone();
    assert!(
        hub.iter().any(|b| b.contains("MARK-LOG-START")),
        "the hub's bot sent the file"
    );
    assert!(
        !m.worker_tg
            .lock()
            .unwrap()
            .iter()
            .any(|b| b.contains("MARK-LOG-START")),
        "the worker sends nothing itself"
    );
    // Slack gets the start of it, and says it is shortened.
    let outs =
        crate::telegram::handle_slack_callback(&m.hub, "D123", None, "U1", &data, true).unwrap();
    assert!(outs[0].text.contains("MARK-LOG-START"), "{outs:?}");
    assert!(outs[0].text.contains("shortened"), "{outs:?}");
}

#[test]
fn a_reply_the_worker_cannot_send_is_kept_and_one_it_sends_has_no_buttons() {
    let m = mesh();
    report_once(&m);
    let wcfg = m.worker.config.snapshot();
    let markup = json!({"inline_keyboard": [[{"text": "Retry", "callback_data": "rt:app-41"}]]});
    assert!(crate::hub_report::leave_reply_to_hub(
        &m.worker.db,
        &m.worker.fleet,
        &wcfg,
        &task("app-41"),
        "tg:42",
        "MARK-KEPT app-41 finished",
        Some(&markup),
    ));
    // The hub goes down past the fallback, and this worker has no bot token.
    crate::hub_report::age_held_for_test(&m.worker.db, 3600);
    {
        let mut cfg = m.worker.config.write();
        cfg.hub_report.hub_url = "http://127.0.0.1:1".into();
        cfg.telegram.bot_token_env = "ATR_TEST_HUB_CHAT_NO_SUCH_TOKEN".into();
    }
    let cfg = m.worker.config.snapshot();
    assert!(crate::hub_report::report_now_for_test(&m.worker, &cfg).is_err());
    assert_eq!(held_replies(&m), 1, "kept: nobody sent it");
    assert!(!m
        .worker_tg
        .lock()
        .unwrap()
        .iter()
        .any(|b| b.contains("MARK-KEPT")));
    // With a token it goes out from here, without the hub's buttons.
    m.worker.config.write().telegram.bot_token_env = TOKEN_ENV.into();
    let cfg = m.worker.config.snapshot();
    assert!(crate::hub_report::report_now_for_test(&m.worker, &cfg).is_err());
    let sent = m.worker_tg.lock().unwrap().clone();
    let msg = sent
        .iter()
        .find(|b| b.contains("MARK-KEPT"))
        .unwrap_or_else(|| panic!("sent from the worker: {sent:?}"));
    assert!(
        !msg.contains("rt:app-41") && !msg.contains("reply_markup"),
        "{msg}"
    );
    assert_eq!(held_replies(&m), 0);
}

#[test]
fn the_key_goes_only_to_a_plain_base_url() {
    use crate::hub_command::safe_url;
    assert!(safe_url("https://m1.example.com"));
    assert!(safe_url("http://127.0.0.1:7421"));
    assert!(!safe_url("http://127.0.0.1:7421@other.example.com"));
    assert!(!safe_url("https://user@m1.example.com"));
    assert!(!safe_url("http://other.example.com"));
    assert!(!safe_url("https://m1.example.com?x=1"));
}

#[test]
fn a_repo_named_by_its_github_slug_reaches_the_worker_by_its_name() {
    let m = mesh();
    let outs = say(&m.hub, &tg_msg("/add example/app-repo fix the flaky test"));
    assert!(outs[0].text.contains("workspace: repo app"), "{outs:?}");
    assert!(outs[0].text.contains("fix the flaky test"), "{outs:?}");
    assert!(!outs[0].text.contains("example/app-repo fix"), "{outs:?}");
    let outs = say(
        &m.hub,
        &tg_msg("/add --provider claude example/app-repo\nline one\nline two"),
    );
    assert!(outs[0].text.contains("workspace: repo app"), "{outs:?}");
    let outs = say(&m.hub, &tg_msg("/code Example/App-Repo fix the flaky test"));
    assert!(!outs[0].text.contains("Name a repo first"), "{outs:?}");
    assert!(outs[0].text.contains("Repo: <b>app</b>"), "{outs:?}");
    let outs = say(&m.hub, &tg_msg("/test example/app-repo #5"));
    assert!(!outs[0].text.contains("Name a repo first"), "{outs:?}");
    assert!(outs[0].text.contains("hub proof"), "{outs:?}");
    // A bare key command gets its usage, not "runs no tasks".
    let outs = say(&m.hub, &tg_msg("/retry"));
    assert!(outs[0].text.starts_with("Usage: /retry"), "{outs:?}");
    assert!(m.worker.db.list_tasks().unwrap().is_empty());
}

#[test]
fn only_the_repo_word_is_rewritten() {
    let v = View {
        worker: WorkerEntry {
            name: "m1".into(),
            label: "atr:m1".into(),
            status_url: String::new(),
            local: false,
            capabilities: vec![],
            preferred_capabilities: vec![],
            proof: true,
            daytime_only: false,
            window: None,
            window_raw: String::new(),
            runner_lock: false,
            enabled: true,
            drain: false,
            hold: false,
            aliases: vec![],
            timezone: String::new(),
            weekends: true,
        },
        status: Some(json!({"repos": [{"name": "app", "github": "example/app-repo"}]})),
        error: String::new(),
        misses: 0,
    };
    let w = v.worker.clone();
    let views = [v];
    let go = |cmd: &str| {
        let (word, rest) = cmd.split_once(' ').unwrap();
        named_for(&views, &w, word, rest, cmd)
    };
    assert_eq!(
        go("/add example/app-repo fix example/app-repo docs"),
        "/add app fix example/app-repo docs"
    );
    assert_eq!(
        go("/add --model x example/app-repo a\nb"),
        "/add --model x app a\nb"
    );
    assert_eq!(go("/add app fix"), "/add app fix");
    assert_eq!(
        go("/test https://github.com/example/app-repo/issues/5"),
        "/test https://github.com/example/app-repo/issues/5"
    );
    assert_eq!(go("/add other/repo fix"), "/add other/repo fix");
}

#[test]
fn a_task_queued_through_the_hub_is_found_at_once_with_two_workers() {
    let m = mesh();
    let m2 = WorkerEntry {
        name: "m2".into(),
        status_url: "http://127.0.0.1:1/status".into(),
        ..m.hub.config.read().workers[0].clone()
    };
    m.hub.config.write().workers.push(m2);
    let outs = say(&m.hub, &tg_msg("/add app fix the flaky test"));
    let yes = button(&m.hub.db, &outs[0], "y:");
    let outs = say(&m.hub, &tg_tap(&yes));
    let key = m.worker.db.list_tasks().unwrap()[0].key.clone();
    assert!(outs[0].text.contains(&key), "{outs:?}");
    // The worker's /status was read before the task existed and is still
    // fresh: the hub knows the key from the queued answer.
    assert_eq!(resolve_key(&m.hub, &key).unwrap().0.name, "m1");
    let outs = say(&m.hub, &tg_msg(&format!("/task {key}")));
    assert!(!outs[0].text.contains("which worker"), "{outs:?}");
    assert!(outs[0].text.contains(&key), "{outs:?}");
}

#[test]
fn a_reply_to_the_edited_confirm_card_is_a_follow_up_on_the_worker() {
    let m = mesh();
    let outs = say(&m.hub, &tg_msg("/add app fix the flaky test"));
    let yes = button(&m.hub.db, &outs[0], "y:");
    let mut outs = say(&m.hub, &tg_tap(&yes));
    let key = m.worker.db.list_tasks().unwrap()[0].key.clone();
    let card = outs.remove(0);
    assert_eq!(card.edit_message_id, Some(77));
    // Sent as the poll loop sends it: the edit binds the card to the task.
    crate::telegram::send_outgoing_for_test(&m.hub.config, &m.hub.db, card);
    assert!(m
        .hub_tg
        .lock()
        .unwrap()
        .iter()
        .any(|b| b.contains("editMessageText") || b.contains("\"message_id\":77")));
    assert_eq!(
        m.hub.db.meta_get("tg_msg_task:42:77").unwrap().as_deref(),
        Some(format!("m1/{key}").as_str())
    );
    let outs = say(&m.hub, &tg_reply("also update the docs", 77));
    assert!(outs[0].text.contains("Follow-up queued"), "{outs:?}");
}

mod assistant;
mod https;
mod layouts;
mod listings;
mod local;
mod placement;

/// #555: one copy of a chat message id runs at a time; a second copy waits
/// for the first one's reply, and the claim is given back when it is done.
#[test]
fn a_chat_message_id_runs_once_at_a_time() {
    let super::Claim::Run(first) = super::RunningId::claim("chat-555-a") else {
        panic!("first copy runs");
    };
    let super::Claim::Wait(slot) = super::RunningId::claim("chat-555-a") else {
        panic!("second copy waits");
    };
    assert!(
        matches!(super::RunningId::claim("chat-555-b"), super::Claim::Run(_)),
        "another id runs"
    );
    first.finish(&super::Reply {
        code: 200,
        body: json!({"ok": true, "outgoing": [{"text": "hi"}]}),
    });
    assert_eq!(
        slot.wait(Duration::from_secs(5)).body["outgoing"][0]["text"],
        "hi"
    );
    assert!(
        matches!(super::RunningId::claim("chat-555-a"), super::Claim::Run(_)),
        "free again"
    );
    // A first copy that stops without an answer gives the waiter an error,
    // never an empty success.
    let super::Claim::Run(first) = super::RunningId::claim("chat-555-c") else {
        panic!("runs");
    };
    let super::Claim::Wait(slot) = super::RunningId::claim("chat-555-c") else {
        panic!("waits");
    };
    drop(first);
    assert_eq!(slot.wait(Duration::from_secs(5)).code, 500);
}

use super::*;
use crate::service::testing::pair_in;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// `[telegram]` on, with a token in the `shadow.env` beside the config. The
/// env var name is unique, so the process environment never has it.
const TG_ON: &str = "[telegram]\nenabled = true\nbot_token_env = \"ATR_TEST_MOVE_TG\"\nallowed_chat_ids = [1]\nevents = [\"failed\"]\n";
const TG_OFF: &str = "[telegram]\nenabled = false\nbot_token_env = \"ATR_TEST_MOVE_TG\"\n";
const SLACK_ON: &str = "[slack]\nenabled = true\nbot_token_env = \"ATR_TEST_MOVE_SB\"\napp_token_env = \"ATR_TEST_MOVE_SA\"\nallowed_user_ids = [\"U1\"]\n";

/// A host with a worker (`config.toml`) and a hub (`hub.toml`) in one folder.
fn host(worker_extra: &str, hub_extra: &str) -> (tempfile::TempDir, Pair) {
    let home = tempfile::tempdir().unwrap();
    let pair = pair_in(home.path(), "127.0.0.1:7420", worker_extra);
    let d = pair.worker_cfg.parent().unwrap().to_path_buf();
    fs::write(
        &pair.hub_cfg,
        format!(
            "listen = \"127.0.0.1:7421\"\nstate_db = \"{d}/data/hub/hub-state.db\"\nworktree_root = \"{d}/wt\"\nrepo_path = \"{d}\"\nsystem_prompt_file = \"{d}/p.md\"\n{hub_extra}\n[hub]\nenabled = true\n\n[[worker]]\nname = \"host-a\"\nstatus_url = \"http://127.0.0.1:7420/status\"\n\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n",
            d = d.display()
        ),
    )
    .unwrap();
    fs::write(
        d.join("shadow.env"),
        "ATR_TEST_MOVE_TG=111:fake-telegram-token\nATR_TEST_MOVE_TG2=222:another-fake-token\nATR_TEST_MOVE_SB=xoxb-fake\nATR_TEST_MOVE_SA=xapp-fake\n",
    )
    .unwrap();
    (home, pair)
}

fn cfg(p: &Path) -> Config {
    load_config(p).unwrap()
}

fn fast() -> MoveOpts {
    MoveOpts {
        dry_run: false,
        wait: Duration::from_millis(600),
    }
}

fn tg_lock(pair: &Pair) -> PathBuf {
    match token_id(&cfg(&pair.worker_cfg), &pair.worker_cfg, Bot::Telegram) {
        TokenId::Lock(p) => p,
        other => panic!("token not read from shadow.env: {other:?}"),
    }
}

#[test]
fn doctor_is_silent_without_a_hub_config() {
    let home = tempfile::tempdir().unwrap();
    let pair = pair_in(home.path(), "127.0.0.1:7420", TG_ON);
    assert!(doctor_line(&pair).is_none());
}

#[test]
fn doctor_fails_one_token_on_in_both_files() {
    let (_h, pair) = host(TG_ON, TG_ON);
    let (ok, detail, hint) = doctor_line(&pair).unwrap();
    assert!(!ok, "{detail}");
    assert!(
        detail.contains("telegram on in both config.toml and hub.toml"),
        "{detail}"
    );
    assert!(hint.unwrap().contains("atr service move-bot hub"));

    // Slack too, by its app token.
    let (_h, pair) = host(SLACK_ON, SLACK_ON);
    let (ok, detail, _) = doctor_line(&pair).unwrap();
    assert!(!ok);
    assert!(detail.starts_with("slack on in both"), "{detail}");

    // A token that is not readable here still counts by the setting that
    // names it: both services read the same shadow.env and environment.
    let unread = TG_ON.replace("ATR_TEST_MOVE_TG", "ATR_TEST_MOVE_UNSET");
    let (_h, pair) = host(&unread, &unread);
    assert!(!doctor_line(&pair).unwrap().0);
}

#[test]
fn doctor_says_where_the_bot_runs_when_it_runs_once() {
    let (_h, pair) = host(TG_OFF, TG_ON);
    let (ok, detail, hint) = doctor_line(&pair).unwrap();
    assert!(ok);
    assert_eq!(detail, "telegram in the hub service (hub.toml), slack off");
    assert!(hint.is_none());

    let (_h, pair) = host(&format!("{TG_ON}{SLACK_ON}"), "");
    let (ok, detail, _) = doctor_line(&pair).unwrap();
    assert!(ok);
    assert_eq!(
        detail,
        "telegram in the worker service (config.toml), slack in the worker service (config.toml)"
    );

    // Two bots with two tokens are two receivers, not a conflict.
    let other = TG_ON.replace("ATR_TEST_MOVE_TG", "ATR_TEST_MOVE_TG2");
    let (_h, pair) = host(TG_ON, &other);
    let (ok, detail, _) = doctor_line(&pair).unwrap();
    assert!(ok, "{detail}");
    assert!(detail.contains("telegram in both services, two different tokens"));
}

#[test]
fn the_plan_turns_the_bot_off_in_the_worker_and_on_in_the_hub() {
    let (_h, pair) = host(&format!("{TG_ON}{SLACK_ON}"), TG_OFF);
    let p = plan(&pair, Kind::Hub).unwrap();
    assert_eq!(p.bots, vec![Bot::Telegram, Bot::Slack]);
    let w = parse_config_toml(&p.from_text).unwrap();
    let h = parse_config_toml(&p.to_text).unwrap();
    assert!(!w.telegram.enabled && !w.slack.enabled);
    assert!(h.telegram.enabled && h.slack.enabled);
    // The worker keeps its token settings (it still sends its own cards
    // when the hub cannot); the hub gets the keys it did not have.
    assert_eq!(w.telegram.allowed_chat_ids, vec![1]);
    assert_eq!(h.telegram.allowed_chat_ids, vec![1]);
    assert_eq!(h.slack.allowed_user_ids, vec!["U1".to_string()]);
    assert!(p
        .notes
        .contains(&"config.toml: [telegram] enabled = false".to_string()));
    assert!(
        p.notes
            .iter()
            .any(|n| n
                .starts_with("hub.toml: [telegram] enabled = true, with allowed_chat_ids, events")),
        "{:?}",
        p.notes
    );
    // A key the hub already sets stays as it is.
    let (_h, pair) = host(TG_ON, &format!("{TG_OFF}events = [\"finished\"]\n"));
    let h = parse_config_toml(&plan(&pair, Kind::Hub).unwrap().to_text).unwrap();
    assert_eq!(h.telegram.events, vec!["finished".to_string()]);
}

#[test]
fn the_plan_refuses_what_is_not_a_move() {
    // One process: no second file to move to.
    let home = tempfile::tempdir().unwrap();
    let single = pair_in(home.path(), "127.0.0.1:7420", TG_ON);
    let e = plan(&single, Kind::Hub).unwrap_err().to_string();
    assert!(e.contains("runs one process"), "{e}");

    // Already there.
    let (_h, pair) = host(TG_OFF, TG_ON);
    let e = plan(&pair, Kind::Hub).unwrap_err().to_string();
    assert!(
        e.contains("telegram already runs in the hub service"),
        "{e}"
    );

    // No bot anywhere.
    let (_h, pair) = host(TG_OFF, TG_OFF);
    let e = plan(&pair, Kind::Hub).unwrap_err().to_string();
    assert!(e.contains("no chat bot is on"), "{e}");

    // The hub names another token: that would be another bot.
    let other = TG_OFF.replace("ATR_TEST_MOVE_TG", "ATR_TEST_MOVE_TG2");
    let (_h, pair) = host(TG_ON, &other);
    let before = fs::read_to_string(&pair.hub_cfg).unwrap();
    let e = plan(&pair, Kind::Hub).unwrap_err().to_string();
    assert!(e.contains("names another telegram token"), "{e}");
    assert_eq!(fs::read_to_string(&pair.hub_cfg).unwrap(), before);
}

#[test]
fn a_dry_run_changes_nothing() {
    let (_h, pair) = host(TG_ON, TG_OFF);
    let (w, h) = (
        fs::read_to_string(&pair.worker_cfg).unwrap(),
        fs::read_to_string(&pair.hub_cfg).unwrap(),
    );
    let out = move_bot(
        &pair,
        Kind::Hub,
        MoveOpts {
            dry_run: true,
            ..fast()
        },
    )
    .unwrap();
    assert!(
        out.starts_with("dry run: would move telegram from the worker service to the hub service"),
        "{out}"
    );
    assert!(out.contains("undo: atr service move-bot worker"), "{out}");
    assert_eq!(fs::read_to_string(&pair.worker_cfg).unwrap(), w);
    assert_eq!(fs::read_to_string(&pair.hub_cfg).unwrap(), h);
    assert!(!pair.worker_cfg.with_file_name("config.toml.bak").exists());
}

/// A stand-in for a running service: holds the token's lock while its
/// config has the bot on, as `telegram::bot_loop` does after a reload.
fn stand_in(
    cfg_path: PathBuf,
    lock: PathBuf,
    stop: Arc<AtomicBool>,
    on_release: impl Fn() + Send + 'static,
) -> std::thread::JoinHandle<bool> {
    std::thread::spawn(move || {
        let mut held: Option<fs::File> = None;
        let mut ever = false;
        while !stop.load(Ordering::SeqCst) {
            let on = load_config(&cfg_path).is_ok_and(|c| c.telegram.enabled);
            if on && held.is_none() {
                let f = fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&lock)
                    .unwrap();
                if f.try_lock().is_ok() {
                    held = Some(f);
                    ever = true;
                }
            } else if !on && held.is_some() {
                on_release();
                held = None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        ever
    })
}

#[test]
fn the_move_hands_the_bot_over_and_is_never_on_in_both_files() {
    let (_h, pair) = host(TG_ON, TG_OFF);
    let lock = tg_lock(&pair);
    let stop = Arc::new(AtomicBool::new(false));
    // The worker receives now. When it lets go, the hub file must still have
    // the bot off: the hub file is written only after that.
    let hub_was_on_at_release = Arc::new(AtomicBool::new(false));
    let flag = hub_was_on_at_release.clone();
    let hub_path = pair.hub_cfg.clone();
    let worker = stand_in(
        pair.worker_cfg.clone(),
        lock.clone(),
        stop.clone(),
        move || {
            if load_config(&hub_path).is_ok_and(|c| c.telegram.enabled) {
                flag.store(true, Ordering::SeqCst);
            }
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while held(&lock) != Some(true) {
        assert!(
            Instant::now() < deadline,
            "the worker stand-in never took the lock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let hub = stand_in(pair.hub_cfg.clone(), lock.clone(), stop.clone(), || {});

    let out = move_bot(
        &pair,
        Kind::Hub,
        MoveOpts {
            dry_run: false,
            wait: Duration::from_secs(10),
        },
    )
    .unwrap();
    assert!(
        out.contains("the hub service receives for telegram now"),
        "{out}"
    );
    assert!(!out.contains("warning"), "{out}");
    assert!(!hub_was_on_at_release.load(Ordering::SeqCst));
    assert!(!cfg(&pair.worker_cfg).telegram.enabled);
    assert!(cfg(&pair.hub_cfg).telegram.enabled);
    assert!(doctor_line(&pair).unwrap().0);
    // Both files were backed up before the edit.
    let bak = |p: &Path| {
        let mut n = p.file_name().unwrap().to_os_string();
        n.push(".bak");
        p.with_file_name(n)
    };
    assert!(cfg(&bak(&pair.worker_cfg)).telegram.enabled);
    assert!(!cfg(&bak(&pair.hub_cfg)).telegram.enabled);

    // The rollback: the same step the other way.
    let out = move_bot(
        &pair,
        Kind::Worker,
        MoveOpts {
            dry_run: false,
            wait: Duration::from_secs(10),
        },
    )
    .unwrap();
    assert!(
        out.contains("the worker service receives for telegram now"),
        "{out}"
    );
    assert!(out.contains("undo: atr service move-bot hub"), "{out}");
    assert!(cfg(&pair.worker_cfg).telegram.enabled);
    assert!(!cfg(&pair.hub_cfg).telegram.enabled);

    stop.store(true, Ordering::SeqCst);
    assert!(worker.join().unwrap());
    assert!(hub.join().unwrap());
}

#[test]
fn a_service_that_never_lets_go_or_never_takes_over_is_named() {
    // Nobody takes the bot: the hub service is not running.
    let (_h, pair) = host(TG_ON, TG_OFF);
    let out = move_bot(&pair, Kind::Hub, fast()).unwrap();
    assert!(
        out.contains("warning: no process took the telegram token"),
        "{out}"
    );
    assert!(out.contains("`atr service restart --only hub`"), "{out}");

    // A process that keeps the lock although its file turned the bot off.
    let (_h, pair) = host(TG_ON, TG_OFF);
    let lock = tg_lock(&pair);
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .unwrap();
    f.try_lock().unwrap();
    let out = move_bot(&pair, Kind::Hub, fast()).unwrap();
    assert!(
        out.contains("warning: a process on this host still received for the telegram token"),
        "{out}"
    );
    // The files still move: one on, one off. The lock keeps the hub from
    // receiving until the old receiver goes.
    assert!(!cfg(&pair.worker_cfg).telegram.enabled);
    assert!(cfg(&pair.hub_cfg).telegram.enabled);
    drop(f);
}

#[test]
fn slack_alerts_only_is_moved_without_waiting_for_a_receiver() {
    let alerts_only = "[slack]\nenabled = true\nbot_token_env = \"ATR_TEST_MOVE_SB\"\napp_token_env = \"ATR_TEST_MOVE_SA\"\n";
    let (_h, pair) = host(alerts_only, "");
    let out = move_bot(&pair, Kind::Hub, fast()).unwrap();
    assert!(!out.contains("warning"), "{out}");
    assert!(cfg(&pair.hub_cfg).slack.enabled);
    assert!(!cfg(&pair.worker_cfg).slack.enabled);
}

#[test]
fn a_token_on_in_both_files_is_turned_off_where_it_leaves_without_waiting() {
    // The hub (first to start) holds the lock; the worker has it on too.
    let (_h, pair) = host(TG_ON, TG_ON);
    let lock = tg_lock(&pair);
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .unwrap();
    f.try_lock().unwrap();
    let p = plan(&pair, Kind::Hub).unwrap();
    assert_eq!(p.already_on, vec![Bot::Telegram]);
    assert!(p
        .notes
        .contains(&"hub.toml: [telegram] stays on (it was on in both files)".to_string()));
    let started = Instant::now();
    let out = move_bot(
        &pair,
        Kind::Hub,
        MoveOpts {
            dry_run: false,
            wait: Duration::from_secs(30),
        },
    )
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "it waited: {out}"
    );
    assert!(!out.contains("warning"), "{out}");
    assert!(!cfg(&pair.worker_cfg).telegram.enabled);
    assert!(cfg(&pair.hub_cfg).telegram.enabled);
    assert!(doctor_line(&pair).unwrap().0);
    drop(f);
}

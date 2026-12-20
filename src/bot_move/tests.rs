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

/// [`move_bot`] with its lines collected; `Err` text as it is.
fn run(pair: &Pair, to: Kind, opts: MoveOpts) -> Result<String> {
    let mut lines = Vec::new();
    let done = move_bot(pair, to, opts, &mut |l| lines.push(l.to_string()))?;
    let text = lines.join("\n");
    assert_eq!(done.warned, text.contains("warning:"), "{text}");
    Ok(text)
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
    let out = run(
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
    assert!(!backup_root(&pair).exists());
}

/// The backup folders of every move so far, oldest first.
fn backups(pair: &Pair) -> Vec<PathBuf> {
    let mut d: Vec<PathBuf> = fs::read_dir(backup_root(pair))
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    d.sort();
    d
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

    let out = run(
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
    // Both files were saved before the edit, in the move's own folder.
    let first = backups(&pair);
    assert_eq!(first.len(), 1);
    let (saved_w, saved_h) = (
        fs::read_to_string(first[0].join("config.toml")).unwrap(),
        fs::read_to_string(first[0].join("hub.toml")).unwrap(),
    );
    assert!(parse_config_toml(&saved_w).unwrap().telegram.enabled);
    assert!(!parse_config_toml(&saved_h).unwrap().telegram.enabled);
    assert!(!first[0].join(PENDING).exists(), "the move finished");

    // The rollback: the same step the other way.
    let out = run(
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
    // The rollback saved its own folder: the files from before the first
    // move are still there, byte for byte.
    let all = backups(&pair);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], first[0]);
    assert_eq!(
        fs::read_to_string(all[0].join("config.toml")).unwrap(),
        saved_w
    );
    assert_eq!(
        fs::read_to_string(all[0].join("hub.toml")).unwrap(),
        saved_h
    );

    stop.store(true, Ordering::SeqCst);
    assert!(worker.join().unwrap());
    assert!(hub.join().unwrap());
}

#[test]
fn a_service_that_never_lets_go_or_never_takes_over_is_named() {
    // Nobody takes the bot: the hub service is not running.
    let (_h, pair) = host(TG_ON, TG_OFF);
    let out = run(&pair, Kind::Hub, fast()).unwrap();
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
    let out = run(&pair, Kind::Hub, fast()).unwrap();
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
    let out = run(&pair, Kind::Hub, fast()).unwrap();
    assert!(!out.contains("warning"), "{out}");
    assert!(cfg(&pair.hub_cfg).slack.enabled);
    assert!(!cfg(&pair.worker_cfg).slack.enabled);
    // #447 part 5: the move says the hub has no key for the workers yet
    // (a note, not a warning: hub commands and alerts work without it).
    assert!(
        out.contains(
            "note: the bot runs in the hub service, but hub.toml has no [hub] command_token_file"
        ),
        "{out}"
    );
    // Moving back says nothing about it.
    let out = run(&pair, Kind::Worker, fast()).unwrap();
    assert!(!out.contains("command_token_file"), "{out}");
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
    let out = run(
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

/// A move stopped after it wrote the file the bot leaves (Ctrl-C, a kill):
/// the bot is off in both files, and the next run finishes it instead of
/// saying there is no bot.
#[test]
fn a_move_stopped_halfway_is_finished_by_the_next_run() {
    for again in [Kind::Hub, Kind::Worker] {
        let (_h, pair) = host(TG_ON, TG_OFF);
        // What the first run had done when it was stopped: backup and
        // marker, then config.toml with the bot off.
        let p = plan(&pair, Kind::Hub).unwrap();
        let dir = backup(&pair).unwrap();
        mark_pending(&dir, Kind::Hub, "telegram", None).unwrap();
        crate::config_edit::write_atomic(&pair.worker_cfg, &p.from_text).unwrap();
        mark_pending(&dir, Kind::Hub, "telegram", Some(&pair.worker_cfg)).unwrap();
        assert!(!cfg(&pair.worker_cfg).telegram.enabled);
        assert!(!cfg(&pair.hub_cfg).telegram.enabled);
        assert!(!doctor_line(&pair).unwrap().1.contains("in the"));

        // Either direction ends with the bot on in one file.
        let out = run(&pair, again, fast()).unwrap();
        assert!(out.contains("this run finishes it"), "{out}");
        let (w, h) = (
            cfg(&pair.worker_cfg).telegram.enabled,
            cfg(&pair.hub_cfg).telegram.enabled,
        );
        assert_eq!((w, h), (again == Kind::Worker, again == Kind::Hub));
        assert!(
            backups(&pair).iter().all(|d| !d.join(PENDING).exists()),
            "no marker left"
        );
        // And then it is an ordinary host: nothing left to resume.
        let e = run(&pair, again, fast()).unwrap_err().to_string();
        assert!(e.contains("already runs in the"), "{e}");
    }
}

/// A marker left by a stopped move does not turn the bot on again once the
/// files were changed by hand since: here the operator put config.toml back
/// from the backup and later turned the bot off there by hand (#477).
#[test]
fn a_stale_marker_does_not_turn_a_bot_on() {
    let (_h, pair) = host(TG_ON, TG_OFF);
    let p = plan(&pair, Kind::Hub).unwrap();
    let dir = backup(&pair).unwrap();
    mark_pending(&dir, Kind::Hub, "telegram", None).unwrap();
    crate::config_edit::write_atomic(&pair.worker_cfg, &p.from_text).unwrap();
    mark_pending(&dir, Kind::Hub, "telegram", Some(&pair.worker_cfg)).unwrap();
    // Hand restore, then a hand edit back to the same bytes the move wrote.
    crate::util::copy_file(&dir.join("config.toml"), &pair.worker_cfg).unwrap();
    assert!(cfg(&pair.worker_cfg).telegram.enabled);
    crate::config_edit::write_atomic(&pair.worker_cfg, &p.from_text).unwrap();
    // A hand edit comes seconds later; set that time outright, so a file
    // system with a coarse clock cannot give the edit the move's own time.
    let written = fs::metadata(&pair.worker_cfg).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&pair.worker_cfg)
        .unwrap()
        .set_modified(written + Duration::from_secs(5))
        .unwrap();
    for to in [Kind::Hub, Kind::Worker] {
        let e = run(&pair, to, fast()).unwrap_err().to_string();
        assert!(e.contains("no chat bot is on"), "{e}");
        assert!(e.contains("stopped halfway"), "{e}");
        assert!(e.contains(&dir.display().to_string()), "{e}");
    }
    assert!(!cfg(&pair.worker_cfg).telegram.enabled);
    assert!(!cfg(&pair.hub_cfg).telegram.enabled);
}

/// The plan is printed before the first write: a stop during the wait
/// still leaves the operator the list of edits and the backup folder.
#[test]
fn the_plan_is_said_before_the_files_are_written() {
    let (_h, pair) = host(TG_ON, TG_OFF);
    let worker = pair.worker_cfg.clone();
    let mut seen = Vec::new();
    move_bot(&pair, Kind::Hub, fast(), &mut |l| {
        seen.push((l.to_string(), cfg(&worker).telegram.enabled))
    })
    .unwrap();
    let before_write: Vec<&str> = seen
        .iter()
        .take_while(|(_, on)| *on)
        .map(|(l, _)| l.as_str())
        .collect();
    assert!(
        before_write.contains(&"  config.toml: [telegram] enabled = false"),
        "{seen:?}"
    );
    assert!(
        before_write
            .iter()
            .any(|l| l.starts_with("saved both files in ")),
        "{seen:?}"
    );
}

/// #447 part 5: a bot in the hub service hands task commands, the assistant
/// and `/watch` to the workers with one key. The doctor warns, without
/// showing a key, until the hub and the worker on this host name the same
/// one; nothing is said while the bot is in the worker service.
#[test]
fn doctor_warns_a_hub_bot_without_the_workers_key() {
    let report = |key: &str| {
        format!("[hub_report]\nhub_url = \"http://127.0.0.1:7421\"\nworker = \"host-a\"\ncommand_token_file = \"{key}\"\n")
    };
    let set_hub_key = |pair: &Pair, key: &Path| {
        let text = fs::read_to_string(&pair.hub_cfg).unwrap().replace(
            "[hub]\nenabled = true\n",
            &format!(
                "[hub]\nenabled = true\ncommand_token_file = \"{}\"\n",
                key.display()
            ),
        );
        fs::write(&pair.hub_cfg, text).unwrap();
    };

    // The bot in the worker service: the worker's bot forwards (the
    // fallback), nothing to say here.
    let (_h, pair) = host(TG_ON, "");
    assert!(key_line(&pair).is_none());

    // The bot in the hub service, no key in hub.toml.
    let (h, pair) = host(TG_OFF, TG_ON);
    let (detail, hint) = key_line(&pair).unwrap();
    assert!(
        detail.contains("hub.toml has no [hub] command_token_file"),
        "{detail}"
    );
    assert!(hint.contains("[hub_report] command_token_file"), "{hint}");

    // A key file that is not there yet.
    let dir = h.path().join(".config/atr");
    let key = dir.join("hub-command.token");
    set_hub_key(&pair, &key);
    assert!(key_line(&pair).unwrap().0.contains("missing or empty"));

    // The hub's key, and a worker that reports with none.
    fs::write(&key, "same-key\n").unwrap();
    let wtext = fs::read_to_string(&pair.worker_cfg).unwrap();
    fs::write(
        &pair.worker_cfg,
        format!(
            "{wtext}\n[hub_report]\nhub_url = \"http://127.0.0.1:7421\"\nworker = \"host-a\"\n"
        ),
    )
    .unwrap();
    let detail = key_line(&pair).unwrap().0;
    assert!(
        detail.contains("config.toml) has no [hub_report] command_token_file"),
        "{detail}"
    );

    // Another key on the worker: refused there, and the line never shows
    // either key.
    let (h, pair) = host(&format!("{TG_OFF}{}", report("OTHER")), TG_ON);
    let dir = h.path().join(".config/atr");
    let (hk, wk) = (dir.join("hub.key"), dir.join("worker.key"));
    fs::write(&hk, "same-key\n").unwrap();
    fs::write(&wk, "other-key\n").unwrap();
    let wtext = fs::read_to_string(&pair.worker_cfg)
        .unwrap()
        .replace("OTHER", &wk.display().to_string());
    fs::write(&pair.worker_cfg, wtext).unwrap();
    set_hub_key(&pair, &hk);
    let (detail, hint) = key_line(&pair).unwrap();
    assert!(detail.contains("hold different keys"), "{detail}");
    assert!(
        !format!("{detail}{hint}").contains("same-key")
            && !format!("{detail}{hint}").contains("other-key"),
        "{detail}"
    );

    // The same key: nothing to say.
    fs::write(&wk, "same-key").unwrap();
    assert!(key_line(&pair).is_none());

    // A worker that does not report to the hub is not checked from here.
    let (h, pair) = host(TG_OFF, TG_ON);
    let k = h.path().join(".config/atr/hub.key");
    fs::write(&k, "same-key\n").unwrap();
    set_hub_key(&pair, &k);
    assert!(key_line(&pair).is_none());
}

/// #594: when the destination changes during the wait, `move_bot` refuses to
/// overwrite it and puts an unchanged source back; when the source also
/// changed during the wait, undo leaves the source alone and tells the
/// operator both files need a look.
#[test]
fn move_bot_undo_leaves_source_alone_when_source_changed_during_the_wait() {
    // Case 1: both source and destination change during the wait.
    let (_h, pair) = host(TG_ON, TG_OFF);
    let lock = tg_lock(&pair);
    let stop = Arc::new(AtomicBool::new(false));
    let worker_path = pair.worker_cfg.clone();
    let hub_path = pair.hub_cfg.clone();
    let worker = stand_in(
        pair.worker_cfg.clone(),
        lock.clone(),
        stop.clone(),
        move || {
            let mut w = fs::read_to_string(&worker_path).unwrap();
            w.push_str("\n# concurrent worker edit during wait\n");
            fs::write(&worker_path, w).unwrap();
            let mut h = fs::read_to_string(&hub_path).unwrap();
            h.push_str("\n# concurrent hub edit during wait\n");
            fs::write(&hub_path, h).unwrap();
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while held(&lock) != Some(true) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }

    let err = run(
        &pair,
        Kind::Hub,
        MoveOpts {
            dry_run: false,
            wait: Duration::from_secs(10),
        },
    )
    .unwrap_err()
    .to_string();
    stop.store(true, Ordering::SeqCst);
    assert!(worker.join().unwrap());

    assert!(
        err.contains("also changed during the wait") && err.contains("left alone"),
        "{err}"
    );
    assert!(
        err.contains("check both"),
        "must tell operator both files need a look: {err}"
    );
    let w_after = fs::read_to_string(&pair.worker_cfg).unwrap();
    let h_after = fs::read_to_string(&pair.hub_cfg).unwrap();
    assert!(
        w_after.contains("# concurrent worker edit during wait"),
        "undo must not overwrite worker edit: {w_after}"
    );
    assert!(
        h_after.contains("# concurrent hub edit during wait"),
        "move must not overwrite hub edit: {h_after}"
    );
    assert!(
        backups(&pair).iter().all(|d| !d.join(PENDING).exists()),
        "stale pending marker must be removed"
    );

    // Case 2: only destination changes during the wait; source is unchanged
    // since this move wrote it, so undo restores the source from backup.
    let (_h, pair) = host(TG_ON, TG_OFF);
    let lock = tg_lock(&pair);
    let stop = Arc::new(AtomicBool::new(false));
    let hub_path = pair.hub_cfg.clone();
    let worker = stand_in(
        pair.worker_cfg.clone(),
        lock.clone(),
        stop.clone(),
        move || {
            let mut h = fs::read_to_string(&hub_path).unwrap();
            h.push_str("\n# concurrent hub edit only\n");
            fs::write(&hub_path, h).unwrap();
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while held(&lock) != Some(true) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }

    let err = run(
        &pair,
        Kind::Hub,
        MoveOpts {
            dry_run: false,
            wait: Duration::from_secs(10),
        },
    )
    .unwrap_err()
    .to_string();
    stop.store(true, Ordering::SeqCst);
    assert!(worker.join().unwrap());

    assert!(err.contains("was put back from"), "{err}");
    assert!(
        cfg(&pair.worker_cfg).telegram.enabled,
        "unchanged source must be restored"
    );
    assert!(
        fs::read_to_string(&pair.hub_cfg)
            .unwrap()
            .contains("# concurrent hub edit only"),
        "destination edit must survive"
    );
    assert!(backups(&pair).iter().all(|d| !d.join(PENDING).exists()));
}

/// #594: `move_bot` holds both config locks across the initial compare, backup,
/// and source write so a locked concurrent edit cannot slip in between and leave
/// a stray backup behind.
#[test]
fn move_bot_holds_config_locks_across_compare_and_source_write() {
    let (_h, pair) = host(TG_ON, TG_OFF);
    let worker_lock = pair.worker_cfg.with_file_name(".config.toml.lock");
    let hub_lock = pair.hub_cfg.with_file_name(".hub.toml.lock");
    let mut saw_backup = false;
    move_bot(&pair, Kind::Hub, fast(), &mut |line| {
        if line.contains("saved both files") {
            saw_backup = true;
            for lock_path in [&worker_lock, &hub_lock] {
                let f = fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(lock_path)
                    .unwrap();
                assert!(
                    matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
                    "expected {} to be held between compare and source write",
                    lock_path.display()
                );
            }
        }
    })
    .unwrap();
    assert!(saw_backup, "expected backup progress line");
}

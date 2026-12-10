//! Repo -> worker routing end to end (#216), in process: one hub host and
//! three workers hand work over through a stateful fake `gh`. Every worker
//! serves its real `/status` and runs its real GitHub poller; only the hub and
//! poller ticks are driven by hand, so nothing waits on a timer.
//!
//! The fleet is the one from the issue: the hub host (`mhost`) and `m1` work on
//! app-repo; `rhost` works on the atr repo, which it calls
//! `agent-task-runner` while the hub calls it `atr`; `laptop` is allowed for
//! the atr repo too but has GitHub intake off. The hub host's own
//! `[[repo]] atr` still lists the intake label `atr:code`.

use atr::hub::{placement, router, Env, GhSeen, Hub, RealActions, RealGh, RealStatus};
use atr::Shared;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

const ATR: &str = "acme/agent-task-runner";
const APP_REPO: &str = "acme/app-repo";

struct Node {
    shared: Arc<Shared>,
    status_url: String,
}

struct Gh(PathBuf);

impl Gh {
    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(&self.0).args(args).output().expect("fake gh");
        assert!(
            out.status.success(),
            "gh {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn seed(&self, repo: &str, n: i64, labels: &str) {
        self.run(&["seed", repo, &n.to_string(), labels]);
    }

    fn labels(&self, repo: &str, n: i64) -> Vec<String> {
        let raw = self.run(&[
            "issue",
            "view",
            &n.to_string(),
            "--repo",
            repo,
            "--json",
            "labels",
        ]);
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let mut out: Vec<String> = v["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["name"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    }
}

fn install_gh(root: &Path) -> Gh {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-gh-hub.sh");
    let dest = root.join("gh");
    std::fs::copy(src, &dest).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Gh(dest)
}

/// One atr with its own config, state db and port. `body` holds its
/// `[[repo]]`, `[hub]` and `[[worker]]` tables; `{dir}` in it is this node's
/// directory. Only HTTP is served: no scheduler and no poll loops.
async fn node(root: &Path, name: &str, gh: &Gh, github: bool, body: &str) -> Node {
    let dir = root.join(name);
    for repo in ["app-repo", "atr"] {
        atr::worktree::init_sample_repo(&dir.join(repo)).unwrap();
    }
    std::fs::write(dir.join("prompt.md"), "system\n").unwrap();
    let cfg_path = dir.join("config.toml");
    let d = dir.display().to_string();
    std::fs::write(
        &cfg_path,
        format!(
            r#"
listen = "127.0.0.1:0"
state_db = "{d}/state.db"
worktree_root = "{d}/work"
system_prompt_file = "{d}/prompt.md"
[github]
enabled = {github}
cli = "{gh}"
[host]
enabled = false
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
{body}
"#,
            gh = gh.0.display(),
            body = body.replace("{dir}", &d),
        ),
    )
    .unwrap();
    let cfg = atr::load_config(&cfg_path).unwrap();
    let shared = Shared::from_config(cfg_path, cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http = shared.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, atr::http::router(http)).await;
    });
    Node {
        shared,
        status_url: format!("http://{addr}/status"),
    }
}

struct Memos {
    placement: placement::Memo,
    router: router::Memo,
}

/// One hub pass with the real `gh` and `/status` clients, as `hub::run_loop`
/// builds it.
async fn hub_tick(hub: &Node, memos: &Arc<Memos>, gh: &Gh, intake: bool) {
    let s = hub.shared.clone();
    let memos = memos.clone();
    let gh = gh.0.display().to_string();
    tokio::task::spawn_blocking(move || {
        let c = s.config.read().unwrap().clone();
        let real_gh = RealGh {
            cfg: &c,
            config_path: &s.config_path,
            gh,
        };
        let status = RealStatus { shared: s.clone() };
        let act = RealActions {
            shared: s.clone(),
            cfg: c.clone(),
        };
        let h = Hub {
            cfg: &c,
            db: &s.db,
            env: Env {
                gh: &real_gh,
                status: &status,
                act: &act,
            },
            memo: &memos.placement,
            router_memo: &memos.router,
            gh_seen: GhSeen::default(),
        };
        if intake {
            h.intake_tick().unwrap();
        } else {
            h.outcome_tick().unwrap();
        }
    })
    .await
    .unwrap();
}

/// Task keys this node holds for `issue`.
fn task_keys(n: &Node, issue: i64) -> Vec<String> {
    let mut keys: Vec<String> = n
        .shared
        .db
        .list_tasks()
        .unwrap()
        .into_iter()
        .filter(|t| t.issue == Some(issue))
        .map(|t| t.key)
        .collect();
    keys.sort();
    keys
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn atr_code_goes_to_rhost_and_app_lanes_stay_on_mhost_and_m1() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh = install_gh(root.path());

    let m1 = node(
        root.path(),
        "m1",
        &gh,
        true,
        &format!(
            "[[repo]]\nname = \"app-repo\"\npath = \"{{dir}}/app-repo\"\ngithub = \"{APP_REPO}\"\nlabel = \"atr:m1,atr:m1:ios,atr:m1:android\"\n"
        ),
    )
    .await;
    let rhost = node(
        root.path(),
        "rhost",
        &gh,
        true,
        &format!(
            "[[repo]]\nname = \"agent-task-runner\"\npath = \"{{dir}}/atr\"\ngithub = \"{ATR}\"\nlabel = \"atr:rhost\"\n"
        ),
    )
    .await;
    // Allowed for the atr repo and first in line, but its GitHub intake is off.
    let laptop = node(
        root.path(),
        "laptop",
        &gh,
        false,
        &format!(
            "[[repo]]\nname = \"agent-task-runner\"\npath = \"{{dir}}/atr\"\ngithub = \"{ATR}\"\nlabel = \"atr:laptop\"\n"
        ),
    )
    .await;
    let hub = node(
        root.path(),
        "mhost",
        &gh,
        true,
        &format!(
            r#"[[repo]]
name = "app-repo"
path = "{{dir}}/app-repo"
github = "{APP_REPO}"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
[[repo]]
name = "atr"
path = "{{dir}}/atr"
github = "{ATR}"
label = "atr:code"
[hub]
enabled = true
notify_agent = "app-team"
repos = ["app-repo", "atr"]
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
coding_class_label = "atr:code"
placement = false
[hub.router]
enabled = false
[hub.allowed_workers]
atr = ["laptop", "rhost"]
app-repo = ["mhost", "m1"]
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "{m1}"
[[worker]]
name = "laptop"
status_url = "{laptop}"
[[worker]]
name = "rhost"
status_url = "{rhost}"
"#,
            m1 = m1.status_url,
            laptop = laptop.status_url,
            rhost = rhost.status_url,
        ),
    )
    .await;
    let memos = Arc::new(Memos {
        placement: placement::Memo::new(),
        router: router::Memo::new(),
    });

    // Coding issues only: a proof lane also needs live iOS/Android
    // capabilities, which a CI host does not have (unit tests cover proofs).
    gh.seed(ATR, 9, "atr:code");
    gh.seed(APP_REPO, 21, "atr:code");
    gh.seed(APP_REPO, 22, "atr:code");
    hub_tick(&hub, &memos, &gh, true).await;

    // The atr issue is on rhost. Not on laptop (GitHub intake off, read from
    // its real /status), and not on the hub host or m1 (not allowed).
    assert_eq!(gh.labels(ATR, 9), vec!["atr:code", "atr:rhost"]);
    let atr_lanes = hub.shared.db.hub_lanes_for(ATR, 9).unwrap();
    assert_eq!(atr_lanes.len(), 1);
    assert_eq!(atr_lanes[0].worker, "rhost");
    let placed = memos.placement.status_json().to_string();
    assert!(placed.contains("GitHub intake off"), "{placed}");

    // The two app-team issues take mhost and m1, one each; rhost and laptop are
    // idle and stay unused.
    let app_worker = |n: i64| -> String {
        let lanes = hub.shared.db.hub_lanes_for(APP_REPO, n).unwrap();
        assert_eq!(lanes.len(), 1, "issue {n}: {lanes:?}");
        lanes[0].worker.clone()
    };
    let (w21, w22) = (app_worker(21), app_worker(22));
    let mut on = vec![w21.clone(), w22.clone()];
    on.sort();
    assert_eq!(on, vec!["m1", "mhost"]);
    let labels21 = gh.labels(APP_REPO, 21);
    assert_eq!(labels21, vec!["atr:code".to_string(), format!("atr:{w21}")]);
    assert_eq!(
        gh.labels(APP_REPO, 22),
        vec!["atr:code".to_string(), format!("atr:{w22}")]
    );

    // A third app-team issue waits for an app-team worker instead of going to rhost.
    gh.seed(APP_REPO, 23, "atr:code");
    hub_tick(&hub, &memos, &gh, true).await;
    assert!(hub
        .shared
        .db
        .hub_lanes_for(APP_REPO, 23)
        .unwrap()
        .is_empty());
    assert_eq!(gh.labels(APP_REPO, 23), vec!["atr:code"]);
    // #253: the reason names mhost and m1, which it waits for. laptop and
    // rhost may never take app-repo; laptop's GitHub intake being off is not
    // why this issue waits, so it is not named with it.
    let placed = memos.placement.status_json();
    let why = placed["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["issue"] == format!("{APP_REPO}#23"))
        .and_then(|w| w["reason"].as_str())
        .unwrap_or_else(|| panic!("no wait for #23 in {placed}"));
    assert!(
        why.contains("mhost: busy (coding); m1: busy (coding); ")
            && why.ends_with("not allowed for acme/app-repo coding: laptop, rhost)"),
        "{why}"
    );
    assert!(!why.contains("GitHub intake off"), "{why}");

    // Every host polls GitHub with its own label list.
    for n in [&hub, &m1, &laptop, &rhost] {
        atr::github::poll_once(&n.shared).await.unwrap();
    }
    assert_eq!(task_keys(&rhost, 9), vec!["agent-task-runner-9"]);
    assert!(task_keys(&laptop, 9).is_empty());
    // The hub host's `[[repo]] atr` lists `atr:code`, which is still on the
    // issue as the kept class label. The hub routes that repo, so the local
    // poller leaves it alone: no second run of the task on the hub host.
    assert!(
        task_keys(&hub, 9).is_empty(),
        "hub host started the atr task itself: {:?}",
        task_keys(&hub, 9)
    );
    let node_of = |w: &str| if w == "mhost" { &hub } else { &m1 };
    assert_eq!(task_keys(node_of(&w21), 21), vec!["app-repo-21"]);
    assert_eq!(task_keys(node_of(&w22), 22), vec!["app-repo-22"]);
    for n in [21, 22, 23] {
        assert!(task_keys(&rhost, n).is_empty());
        assert!(task_keys(&laptop, n).is_empty());
    }
    // Nobody started the waiting issue behind the hub's back either.
    assert!(task_keys(&hub, 23).is_empty() && task_keys(&m1, 23).is_empty());

    // The ack: rhost lists the task under its own repo name
    // (`agent-task-runner`), the hub knows the repo as `atr`.
    hub_tick(&hub, &memos, &gh, false).await;
    let lane = &hub.shared.db.hub_lanes_for(ATR, 9).unwrap()[0];
    assert_eq!(
        (lane.state.as_str(), lane.task_key.as_str()),
        ("assigned", "agent-task-runner-9")
    );
    for n in [21, 22] {
        let l = &hub.shared.db.hub_lanes_for(APP_REPO, n).unwrap()[0];
        assert_eq!(l.task_key, format!("app-repo-{n}"), "{l:?}");
    }

    // A label for rhost put on an app-team issue by hand is taken off again and
    // the cycle stays where it is.
    gh.run(&[
        "issue",
        "edit",
        "21",
        "--repo",
        APP_REPO,
        "--add-label",
        "atr:rhost",
    ]);
    hub_tick(&hub, &memos, &gh, true).await;
    assert_eq!(gh.labels(APP_REPO, 21), labels21);
    let events = hub.shared.db.hub_events_for(APP_REPO, 21).unwrap();
    assert!(
        events.iter().any(|e| e.kind == "worker_not_allowed"),
        "{events:?}"
    );
    assert_eq!(app_worker(21), w21);
    atr::github::poll_once(&rhost.shared).await.unwrap();
    assert!(task_keys(&rhost, 21).is_empty());
}

/// Wakes the fake tincan recorded (one `ask` argv line per call) and its log.
fn tincan_wakes(tincan: &Path) -> (usize, String) {
    let log = std::fs::read_to_string(format!("{}.log", tincan.display())).unwrap_or_default();
    (log.lines().filter(|l| *l == "ask").count(), log)
}

/// #233: GitHub has merged or closed the issue, but a worker label, an intake
/// label and a worker task are still around. The hub claims nothing, adopts
/// nothing, edits nothing and wakes nobody; an open issue beside them still
/// gets its end-wake. Real `/status` over HTTP, real `gh` and `tincan`
/// wrappers against the stubs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn merged_and_closed_issues_get_no_claim_no_adoption_and_no_wake() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh = install_gh(root.path());
    let tincan = root.path().join("tincan");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-tincan.sh"),
        &tincan,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tincan, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let m1 = node(
        root.path(),
        "m1",
        &gh,
        true,
        &format!(
            "[[repo]]\nname = \"app-repo\"\npath = \"{{dir}}/app-repo\"\ngithub = \"{APP_REPO}\"\nlabel = \"atr:m1,atr:m1:ios,atr:m1:android\"\n"
        ),
    )
    .await;
    let hub = node(
        root.path(),
        "mhost",
        &gh,
        true,
        &format!(
            r#"[[repo]]
name = "app-repo"
path = "{{dir}}/app-repo"
github = "{APP_REPO}"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
[hub]
enabled = true
notify_agent = "app-team"
repos = ["app-repo"]
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
placement = false
[hub.router]
enabled = false
[hub.allowed_workers]
app-repo = ["m1"]
[notify.tincan]
enabled = true
bin = "{tincan}"
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "{m1}"
"#,
            tincan = tincan.display(),
            m1 = m1.status_url,
        ),
    )
    .await;
    let memos = Arc::new(Memos {
        placement: placement::Memo::new(),
        router: router::Memo::new(),
    });
    let lanes = |n: i64| hub.shared.db.hub_lanes_for(APP_REPO, n).unwrap();
    let event_kinds = |n: i64| -> Vec<String> {
        hub.shared
            .db
            .hub_events_for(APP_REPO, n)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    };
    // A task as a dispatcher leaves it on m1: a proof lane key, stopped.
    let leftover = |n: i64| {
        let key = format!("app-repo-{n}-android");
        let repo = root.path().join("m1/app-repo");
        m1.shared
            .db
            .upsert_task(&key, repo.to_str().unwrap(), Some(n))
            .unwrap();
        m1.shared.db.set_status(&key, "needs_attention").unwrap();
    };

    // #30: claimed while open, acked by m1, then merged with the worker
    // label and the task still there.
    gh.seed(APP_REPO, 30, "atr:code");
    hub_tick(&hub, &memos, &gh, true).await;
    assert_eq!(gh.labels(APP_REPO, 30), vec!["atr:m1"]);
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(task_keys(&m1, 30), vec!["app-repo-30"]);
    hub_tick(&hub, &memos, &gh, false).await;
    assert_eq!(lanes(30).len(), 1);
    assert_eq!(lanes(30)[0].task_key, "app-repo-30");
    gh.run(&["close", APP_REPO, "30", "merged"]);

    // #31: a merged PR the hub never knew: lane label, intake label and a
    // stopped task on m1. #32: a closed issue that still has an intake label.
    gh.seed(APP_REPO, 31, "atr:go,atr:m1:android");
    gh.run(&["close", APP_REPO, "31", "merged"]);
    leftover(31);
    gh.seed(APP_REPO, 32, "atr:code");
    gh.run(&["close", APP_REPO, "32"]);
    // #33: open, with the same kind of stopped task. This one is owed a wake.
    gh.seed(APP_REPO, 33, "bug");
    leftover(33);

    for _ in 0..2 {
        hub_tick(&hub, &memos, &gh, false).await;
        hub_tick(&hub, &memos, &gh, true).await;
        atr::github::poll_once(&m1.shared).await.unwrap();
        atr::github::poll_once(&hub.shared).await.unwrap();
    }

    // The open cycle of the merged issue is gone, with one event and no edit.
    assert!(lanes(30).is_empty(), "{:?}", lanes(30));
    assert_eq!(event_kinds(30), vec!["issue_closed"]);
    assert_eq!(gh.labels(APP_REPO, 30), vec!["atr:m1"]);
    // Nothing was recorded, claimed or started for the other two.
    for n in [31, 32] {
        assert!(lanes(n).is_empty(), "#{n}: {:?}", lanes(n));
        assert!(event_kinds(n).is_empty(), "#{n}");
        assert!(hub.shared.db.hub_wake(APP_REPO, n).unwrap().is_none());
        assert!(
            task_keys(&hub, n).is_empty(),
            "#{n} started on the hub host"
        );
    }
    assert_eq!(gh.labels(APP_REPO, 31), vec!["atr:go", "atr:m1:android"]);
    assert_eq!(gh.labels(APP_REPO, 32), vec!["atr:code"]);
    assert_eq!(task_keys(&m1, 31), vec!["app-repo-31-android"]);
    assert!(task_keys(&m1, 32).is_empty());

    // Exactly one wake went out, and it is the open issue's.
    let open = lanes(33);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].state, "failed");
    let (count, log) = tincan_wakes(&tincan);
    assert_eq!(count, 1, "{log}");
    assert!(log.contains(&format!("{APP_REPO}#33 failed")), "{log}");
    for n in [30, 31, 32] {
        assert!(
            !log.contains(&format!("{APP_REPO}#{n} ")),
            "woke for #{n}: {log}"
        );
    }
    // The merged and closed issues were never edited or commented on.
    let gh_log = std::fs::read_to_string(root.path().join("gh-state/gh.log")).unwrap();
    for n in [31, 32] {
        for verb in ["edit", "comment"] {
            assert!(
                !gh_log.contains(&format!("issue {verb} {n} ")),
                "#{n} got an `issue {verb}`: {gh_log}"
            );
        }
    }
    assert_eq!(
        gh_log.matches("issue edit 30 ").count(),
        1,
        "only the claim edited #30: {gh_log}"
    );
}

/// `tasks[]` row of `key` from a node's `/status`, read over HTTP as the hub
/// reads it.
async fn status_task(n: &Node, key: &str) -> serde_json::Value {
    let url = n.status_url.clone();
    let st: serde_json::Value =
        tokio::task::spawn_blocking(move || ureq::get(&url).call().unwrap().into_json().unwrap())
            .await
            .unwrap();
    st["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["key"] == key)
        .cloned()
        .unwrap_or_else(|| panic!("no {key} in {}", n.status_url))
}

/// The done row of `key` in the node's `atr status` text.
fn done_row(n: &Node, key: &str) -> String {
    let text = atr::app::format_status_table(&n.shared, None);
    text.lines()
        .skip_while(|l| !l.starts_with("done ("))
        .find(|l| l.split_whitespace().next() == Some(key))
        .unwrap_or_else(|| panic!("no done row for {key} in\n{text}"))
        .to_string()
}

/// The rehearsal of #246: a worker finishes a task the hub handed it, and
/// the worker label stays on the issue, so every poll lists it again. The
/// poll rewrote the task's `updated`, which `atr status`, `/status` and the
/// hub showed as the finish time: every finished task had finished "now".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_task_keeps_its_finish_time_while_the_polls_go_on() {
    std::env::set_var("ATR_PLAN_USAGE", "off");
    let root = tempfile::tempdir().unwrap();
    let gh = install_gh(root.path());
    let m1 = node(
        root.path(),
        "m1",
        &gh,
        true,
        &format!(
            "[[repo]]\nname = \"app-repo\"\npath = \"{{dir}}/app-repo\"\ngithub = \"{APP_REPO}\"\nlabel = \"atr:m1,atr:m1:ios,atr:m1:android\"\n"
        ),
    )
    .await;
    let hub = node(
        root.path(),
        "mhost",
        &gh,
        true,
        &format!(
            r#"[[repo]]
name = "app-repo"
path = "{{dir}}/app-repo"
github = "{APP_REPO}"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
[hub]
enabled = true
notify_agent = "app-team"
repos = ["app-repo"]
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
placement = false
[hub.router]
enabled = false
[hub.allowed_workers]
app-repo = ["m1"]
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "{m1}"
"#,
            m1 = m1.status_url,
        ),
    )
    .await;
    let memos = Arc::new(Memos {
        placement: placement::Memo::new(),
        router: router::Memo::new(),
    });
    let key = "app-repo-40";
    let db = &m1.shared.db;

    // Handed to m1, picked up by its poller, acked by the hub.
    gh.seed(APP_REPO, 40, "atr:code");
    hub_tick(&hub, &memos, &gh, true).await;
    atr::github::poll_once(&m1.shared).await.unwrap();
    assert_eq!(task_keys(&m1, 40), vec![key]);
    hub_tick(&hub, &memos, &gh, false).await;
    assert!(status_task(&m1, key).await["finished_at"].is_null());

    // m1 runs it and parks it after a good turn.
    assert!(db.claim_task(key).unwrap());
    let run = db.start_run(key, "claude", "m").unwrap();
    db.finish_run(run, "success", Some(0)).unwrap();
    db.set_status(key, "waiting").unwrap();
    let done = status_task(&m1, key).await;
    let finished = done["finished_at"]
        .as_str()
        .expect("a finish time")
        .to_string();
    let written = done["updated"].as_str().unwrap().to_string();

    // The hub reads the result; the worker label is still on the issue.
    hub_tick(&hub, &memos, &gh, false).await;
    let lane = &hub.shared.db.hub_lanes_for(APP_REPO, 40).unwrap()[0];
    assert_eq!(
        (lane.state.as_str(), lane.task_key.as_str()),
        ("passed", key)
    );
    assert!(
        gh.labels(APP_REPO, 40).contains(&"atr:m1".to_string()),
        "{:?}",
        gh.labels(APP_REPO, 40)
    );
    let lists = |log: &str| {
        log.matches("issue list --repo acme/app-repo --label atr:m1 ")
            .count()
    };
    let gh_log = || std::fs::read_to_string(root.path().join("gh-state/gh.log")).unwrap();
    let listed = lists(&gh_log());

    // Polls and hub passes go on. Each m1 poll lists the issue again.
    for _ in 0..3 {
        atr::github::poll_once(&m1.shared).await.unwrap();
        atr::github::poll_once(&hub.shared).await.unwrap();
        hub_tick(&hub, &memos, &gh, false).await;
        hub_tick(&hub, &memos, &gh, true).await;
    }
    assert_eq!(lists(&gh_log()), listed + 3, "{}", gh_log());
    let later = status_task(&m1, key).await;
    assert_eq!(later["finished_at"], finished.as_str());
    assert_eq!(later["updated"], written.as_str(), "a poll wrote the row");
    assert_eq!(later["status"], "waiting");
    assert_eq!(task_keys(&m1, 40), vec![key], "no second task");
    assert_eq!(
        hub.shared.db.hub_lanes_for(APP_REPO, 40).unwrap()[0].state,
        "passed"
    );

    // What `atr status` prints: finished yesterday at 10:00, and it still
    // says so a few polls later (it used to say the current minute).
    let then = "2026-12-03T10:00:00.000Z";
    db.set_timestamps(key, then, then).unwrap();
    let row = done_row(&m1, key);
    let shown = m1
        .shared
        .config
        .read()
        .unwrap()
        .display_timezone
        .format_str(then);
    assert!(row.ends_with(&shown), "{row} / {shown}");
    for _ in 0..3 {
        atr::github::poll_once(&m1.shared).await.unwrap();
    }
    assert_eq!(done_row(&m1, key), row);
    let last = status_task(&m1, key).await;
    assert_eq!(
        (last["finished_at"].as_str(), last["updated"].as_str()),
        (Some(then), Some(then))
    );
}

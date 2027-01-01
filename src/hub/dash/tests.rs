use super::*;

const NOW: &str = "2026-12-03T11:05:00Z";

fn now() -> Timestamp {
    crate::rfc3339::parse(NOW).unwrap()
}

fn at(s: &str) -> Timestamp {
    crate::rfc3339::parse(s).unwrap()
}

fn cfg(extra: &str) -> Config {
    crate::config::parse_config_toml(&format!(
        r#"
display_timezone = "Asia/Dubai"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[repo]]
name = "app-repo"
path = "/tmp"
github = "acme/app-repo"
label = "atr:mhost"
[hub]
enabled = true
intake_labels = ["atr:go", "atr:code"]
coding_labels = ["atr:code"]
[[worker]]
name = "mhost"
status_url = "http://127.0.0.1:1/status"
[[worker]]
name = "m1"
status_url = "http://127.0.0.1:2/status"
{extra}
"#
    ))
    .unwrap()
}

/// A worker `/status` with the fields the hub reads. `tasks` are raw rows.
fn status(tasks: Vec<Value>) -> Value {
    let running: Vec<Value> = tasks
        .iter()
        .filter(|t| t["status"] == "running")
        .map(|t| t["key"].clone())
        .collect();
    json!({
        "version": "0.1.75",
        "github_auth": {"level": "ok"},
        "intake_paused": false,
        "running": running,
        "providers": [{"name": "claude", "kind": "claude", "enabled": true, "inflight": running.len()}],
        "host": {
            "waiting": null,
            "slots": {
                "testing": {"inflight": 0, "max": 1},
                "coding": {"inflight": running.len(), "max": 3},
                "research": {"inflight": 0, "max": 3},
                "total": {"inflight": running.len(), "max": 3},
            },
            "compute": {"cores": 10, "load1": 4.2, "load_per_core": 0.42,
                        "available_memory_mb": 21504, "total_memory_mb": 49152},
            "heavy": {"atr": 0, "testing": 0, "external": 0, "max": 0},
            "limits": {"enabled": false},
        },
        "runner_lock": {"held": false},
        "capabilities": {"ios": true, "android": true},
        "tasks": tasks,
    })
}

fn task(key: &str, issue: i64, st: &str, updated: &str) -> Value {
    json!({
        "key": key, "issue": issue, "repo": "app-repo", "role": "worker", "status": st,
        "title": format!("Fix the thing in #{issue}"), "provider": "claude",
        "updated": updated, "why": "", "last_outcome": if st == "done" { "success" } else { "" },
        "issue_url": format!("https://github.com/acme/app-repo/issues/{issue}"),
    })
}

fn up(v: Value, secs_ago: i64) -> Snap {
    let t = now() - jiff::SignedDuration::from_secs(secs_ago);
    Snap {
        status: Some(v),
        ok_at: Some(t),
        tried_at: Some(t),
        ..Snap::default()
    }
}

fn silent(last_ok_secs_ago: Option<i64>) -> Snap {
    Snap {
        status: None,
        ok_at: last_ok_secs_ago.map(|s| now() - jiff::SignedDuration::from_secs(s)),
        tried_at: Some(now()),
        error: "GET http://127.0.0.1:2/status: connection refused".into(),
        misses: 1,
        ..Snap::default()
    }
}

struct Fix {
    cfg: Config,
    snaps: HashMap<String, Snap>,
    lanes: Vec<HubLane>,
    events: Vec<HubEvent>,
    samples: Vec<QuotaSample>,
    waiting: Vec<(String, String)>,
    heartbeats: Vec<HubHeartbeat>,
    hub_host: Option<String>,
    /// Addresses this test's hub host owns besides loopback.
    here: Vec<String>,
    hub_version: String,
    paused: bool,
    worker_samples: HashMap<String, Vec<HubWorkerSample>>,
    range: super::super::history::Range,
    gh_ended: HashMap<(String, i64), String>,
}

impl Fix {
    fn new(extra: &str) -> Self {
        Self {
            cfg: cfg(extra),
            snaps: HashMap::new(),
            lanes: Vec::new(),
            events: Vec::new(),
            samples: Vec::new(),
            waiting: Vec::new(),
            heartbeats: Vec::new(),
            hub_host: Some("hub-host".into()),
            here: Vec::new(),
            hub_version: crate::VERSION.to_string(),
            paused: false,
            worker_samples: HashMap::new(),
            range: super::super::history::Range::from_query(Some("period=30d"), now()).unwrap(),
            gh_ended: HashMap::new(),
        }
    }
    /// GitHub has merged or closed this pull request or issue (the hub's
    /// `attention_gh` note).
    fn gh_said(mut self, repo: &str, n: i64, word: &str) -> Self {
        self.gh_ended
            .extend(gh_ended_of(&[(repo.into(), n, word.into(), String::new())]));
        self
    }
    /// The range the page asked for (`?period=…`).
    fn period(mut self, query: &str) -> Self {
        self.range = super::super::history::Range::from_query(Some(query), now()).unwrap();
        self
    }
    fn snap(mut self, name: &str, s: Snap) -> Self {
        self.snaps.insert(name.into(), s);
        self
    }
    fn build(&self) -> Value {
        let same_host = same_host_workers(&self.cfg.workers, self.hub_host.as_deref(), &|h| {
            self.here.iter().any(|a| a == h)
        });
        build(&Input {
            cfg: &self.cfg,
            now: now(),
            snaps: &self.snaps,
            lanes: &self.lanes,
            events: &self.events,
            samples: &self.samples,
            waiting: &self.waiting,
            heartbeats: &self.heartbeats,
            hub_host: self.hub_host.as_deref(),
            same_host: &same_host,
            hub_version: &self.hub_version,
            intake_paused: self.paused,
            worker_samples: &self.worker_samples,
            range: &self.range,
            gh_ended: &self.gh_ended,
        })
    }
}

fn lane(issue: i64, name: &str, worker: &str, state: &str, created: &str) -> HubLane {
    HubLane {
        repo: "acme/app-repo".into(),
        issue,
        lane: name.into(),
        intake: "atr:go".into(),
        kind: if name.is_empty() { "coding" } else { "proof" }.into(),
        worker: worker.into(),
        label: if name.is_empty() {
            format!("atr:{worker}")
        } else {
            format!("atr:{worker}:{name}")
        },
        state: state.into(),
        tries: 0,
        misses: 0,
        task_key: String::new(),
        detail: String::new(),
        created: created.into(),
        head_sha: String::new(),
        labels_sig: String::new(),
        route_reason: String::new(),
        seen_detail: String::new(),
    }
}

fn rows<'a>(v: &'a Value, group: &str) -> &'a Vec<Value> {
    v["tasks"][group]["rows"].as_array().unwrap()
}

fn card<'a>(v: &'a Value, name: &str) -> &'a Value {
    v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == name)
        .unwrap()
}

#[test]
fn every_configured_machine_gets_a_card_from_config_alone() {
    // The card list is the hub's `[[worker]]` list: a host added to it shows
    // with its state, version, load, memory and slots, with no code change.
    // The hub's own host is such an entry (its worker service on loopback).
    let extra = r#"
[[worker]]
name = "hub-host"
status_url = "http://127.0.0.1:7420/status"
[[worker]]
name = "host-z"
status_url = "http://127.0.0.1:3/status"
"#;
    let mut hub_host = status(vec![]);
    hub_host["version"] = json!("0.1.90");
    let f = Fix::new(extra)
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5))
        .snap("hub-host", up(hub_host, 2))
        .snap("host-z", silent(None));
    let v = f.build();
    let names: Vec<&str> = v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 4, "{names:?}");
    for n in ["mhost", "m1", "hub-host", "host-z"] {
        assert!(names.contains(&n), "{n} missing from {names:?}");
    }
    let h = card(&v, "hub-host");
    assert_eq!(h["word"], "Up");
    assert_eq!(h["version"], "0.1.90");
    assert_eq!(h["cpu"], "42%");
    assert_eq!(h["memory"], "21.0 of 48 GB available (43%)");
    assert_eq!(h["slots"]["text"], "3 of 3 slots free");
    // A configured machine that does not answer is a card too, and counts.
    assert_eq!(card(&v, "host-z")["state"], "down");
    assert_eq!(
        v["overall"]["summary"],
        "3 of 4 machines up · 0 tasks running · 0 waiting · 0 stuck"
    );
}

/// Point every `[[worker]]` at its own remote host, as a hub apart from them.
fn remote_workers(mut f: Fix) -> Fix {
    for w in &mut f.cfg.workers {
        w.status_url = format!("https://{}.example.net/status", w.name);
    }
    f
}

#[test]
fn a_hub_on_a_host_of_its_own_gets_its_own_card() {
    let f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    let v = f.build();
    let cards = v["workers"].as_array().unwrap();
    assert_eq!(cards.len(), 3);
    let hub = card(&v, "hub-host");
    assert_eq!(hub["roles"], json!(["hub"]));
    assert_eq!(hub["roles_text"], "hub");
    assert_eq!(hub["word"], "Up");
    assert_eq!(hub["version"], crate::VERSION);
    // The workers keep their single role, and the hub is not a worker in the
    // machine counts.
    assert_eq!(card(&v, "mhost")["roles"], json!(["worker"]));
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up · 0 tasks running · 0 waiting · 0 stuck"
    );
    assert_eq!(v["overall"]["level"], "ok");
}

fn hub_cards(v: &Value) -> usize {
    v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["roles"].as_array().unwrap().iter().any(|r| r == "hub"))
        .count()
}

fn names_are_unique(v: &Value) -> bool {
    let names: Vec<&str> = v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["name"].as_str().unwrap())
        .collect();
    let set: HashSet<&&str> = names.iter().collect();
    set.len() == names.len()
}

#[test]
fn a_worker_on_the_hub_host_shares_one_card_with_the_hub() {
    // By a loopback status_url, by the host's own full name, by a
    // non-loopback address of the host, and in-process.
    for url in [
        "http://127.0.0.1:7420/status",
        "http://127.3.4.5:7420/status",
        "http://localhost:7420/status",
        "http://[::1]:7420/status",
        "https://Hub-Host/status",
        "https://hub-host./status",
        "http://192.0.2.10:7420/status",
        "https://alias.example.net/status",
    ] {
        let mut f = remote_workers(Fix::new(""))
            .snap("mhost", up(status(vec![]), 5))
            .snap("m1", up(status(vec![]), 5));
        f.here = vec!["192.0.2.10".into(), "alias.example.net".into()];
        f.cfg.workers[0].status_url = url.into();
        let v = f.build();
        assert_eq!(
            v["workers"].as_array().unwrap().len(),
            2,
            "{url}: one card per host"
        );
        let c = card(&v, "mhost");
        assert_eq!(c["roles"], json!(["hub", "worker"]), "{url}");
        assert_eq!(c["roles_text"], "hub and worker");
        assert_eq!(card(&v, "m1")["roles"], json!(["worker"]));
        assert_eq!(hub_cards(&v), 1, "{url}");
        assert!(
            v["workers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["hub_only"].is_null()),
            "{url}: no hub-only card beside the worker"
        );
        assert_eq!(
            v["overall"]["summary"],
            "2 of 2 machines up · 0 tasks running · 0 waiting · 0 stuck"
        );
    }
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[1].local = true;
    let v = f.build();
    assert_eq!(v["workers"].as_array().unwrap().len(), 2);
    assert_eq!(card(&v, "m1")["roles"], json!(["hub", "worker"]));
}

#[test]
fn another_host_with_the_same_first_name_is_not_the_hub_host() {
    // `hub-host.example.net` is some other machine, not `hub-host`.
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[0].status_url = "https://hub-host.example.net/status".into();
    let v = f.build();
    assert_eq!(v["workers"].as_array().unwrap().len(), 3);
    assert_eq!(card(&v, "mhost")["roles"], json!(["worker"]));
    assert_eq!(card(&v, "hub-host")["hub_only"], true);
}

#[test]
fn the_hub_mark_goes_to_a_worker_that_is_on_and_answering() {
    // The first worker on the hub host is off, then one that is down: the
    // mark moves to the one that answers; one card, never a second.
    let mut f = Fix::new("")
        .snap("mhost", silent(None))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[0].enabled = false;
    let v = f.build();
    assert_eq!(v["workers"].as_array().unwrap().len(), 2);
    assert_eq!(card(&v, "m1")["roles"], json!(["hub", "worker"]));
    assert_eq!(card(&v, "mhost")["roles"], json!(["worker"]));

    let f = Fix::new("")
        .snap("mhost", silent(Some(900)))
        .snap("m1", up(status(vec![]), 5));
    let v = f.build();
    assert_eq!(card(&v, "m1")["roles"], json!(["hub", "worker"]));
    assert_eq!(hub_cards(&v), 1);

    // Only a disabled one on the host: it still carries the mark.
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[0].status_url = "http://127.0.0.1:7420/status".into();
    f.cfg.workers[0].enabled = false;
    let v = f.build();
    assert_eq!(v["workers"].as_array().unwrap().len(), 2);
    assert_eq!(card(&v, "mhost")["roles"], json!(["hub", "worker"]));
}

#[test]
fn two_workers_on_the_hub_host_put_the_hub_role_on_one_card() {
    let f = Fix::new("")
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    let v = f.build();
    assert_eq!(
        v["workers"].as_array().unwrap().len(),
        2,
        "no hub-only card"
    );
    assert_eq!(hub_cards(&v), 1);
    assert!(v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["hub_only"].is_null()));
}

#[test]
fn the_hub_only_card_has_no_heartbeat_and_never_shares_a_name() {
    let f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    let v = f.build();
    let hub = card(&v, "hub-host");
    assert_eq!(hub["hub_only"], true);
    assert!(hub["heartbeat"].is_null() && hub["status_read"].is_null());
    assert!(names_are_unique(&v));

    // A remote worker that has the hub host's name: the hub card is renamed.
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[0].name = "hub-host".into();
    f.snaps.insert("hub-host".into(), up(status(vec![]), 5));
    let v = f.build();
    assert_eq!(v["workers"].as_array().unwrap().len(), 3);
    assert!(names_are_unique(&v));
    assert_eq!(card(&v, "hub-host (hub)")["hub_only"], true);

    // Even the fallback names are taken: still a name no card has.
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[0].name = "hub-host".into();
    f.cfg.workers[1].name = "hub-host (hub)".into();
    let v = f.build();
    assert_eq!(v["workers"].as_array().unwrap().len(), 3);
    assert!(names_are_unique(&v));

    // The next free names run on without a gap.
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.cfg.workers[0].name = "hub-host".into();
    f.cfg.workers[1].name = "hub-host (hub)".into();
    f.cfg.workers.push(f.cfg.workers[0].clone());
    f.cfg.workers[2].name = "hub-host (hub 2)".into();
    let v = f.build();
    assert!(names_are_unique(&v));
    assert_eq!(card(&v, "hub-host (hub 3)")["hub_only"], true);

    // No host name (the lookup failed): the card is `hub`, never `unknown`.
    let mut f = remote_workers(Fix::new(""))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5));
    f.hub_host = None;
    let v = f.build();
    assert_eq!(card(&v, "hub")["hub_only"], true);
    assert!(v["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["name"] != "unknown"));
}

#[test]
fn the_address_check_knows_loopback_and_not_a_documentation_address() {
    assert!(address_is_here("127.0.0.1"));
    assert!(address_is_here("::1"));
    assert!(address_is_here("localhost"));
    // Binds anywhere, so it must not count as an address of this host.
    assert!(!address_is_here("0.0.0.0"));
    assert!(!address_is_here("::"));
    assert!(!address_is_here("::ffff:0.0.0.0"));
    assert!(address_is_here("::ffff:127.0.0.1"));
    // 192.0.2.0/24 is reserved for documentation: never an address of a host.
    assert!(!address_is_here("192.0.2.77"));
}

#[test]
fn all_good_when_every_machine_answers_and_nothing_is_stuck() {
    let f = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![task(
                    "app-repo-363",
                    363,
                    "running",
                    "2026-12-03T10:50:00Z",
                )]),
                12,
            ),
        )
        .snap("m1", up(status(vec![]), 3));
    let v = f.build();
    assert_eq!(v["overall"]["level"], "ok");
    assert_eq!(v["overall"]["headline"], "All good");
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up · 1 task running · 0 waiting · 0 stuck"
    );
    assert!(v["overall"]["problems"].as_array().unwrap().is_empty());
    // UTC first, the display zone's city in brackets.
    assert_eq!(v["now"], "11:05 UTC (15:05 Dubai)");

    let mhost = card(&v, "mhost");
    assert_eq!(mhost["word"], "Up");
    assert_eq!(mhost["note"], "working");
    assert_eq!(mhost["heartbeat"]["text"], "12 s ago");
    assert_eq!(mhost["heartbeat"]["at"], "11:04 UTC (15:04 Dubai)");
    assert_eq!(mhost["slots"]["text"], "2 of 3 slots free");
    assert_eq!(mhost["cpu"], "42%");
    assert_eq!(mhost["memory"], "21.0 of 48 GB available (43%)");
    assert_eq!(mhost["running"][0]["title"], "Fix the thing in #363");
    assert_eq!(
        mhost["running"][0]["url"],
        "https://github.com/acme/app-repo/issues/363"
    );
    let m1 = card(&v, "m1");
    assert_eq!(
        (m1["word"].as_str(), m1["note"].as_str()),
        (Some("Up"), Some("idle"))
    );
    assert_eq!(m1["heartbeat"]["text"], "just now");
    assert_eq!(m1["slots"]["text"], "3 of 3 slots free");

    let run = rows(&v, "running");
    assert_eq!(run.len(), 1);
    assert_eq!(run[0]["machine"], "mhost");
    assert_eq!(run[0]["what"], "app-repo #363");
    assert_eq!(run[0]["links"][0]["text"], "issue #363");
}

#[test]
fn a_silent_machine_needs_attention_and_all_silent_is_down() {
    let f = Fix::new("")
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", silent(Some(6 * 60)));
    let v = f.build();
    assert_eq!(v["overall"]["level"], "attention");
    assert_eq!(v["overall"]["headline"], "Needs attention");
    assert_eq!(
        v["overall"]["problems"][0]["text"],
        "m1 is not answering (last answered 6 min ago)"
    );
    let m1 = card(&v, "m1");
    assert_eq!(m1["word"], "Down");
    assert_eq!(m1["level"], "fail");
    assert_eq!(m1["note"], "not answering; last answered 6 min ago");
    assert_eq!(m1["heartbeat"]["text"], "6 min ago");
    assert!(m1["slots"].is_null());
    // The connection error is a detail, not main-view text.
    let d = m1["details"].to_string();
    assert!(d.contains("connection refused"), "{d}");

    let f = Fix::new("")
        .snap("mhost", silent(None))
        .snap("m1", silent(Some(40)));
    let v = f.build();
    assert_eq!(v["overall"]["level"], "down");
    assert_eq!(v["overall"]["headline"], "Down");
    assert_eq!(v["overall"]["summary"], "No machine is answering the hub.");
    assert_eq!(card(&v, "mhost")["note"], "has not answered the hub yet");
    assert!(card(&v, "mhost")["heartbeat"].is_null());
}

#[test]
fn a_machine_never_read_is_down_until_it_answers() {
    // No snapshot at all (hub just started): not "all good".
    let v = Fix::new("").build();
    assert_eq!(v["overall"]["level"], "down");
}

#[test]
fn resting_draining_and_off_machines_are_not_problems() {
    // 15:05 in Dubai is outside 20:00-23:00.
    let f = Fix::new(
        r#"
[[worker]]
name = "laptop"
status_url = "http://127.0.0.1:3/status"
daytime_only = true
window = "20:00-23:00"
[[worker]]
name = "old"
status_url = "http://127.0.0.1:4/status"
enabled = false
[[worker]]
name = "leaving"
status_url = "http://127.0.0.1:5/status"
drain = true
"#,
    )
    .snap("mhost", up(status(vec![]), 1))
    .snap("m1", up(status(vec![]), 1))
    .snap("laptop", silent(None))
    .snap("leaving", up(status(vec![]), 1));
    let v = f.build();
    assert_eq!(v["overall"]["level"], "ok", "{}", v["overall"]);
    assert_eq!(
        v["overall"]["summary"],
        "3 of 3 machines up · 0 tasks running · 0 waiting · 0 stuck"
    );
    let l = card(&v, "laptop");
    assert_eq!(l["word"], "Off hours");
    assert_eq!(l["note"], "outside its working hours (20:00-23:00)");
    assert_eq!(l["window"], "20:00-23:00");
    assert_eq!(card(&v, "old")["word"], "Off");
    let d = card(&v, "leaving");
    assert_eq!(d["word"], "Draining");
    assert_eq!(d["note"], "finishing its work; gets nothing new");
    assert_eq!(d["drain"], true);
}

/// #254, the rehearsal: one machine is Limited (GitHub intake off) and two
/// issues wait that no machine could take. The top line said "All good".
#[test]
fn a_limited_machine_and_issues_nobody_can_take_need_attention() {
    let mut off = status(vec![]);
    off["github_auth"] = json!({"level": "off", "configured": false});
    let mut f = Fix::new("")
        .snap("mhost", up(status(vec![]), 1))
        .snap("m1", up(off, 1));
    // The Limited machine alone is already not "All good".
    let v = f.build();
    assert_eq!(v["overall"]["level"], "attention", "{}", v["overall"]);
    assert_eq!(v["overall"]["headline"], "Needs attention");
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up, 1 limited · 0 tasks running · 0 waiting · 0 stuck"
    );
    assert_eq!(
        v["overall"]["problems"],
        json!([{"level": "warn",
                "text": "GitHub intake is off on m1, so the hub cannot hand it work"}])
    );
    let m1 = card(&v, "m1");
    assert_eq!(
        (m1["word"].as_str(), m1["level"].as_str()),
        (Some("Limited"), Some("warn"))
    );

    // Two issues nobody can take, and one that only waits for a busy machine.
    f.waiting = vec![
        (
            "acme/reh-alpha#11".into(),
            "no worker can take it (m1: GitHub intake off; \
             not allowed for acme/reh-alpha coding: mhost)"
                .into(),
        ),
        (
            "acme/reh-beta#11".into(),
            "no worker can take it (mhost: draining; not allowed for acme/reh-beta coding: m1)"
                .into(),
        ),
        (
            "acme/app-repo#520".into(),
            "no worker under limits (mhost: busy (coding); m1: GitHub intake off)".into(),
        ),
    ];
    let v = f.build();
    assert_eq!(v["overall"]["level"], "attention");
    assert_eq!(v["overall"]["headline"], "Needs attention");
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up, 1 limited · 0 tasks running · 3 waiting, 2 cannot be taken · 0 stuck"
    );
    let problems: Vec<&str> = v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        problems,
        [
            "GitHub intake is off on m1, so the hub cannot hand it work",
            "2 issues cannot be taken by any machine: acme/reh-alpha #11, acme/reh-beta #11",
        ]
    );
    // The rows say which wait ends by itself ("yet") and which does not.
    let w = rows(&v, "waiting");
    assert_eq!(
        w[0]["reason"],
        "no machine can take it: m1: GitHub intake off; not allowed for acme/reh-alpha coding: mhost"
    );
    assert_eq!(
        w[2]["reason"],
        "no machine can take it yet: mhost: busy (coding); m1: GitHub intake off"
    );
}

#[test]
fn an_issue_nobody_can_take_needs_attention_and_a_busy_wait_does_not() {
    // Every machine is fine, the issue only waits for room: still all good.
    let mut f = Fix::new("")
        .snap("mhost", up(status(vec![]), 1))
        .snap("m1", up(status(vec![]), 1));
    f.waiting = vec![(
        "acme/app-repo#520".into(),
        "no worker under limits (mhost: busy (coding); m1: projected load 1.10/core > 0.85)".into(),
    )];
    let v = f.build();
    assert_eq!(v["overall"]["headline"], "All good", "{}", v["overall"]);
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up · 0 tasks running · 1 waiting · 0 stuck"
    );

    // A draining machine is not a problem by itself; an issue only it may
    // take is, for as long as it drains.
    let mut f = Fix::new(
        "[[worker]]\nname = \"leaving\"\nstatus_url = \"http://127.0.0.1:5/status\"\ndrain = true\n",
    )
    .snap("mhost", up(status(vec![]), 1))
    .snap("m1", up(status(vec![]), 1))
    .snap("leaving", up(status(vec![]), 1));
    assert_eq!(f.build()["overall"]["headline"], "All good");
    f.waiting = vec![(
        "acme/reh-beta#11".into(),
        "no worker can take it (leaving: draining; not allowed for acme/reh-beta coding: mhost, m1)"
            .into(),
    )];
    let v = f.build();
    assert_eq!(v["overall"]["level"], "attention");
    assert_eq!(v["overall"]["headline"], "Needs attention");
    assert_eq!(
        v["overall"]["summary"],
        "3 of 3 machines up · 0 tasks running · 1 waiting, 1 cannot be taken · 0 stuck"
    );
    assert_eq!(
        v["overall"]["problems"],
        json!([{"level": "warn",
                "text": "1 issue cannot be taken by any machine: acme/reh-beta #11"}])
    );

    // Many: the first three are named, the rest counted.
    f.waiting = (1..=5)
        .map(|n| {
            (
                format!("acme/reh-beta#{n}"),
                "no worker can take it (leaving: draining)".to_string(),
            )
        })
        .collect();
    let v = f.build();
    assert_eq!(
        v["overall"]["problems"][0]["text"],
        "5 issues cannot be taken by any machine: \
         acme/reh-beta #1, acme/reh-beta #2, acme/reh-beta #3 and 2 more"
    );
}

#[test]
fn machine_states_read_in_plain_words() {
    let mut auth = status(vec![]);
    auth["github_auth"]["level"] = json!("fail");
    let mut paused = status(vec![]);
    paused["intake_paused"] = json!(true);
    let f = Fix::new("")
        .snap("mhost", up(auth, 1))
        .snap("m1", up(paused, 1));
    let v = f.build();
    assert_eq!(card(&v, "mhost")["word"], "Needs attention");
    assert_eq!(
        card(&v, "mhost")["note"],
        "GitHub sign-in is failing on this machine"
    );
    assert_eq!(card(&v, "m1")["word"], "Paused");
    assert_eq!(v["overall"]["level"], "attention");
    assert_eq!(
        v["overall"]["problems"][0]["text"],
        "GitHub sign-in is failing on mhost"
    );
}

#[test]
fn a_paused_hub_needs_attention() {
    let mut f = Fix::new("")
        .snap("mhost", up(status(vec![]), 1))
        .snap("m1", up(status(vec![]), 1));
    f.paused = true;
    let v = f.build();
    assert_eq!(v["overall"]["level"], "attention");
    assert!(v["overall"]["problems"][0]["text"]
        .as_str()
        .unwrap()
        .starts_with("New work is paused on the hub"));
}

#[test]
fn tasks_are_grouped_with_plain_reasons_and_links() {
    let mut queued = task("app-repo-401", 401, "queued", "2026-12-03T11:00:00Z");
    queued["why"] = json!("after app-repo-170");
    let mut held = task("app-repo-402", 402, "held", "2026-12-03T10:05:00Z");
    held["why"] = json!("waiting for #170 to merge");
    let mut needs = task(
        "app-repo-403",
        403,
        "needs_attention",
        "2026-12-03T09:05:00Z",
    );
    needs["why"] = json!("tests edited; approve to continue");
    let mut failed = task("app-repo-404", 404, "failed", "2026-12-03T08:05:00Z");
    failed["why"] = json!("stalled");
    let old_failed = task("app-repo-300", 300, "failed", "2026-11-20T08:05:00Z");
    let cancelled = task("app-repo-405", 405, "cancelled", "2026-12-03T08:05:00Z");
    let mut done = task("app-repo-406", 406, "done", "2026-12-03T07:00:00Z");
    done["pr_url"] = json!("https://github.com/acme/app-repo/pull/410");
    // Both finished the day before; `Fix`'s range (30 days) holds them.
    let done_yesterday = task("app-repo-390", 390, "done", "2026-12-02T19:00:00Z");
    let done_early = task("app-repo-391", 391, "waiting", "2026-12-02T21:00:00Z");
    let chat = task("tg42", 0, "waiting", "2026-12-03T10:00:00Z");
    let tui = task("cli-default", 0, "waiting", "2026-12-03T10:00:00Z");
    let mut plain = task("free-queue", 0, "queued", "2026-12-03T11:04:00Z");
    plain["title"] = json!("");
    plain["issue"] = Value::Null;
    plain["issue_url"] = Value::Null;
    let mut queued2 = task("app-repo-407", 407, "queued", "2026-12-03T11:00:00Z");
    queued2["why"] = json!("after app-repo-401,other-key");
    let f = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![
                    queued,
                    queued2,
                    held,
                    needs,
                    failed,
                    old_failed,
                    cancelled,
                    done,
                    done_yesterday,
                    done_early,
                    chat,
                    tui,
                    plain,
                ]),
                2,
            ),
        )
        .snap("m1", up(status(vec![]), 2));
    let v = f.build();

    let w = rows(&v, "waiting");
    assert_eq!(w.len(), 3, "{w:?}");
    let q = w.iter().find(|r| r["what"] == "app-repo #401").unwrap();
    // The task it waits for is not on this machine's list: its name stays.
    assert_eq!(q["reason"], "waiting for app-repo-170 to finish");
    let q2 = w.iter().find(|r| r["what"] == "app-repo #407").unwrap();
    assert_eq!(
        q2["reason"],
        "waiting for app-repo #401, other-key to finish"
    );
    assert_eq!(q["since"], "5 min ago");
    let p = w.iter().find(|r| r["title"] == "free-queue").unwrap();
    assert_eq!(p["reason"], "waiting for a free slot on mhost");

    let h = rows(&v, "held");
    assert_eq!(h.len(), 1);
    assert_eq!(h[0]["reason"], "waiting for #170 to merge");

    let s = rows(&v, "failed_7d");
    assert_eq!(s.len(), 2, "{s:?}");
    assert_eq!(
        s.iter().find(|r| r["what"] == "app-repo #403").unwrap()["reason"],
        "needs a look: tests edited; approve to continue"
    );
    assert_eq!(
        s.iter().find(|r| r["what"] == "app-repo #404").unwrap()["reason"],
        "failed: stalled"
    );
    // The Nov 20 failure is past 7 days but inside 30, and no longer hidden.
    assert_eq!(v["tasks"]["failed_7d"]["total"], s.len());
    let f30 = rows(&v, "failed_30d");
    assert_eq!(f30.len(), s.len() + 1, "{f30:?}");
    assert!(f30.iter().any(|r| r["what"] == "app-repo #300"));
    assert!(v["tasks"].get("older_failed").is_none());

    let d = rows(&v, "done");
    let whats: Vec<&str> = d.iter().map(|r| r["what"].as_str().unwrap()).collect();
    // Newest first.
    assert_eq!(
        whats,
        ["app-repo #406", "app-repo #391", "app-repo #390"],
        "{whats:?}"
    );
    let pr = d.iter().find(|r| r["what"] == "app-repo #406").unwrap();
    assert_eq!(pr["reason"], "finished");
    assert_eq!(pr["since"], "07:00 UTC (11:00 Dubai)");
    assert_eq!(pr["links"][0]["text"], "pull request");
    assert_eq!(
        pr["links"][0]["url"],
        "https://github.com/acme/app-repo/pull/410"
    );
    assert_eq!(pr["links"][1]["text"], "issue #406");

    assert_eq!(v["overall"]["level"], "attention");
    // #365: a task that asks for a person is not called failed.
    let lines: Vec<(&str, &str)> = v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["text"].as_str().unwrap(), p["tab"].as_str().unwrap_or("")))
        .collect();
    assert_eq!(
        lines,
        [
            ("1 task failed in the last 24 hours", "failed"),
            ("1 task needed a look in the last 24 hours", "failed"),
        ]
    );
    assert_eq!(
        v["overall"]["summary"],
        "2 of 2 machines up · 0 tasks running · 4 waiting · 2 stuck"
    );
    // The rows behind those lines carry the badge's reason.
    let stuck_of = |what: &str| s.iter().find(|r| r["what"] == what).unwrap()["stuck"].clone();
    assert_eq!(
        stuck_of("app-repo #403"),
        "needed a look in the last 24 hours"
    );
    assert_eq!(stuck_of("app-repo #404"), "failed in the last 24 hours");
    assert!(f30
        .iter()
        .any(|r| r["what"] == "app-repo #300" && r.get("stuck").is_none()));
}

/// #365: "N stuck" in the headline leads to its rows. Each problem line says
/// what it counts, points at the Failed tab, and every row it counts is in
/// that tab with a `stuck` reason, first, even a lane handed over long ago.
#[test]
fn the_stuck_lines_say_what_they_count_and_lead_to_the_failed_tab() {
    let mut t = task("app-repo-363", 363, "failed", "2026-12-03T10:00:00Z");
    t["why"] = json!("stalled");
    let mut f = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![
                    t,
                    // Failed two days ago: in the tab, not stuck.
                    task("app-repo-300", 300, "failed", "2026-12-01T10:00:00Z"),
                ]),
                2,
            ),
        )
        .snap("m1", silent(Some(300)));
    f.lanes = vec![
        HubLane {
            detail: "no ack".into(),
            ..lane(510, "", "m1", "failed", "2026-12-03T10:30:00Z")
        },
        // On a machine that stopped answering; handed over 40 days ago.
        HubLane {
            misses: 1,
            ..lane(501, "ios", "m1", "assigned", "2026-10-24T10:00:00Z")
        },
        // The machine stopped answering while it had it: not "failed".
        HubLane {
            detail: "worker unreachable".into(),
            ..lane(520, "", "m1", "failed", "2026-12-03T09:00:00Z")
        },
        // Closed by the hub for being open too long: not "failed" either.
        lane(530, "", "mhost", "expired", "2026-12-03T08:00:00Z"),
        lane(531, "", "mhost", "expired", "2026-12-03T08:30:00Z"),
    ];
    let v = f.build();
    let probs: Vec<&Value> = v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p.get("tab").is_some())
        .collect();
    let texts: Vec<&str> = probs.iter().map(|p| p["text"].as_str().unwrap()).collect();
    assert_eq!(
        texts,
        [
            "2 tasks failed in the last 24 hours",
            "2 tasks are stuck on machines that stopped answering",
            "2 tasks were closed by the hub (open too long)",
        ],
        "{}",
        v["overall"]["problems"]
    );
    assert!(probs.iter().all(|p| p["tab"] == "failed"));
    // A problem with nothing to open has no `tab`.
    assert!(v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["text"]
            .as_str()
            .unwrap()
            .starts_with("m1 is not answering")
            && p.get("tab").is_none()));
    assert!(v["overall"]["summary"]
        .as_str()
        .unwrap()
        .ends_with(" · 6 stuck"));
    for window in ["failed_1d", "failed_7d", "failed_30d"] {
        let rows = rows(&v, window);
        let stuck: Vec<&str> = rows
            .iter()
            .take_while(|r| r.get("stuck").is_some())
            .map(|r| r["stuck"].as_str().unwrap())
            .collect();
        assert_eq!(stuck.len(), 6, "{window}: {rows:?}");
        for (kind, n) in [
            ("failed in the last 24 hours", 2),
            ("its machine stopped answering", 2),
            ("the hub closed it: open too long", 2),
        ] {
            assert_eq!(stuck.iter().filter(|s| **s == kind).count(), n, "{kind}");
        }
        assert!(rows[6..].iter().all(|r| r.get("stuck").is_none()));
        // #366: the 1 day window is exactly the stuck rows here.
        assert_eq!(
            rows.iter().any(|r| r["what"] == "app-repo #300"),
            window != "failed_1d",
            "{window}: {rows:?}"
        );
    }
}

#[test]
fn one_failed_task_reads_in_the_singular() {
    let v = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![task(
                    "app-repo-1",
                    1,
                    "failed",
                    "2026-12-03T10:00:00Z",
                )]),
                2,
            ),
        )
        .snap("m1", up(status(vec![]), 2))
        .build();
    assert_eq!(
        v["overall"]["problems"],
        json!([{"level": "warn", "text": "1 task failed in the last 24 hours", "tab": "failed"}])
    );
}

#[test]
fn main_view_shows_no_task_names_or_raw_states() {
    let mut t = task(
        "app-repo-363-ios",
        363,
        "needs_attention",
        "2026-12-03T10:00:00Z",
    );
    t["why"] = json!("simulator did not boot");
    t["route_reason"] = json!("tier normal; 5h ok; host mhost load 0.2");
    let f = Fix::new("")
        .snap("mhost", up(status(vec![t]), 2))
        .snap("m1", up(status(vec![]), 2));
    let v = f.build();
    let r = &rows(&v, "failed_7d")[0];
    assert_eq!(r["what"], "app-repo #363 · iOS");
    let main = format!("{} {} {} {}", r["title"], r["what"], r["reason"], r["note"]);
    assert!(!main.contains("app-repo-363-ios"), "{main}");
    assert!(!main.contains("needs_attention"), "{main}");
    assert!(!main.contains("tier normal"), "{main}");
    // They are one click away.
    let details = r["details"].to_string();
    assert!(details.contains("app-repo-363-ios"), "{details}");
    assert!(details.contains("tier normal"), "{details}");
}

#[test]
fn groups_from_a_newer_worker_use_its_reasons_and_progress() {
    // A worker that reports `groups`: display-zone `updated`, `why`, progress.
    let raw = task("app-repo-363", 363, "running", "2026-12-03T10:50:00Z");
    let mut st = status(vec![raw.clone()]);
    let mut item = raw;
    item["updated"] = json!("2026-12-03 14:50 Asia/Dubai");
    item["elapsed_s"] = json!(900);
    item["progress"] = json!("running cargo test\nmore");
    item["model"] = json!("opus");
    st["groups"] = json!({"failing": [], "running": [item], "waiting": [], "done": []});
    let f = Fix::new("")
        .snap("mhost", up(st, 2))
        .snap("m1", up(status(vec![]), 2));
    let v = f.build();
    let r = &rows(&v, "running")[0];
    assert_eq!(r["reason"], "running cargo test");
    assert_eq!(r["since"], "15 min");
    assert_eq!(r["since_s"], 900, "the Time sort needs seconds: {r}");
    assert!(r["details"].to_string().contains("claude / opus"));
    assert_eq!(card(&v, "mhost")["running"][0]["since"], "15 min");
}

#[test]
fn a_lane_not_started_waits_and_a_lane_on_a_silent_machine_is_stuck() {
    let mut f = Fix::new("")
        .snap("mhost", up(status(vec![]), 2))
        .snap("m1", silent(Some(300)));
    f.lanes = vec![
        lane(500, "", "mhost", "assigned", "2026-12-03T11:04:20Z"),
        HubLane {
            misses: 2,
            ..lane(501, "ios", "m1", "assigned", "2026-12-03T10:55:00Z")
        },
    ];
    f.events = vec![HubEvent {
        id: 1,
        repo: "acme/app-repo".into(),
        issue: 500,
        lane: String::new(),
        kind: "ack_timeout_reassigned".into(),
        detail: "m1 -> mhost: no ack".into(),
        at: "2026-12-03T11:04:20Z".into(),
    }];
    let v = f.build();
    let w = rows(&v, "waiting");
    assert_eq!(w.len(), 1);
    assert_eq!(w[0]["title"], "acme/app-repo #500 · code");
    assert_eq!(w[0]["machine"], "mhost");
    assert_eq!(
        w[0]["reason"],
        "handed to mhost, not started yet; the hub moves it if it has not started within 3 min"
    );
    assert_eq!(w[0]["since"], "40 s ago");
    assert_eq!(
        w[0]["note"],
        "Earlier: the machine did not start it in time, so the hub moved it (m1 -> mhost: no ack)."
    );
    assert_eq!(
        w[0]["links"][0]["url"],
        "https://github.com/acme/app-repo/issues/500"
    );
    let s = rows(&v, "failed_7d");
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["title"], "acme/app-repo #501 · iOS · test");
    assert_eq!(
        s[0]["reason"],
        "m1 is not answering (2 of 3 checks missed); the hub moves or fails it after that"
    );
    assert_eq!(v["hub"]["events"][0]["issue"], "acme/app-repo #500");
    assert_eq!(v["hub"]["events"][0]["ago"], "40 s ago");
}

#[test]
fn a_lane_the_worker_already_shows_is_one_row_not_two() {
    let mut f = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![
                    task("app-repo-500", 500, "running", "2026-12-03T11:00:00Z"),
                    task("app-repo-502-ios", 502, "queued", "2026-12-03T11:00:00Z"),
                ]),
                2,
            ),
        )
        .snap("m1", up(status(vec![]), 2));
    f.lanes = vec![
        // Acked: the hub recorded the task key.
        HubLane {
            task_key: "app-repo-500".into(),
            ..lane(500, "", "mhost", "assigned", "2026-12-03T10:59:00Z")
        },
        // Not acked by the hub yet, but the worker already lists the task.
        lane(502, "ios", "mhost", "assigned", "2026-12-03T10:59:30Z"),
        // Finished lanes never add rows.
        lane(480, "", "mhost", "passed", "2026-12-03T09:00:00Z"),
    ];
    f.events = vec![HubEvent {
        id: 1,
        repo: "acme/app-repo".into(),
        issue: 500,
        lane: String::new(),
        kind: "lane_moved".into(),
        detail: "m1 -> mhost: failed".into(),
        at: "2026-12-03T10:59:00Z".into(),
    }];
    let v = f.build();
    assert_eq!(rows(&v, "running").len(), 1);
    assert_eq!(rows(&v, "waiting").len(), 1, "{:?}", rows(&v, "waiting"));
    assert_eq!(rows(&v, "waiting")[0]["what"], "app-repo #502 · iOS");
    assert!(rows(&v, "failed_7d").is_empty());
    assert_eq!(
        rows(&v, "running")[0]["note"],
        "Earlier: it failed and the hub moved it to another machine (m1 -> mhost: failed)."
    );
}

#[test]
fn a_lane_that_failed_unseen_and_an_unplaced_issue_show_with_reasons() {
    let mut f = Fix::new("")
        .snap("mhost", up(status(vec![]), 2))
        .snap("m1", up(status(vec![]), 2));
    f.lanes = vec![
        HubLane {
            detail: "no ack".into(),
            ..lane(510, "", "m1", "failed", "2026-12-03T10:00:00Z")
        },
        // Older than a day: gone from the main view.
        HubLane {
            detail: "no ack".into(),
            ..lane(400, "", "m1", "failed", "2026-11-30T10:00:00Z")
        },
    ];
    f.waiting = vec![(
        "acme/app-repo#520".into(),
        "no worker under limits (mhost: busy (coding); m1: projected load 1.10/core > 0.85)".into(),
    )];
    let v = f.build();
    let s = rows(&v, "failed_7d");
    assert_eq!(s.len(), 1);
    assert_eq!(
        s[0]["reason"],
        "no machine started it in time; the hub gave it back"
    );
    let w = rows(&v, "waiting");
    assert_eq!(w[0]["title"], "acme/app-repo #520");
    assert_eq!(
        w[0]["reason"],
        "no machine can take it yet: mhost: busy (coding); m1: projected load 1.10/core > 0.85"
    );
    assert_eq!(
        w[0]["links"][0]["url"],
        "https://github.com/acme/app-repo/issues/520"
    );
}

fn plan(provider: &str, metric: &str, pct: f64, resets: &str) -> Value {
    json!({"provider": provider, "metric": metric, "pct": pct, "resets_at": resets,
           "status": "ok", "source": "test", "read_at": NOW})
}

#[test]
fn usage_shares_a_bar_when_machines_agree_and_splits_when_they_differ() {
    let mut a = status(vec![]);
    a["plan_usage"] = json!([
        plan("claude", "five_hour", 12.0, "2026-12-03T14:00:00Z"),
        plan("claude", "seven_day", 95.0, "2026-12-05T09:00:00Z"),
        // Already reset: an old number, shown as a stale read.
        plan("claude", "weekly", 80.0, "2026-12-03T10:00:00Z"),
    ]);
    a["providers"] = json!([
        {"name": "claude", "kind": "claude", "enabled": true, "inflight": 0},
        {"name": "spark", "kind": "codex", "enabled": true, "inflight": 0},
    ]);
    let mut b = status(vec![]);
    b["plan_usage"] = json!([
        plan("claude", "five_hour", 12.4, "2026-12-03T14:00:00Z"),
        plan("claude", "seven_day", 40.0, "2026-12-06T09:00:00Z"),
    ]);
    b["providers"] = json!([
        {"name": "claude", "kind": "claude", "enabled": true, "cooling": true, "inflight": 0},
    ]);
    let f = Fix::new("").snap("mhost", up(a, 2)).snap("m1", up(b, 2));
    let v = f.build();
    let u = &v["usage"];
    assert_eq!(u["machines_reporting"], 2);
    let claude = &u["rows"][0];
    assert_eq!(claude["provider"], "claude");
    assert_eq!(claude["note"], "cooling down on m1");
    let bars = claude["bars"].as_array().unwrap();
    let labels: Vec<&str> = bars.iter().map(|b| b["label"].as_str().unwrap()).collect();
    assert_eq!(
        labels,
        vec!["5 hours", "7 days · mhost", "7 days · m1", "7 days · mhost"],
        "{bars:?}"
    );
    assert_eq!(bars[0]["pct"], 12);
    assert_eq!(bars[0]["level"], "ok");
    assert_eq!(bars[0]["machines"], json!(["mhost", "m1"]));
    assert_eq!(
        bars[0]["resets"],
        "resets 14:00 UTC (18:00 Dubai) (in 2 h 55 min)"
    );
    assert_eq!(bars[1]["pct"], 95);
    assert_eq!(bars[1]["level"], "fail");
    assert_eq!(bars[1]["word"], "almost used up");
    assert_eq!(
        bars[1]["resets"],
        "resets Dec 5 09:00 UTC (13:00 Dubai) (in 1 d 21 h)"
    );
    assert_eq!(bars[2]["level"], "ok");
    assert_eq!(bars[2]["stale"], false);
    // The passed reset is a stale read, never a current meter.
    assert_eq!(bars[3]["stale"], true);
    assert_eq!(bars[3]["word"], "stale read");
    assert_eq!(bars[3]["level"], "warn");
    assert_eq!(bars[3]["pct"], 80);
    assert_eq!(
        bars[3]["resets"],
        "reset time passed (10:00 UTC (14:00 Dubai)); last read 80%"
    );
    assert_eq!(u["no_numbers"], json!(["spark"]));
    assert_eq!(
        u["no_numbers_why"]["spark"],
        "this provider reports no usage numbers"
    );
}

#[test]
fn usage_bars_carry_a_seven_day_trend_from_the_samples() {
    let mut a = status(vec![]);
    a["plan_usage"] = json!([plan("claude", "five_hour", 12.0, "2026-12-03T14:00:00Z")]);
    a["providers"] = json!([{"name": "claude", "kind": "claude", "enabled": true, "inflight": 0}]);
    let mut f = Fix::new("").snap("mhost", up(a, 2));
    let sample = |pct: f64, t: &str, metric: &str| QuotaSample {
        worker: "mhost".into(),
        provider: "claude".into(),
        metric: metric.into(),
        pct,
        resets_at: String::new(),
        at: t.into(),
    };
    let probe = f.build();
    let metric = {
        // The window name the router gives the 5 hour meter.
        let _ = probe;
        crate::hub::router::states_from_status(
            &f.cfg,
            f.snaps["mhost"].status.as_ref().unwrap(),
            &[],
        )
        .iter()
        .find(|p| p.name == "claude")
        .unwrap()
        .windows[0]
            .name
            .clone()
    };
    f.samples = vec![
        sample(5.0, "2026-12-01T11:00:00Z", &metric),
        sample(9.0, "2026-12-02T11:00:00Z", &metric),
        sample(12.0, "2026-12-03T10:00:00Z", &metric),
        sample(70.0, "2026-12-03T10:00:00Z", "other"),
    ];
    let v = f.build();
    let trend = &v["usage"]["rows"][0]["bars"][0]["trend"];
    let pts = trend["points"].as_array().unwrap();
    let pcts: Vec<i64> = pts.iter().map(|p| p[1].as_i64().unwrap()).collect();
    assert_eq!(pcts, vec![5, 9, 12], "{trend}");
    assert_eq!(
        trend["to"].as_i64().unwrap() - trend["from"].as_i64().unwrap(),
        7 * 86400
    );
    // One sample is no line.
    f.samples.truncate(1);
    assert!(f.build()["usage"]["rows"][0]["bars"][0]["trend"].is_null());
}

#[test]
fn usage_is_empty_without_a_reachable_machine() {
    let v = Fix::new("")
        .snap("mhost", silent(None))
        .snap("m1", silent(None))
        .build();
    assert!(v["usage"]["rows"].as_array().unwrap().is_empty());
    assert_eq!(v["usage"]["machines_reporting"], 0);
}

#[test]
fn utc_display_zone_adds_no_brackets() {
    let mut f = Fix::new("").snap("mhost", up(status(vec![]), 2));
    f.cfg.display_timezone = crate::tz::DisplayTz::parse("UTC").unwrap();
    let v = f.build();
    assert_eq!(v["now"], "11:05 UTC");
}

#[test]
fn no_enabled_machine_is_down_with_a_next_step() {
    let mut f = Fix::new("");
    for w in &mut f.cfg.workers {
        w.enabled = false;
    }
    let v = f.build();
    assert_eq!(v["overall"]["level"], "down");
    assert!(v["overall"]["problems"][0]["text"]
        .as_str()
        .unwrap()
        .contains("atr worker add"));
}

// #246: `updated` is the last write to the worker's row (its label poll
// rewrote it every few seconds); `finished_at` is when the task finished.
#[test]
fn finished_rows_use_the_finish_time_not_the_last_write() {
    let poll = "2026-12-03T11:04:55Z";
    let fin = |key: &str, issue: i64, st: &str, finished_at: &str| {
        let mut t = task(key, issue, st, poll);
        t["finished_at"] = json!(finished_at);
        t
    };
    let done = fin("app-repo-406", 406, "done", "2026-12-03T07:00:00Z");
    // The day before, though its row was written a moment ago.
    let done_yesterday = fin("app-repo-390", 390, "done", "2026-12-02T19:00:00Z");
    let failed = fin("app-repo-404", 404, "failed", "2026-12-03T08:05:00Z");
    let old_failed = fin("app-repo-300", 300, "failed", "2026-11-20T08:05:00Z");
    // Not finished: no finish time, `updated` is when it was queued.
    let mut queued = task("app-repo-401", 401, "queued", "2026-12-03T11:00:00Z");
    queued["finished_at"] = Value::Null;
    // A worker from before #246 has no such field: `updated`, as before.
    let legacy = task("app-repo-407", 407, "done", "2026-12-03T09:30:00Z");
    let v = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![done, done_yesterday, failed, old_failed, queued]),
                2,
            ),
        )
        .snap("m1", up(status(vec![legacy]), 2))
        .period("period=custom&from=2026-12-03&to=2026-12-03")
        .build();

    let d = rows(&v, "done");
    let since = |what: &str| {
        d.iter()
            .find(|r| r["what"] == what)
            .unwrap_or_else(|| panic!("no {what} in {d:?}"))["since"]
            .clone()
    };
    assert_eq!(d.len(), 2, "{d:?}");
    assert_eq!(since("app-repo #406"), "07:00 UTC (11:00 Dubai)");
    assert_eq!(since("app-repo #407"), "09:30 UTC (13:30 Dubai)");

    let s = rows(&v, "failed_7d");
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0]["what"], "app-repo #404");
    assert_eq!(s[0]["since"], "3 h ago");
    // The Nov 20 failure is past 7 days but inside 30, and no longer hidden.
    assert_eq!(v["tasks"]["failed_7d"]["total"], s.len());
    let f30 = rows(&v, "failed_30d");
    assert_eq!(f30.len(), s.len() + 1, "{f30:?}");
    assert!(f30.iter().any(|r| r["what"] == "app-repo #300"));
    assert!(v["tasks"].get("older_failed").is_none());

    let w = rows(&v, "waiting");
    assert_eq!(w[0]["since"], "5 min ago");
}

#[test]
fn group_rows_are_capped_and_the_total_is_kept() {
    let tasks: Vec<Value> = (0..(GROUP_CAP as i64 + 5))
        .map(|n| {
            task(
                &format!("app-repo-{n}"),
                n + 1,
                "queued",
                "2026-12-03T11:00:00Z",
            )
        })
        .collect();
    let v = Fix::new("")
        .snap("mhost", up(status(tasks), 2))
        .snap("m1", up(status(vec![]), 2))
        .build();
    assert_eq!(v["tasks"]["waiting"]["total"], GROUP_CAP + 5);
    assert_eq!(rows(&v, "waiting").len(), GROUP_CAP);
}

#[test]
fn wording_helpers() {
    assert_eq!(span_text(0), "0 s");
    assert_eq!(span_text(59), "59 s");
    assert_eq!(span_text(60), "1 min");
    assert_eq!(span_text(3600), "1 h");
    assert_eq!(span_text(3 * 3600 + 5 * 60), "3 h 5 min");
    assert_eq!(span_text(2 * 86_400), "2 d");
    assert_eq!(span_text(2 * 86_400 + 3 * 3600), "2 d 3 h");
    assert_eq!(span_text(-5), "0 s");

    let same = |k: &str| k.to_string();
    let wr = |why: &str| waiting_reason(why, "m1", &same);
    assert_eq!(wr(""), "waiting for a free slot on m1");
    assert_eq!(wr("after a,b"), "waiting for a, b to finish");
    assert_eq!(
        wr("waiting: load 9.1 above 8.0"),
        "m1 is busy: load 9.1 above 8.0"
    );
    assert_eq!(
        wr("retry 2026-12-03 15:10 (rate limit)"),
        "will try again 2026-12-03 15:10 (rate limit)"
    );
    assert_eq!(wr("waiting on class atr:code"), "waiting on class atr:code");

    assert_eq!(unplaced_reason(""), "no machine can take it yet");
    assert_eq!(
        unplaced_reason("no worker can take it (m1: GitHub intake off)"),
        "no machine can take it: m1: GitHub intake off"
    );
    assert!(nobody_can_take("no worker can take it (m1: draining)"));
    assert!(!nobody_can_take(
        "no worker under limits (m1: busy (coding))"
    ));
    assert_eq!(unplaced_reason("something else"), "something else");
    // #306: what each machine lacks, as the hub recorded it, in the page's
    // own word for a worker.
    assert_eq!(
        unplaced_reason(
            "no worker can take it (mhost: needs android, this worker has none; \
             m1: needs ios, which is not in this worker's capabilities; \
             rhost: draining (does not watch atr:rhost:ios or atr:rhost:android on acme/app))"
        ),
        "no machine can take it: mhost: needs android, this machine has none; \
         m1: needs ios, which is not in this machine's capabilities; \
         rhost: draining (does not watch atr:rhost:ios or atr:rhost:android on acme/app)"
    );
    assert_eq!(
        unplaced_reason("no worker under limits (mhost: no free testing slot (0 of 2 free))"),
        "no machine can take it yet: mhost: no free testing slot (0 of 2 free)"
    );

    assert_eq!(
        event_text("cycle_expired", ""),
        "open too long; the hub closed it"
    );
    assert_eq!(event_text("brand_new_kind", "x"), "brand new kind (x)");
    assert_eq!(
        event_text("ack_prior_outcome", ""),
        "the machine ran it before this hand-over and has not run it since, so the hub ended it"
    );
    assert_eq!(
        event_text("issue_closed", "merged"),
        "no longer open on GitHub; the hub dropped it and woke nobody (merged)"
    );

    assert_eq!(window_label("5h"), "5 hours");
    assert_eq!(window_label("weekly"), "7 days");
    assert_eq!(window_label("gemini_5h"), "Gemini, 5 hours");
    assert_eq!(window_label("claude_gpt_7d"), "Claude and GPT, 7 days");
    assert_eq!(window_label("odd_meter"), "odd meter");

    assert_eq!(place_name("Asia/Dubai").as_deref(), Some("Dubai"));
    assert_eq!(place_name("America/New_York").as_deref(), Some("New York"));
    assert_eq!(place_name("UTC"), None);
    assert_eq!(place_name("Etc/UTC"), None);
}

#[test]
fn cache_keeps_the_last_heartbeat_through_a_failed_read() {
    let c = Cache::default();
    let t1 = at("2026-12-03T11:00:00Z");
    let t2 = at("2026-12-03T11:02:00Z");
    c.note("m1", Ok(&json!({"version": "1"})), t1);
    c.note("m1", Err("connection refused"), t2);
    let s = &c.snapshot()["m1"];
    // The last good read is kept; one miss is counted.
    assert_eq!(s.status.as_ref().unwrap()["version"], "1");
    assert_eq!(s.misses, 1);
    assert_eq!(s.ok_at, Some(t1));
    assert_eq!(s.tried_at, Some(t2));
    assert_eq!(s.error, "connection refused");
    c.note("m1", Ok(&json!({"version": "2"})), t2);
    let s = &c.snapshot()["m1"];
    assert_eq!(s.ok_at, Some(t2));
    assert!(s.error.is_empty());
    assert_eq!(s.misses, 0);
}

#[test]
fn page_is_read_only() {
    assert!(!PAGE.contains("<form"));
    assert!(!PAGE.to_ascii_lowercase().contains("method:"));
    // One request, a GET for the data. The buttons and the range picker only
    // change the view: the theme, the usage chart/table view, the Work tabs
    // and a headline line that opens its tab (#365); the range picker (#338)
    // asks the same GET again with `?period=` (they never send anything
    // else), and also picks the Failed window (#366: no toggle of its own).
    assert_eq!(PAGE.matches("fetch(").count(), 1);
    assert!(PAGE.contains("fetch(\"hub.json?\" + rangeQuery(range)"));
    // #403: a machine card and a provider row open and close in place.
    assert_eq!(PAGE.matches("<button").count(), 8);
    assert_eq!(PAGE.matches("data-machine=").count(), 1);
    assert_eq!(PAGE.matches("data-provider=").count(), 1);
    assert_eq!(PAGE.matches("data-goto=").count(), 1);
    assert_eq!(PAGE.matches("data-tab=").count(), 1);
    assert!(!PAGE.contains("data-days="));
    assert_eq!(PAGE.matches("data-view=").count(), 2);
    assert!(PAGE.contains("id=\"theme\""));
    assert!(PAGE.contains("id=\"pause\""));
    assert!(PAGE.contains("aria-label=\"Work\""));
    assert!(PAGE.contains("aria-label=\"Filter work\""));
    assert!(PAGE.contains("aria-label=\"Search tasks\""));
    assert!(PAGE.contains("id=\"live\""));
    assert!(!PAGE.contains("id=\"hero\" aria-live"));
    assert!(PAGE.contains("captureView"));
    assert!(PAGE.contains("data-sort="));
    // Readable on a phone, light and dark.
    assert!(PAGE.contains("width=device-width"));
    assert!(PAGE.contains("prefers-color-scheme: dark"));
    assert!(PAGE.contains("data-theme"));
    crate::dashboard::tests::assert_no_fast_meta_refresh(PAGE);
    assert!(PAGE.contains("visibilitychange"));
    assert!(PAGE.contains("AbortController"));
    assert!(PAGE.contains("<noscript>"));
}

#[test]
fn hub_page_pauses_while_hidden_and_refreshes_on_visible() {
    let v = Fix::new(
        r#"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
"#,
    )
    .snap("host-a", up(status(vec![]), 4))
    .build();
    let probe = r#"
(async () => {
  let hidden = false;
  Object.defineProperty(document, "hidden", { configurable: true, get: () => hidden });
  await new Promise(r => setTimeout(r, 150));
  const timerBefore = timer !== null;
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  const timerWhileHidden = timer;
  let calls = 0;
  const origTick = tick;
  tick = async function() { calls++; return origTick.call(this); };
  // Becoming visible refreshes once when not manually paused.
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 150));
  const callsAfterShow = calls;
  const timerAfterShow = timer !== null;
  // When manually paused, becoming visible must not resume polling.
  $("pause").click();
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 100));
  report({
    timerBefore,
    timerWhileHidden,
    callsAfterShow,
    timerAfterShow,
    callsWhileManuallyPaused: calls - callsAfterShow,
    timerWhileManuallyPaused: timer,
  });
})();
"#;
    let Some(r) = chrome_probe(&v, probe, 1024, 700) else {
        return;
    };
    assert_eq!(r["timerBefore"], true, "{r}");
    assert!(r["timerWhileHidden"].is_null(), "{r}");
    assert_eq!(r["callsAfterShow"], 1, "{r}");
    assert_eq!(r["timerAfterShow"], true, "{r}");
    assert_eq!(r["callsWhileManuallyPaused"], 0, "{r}");
    assert!(r["timerWhileManuallyPaused"].is_null(), "{r}");
}

#[test]
fn work_box_sizes_to_its_content_and_scrolls_when_full() {
    // No fixed height: an empty tab is a compact box (the tab row and one
    // line). A full tab stops at max-height and its rows scroll inside.
    let css = |sel: &str| -> String {
        let at = PAGE.find(sel).unwrap_or_else(|| panic!("{sel} missing"));
        PAGE[at..at + PAGE[at..].find('}').unwrap()].to_string()
    };
    let work = css(".work { padding: 0;");
    assert!(!work.contains("height: max("), "{work}");
    assert!(work.contains("max-height: 60vh"), "{work}");
    let scroll = css(".work > .scroll {");
    assert!(scroll.contains("overflow-y: auto"), "{scroll}");
    assert!(scroll.contains("min-height: 0"), "{scroll}");
    assert!(PAGE.contains(".work thead th { position: sticky; top: 0;"));
    assert!(!PAGE.contains(".work { height:"));
    assert!(PAGE.contains(".work { max-height: 80vh; }"));
}

// Until #254 this machine left the top line on "All good": the hub can hand
// it nothing until someone turns GitHub intake on, so it is a problem.
#[test]
fn a_machine_with_github_intake_off_is_limited_and_needs_attention() {
    let mut off = status(vec![]);
    off["github_auth"]["level"] = json!("off");
    let v = Fix::new("")
        .snap("mhost", up(status(vec![]), 1))
        .snap("m1", up(off, 1))
        .build();
    let c = card(&v, "m1");
    assert_eq!(c["word"], "Limited");
    assert_eq!(
        c["note"],
        "GitHub intake is off on this machine, so the hub cannot hand it work"
    );
    assert_eq!(v["overall"]["level"], "attention", "{}", v["overall"]);
    assert_eq!(v["overall"]["headline"], "Needs attention");
}

#[test]
fn a_lane_is_matched_under_the_workers_own_repo_name() {
    // The worker calls acme/app-repo `app`; the hub calls it `app-repo`.
    let mut t = task("app-502", 502, "queued", "2026-12-03T11:00:00Z");
    t["repo"] = json!("app");
    let mut st = status(vec![t]);
    st["repos"] = json!([{"name": "app", "github": "acme/app-repo", "mode": "direct",
                          "enabled": true, "label": "atr:mhost"}]);
    let mut f = Fix::new("")
        .snap("mhost", up(st, 2))
        .snap("m1", up(status(vec![]), 2));
    // Not acked by the hub yet (no task key recorded).
    f.lanes = vec![lane(502, "", "mhost", "assigned", "2026-12-03T10:59:30Z")];
    let v = f.build();
    let w = rows(&v, "waiting");
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(w[0]["what"], "app #502");
}

#[test]
fn only_resting_machines_is_not_down() {
    // 15:05 in Dubai is outside both windows.
    let mut f = Fix::new("");
    for w in &mut f.cfg.workers {
        w.daytime_only = true;
        w.window = Some((20 * 60, 23 * 60));
        w.window_raw = "20:00-23:00".into();
    }
    let v = f
        .snap("mhost", silent(None))
        .snap("m1", silent(None))
        .build();
    assert_eq!(v["overall"]["level"], "ok", "{}", v["overall"]);
    assert_eq!(
        v["overall"]["summary"],
        "No machine is due to be up right now (all resting or turned off)."
    );
}

#[test]
fn shared_lists_that_differ_from_the_hub_need_attention() {
    let f = Fix::new(
        r#"
[shared_config]
serve = true
[labels."atr:code"]
providers = ["claude"]
"#,
    );
    let version = crate::shared_config::Published::from_config(&f.cfg).version;
    let mut same = status(vec![]);
    same["shared_config"] = json!({"mode": "worker", "version": version});
    let mut old = status(vec![]);
    old["shared_config"] =
        json!({"mode": "worker", "version": "0000000000aa", "error": "hub not reachable"});
    let v = f
        .snap("mhost", up(same.clone(), 1))
        .snap("m1", up(old, 1))
        .build();
    assert_eq!(card(&v, "mhost")["lists"]["text"], "same as the hub");
    assert_eq!(card(&v, "m1")["lists"]["text"], "older than the hub's");
    assert_eq!(card(&v, "m1")["lists"]["level"], "warn");
    assert_eq!(v["overall"]["level"], "attention");
    assert_eq!(
        v["overall"]["problems"][0]["text"],
        "m1 has not taken the hub's current provider and repo lists yet"
    );
    let d = card(&v, "m1")["details"].to_string();
    assert!(d.contains("last pull failed: hub not reachable"), "{d}");

    // A worker that reports no shared config keeps its own lists.
    let f = Fix::new(
        "[shared_config]\nserve = true\n[labels.\"atr:code\"]\nproviders = [\"claude\"]\n",
    );
    let v = f
        .snap("mhost", up(same, 1))
        .snap("m1", up(status(vec![]), 1))
        .build();
    assert_eq!(
        card(&v, "m1")["lists"]["text"],
        "its own (does not follow the hub)"
    );
    assert_eq!(
        v["overall"]["problems"][0]["text"],
        "m1 keeps its own provider and repo lists (it does not follow the hub)"
    );

    // No shared config on the hub: nothing about lists on any card.
    let v = Fix::new("")
        .snap("mhost", up(status(vec![]), 1))
        .snap("m1", up(status(vec![]), 1))
        .build();
    assert!(card(&v, "m1")["lists"].is_null());
    assert_eq!(v["overall"]["level"], "ok");
}

fn sample(worker: &str, at: &str, load: f64, free: Option<f64>) -> HubWorkerSample {
    HubWorkerSample {
        worker: worker.into(),
        at: at.into(),
        load_per_core: load,
        mem_free_pct: free,
        ..Default::default()
    }
}

#[test]
fn a_status_becomes_one_sample_with_load_per_core_and_memory_free() {
    let st = json!({"host": {
        "compute": {"cores": 4, "load1": 2.0, "available_memory_mb": 8192, "total_memory_mb": 32768},
        "slots": {"coding": {"inflight": 1, "max": 2}, "total": {"inflight": 1, "max": 3}}
    }});
    let s = worker_sample("mhost", &st, now()).unwrap();
    assert_eq!(s.worker, "mhost");
    assert_eq!(s.at, "2026-12-03T11:05:00Z");
    assert_eq!(s.load_per_core, 0.5);
    assert_eq!(s.mem_avail_mb, Some(8192));
    assert_eq!(s.mem_free_pct, Some(25.0));
    let slots: Value = serde_json::from_str(&s.slots_json).unwrap();
    assert_eq!(slots["coding"], json!([1, 2]));
    assert!(worker_sample("mhost", &json!({}), now()).is_none());
}

#[test]
fn samples_upsert_and_keep_seven_days() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
    let keep = SAMPLE_KEEP;
    let old = sample("mhost", "2026-11-25T11:00:00Z", 0.1, None);
    let mid = sample("mhost", "2026-11-30T11:00:00Z", 0.2, Some(50.0));
    db.hub_record_worker_sample(&old, keep).unwrap();
    db.hub_record_worker_sample(&mid, keep).unwrap();
    // The same second again replaces the row.
    let mut again = sample("mhost", "2026-12-03T11:00:00Z", 0.3, Some(40.0));
    db.hub_record_worker_sample(&again, keep).unwrap();
    again.load_per_core = 0.9;
    db.hub_record_worker_sample(&again, keep).unwrap();
    let all = db.hub_worker_samples_since("2026-11-01T00:00:00Z").unwrap();
    // 11-25 is more than 7 days before 12-03 11:00: pruned. 11-30 stays.
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].load_per_core, 0.2);
    assert_eq!(all[1].load_per_core, 0.9);
    // Another worker's rows are not touched by this worker's prune.
    db.hub_record_worker_sample(&sample("m1", "2026-12-03T11:01:00Z", 1.0, None), keep)
        .unwrap();
    assert_eq!(
        db.hub_worker_samples_since("2026-12-03T00:00:00Z")
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn the_card_series_is_the_last_24_hours_with_the_gate() {
    let rows = vec![
        sample("mhost", "2026-12-02T10:00:00Z", 9.0, Some(1.0)), // older than 24 h
        sample("mhost", "2026-12-03T10:00:00Z", 0.4, Some(60.0)),
        sample("mhost", "2026-12-03T10:02:00Z", 0.6, Some(50.0)),
        sample("mhost", "2026-12-03T11:00:00Z", 1.2, None),
    ];
    let v = card_series(&rows, now(), Some(2.0));
    assert_eq!(v["max_load"], json!(2.0));
    let load = v["load"].as_array().unwrap();
    assert_eq!(load.len(), 2); // the first two share a 10-minute bucket
    assert_eq!(load[0][1], json!(0.5));
    assert_eq!(load[1][1], json!(1.2));
    let mem = v["memory"].as_array().unwrap();
    assert_eq!(mem.len(), 1);
    assert_eq!(mem[0][1], json!(55.0));
    // Fewer than two points in the window: nothing to draw.
    assert!(card_series(&rows[..2], now(), None).is_null());
    assert!(card_series(&[], now(), None).is_null());
}

#[test]
fn an_up_card_carries_its_series_and_a_down_card_does_not() {
    let mut f = Fix::new("");
    let name = f.cfg.workers[0].name.clone();
    f.worker_samples.insert(
        name.clone(),
        vec![
            sample(&name, "2026-12-03T10:00:00Z", 0.4, Some(60.0)),
            sample(&name, "2026-12-03T11:00:00Z", 0.5, Some(55.0)),
        ],
    );
    let f = f.snap(&name, up(status(vec![]), 5));
    let v = f.build();
    assert!(card(&v, &name)["history"]["load"].is_array());
    let mut g = Fix::new("");
    g.worker_samples = f.worker_samples.clone();
    let g = g.snap(&name, silent(Some(600)));
    assert!(card(&g.build(), &name)["history"].is_null());
}

#[test]
fn finished_task_metrics_render_and_omit_missing_without_changing_reason() {
    assert_eq!(tokens_text(0), "0 tokens");
    assert_eq!(tokens_text(1), "1 token");
    assert_eq!(tokens_text(970), "970 tokens");
    assert_eq!(tokens_text(12_300), "12.3 k tokens");
    assert_eq!(tokens_text(150_000), "150 k tokens");
    assert_eq!(tokens_text(1_400_000), "1.4 M tokens");
    assert_eq!(tokens_text(120_000_000), "120 M tokens");

    assert_eq!(cost_text(0.0), "$0.00");
    assert_eq!(cost_text(0.004), "$0.0040");
    assert_eq!(cost_text(0.0123), "$0.01");
    assert_eq!(cost_text(1.1), "$1.10");
    assert_eq!(cost_text(-1.0), "");
    assert_eq!(cost_text(f64::NAN), "");

    let mut done = task("app-repo-410", 410, "done", "2026-12-03T10:00:00Z");
    done["elapsed_s"] = json!(900);
    done["tokens"] = json!(1_400_000);
    done["cost_usd"] = json!(1.10);

    let mut done_no_cost = task("app-repo-411", 411, "waiting", "2026-12-03T10:01:00Z");
    done_no_cost["elapsed_s"] = json!(120);
    done_no_cost["tokens"] = json!(970);
    done_no_cost["cost_usd"] = Value::Null;

    // Legacy worker without metric fields.
    let done_legacy = task("app-repo-412", 412, "done", "2026-12-03T10:02:00Z");

    let mut failed = task("app-repo-413", 413, "failed", "2026-12-03T10:03:00Z");
    failed["why"] = json!("stalled");
    failed["elapsed_s"] = json!(45);
    failed["tokens"] = json!(50);
    failed["cost_usd"] = json!(0.004);

    let mut f = Fix::new("")
        .snap(
            "mhost",
            up(status(vec![done, done_no_cost, done_legacy, failed]), 2),
        )
        .snap("m1", up(status(vec![]), 2));
    f.lanes = vec![HubLane {
        task_key: "app-repo-413".into(),
        ..lane(413, "", "mhost", "assigned", "2026-12-03T10:00:00Z")
    }];
    f.events = vec![HubEvent {
        id: 1,
        repo: "acme/app-repo".into(),
        issue: 413,
        lane: String::new(),
        kind: "lane_moved".into(),
        detail: "m1 -> mhost: failed".into(),
        at: "2026-12-03T10:00:00Z".into(),
    }];
    let v = f.build();

    let d = rows(&v, "done");
    let find_done = |what: &str| {
        d.iter()
            .find(|r| r["what"] == what)
            .unwrap_or_else(|| panic!("no {what} in {d:?}"))
            .clone()
    };

    let r410 = find_done("app-repo #410");
    assert_eq!(r410["reason"], "finished");
    assert_eq!(r410["note"], "15 min · 1.4 M tokens · $1.10");
    assert_eq!(r410["elapsed_s"], 900);
    assert_eq!(r410["tokens"], 1_400_000);
    assert!((r410["cost_usd"].as_f64().unwrap() - 1.10).abs() < 1e-9);
    let det410 = r410["details"].to_string();
    assert!(det410.contains("\"Duration\",\"15 min\""), "{det410}");
    assert!(det410.contains("\"Tokens\",\"1.4 M tokens\""), "{det410}");
    assert!(det410.contains("\"Cost\",\"$1.10\""), "{det410}");

    let r411 = find_done("app-repo #411");
    assert_eq!(r411["reason"], "finished");
    assert_eq!(r411["note"], "2 min · 970 tokens");
    assert_eq!(r411["elapsed_s"], 120);
    assert_eq!(r411["tokens"], 970);
    assert!(r411["cost_usd"].is_null(), "{r411}");
    let det411 = r411["details"].to_string();
    assert!(!det411.contains("\"Cost\""), "{det411}");

    let r412 = find_done("app-repo #412");
    assert_eq!(r412["reason"], "finished");
    assert_eq!(r412["note"], "");
    assert!(r412["elapsed_s"].is_null(), "{r412}");
    assert!(r412["tokens"].is_null(), "{r412}");
    assert!(r412["cost_usd"].is_null(), "{r412}");
    let det412 = r412["details"].to_string();
    assert!(!det412.contains("\"Duration\""), "{det412}");
    assert!(!det412.contains("\"Tokens\""), "{det412}");
    assert!(!det412.contains("\"Cost\""), "{det412}");

    // Recent failures land in the failed windows; the stuck list is the headline only.
    let s = rows(&v, "failed_7d");
    assert_eq!(s.len(), 1);
    assert_eq!(s[0]["reason"], "failed: stalled");
    assert_eq!(
        s[0]["note"],
        "45 s · 50 tokens · $0.0040 · Earlier: it failed and the hub moved it to another machine (m1 -> mhost: failed)."
    );
    assert_eq!(s[0]["elapsed_s"], 45);
    assert_eq!(s[0]["tokens"], 50);
    assert!((s[0]["cost_usd"].as_f64().unwrap() - 0.004).abs() < 1e-9);
}

#[test]
fn failed_windows_filter_by_age_cap_and_carry_filter_fields() {
    let mut tasks = vec![
        task("app-repo-1", 1, "failed", "2026-12-03T08:05:00Z"),
        task("app-repo-2", 2, "failed", "2026-11-30T08:05:00Z"),
        task("app-repo-3", 3, "failed", "2026-11-20T08:05:00Z"),
        // Past 30 days: in neither window.
        task("app-repo-4", 4, "failed", "2026-10-01T08:05:00Z"),
    ];
    tasks[1]["why"] = json!("stalled");
    let v = Fix::new("").snap("mhost", up(status(tasks), 2)).build();
    let w1 = rows(&v, "failed_1d");
    let w7 = rows(&v, "failed_7d");
    let w30 = rows(&v, "failed_30d");
    // #366: the last 24 hours, the same rows the headline counts as stuck.
    assert_eq!(w1.len(), 1, "{w1:?}");
    assert_eq!(w1[0]["what"], "app-repo #1");
    assert_eq!(w1[0]["stuck"], "failed in the last 24 hours");
    assert_eq!(v["tasks"]["failed_1d"]["total"], 1);
    assert_eq!(w7.len(), 2, "{w7:?}");
    assert_eq!(w30.len(), 3, "{w30:?}");
    // Newest first.
    assert_eq!(w30[0]["what"], "app-repo #1");
    assert_eq!(w30[2]["what"], "app-repo #3");
    assert_eq!(w7[1]["reason"], "failed: stalled");
    assert_eq!(w7[0]["machine"], "mhost");
    assert_eq!(w7[0]["provider"], "claude");
    assert_eq!(w7[0]["repo"], "app-repo");
    assert_eq!(w7[0]["class"], "coding");
    assert!(w7[0]["age_s"].as_i64().unwrap() > 0);
    // Only the last 24 h counts as stuck for the headline.
    assert!(v["overall"]["summary"]
        .as_str()
        .unwrap()
        .contains("1 stuck"));
}

/// #345: the Done tab lists what finished in the range the page picked,
/// counted on the hub. `Fix` asks for 30 days unless a test picks another
/// range (the page's own default, 24 hours, is tested in `history.rs` and
/// `http.rs`).
#[test]
fn done_follows_the_chosen_range() {
    // NOW is 2026-12-03 11:05 UTC.
    let fin = |key: &str, issue: i64, finished_at: &str| {
        let mut t = task(key, issue, "done", "2026-12-03T11:04:55Z");
        t["finished_at"] = json!(finished_at);
        t
    };
    let mut on_m1 = fin("app-repo-500", 500, "2026-12-03T10:05:00Z"); // 1 h ago
    on_m1["provider"] = json!("codex");
    let mhost = vec![
        fin("app-repo-501", 501, "2026-12-02T05:05:00Z"), // 30 h ago
        fin("app-repo-502", 502, "2026-11-28T09:00:00Z"), // 5 days ago
        fin("app-repo-503", 503, "2026-11-13T09:00:00Z"), // 20 days ago
        fin("app-repo-504", 504, "2026-10-24T09:00:00Z"), // 40 days ago
    ];
    let base = || {
        Fix::new("")
            .snap("mhost", up(status(mhost.clone()), 2))
            .snap("m1", up(status(vec![on_m1.clone()]), 2))
    };
    let done = |f: Fix| {
        let v = f.build();
        let d = v["tasks"]["done"].clone();
        let whats: Vec<String> = d["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["what"].as_str().unwrap().to_string())
            .collect();
        (d, whats)
    };

    // `Fix`'s range: the last 30 days.
    let (d, whats) = done(base());
    assert_eq!(
        whats,
        [
            "app-repo #500",
            "app-repo #501",
            "app-repo #502",
            "app-repo #503"
        ]
    );
    assert_eq!(d["total"], 4);
    assert_eq!(d["range"], "last 30 days");
    assert_eq!(d["short"], "30 d");
    let (d30, _) = done(base().period("period=30d"));
    assert_eq!(d30, d);

    let (d, whats) = done(base().period("period=24h"));
    assert_eq!(whats, ["app-repo #500"]);
    assert_eq!(d["total"], 1);
    assert_eq!(d["range"], "last 24 hours");
    assert_eq!(d["short"], "24 h");

    let (d, whats) = done(base().period("period=7d"));
    assert_eq!(whats, ["app-repo #500", "app-repo #501", "app-repo #502"]);
    assert_eq!(d["short"], "7 d");

    // `month` is no longer a choice; an old page asking for it gets 30 days.
    let (d, whats) = done(base().period("period=month"));
    assert_eq!(whats, done(base().period("period=30d")).1);
    assert_eq!(d["short"], "30 d");

    // Whole UTC days, both ends included.
    let (d, whats) = done(base().period("period=custom&from=2026-11-13&to=2026-11-28"));
    assert_eq!(whats, ["app-repo #502", "app-repo #503"]);
    assert_eq!(d["range"], "2026-11-13 to 2026-11-28");
    assert_eq!(d["short"], "16 d");
    let (d, _) = done(base().period("period=custom&from=2026-11-14&to=2026-11-27"));
    assert_eq!(d["total"], 0);

    // Each row keeps what the machine, provider and repo filters match on.
    let (d, _) = done(base());
    let r = &d["rows"][0];
    assert_eq!(
        (&r["machine"], &r["provider"], &r["repo"]),
        (&json!("m1"), &json!("codex"), &json!("app-repo"))
    );
    assert!(d["rows"].as_array().unwrap()[1..]
        .iter()
        .all(|r| r["machine"] == "mhost" && r["provider"] == "claude"));

    // The range does not reach the other tabs.
    let mut failed = task("app-repo-505", 505, "failed", "2026-11-20T08:05:00Z");
    failed["finished_at"] = json!("2026-11-20T08:05:00Z");
    let v = Fix::new("")
        .snap("mhost", up(status(vec![failed]), 2))
        .period("period=24h")
        .build();
    assert_eq!(v["tasks"]["failed_30d"]["total"], 1);
}

#[test]
fn done_is_capped_newest_first_and_the_total_kept() {
    let tasks: Vec<Value> = (0..(DONE_CAP as i64 + 5))
        .map(|n| {
            let mut t = task(
                &format!("app-repo-{n}"),
                n + 1,
                "done",
                "2026-12-03T11:04:55Z",
            );
            let at = now() - jiff::SignedDuration::from_mins(10 * (n + 1));
            t["finished_at"] = json!(crate::rfc3339::secs(at));
            t
        })
        .collect();
    let v = Fix::new("").snap("mhost", up(status(tasks), 2)).build();
    let d = rows(&v, "done");
    assert_eq!(d.len(), DONE_CAP);
    assert_eq!(v["tasks"]["done"]["total"], DONE_CAP + 5);
    assert_eq!(d[0]["what"], "app-repo #1");
    assert!(d
        .windows(2)
        .all(|w| w[0]["age_s"].as_i64() <= w[1]["age_s"].as_i64()));
}

/// The page's Work tab helpers, run under node: the Done tab says its range,
/// and the filters apply to the rows the hub sent for that range (#345).
#[test]
fn the_work_helpers_label_done_by_range_and_filter_it() {
    let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
        assert!(std::env::var_os("CI").is_none(), "CI has no node");
        eprintln!("node is not installed: skipping");
        return;
    };
    assert!(node.status.success());
    let begin = PAGE.find("// BEGIN work helpers").unwrap();
    let end = PAGE.find("// END work helpers").unwrap();
    let helpers = &PAGE[begin..end];
    let script = format!(
        r#"{helpers}
const assert = require("assert");
const row = (machine, provider, repo) => ({{machine, provider, repo}});
const t = {{
  done: {{total: 3, short: "7 d", range: "last 7 days", rows: [
    row("mhost", "claude / opus", "app"), row("m1", "codex", "app"), row("mhost", "claude", "site"),
  ]}},
  failed_7d: {{total: 0, rows: []}},
}};
assert.strictEqual(tabLabel(t, "done", "Done", 7), "Done · 7 d");
assert.strictEqual(tabLabel({{}}, "done", "Done", 7), "Done");
assert.strictEqual(tabLabel(t, "failed", "Failed", 30), "Failed · 30 d");
// #366: Failed follows the range picker: 24 h, 7 d, else 30 d.
assert.deepStrictEqual(["24h", "7d", "30d", "custom"].map(failedDays), [1, 7, 30, 30]);
const f1 = {{failed_1d: {{total: 1, rows: [row("m1", "codex", "app")]}}, failed_7d: {{total: 2, rows: []}}}};
assert.strictEqual(tabGroup(f1, "failed", 1).total, 1);
assert.strictEqual(tabGroup(f1, "failed", 7).total, 2);
assert.strictEqual(tabGroup(f1, "failed", 3).total, 2);
assert.strictEqual(tabLabel(f1, "failed", "Failed", 1), "Failed · 24 h");
assert.strictEqual(emptyText(f1, "failed", 1), "Nothing failed in the last 24 hours.");
assert.strictEqual(emptyText(f1, "failed", 30), "Nothing failed in the last 30 days.");
assert.strictEqual(workRows(f1, {{tab: "failed", days: 1, machine: "m1", provider: "", repo: ""}}).length, 1);
// The stuck drill-down (#365) opens Failed in the 1 day range too.
assert.strictEqual(startTab({{running: {{total: 0}}, failed_1d: {{total: 1}}}}, [{{tab: "failed"}}], 1), "failed");
assert.strictEqual(tabLabel(t, "running", "Running", 7), "Running");
assert.strictEqual(emptyText(t, "done"), "Nothing finished in the chosen range (last 7 days).");
assert.strictEqual(emptyText({{}}, "done"), "Nothing finished in this range.");
const st = (machine, provider, repo) => ({{tab: "done", days: 7, machine, provider, repo}});
assert.strictEqual(workRows(t, st("", "", "")).length, 3);
assert.strictEqual(workRows(t, st("mhost", "", "")).length, 2);
assert.strictEqual(workRows(t, st("mhost", "claude", "app")).length, 1);
assert.strictEqual(workRows(t, st("", "codex", "")).length, 1);
assert.strictEqual(workRows(t, st("", "", "site")).length, 1);
assert.strictEqual(workRows(t, st("m1", "", "site")).length, 0);
// #365: until a tab is picked, a headline problem's tab opens when nothing runs.
const stuck = [{{level: "warn", text: "1 task failed in the last 24 hours", tab: "failed"}}];
const failing = {{running: {{total: 0, rows: []}}, failed_7d: {{total: 1, rows: [row("m1", "codex", "app")]}}}};
assert.strictEqual(startTab(failing, stuck, 7), "failed");
assert.strictEqual(startTab(failing, [], 7), "running");
assert.strictEqual(startTab(failing, [{{text: "x", tab: "nowhere"}}], 7), "running");
assert.strictEqual(startTab({{running: {{total: 1}}, failed_7d: {{total: 1}}}}, stuck, 7), "running");
assert.strictEqual(startTab({{failed_7d: {{total: 0}}}}, stuck, 7), "running");
// Opening it clears the filters, so no stuck row is hidden.
const went = goTo({{tab: "done", picked: false, days: 30, machine: "mhost", provider: "claude", repo: "app", q: "x", sortCol: "title", sortDir: -1}}, "failed");
assert.deepStrictEqual(went, {{tab: "failed", picked: true, days: 30, machine: "", provider: "", repo: "", q: "", sortCol: "", sortDir: 1}});
// A search that misses the stuck row must not hide it after the jump.
const miss = {{failed_7d: {{total: 1, rows: [Object.assign(row("m1", "codex", "app"), {{title: "fix login", stuck: "x"}})]}}}};
const typed = {{tab: "running", picked: false, days: 7, machine: "", provider: "", repo: "", q: "nomatch"}};
assert.strictEqual(workRows(miss, Object.assign({{}}, typed, {{tab: "failed"}})).length, 0);
assert.strictEqual(workRows(miss, goTo(typed, "failed")).length, 1);
// Search: every word, any case, any column, surrounding blanks ignored.
const sr = {{machine: "mhost", what: "key-1", title: "Fix login", provider: "claude / opus", repo: "app", class: "coding", reason: "tests failed", note: "retry soon"}};
const hit = q => matches(sr, {{q}});
for (const q of ["mhost", "key-1", "login", "opus", "app", "coding", "failed", "soon", "  CLAUDE  ", "claude app", "app claude", "fix  coding"]) assert.ok(hit(q), q);
for (const q of ["nope", "claude site", "login zzz"]) assert.ok(!hit(q), q);
assert.ok(hit("") && hit("   "));
// Server rows carry the model only in the "Provider" detail.
const srv = {{machine: "m1", provider: "claude", details: [["Provider", "claude / opus"], ["Tokens", "sonnet"]]}};
assert.ok(matches(srv, {{q: "opus"}}) && !matches(srv, {{q: "sonnet"}}));
// The time column sorts by seconds: "12 min" before "2 h", whatever the text.
const t0 = (since, extra) => Object.assign({{since, title: since}}, extra);
const run = [t0("2 h", {{since_s: 7200}}), t0("12 min", {{since_s: 720}}), t0("45 s", {{since_s: 45}}), t0("3 d 4 h", {{since_s: 273600}})];
assert.deepStrictEqual(sortRows(run, "since", 1).map(r => r.since), ["45 s", "12 min", "2 h", "3 d 4 h"]);
assert.deepStrictEqual(sortRows(run, "since", -1).map(r => r.since), ["3 d 4 h", "2 h", "12 min", "45 s"]);
const done = [t0("Dec 17 11:05 UTC", {{age_s: 90000}}), t0("11:05 UTC", {{age_s: 600}}), t0("", {{}}), t0("Dec 1", {{age_s: 1e6}})];
assert.deepStrictEqual(sortRows(done, "since", 1).map(r => r.since), ["11:05 UTC", "Dec 17 11:05 UTC", "Dec 1", ""]);
assert.deepStrictEqual(sortRows(done, "since", -1).map(r => r.since), ["Dec 1", "Dec 17 11:05 UTC", "11:05 UTC", ""]);
// Newest first is what Finished shows for seconds ascending. Announce that
// direction, not the raw seconds. Other tabs keep the seconds direction.
assert.strictEqual(shownDir("done", "since", 1), -1);
assert.strictEqual(shownDir("done", "since", -1), 1);
assert.strictEqual(shownDir("running", "since", 1), 1);
assert.strictEqual(shownDir("failed", "title", -1), -1);
// Text columns still sort by text; no column keeps the hub's order.
assert.deepStrictEqual(sortRows([{{title: "b10"}}, {{title: "b9"}}, {{title: "a"}}], "title", 1).map(r => r.title), ["a", "b9", "b10"]);
assert.strictEqual(sortRows(run, "", 1), run);
// Three clicks: ascending, descending, back to the default order.
let sv = {{sortCol: "", sortDir: 1}};
sv = nextSort(sv, "since"); assert.deepStrictEqual(sv, {{sortCol: "since", sortDir: 1}});
sv = nextSort(sv, "since"); assert.deepStrictEqual(sv, {{sortCol: "since", sortDir: -1}});
sv = nextSort(sv, "since"); assert.deepStrictEqual(sv, {{sortCol: "", sortDir: 1}});
assert.deepStrictEqual(nextSort({{sortCol: "since", sortDir: -1}}, "title"), {{sortCol: "title", sortDir: 1}});
"#
    );
    let dir = std::env::temp_dir().join(format!("atr-hub-work-js-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("work.js");
    std::fs::write(&file, script).unwrap();
    let out = std::process::Command::new("node")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn failed_windows_are_capped_and_totals_kept() {
    let tasks: Vec<Value> = (0..(GROUP_CAP as i64 + 5))
        .map(|n| {
            task(
                &format!("app-repo-{n}"),
                n + 1,
                "failed",
                "2026-12-03T08:05:00Z",
            )
        })
        .collect();
    let v = Fix::new("").snap("mhost", up(status(tasks), 2)).build();
    assert_eq!(rows(&v, "failed_30d").len(), GROUP_CAP);
    assert_eq!(v["tasks"]["failed_30d"]["total"], GROUP_CAP + 5);
}

#[test]
fn page_orders_work_above_machines_above_usage_and_has_tabs_and_filters() {
    let p = PAGE;
    let at = |needle: &str| p.find(needle).unwrap_or_else(|| panic!("no {needle}"));
    let hero = at(r#"id="hero""#);
    let work = at(r#"id="tasks""#);
    let usage = at(r#"id="usage""#);
    let machines = at(r#"id="machines""#);
    assert!(hero < work && work < machines && machines < usage);
    for needle in [
        "Running",
        "Waiting",
        "Held",
        "Failed",
        r#"["done", "Done""#,
        r#""failed_""#,
    ] {
        assert!(p.contains(needle), "{needle}");
    }
    for filter in ["machine", "provider", "repo"] {
        assert!(p.contains(&format!(r#"select("{filter}""#)), "{filter}");
    }
    assert!(!p.contains("older failed task"));
}

#[test]
fn a_passed_reset_is_never_a_current_meter() {
    let mut a = status(vec![]);
    a["plan_usage"] = json!([plan("claude", "seven_day", 19.0, "2026-12-01T09:00:00Z")]);
    a["providers"] = json!([{"name": "claude", "kind": "claude", "enabled": true, "inflight": 0}]);
    let v = Fix::new("").snap("m1", up(a, 2)).build();
    let bars = v["usage"]["rows"][0]["bars"].as_array().unwrap();
    assert_eq!(bars.len(), 1, "{bars:?}");
    assert_eq!(bars[0]["label"], "7 days · m1");
    assert_eq!(bars[0]["stale"], true);
    assert_eq!(bars[0]["word"], "stale read");
    assert!(!bars[0]["resets"].as_str().unwrap().starts_with("resets "));
}

/// The page puts Work above the machines, and the Providers section under
/// the machines (#338); its totals open that section (#403: they were a row
/// at the top, the same numbers twice).
#[test]
fn the_page_order_is_work_machines_then_provider_totals_and_rows() {
    let page = PAGE;
    let at = |needle: &str| page.find(needle).unwrap_or_else(|| panic!("{needle}"));
    let order = [
        at(r#"id="hero""#),
        at(r#"id="tasks""#),
        at(r#"id="machines""#),
        at("<h2>Providers"),
        at(r#"id="kpis""#),
        at(r#"id="usage""#),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
}

/// The Items box (#402): hidden while the key is absent, and its pure
/// helpers' wording, run under node.
#[test]
fn the_items_box_reads_in_plain_words() {
    assert!(PAGE.contains(r#"<section class="card work" id="items" hidden></section>"#));
    assert!(PAGE.contains(r#"<h2 id="items-h" hidden>"#));
    let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
        assert!(std::env::var_os("CI").is_none(), "CI has no node");
        eprintln!("node is not installed: skipping");
        return;
    };
    assert!(node.status.success());
    let begin = PAGE.find("// BEGIN items helpers").unwrap();
    let end = PAGE.find("// END items helpers").unwrap();
    let helpers = &PAGE[begin..end];
    let script = format!(
        r##"const esc = s => String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;");
{helpers}
const assert = require("assert");
assert.strictEqual(itemsSummary({{open: 0}}), "Nothing open");
assert.strictEqual(itemsSummary({{open: 3, needs_you: 1}}), "3 open, 1 needs you");
assert.strictEqual(itemsSummary({{open: 3, needs_you: 2}}), "3 open, 2 need you");
const ask = {{id: 2, title: "Decide", status: "needs_you", status_label: "needs you", question: "Which?", options: ["A", "B"], done_means: "", tasks: 0, prs: 0, issues: 0, changed: "11:05 UTC"}};
assert.strictEqual(itemNext(ask), "Needs you: Which? (A / B)");
const work = {{id: 1, title: "Fix <login>", status: "in_progress", status_label: "in progress", question: "", options: [], done_means: "PR merged", tasks: 1, prs: 2, issues: 0, changed: "11:00 UTC"}};
assert.strictEqual(itemNext(work), "Done means: PR merged");
assert.strictEqual(itemLinks(work), "1 task, 2 pull requests");
assert.strictEqual(itemNext({{status: "done", closed: "Dec 10 09:00 UTC"}}), "Done Dec 10 09:00 UTC");
const box = itemsBox({{open: 2, needs_you: 1, rows: [ask, work], closed: [], closed_days: 7, more_open: 0}});
assert.ok(box.includes("<th>Item</th><th>Status</th><th>Next</th>"), box);
assert.ok(box.includes("#1 Fix &lt;login>"), box);
assert.ok(box.includes('data-label="Next">Needs you: Which? (A / B)'), box);
assert.ok(itemsBox({{open: 0, rows: [], closed: []}}).includes("No items."));
assert.ok(itemsBox({{error: "items cannot be read; see atr doctor"}}).includes("cannot be read"));
assert.ok(itemsBox({{open: 101, rows: [work], closed: [], more_open: 1}}).includes("and 1 more open"));
"##
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("items.js");
    std::fs::write(&file, script).unwrap();
    let out = std::process::Command::new("node")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The page's pure history helpers, run under node against a small `history`.
#[test]
fn the_history_helpers_total_a_range_and_format_it() {
    let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
        assert!(std::env::var_os("CI").is_none(), "CI has no node");
        eprintln!("node is not installed: skipping");
        return;
    };
    assert!(node.status.success());
    let begin = PAGE.find("// BEGIN usage helpers").unwrap();
    let end = PAGE.find("// END usage helpers").unwrap();
    let helpers = &PAGE[begin..end];
    let script = format!(
        r#"{helpers}
const assert = require("assert");
const cell = (input, cached, cw, output, runs, cost) =>
  ({{input, cached, cache_write: cw, output, runs, successes: runs, cost_usd: cost}});
const z = cell(0, 0, 0, 0, 0, null);
const h = {{
  days: ["d1", "d2", "d3"],
  providers: [
    {{name: "claude", by_day: [cell(1000, 0, 0, 0, 1, 1.5), cell(100, 800, 100, 50, 2, 2.0), cell(10, 0, 0, 5, 1, null)]}},
    {{name: "agy", by_day: [z, cell(7, 0, 0, 3, 1, null), z]}},
  ],
}};
assert.strictEqual(cellTokens(h.providers[0].by_day[1]), 1050);
const one = historyTotals(h, 1);
assert.strictEqual(one.tokens, 15);
assert.strictEqual(one.cost_usd, null);
const all = historyTotals(h, 30);
assert.strictEqual(all.runs, 5);
assert.strictEqual(all.tokens, 1000 + 1050 + 15 + 10);
assert.strictEqual(all.cost_usd, 3.5);
assert.strictEqual(fmtCost(all.cost_usd), "$3.50");
assert.strictEqual(fmtCost(null), "no cost reported");
assert.strictEqual(cacheHit(h.providers[0].by_day[1]), 80);
assert.strictEqual(cacheHit(z), null);
const s = dailySeries(h, 2);
assert.deepStrictEqual(s.map(d => d.day), ["d2", "d3"]);
assert.strictEqual(s[0].tokens, 1060);
assert.strictEqual(s[0].cells[1].name, "agy");
assert.strictEqual(s[1].cells[0].cell.input, 10);
assert.strictEqual(providerTotals(h.providers[0], 2).runs, 3);
assert.strictEqual(fmtTok(292e6), "292 M");
assert.strictEqual(fmtTok(1.69e6), "1.69 M");
assert.strictEqual(fmtTok(950), "950");
assert.strictEqual(hasHistory({{days: [], providers: []}}), false);
assert.strictEqual(hasHistory(undefined), false);
assert.strictEqual(hasHistory(h), true);
assert.strictEqual(bucketCount(h), 3);
assert.strictEqual(isHourly(h), false);
assert.strictEqual(bucketLabel(h, "2026-12-07"), "2026-12-07");
const hours = {{unit: "hour", period: "24h", days: ["2026-12-07T09:00:00Z"], providers: []}};
assert.strictEqual(isHourly(hours), true);
assert.strictEqual(bucketLabel(hours, "2026-12-07T09:00:00Z"), "2026-12-07 09:00 UTC");
assert.strictEqual(rangeShort(hours), "24 h");
assert.strictEqual(rangeShort({{period: "custom", days: ["a", "b"]}}), "2 d");
assert.strictEqual(rangeShort(h), "3 d");
"#
    );
    let dir = std::env::temp_dir().join(format!("atr-hub-js-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("helpers.js");
    std::fs::write(&file, script).unwrap();
    let out = std::process::Command::new("node")
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn down_machine_falls_back_to_hub_heartbeats_and_keeps_last_slots() {
    let mut f = Fix::new(
        r#"
[[worker]]
name = "rhost"
status_url = "http://127.0.0.1:3/status"
daytime_only = true
window = "05:00-17:00"
drain = true
"#,
    )
    .snap("mhost", up(status(vec![]), 2))
    .snap("m1", up(status(vec![]), 2))
    .snap("rhost", silent(None));
    f.hub_version = "0.1.78".into();
    // 15:05 Dubai is inside 05:00-17:00, so rhost is expected up and thus Down.
    f.heartbeats.push(HubHeartbeat {
        worker: "rhost".into(),
        at: "2026-12-01T16:50:00Z".into(),
        version: "0.1.77".into(),
        interval_secs: 30,
        running: 0,
        queued: 0,
        detail: json!({
            "slots": {
                "coding": {"inflight": 1, "max": 1},
                "testing": {"inflight": 0, "max": 1},
                "research": {"inflight": 0, "max": 2},
                "total": {"inflight": 1, "max": 1},
            }
        })
        .to_string(),
        last_event: String::new(),
        last_event_at: String::new(),
        reports: 5,
    });
    let v = f.build();
    let r = card(&v, "rhost");
    assert_eq!(r["word"], "Down");
    assert_eq!(r["level"], "fail");
    assert!(
        r["note"]
            .as_str()
            .unwrap()
            .starts_with("not answering; last heartbeat "),
        "{r}"
    );
    assert_eq!(r["heartbeat"]["source"], "push");
    assert_eq!(r["heartbeat"]["at"], "Dec 1 16:50 UTC (20:50 Dubai)");
    assert_eq!(r["push_heartbeat"]["stale"], true);
    assert!(r["status_read"].is_null());
    assert_eq!(r["version"], "0.1.77");
    assert_eq!(r["version_behind"], true);
    assert_eq!(r["version_ahead"], false);
    assert_eq!(r["window"], "05:00-17:00");
    assert_eq!(r["drain"], true);
    assert!(r["error"].as_str().unwrap().contains("connection refused"));
    assert_eq!(r["slots"]["last_known"], true);
    let slot_names: Vec<&str> = r["slots"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(slot_names, vec!["coding", "testing", "research", "total"]);
    assert_eq!(r["slots"]["rows"][0]["used"], 0);
    assert_eq!(r["slots"]["rows"][0]["max"], 1);
    assert!(v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["text"]
            .as_str()
            .unwrap()
            .contains("rhost is not answering (last heartbeat ")));
}

#[test]
fn off_hours_machine_with_heartbeat_shows_off_hours_not_down() {
    // 15:05 Dubai is outside 20:00-23:00.
    let mut f = Fix::new(
        r#"
[[worker]]
name = "rhost"
status_url = "http://127.0.0.1:3/status"
daytime_only = true
window = "20:00-23:00"
"#,
    )
    .snap("mhost", up(status(vec![]), 2))
    .snap("m1", up(status(vec![]), 2))
    .snap("rhost", silent(None));
    f.heartbeats.push(HubHeartbeat {
        worker: "rhost".into(),
        at: "2026-12-03T10:50:00Z".into(),
        version: "0.1.78".into(),
        interval_secs: 30,
        ..HubHeartbeat::default()
    });
    let v = f.build();
    let r = card(&v, "rhost");
    assert_eq!(r["word"], "Off hours");
    assert_eq!(r["state"], "resting");
    assert_eq!(r["push_heartbeat"]["text"], "15 min ago");
    assert_eq!(v["overall"]["level"], "ok");
}

#[test]
fn cache_keeps_last_slots_and_heavy_across_failed_read() {
    let c = Cache::default();
    let t1 = at("2026-12-03T11:00:00Z");
    let t2 = at("2026-12-03T11:02:00Z");
    let mut st = status(vec![]);
    st["host"]["heavy"] = json!({"atr": 1, "external": 0, "max": 2});
    c.note("m1", Ok(&st), t1);
    // Down only after several misses in a row; then the last slots remain.
    for _ in 0..DOWN_AFTER_MISSES {
        c.note("m1", Err("timed out"), t2);
    }
    let mut snaps = c.snapshot();
    settle(&mut snaps, t2, REFRESH);
    assert!(snaps["m1"].status.is_none());
    assert!(snaps["m1"].last_slots.is_some());
    assert!(snaps["m1"].last_heavy.is_some());
    let mut f = Fix::new("").snap("mhost", up(status(vec![]), 1));
    f.snaps.insert("m1".into(), snaps["m1"].clone());
    let v = f.build();
    let m1 = card(&v, "m1");
    assert_eq!(m1["slots"]["last_known"], true);
    let names: Vec<&str> = m1["slots"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["coding", "testing", "research", "total", "heavy"]
    );
}

#[test]
fn wide_card_capacity_identity_and_work_fields() {
    let mut run_task = task("app-repo-411", 411, "running", "2026-12-03T10:51:00Z");
    run_task["elapsed_s"] = json!(840);
    run_task["progress"] = json!("editing app/lib/home/filter_bar.dart");
    run_task["output"] = json!("pr");

    // 5 done + 2 failing (one older than 24h) + 1 cancelled + 1 chat -> recent takes top 5 non-cancelled.
    let mut d1 = task("app-repo-410", 410, "done", "2026-12-03T10:50:00Z");
    d1["finished_at"] = json!("2026-12-03T10:50:00Z");
    d1["pr_url"] = json!("https://github.com/acme/app-repo/pull/417");
    let mut f1 = task("app-repo-409", 409, "failed", "2026-12-03T10:40:00Z");
    f1["finished_at"] = json!("2026-12-03T10:40:00Z");
    f1["why"] = json!("check-only task modified files");
    let mut d2 = task("app-repo-408", 408, "done", "2026-12-03T10:30:00Z");
    d2["finished_at"] = json!("2026-12-03T10:30:00Z");
    let mut f_old = task(
        "app-repo-405",
        405,
        "needs_attention",
        "2026-12-01T08:00:00Z",
    );
    f_old["finished_at"] = json!("2026-12-01T08:00:00Z");
    f_old["why"] = json!("needs approval");
    let mut d3 = task("app-repo-404", 404, "done", "2026-12-03T10:20:00Z");
    d3["finished_at"] = json!("2026-12-03T10:20:00Z");
    let mut d4 = task("app-repo-403", 403, "done", "2026-12-03T10:10:00Z");
    d4["finished_at"] = json!("2026-12-03T10:10:00Z");
    let mut d5 = task("app-repo-402", 402, "done", "2026-12-02T10:00:00Z");
    d5["finished_at"] = json!("2026-12-02T10:00:00Z");
    let mut cancelled = task("app-repo-401", 401, "cancelled", "2026-12-03T10:55:00Z");
    cancelled["finished_at"] = json!("2026-12-03T10:55:00Z");
    let chat = task("tg42", 0, "done", "2026-12-03T10:59:00Z");

    let mut st = status(vec![
        run_task, f_old, d5, d4, d3, d2, f1, d1, cancelled, chat,
    ]);
    st["host"]["memory_pressure"] = json!("normal");
    st["host"]["swap_used_mb"] = json!(185);
    st["host"]["heavy"] = json!({"atr": 1, "external": 0, "max": 2});
    st["host"]["compute"]["free_disk_mb"] = json!(203_776);
    st["host"]["limits"] = json!({"enabled": true, "max_load": 0.85});

    let mut f = Fix::new("")
        .snap("mhost", up(st, 15))
        .snap("m1", up(status(vec![]), 5));
    f.hub_version = "0.1.75".into();
    let v = f.build();
    let mhost = card(&v, "mhost");

    assert_eq!(mhost["hardware"], "10 cores · 48 GB");
    assert_eq!(mhost["disk"], "199 GB free");
    assert_eq!(mhost["capabilities"], "ios, android (both ready)");
    assert_eq!(mhost["version"], "0.1.75");
    assert_eq!(mhost["version_behind"], false);
    assert_eq!(mhost["compute"]["load_text"], "4.20 · 42%");
    assert_eq!(
        mhost["compute"]["mem_text"],
        "21.0 of 48 GB available (43%)"
    );
    assert_eq!(mhost["compute"]["mem_used_pct"], 56);
    assert_eq!(
        mhost["compute"]["mem_note"],
        "pressure normal · swap 185 MB"
    );

    let slot_names: Vec<&str> = mhost["slots"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        slot_names,
        vec!["coding", "testing", "research", "total", "heavy"]
    );
    assert_eq!(mhost["slots"]["rows"][4]["used"], 1);
    assert_eq!(mhost["slots"]["rows"][4]["max"], 2);

    assert_eq!(mhost["running"][0]["provider"], "claude");
    assert_eq!(mhost["running"][0]["class"], "coding");
    assert_eq!(mhost["running"][0]["since"], "14 min");
    assert_eq!(
        mhost["running"][0]["progress"],
        "editing app/lib/home/filter_bar.dart"
    );

    let recent = mhost["recent"].as_array().unwrap();
    assert_eq!(recent.len(), 5, "{recent:?}");
    let whats: Vec<&str> = recent.iter().map(|r| r["what"].as_str().unwrap()).collect();
    assert_eq!(
        whats,
        vec![
            "app-repo #410",
            "app-repo #409",
            "app-repo #408",
            "app-repo #404",
            "app-repo #403",
        ]
    );
    assert_eq!(recent[0]["level"], "ok");
    assert_eq!(recent[0]["pr_text"], "PR #417");
    assert_eq!(
        recent[0]["pr_url"],
        "https://github.com/acme/app-repo/pull/417"
    );
    assert_eq!(recent[1]["level"], "fail");
    assert_eq!(recent[1]["why"], "check-only task modified files");
}

/// #557: a card's Details have the worker's run counters from its last
/// `/status`, as the `atr status` lines; the card's face does not (they use
/// atr's own names, like `verify_failed`). A worker that sends none adds
/// nothing.
#[test]
fn card_details_show_the_worker_run_counters() {
    let mut st = status(vec![]);
    st["run_metrics"] = json!({
        "since": "2026-12-03T08:00:00Z",
        "runs": {"started": 4, "finished": 3, "failed": 0, "in_progress": 1},
        "lanes": {"code": 3, "proof": 1},
        "outcomes": {"success": 2, "verify_failed": 1},
        "phases": [{"phase": "cli", "count": 3, "total_ms": 6000,
                    "avg_ms": 2000, "max_ms": 3000, "last_ms": 1000}],
    });
    let v = Fix::new("")
        .snap("mhost", up(st, 15))
        .snap("m1", up(status(vec![]), 5))
        .build();
    let mhost = card(&v, "mhost");
    let details = mhost["details"].as_array().unwrap();
    let get = |k: &str| {
        details
            .iter()
            .find(|p| p[0].as_str().is_some_and(|x| x.starts_with(k)))
            .map(|p| p[1].as_str().unwrap().to_string())
    };
    assert_eq!(
        get("Runs since").as_deref(),
        Some("4 started · 3 finished · 0 failed · 1 in progress"),
        "{details:?}"
    );
    assert_eq!(get("Run lanes").as_deref(), Some("code 3 · proof 1"));
    assert_eq!(
        get("Run outcomes").as_deref(),
        Some("success 2 · verify_failed 1")
    );
    assert_eq!(
        get("Run phases (avg / max)").as_deref(),
        Some("cli 2.0s / 3.0s")
    );
    assert!(mhost.get("runs").is_none(), "nothing on the card's face");
    let m1 = card(&v, "m1");
    assert!(!m1["details"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p[0].as_str().is_some_and(|x| x.starts_with("Run"))));
}

#[test]
fn version_behind_compares_semver_safely() {
    assert!(version_behind("0.1.77", "0.1.78"));
    assert!(version_behind("v0.1.77", "0.1.78"));
    assert!(version_behind("0.1.77 (abc)", "0.1.78"));
    assert!(!version_behind("0.1.78", "0.1.78"));
    assert!(!version_behind("0.1.79", "0.1.78"));
    assert!(!version_behind("", "0.1.78"));
    assert!(!version_behind("dev", "0.1.78"));
}

#[test]
fn version_skew_says_behind_ahead_or_nothing() {
    assert_eq!(
        version_skew("0.1.77", "0.1.78 (abc1234)"),
        Some(Skew::Behind)
    );
    assert_eq!(version_skew("0.2.0 (def5678)", "0.1.78"), Some(Skew::Ahead));
    // Two builds of one release are the same version.
    assert_eq!(version_skew("0.1.78 (abc1234)", "v0.1.78 (def5678)"), None);
    assert_eq!(version_skew("", "0.1.78"), None);
    assert_eq!(version_skew("0.1.78", "dev"), None);
}

#[test]
fn hub_page_has_wide_cards_and_bottom_machine_section() {
    assert!(PAGE.contains("max-width: 1320px"));
    assert!(PAGE.contains("slotPips"));
    assert!(PAGE.contains("push_heartbeat"));
    assert!(PAGE.contains("w.recent"));
    assert!(PAGE.contains("daytime "));
    assert!(PAGE.contains("draining"));
    let i_hero = PAGE.find("id=\"hero\"").unwrap();
    let i_tasks = PAGE.find("id=\"tasks\"").unwrap();
    let i_usage = PAGE.find("id=\"usage\"").unwrap();
    let i_machines = PAGE.find("id=\"machines\"").unwrap();
    let i_behind = PAGE.find("id=\"behind\"").unwrap();
    assert!(i_hero < i_tasks);
    // The Providers section sits under Machines (#338, #403).
    assert!(i_tasks < i_machines);
    assert!(i_machines < i_usage);
    assert!(i_usage < i_behind);
    let i_heading = PAGE.find("<h2>Providers").unwrap();
    assert!(i_machines < i_heading && i_heading < i_usage);
    assert!(PAGE.contains("function spark"));
    assert!(PAGE.contains("lastTasks = d.tasks"));
    assert!(PAGE.contains("paintRange"));
    // The range picker drives the totals, the Done and Failed tabs and
    // usage, so it sits in the sticky top bar, above the headline, not under
    // the machines.
    let i_range = PAGE.find("id=\"range\"").unwrap();
    assert!(i_range < i_hero);
    assert!(PAGE[..i_range].contains("<div class=\"top\">"));
    assert!(PAGE.contains("position: sticky"));
    assert!(PAGE.contains("id=\"kpis\""));
    assert!(!PAGE.contains("Usage by provider"));
    assert!(PAGE.contains("machines-count"));
    assert!(!PAGE.contains("lastTasks = d  paintWork"));
    assert!(!PAGE.contains(".stale </style>"));
}

/// #338: the usage range picker has every period the hub answers for, and a
/// change asks `/hub.json` again with that period.
#[test]
fn usage_range_picker_has_every_period_and_asks_again() {
    for (value, words) in [
        ("24h", ">24 hours<"),
        ("7d", ">7 days<"),
        ("30d", ">30 days<"),
        ("custom", ">Custom<"),
    ] {
        let option = format!("<option value=\"{value}\"");
        let at = PAGE.find(&option).unwrap_or_else(|| panic!("{value}"));
        assert!(PAGE[at..].starts_with(&option));
        assert!(PAGE[at..at + 80].contains(words), "{value}");
        super::super::history::Range::from_query(
            Some(&format!("period={value}&from=2026-12-01&to=2026-12-03")),
            crate::rfc3339::parse("2026-12-07T10:00:00Z").unwrap(),
        )
        .unwrap_or_else(|e| panic!("{value}: {e}"));
    }
    // Exactly those four: "This month" is gone, and a saved "month" reads
    // as 30 days.
    let picker = &PAGE[PAGE.find("<select id=\"period\"").unwrap()..];
    let picker = &picker[..picker.find("</select>").unwrap()];
    assert_eq!(picker.matches("<option").count(), 4, "{picker}");
    assert!(!PAGE.contains("This month"));
    assert!(PAGE.contains("saved.period === \"month\") range.period = \"30d\""));
    assert!(PAGE.contains("id=\"from\"") && PAGE.contains("id=\"to\""));
    assert!(PAGE.contains("addEventListener(\"change\", setRange)"));
    assert!(PAGE.contains("\"period=\" + encodeURIComponent(r.period)"));
}

/// #362: a proof lane that ended green without `VERDICT: PASS` is not
/// "finished": it is listed with the failures, in words, and so is a hub
/// lane that ended `not_proven` where no worker row stands for it.
#[test]
fn a_proof_lane_that_did_not_prove_its_change_is_not_shown_as_finished() {
    let verdict = |key: &str, issue: i64, v: Value, line: Value| {
        let mut t = task(key, issue, "waiting", "2026-12-03T10:00:00Z");
        t["verdict"] = v;
        t["verdict_line"] = line;
        t
    };
    let not_proven = verdict(
        "app-repo-432-ios",
        432,
        json!("NOT PROVEN"),
        json!("VERDICT: NOT PROVEN — the Preview fixtures were not reset"),
    );
    let flaky = verdict("app-repo-433-ios", 433, json!("FLAKY"), Value::Null);
    let failed = verdict(
        "app-repo-434-android",
        434,
        json!("FAIL"),
        json!("VERDICT: FAIL — sign-in crashes"),
    );
    let silent = verdict("app-repo-435-ios", 435, Value::Null, Value::Null);
    let passed = verdict(
        "app-repo-436-ios",
        436,
        json!("PASS"),
        json!("VERDICT: PASS"),
    );
    // A coding task carries no verdict field and reads as before.
    let coding = task("app-repo-437", 437, "waiting", "2026-12-03T10:00:00Z");
    let mut f = Fix::new("")
        .snap(
            "mhost",
            up(
                status(vec![not_proven, flaky, failed, silent, passed, coding]),
                2,
            ),
        )
        .snap("m1", up(status(vec![]), 2));
    // A lane the hub ended `not_proven` whose task m1 no longer lists.
    let mut gone = lane(438, "android", "m1", "not_proven", "2026-12-03T10:30:00Z");
    gone.detail = "VERDICT: NOT PROVEN — emulator never booted".into();
    f.lanes.push(gone);
    let v = f.build();

    let failed_rows = rows(&v, "failed_7d");
    let reason = |what: &str| {
        failed_rows
            .iter()
            .find(|r| r["what"].as_str().is_some_and(|w| w.starts_with(what)))
            .unwrap_or_else(|| panic!("{what} not in {failed_rows:?}"))["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        reason("app-repo #432"),
        "not proven: VERDICT: NOT PROVEN — the Preview fixtures were not reset"
    );
    assert_eq!(reason("app-repo #433"), "not proven: flaky");
    assert_eq!(
        reason("app-repo #434"),
        "proof failed: VERDICT: FAIL — sign-in crashes"
    );
    assert_eq!(
        reason("app-repo #435"),
        "not proven: its last message has no verdict"
    );
    let hub_row = failed_rows
        .iter()
        .find(|r| r["id"] == "hub/acme/app-repo#438/android")
        .unwrap_or_else(|| panic!("{failed_rows:?}"));
    assert_eq!(
        hub_row["reason"],
        "not proven: VERDICT: NOT PROVEN — emulator never booted"
    );

    let done: Vec<&str> = rows(&v, "done")
        .iter()
        .map(|r| r["what"].as_str().unwrap())
        .collect();
    assert!(
        done.iter().any(|w| w.starts_with("app-repo #436")),
        "{done:?}"
    );
    assert!(
        done.iter().any(|w| w.starts_with("app-repo #437")),
        "{done:?}"
    );
    for n in 432..=435 {
        assert!(
            !done
                .iter()
                .any(|w| w.starts_with(&format!("app-repo #{n}"))),
            "{n}: {done:?}"
        );
    }
}

/// #363: a lane held on a machine that still has a run of it from before the
/// hand-over says so, instead of promising a move that will not happen.
#[test]
fn a_lane_held_by_an_earlier_run_says_only_a_new_run_counts() {
    let mut f = Fix::new("")
        .snap("mhost", up(status(vec![]), 2))
        .snap("m1", up(status(vec![]), 2));
    f.lanes = vec![HubLane {
        detail: "waiting: m1 already had app-repo-502-ios before this assignment".into(),
        ..lane(502, "ios", "m1", "assigned", "2026-12-03T10:55:00Z")
    }];
    let v = f.build();
    let w = rows(&v, "waiting");
    assert_eq!(w.len(), 1, "{w:?}");
    assert_eq!(
        w[0]["reason"],
        "handed to m1, which is still busy with a run of it from before; only a new run counts"
    );
}

/// #362: a proof lane that did not pass stays in Failed as long as any
/// other failure (30 days), not only 7: from day 8 it was in neither list.
#[test]
fn a_not_proven_lane_from_last_week_is_in_the_30_day_failed_list() {
    let mut old = task("app-repo-440-ios", 440, "waiting", "2026-11-20T10:00:00Z");
    old["verdict"] = json!("NOT PROVEN");
    old["verdict_line"] = json!("VERDICT: NOT PROVEN — no simulator");
    let mut too_old = task("app-repo-441-ios", 441, "waiting", "2026-10-20T10:00:00Z");
    too_old["verdict"] = json!("FLAKY");
    let v = Fix::new("")
        .snap("mhost", up(status(vec![old, too_old]), 2))
        .snap("m1", up(status(vec![]), 2))
        .build();
    let has = |group: &str, n: i64| {
        rows(&v, group).iter().any(|r| {
            r["what"]
                .as_str()
                .is_some_and(|w| w.starts_with(&format!("app-repo #{n}")))
        })
    };
    assert!(has("failed_30d", 440), "{}", v["tasks"]);
    assert!(!has("failed_7d", 440));
    assert!(!has("done", 440));
    // Past 30 days it ages out like any failure, and is still not "finished".
    assert!(!has("failed_30d", 441));
    assert!(!has("done", 441));
}

/// A Chrome or Chromium to run the page in, if this host has one.
fn chrome() -> Option<std::path::PathBuf> {
    let mut names: Vec<std::path::PathBuf> = std::env::var_os("CHROME")
        .map(std::path::PathBuf::from)
        .into_iter()
        .collect();
    names.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
    for n in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ] {
        names.push(n.into());
    }
    names.into_iter().find(|n| {
        std::process::Command::new(n)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// [`probe_page`] on the real hub page over `v` (the `/hub.json` it gets).
fn chrome_probe(v: &Value, script: &str, width: u32, height: u32) -> Option<Value> {
    let page = PAGE.replacen(
        "const r = await fetch(\"hub.json?\" + rangeQuery(range), {cache: \"no-store\", signal: c ? c.signal : undefined});",
        &format!("const r = {{ok: true, json: async () => ({v})}};"),
        1,
    );
    assert_ne!(page, PAGE, "the fetch line moved; update this test");
    probe_page(&page, script, width, height)
}

/// Runs `page` in headless Chrome in a `width` x `height` frame, with
/// `script` added at its end. `script` has a `measure()` that lists what
/// sticks out sideways, and ends by writing its result with `report(obj)`.
/// `None` where no Chrome is installed outside CI; a Chrome that does not run
/// the probe fails.
pub(crate) fn probe_page(page: &str, script: &str, width: u32, height: u32) -> Option<Value> {
    let Some(chrome) = chrome() else {
        // CI runners have one: there a missing Chrome is a failure, not a skip.
        assert!(
            std::env::var_os("CI").is_none(),
            "CI has no Chrome or Chromium (set CHROME to its path)"
        );
        eprintln!("no Chrome or Chromium: skipping");
        return None;
    };
    let probe = format!(
        r#"<script>
function measure() {{
  const vw = document.documentElement.clientWidth, bad = [];
  const inBox = el => {{ for (let p = el.parentElement; p && p !== document.body; p = p.parentElement) {{
    if (getComputedStyle(p).overflowX !== "visible") return true; }} return false; }};
  for (const el of document.body.querySelectorAll("*")) {{
    const r = el.getBoundingClientRect();
    if (r.width && (r.right > vw + 1 || r.left < -1) && !inBox(el)) bad.push((el.id || el.className || el.tagName) + " " + Math.round(r.left) + ".." + Math.round(r.right));
  }}
  return {{vw, bad: bad.slice(0, 10)}};
}}
function report(o) {{ parent.document.title = "probe " + JSON.stringify(o); }}
{script}
</script>
</body>"#
    );
    let page = page.replacen("</body>", &probe, 1);
    // Headless Chrome keeps a window at least 500 px wide, so the page runs
    // in a frame of its own (a `srcdoc` frame shares the wrapper's origin, so
    // the probe can write the wrapper's title).
    let wrapper = format!(
        "<!DOCTYPE html><html><head><title>wait</title></head><body style=\"margin:0\">\
         <iframe style=\"width:{width}px;height:{height}px;border:0\" srcdoc=\"{}\"></iframe></body></html>",
        page.replace('&', "&amp;").replace('"', "&quot;")
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("index.html");
    std::fs::write(&file, wrapper).unwrap();
    let mut cmd = std::process::Command::new(chrome);
    cmd.arg("--headless=new")
        .arg("--no-sandbox")
        .arg("--disable-gpu")
        .arg("--hide-scrollbars")
        .arg(format!(
            "--user-data-dir={}",
            dir.path().join("profile").display()
        ))
        .arg(format!(
            "--window-size={},{}",
            width.max(800) + 40,
            height + 100
        ))
        .arg("--virtual-time-budget=8000")
        .arg("--dump-dom")
        .arg(format!("file://{}", file.display()));
    let out = crate::util::output_with_timeout(&mut cmd, std::time::Duration::from_secs(120))
        .unwrap_or_else(|e| panic!("Chrome is installed but did not run the page: {e:#}"));
    let dom = String::from_utf8_lossy(&out.stdout);
    let at = dom.find("<title>probe ").unwrap_or_else(|| {
        panic!(
            "Chrome ran but the probe wrote no result\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let text = &dom[at + "<title>probe ".len()..];
    let text = &text[..text.find("</title>").unwrap()];
    Some(serde_json::from_str(&text.replace("&quot;", "\"").replace("&amp;", "&")).unwrap())
}

/// #403: on a 360 px phone nothing sticks out sideways, so the page never
/// scrolls left and right (a wide table scrolls inside its own box). Runs the
/// real page in headless Chrome over a busy `/hub.json` on the default range
/// (24 hourly buckets), then again with Custom open (two date inputs in the
/// top bar). To see it fail, give `.top .tools` a `min-width: 400px`.
#[test]
fn the_page_has_no_horizontal_overflow_at_360_px() {
    let long = "A very long task title that keeps going to see whether it wraps or pushes the page sideways on a phone";
    let mut tasks = vec![
        task("a-1", 401, "running", "2026-12-03T10:40:00Z"),
        task("a-2", 398, "done", "2026-12-03T09:40:00Z"),
        task("a-3", 395, "failed", "2026-12-03T08:40:00Z"),
        task("a-4", 399, "queued", "2026-12-03T10:50:00Z"),
    ];
    for t in &mut tasks {
        t["title"] = json!(long);
    }
    tasks[2]["why"] =
        json!("tests failed: 3 of 212 in a_test_with_a_very_long_name_without_spaces_at_all");
    let mut v = Fix::new(
        r#"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
[[worker]]
name = "host-b"
status_url = "http://127.0.0.1:4/status"
"#,
    )
    .snap("host-a", up(status(tasks), 4))
    .snap("host-b", silent(Some(3600)))
    .build();
    let cell = |n: i64| json!({"runs": n, "successes": n, "input": n * 1_000_000, "cached": n * 4_000_000, "cache_write": 0, "output": n * 100_000, "cost_usd": null});
    let hours: Vec<String> = (0..24)
        .map(|h| {
            format!(
                "2026-12-0{}T{:02}:00:00Z",
                if h < 13 { 2 } else { 3 },
                (h + 11) % 24
            )
        })
        .collect();
    v["history"] = json!({
        "unit": "hour", "period": "24h", "label": "last 24 hours",
        "days": hours,
        "providers": [
            {"name": "claude", "kind": "claude", "by_day": (1..=24).map(cell).collect::<Vec<_>>()},
            {"name": "a-provider-with-a-long-name", "kind": "grok", "by_day": (1..=24).map(cell).collect::<Vec<_>>()},
        ],
        "workers": [],
    });
    let probe = r#"setTimeout(() => {
  const first = measure();
  const painted = !!document.querySelector(".machine") && !!document.querySelector(".chart");
  // The Chart/Table switch lives inside the tokens panel: switching redraws
  // the section, and the panel must stay open.
  const panel = () => document.querySelector('details[data-id="usage/chart"]');
  panel().open = true;
  document.querySelector('button[data-view="table"]').click();
  const kept = !!panel() && panel().open && !!panel().querySelector("table");
  // Open Custom: the two date inputs join the top bar.
  const sel = document.getElementById("period");
  sel.value = "custom";
  sel.dispatchEvent(new Event("change"));
  setTimeout(() => {
    const custom = measure();
    const shown = !document.getElementById("custom").hidden;
    report({vw: first.vw, bad: first.bad, painted, custom: custom.bad, shown, kept});
  }, 1000);
}, 1500);
"#;
    let Some(r) = chrome_probe(&v, probe, 360, 800) else {
        return;
    };
    assert_eq!(r["vw"], 360, "{r}");
    assert_eq!(r["painted"], true, "the page did not draw the data: {r}");
    assert_eq!(
        r["bad"],
        json!([]),
        "these stick out sideways at 360 px: {r}"
    );
    assert_eq!(r["shown"], true, "Custom did not open: {r}");
    assert_eq!(
        r["kept"], true,
        "the tokens panel closed on Chart/Table: {r}"
    );
    assert_eq!(
        r["custom"],
        json!([]),
        "with Custom open these stick out at 360 px: {r}"
    );
}

/// The page's own behaviour in headless Chrome: a hub outage is written to the
/// polite status line once, Pause cancels the armed timer and skips a queued
/// refresh, a refresh keeps focus on a filter select and a headline button, a
/// headline jump clears a search, and the Time column sorts by seconds.
#[test]
fn the_page_announces_outages_pauses_and_keeps_focus() {
    let t = |n: i64, secs: i64, title: &str| {
        let mut x = task(
            &format!("app-repo-{n}"),
            n,
            "running",
            "2026-12-03T10:50:00Z",
        );
        x["elapsed_s"] = json!(secs);
        x["title"] = json!(title);
        x
    };
    let mut rows = vec![t(1, 7200, "two hours"), t(2, 720, "twelve minutes")];
    rows.push(task("app-repo-9", 9, "failed", "2026-12-03T10:50:00Z"));
    rows.push(task(
        "app-repo-8",
        8,
        "needs_attention",
        "2026-12-03T10:50:00Z",
    ));
    let st = status(rows);
    let v = Fix::new(
        r#"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
"#,
    )
    .snap("host-a", up(st, 4))
    .build();
    let probe = r##"
setTimeout(async () => {
  const out = {};
  let paints = 0, last = null;
  const real = paint;
  paint = d => { paints++; last = d; return real(d); };
  await tick();
  const live = () => document.getElementById("live").textContent;
  const sortTh = () => document.querySelector('th[data-sort="since"]');
  // Time column: "12 min" comes before "2 h" ascending; a third click resets.
  const titles = () => [...document.querySelectorAll("#tasks tbody tr")].map(r => r.querySelector(".title").textContent);
  sortTh().click();
  out.timeAsc = titles();
  out.timeAria = sortTh().getAttribute("aria-sort");
  sortTh().click();
  sortTh().click();
  out.third = sortTh().getAttribute("aria-sort");
  const beforeKeys = titles();
  sortTh().focus();
  sortTh().dispatchEvent(new KeyboardEvent("keydown", {key: "Enter", bubbles: true}));
  out.enterSort = sortTh().getAttribute("aria-sort");
  out.enterOrder = titles();
  out.enterChanged = JSON.stringify(out.enterOrder) !== JSON.stringify(beforeKeys);
  sortTh().dispatchEvent(new KeyboardEvent("keydown", {key: " ", bubbles: true}));
  out.spaceSort = sortTh().getAttribute("aria-sort");
  out.spaceOrder = titles();
  out.spaceChanged = JSON.stringify(out.spaceOrder) !== JSON.stringify(out.enterOrder);
  sortTh().click();
  // Focus survives a redraw on a filter select.
  document.querySelector('select[data-filter="machine"]').focus();
  paint(last);
  out.selectFocus = !!document.activeElement.dataset && document.activeElement.dataset.filter === "machine";
  // An outage writes the Down line, once.
  lost("HTTP 500");
  out.down = live();
  const node = document.getElementById("live").firstChild;
  lost("HTTP 500");
  out.same = document.getElementById("live").firstChild === node;
  // Pause clears the armed timer; a refresh queued behind a running one does not run.
  await tick();
  out.armed = timer !== null;
  const p1 = tick();
  tick();
  document.getElementById("pause").click();
  out.cleared = timer === null && paused === true;
  const before = paints;
  await p1;
  await new Promise(r => setTimeout(r, 200));
  out.pausedPaints = paints - before;
  out.timerAfter = timer === null;
  // Two stuck lines share data-goto="failed". Focus stays on the later button.
  await tick();
  const gotos = () => [...document.querySelectorAll("button.goto")];
  out.gotoIds = gotos().map(b => b.id);
  const second = gotos()[1];
  second.focus();
  paint(last);
  out.headlineFocus = document.activeElement === document.getElementById(second.id) && second.id !== gotos()[0].id;
  report(out);
}, 1500);
"##;
    let Some(r) = chrome_probe(&v, probe, 1280, 800) else {
        return;
    };
    assert_eq!(r["timeAsc"], json!(["twelve minutes", "two hours"]), "{r}");
    assert_eq!(r["timeAria"], "ascending", "{r}");
    assert_eq!(r["third"], "none", "{r}");
    assert_eq!(r["enterChanged"], true, "{r}");
    assert_eq!(r["enterSort"], "ascending", "{r}");
    assert_eq!(
        r["enterOrder"],
        json!(["twelve minutes", "two hours"]),
        "{r}"
    );
    assert_eq!(r["spaceChanged"], true, "{r}");
    assert_eq!(r["spaceSort"], "descending", "{r}");
    assert_eq!(
        r["spaceOrder"],
        json!(["two hours", "twelve minutes"]),
        "{r}"
    );
    assert_eq!(r["selectFocus"], true, "{r}");
    assert!(r["down"].as_str().unwrap().starts_with("Down."), "{r}");
    assert_eq!(r["same"], true, "{r}");
    assert_eq!(r["armed"], true, "{r}");
    assert_eq!(r["cleared"], true, "{r}");
    assert_eq!(
        r["pausedPaints"], 1,
        "the queued refresh ran while paused: {r}"
    );
    assert_eq!(r["timerAfter"], true, "{r}");
    let ids = r["gotoIds"].as_array().expect("goto ids");
    assert!(ids.len() >= 2, "{r}");
    assert_ne!(ids[0], ids[1], "{r}");
    assert!(
        ids.iter()
            .all(|id| id.as_str().is_some_and(|s| s.starts_with("goto-"))),
        "{r}"
    );
    assert_eq!(r["headlineFocus"], true, "{r}");
    assert_real_ime_composition_and_reentry(&v);
}

struct ChromeChildGuard(std::process::Child);

impl Drop for ChromeChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct CdpSession {
    stream: std::net::TcpStream,
    next_id: u64,
    child: ChromeChildGuard,
    _dir: tempfile::TempDir,
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        // Ask Chrome to exit cleanly so its helper processes shut down before
        // ChromeChildGuard falls back to kill + wait.
        self.next_id += 1;
        let req = json!({"id": self.next_id, "method": "Browser.close", "params": {}});
        let _ = self.try_send_frame(0x1, req.to_string().as_bytes());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if matches!(self.child.0.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

impl CdpSession {
    fn open(v: &Value) -> Option<Self> {
        use std::io::{Read, Write};
        use std::time::{Duration, Instant};

        let Some(chrome) = chrome() else {
            assert!(
                std::env::var_os("CI").is_none(),
                "CI has no Chrome or Chromium (set CHROME to its path)"
            );
            eprintln!("no Chrome or Chromium: skipping");
            return None;
        };
        let page = PAGE.replacen(
            "const r = await fetch(\"hub.json?\" + rangeQuery(range), {cache: \"no-store\", signal: c ? c.signal : undefined});",
            &format!("const r = {{ok: true, json: async () => ({v})}};"),
            1,
        );
        assert_ne!(page, PAGE, "the fetch line moved; update this test");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.html");
        let profile = dir.path().join("profile");
        let err_path = dir.path().join("chrome.err");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(&file, page).unwrap();
        let err_file = std::fs::File::create(&err_path).unwrap();

        let mut cmd = std::process::Command::new(chrome);
        cmd.arg("--headless=new")
            .arg("--no-sandbox")
            .arg("--disable-gpu")
            .arg("--hide-scrollbars")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--window-size=1280,800")
            .arg(format!("file://{}", file.display()))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(err_file));
        let mut child = ChromeChildGuard(
            cmd.spawn()
                .unwrap_or_else(|e| panic!("Chrome is installed but did not start: {e:#}")),
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        let port = loop {
            if let Ok(raw) = std::fs::read_to_string(profile.join("DevToolsActivePort")) {
                if let Some(port) = raw
                    .lines()
                    .next()
                    .and_then(|l| l.trim().parse::<u16>().ok())
                {
                    break port;
                }
            }
            if let Ok(err) = std::fs::read_to_string(&err_path) {
                if let Some(after) = err.split("DevTools listening on ws://127.0.0.1:").nth(1) {
                    if let Some(port) = after.split('/').next().and_then(|p| p.parse::<u16>().ok())
                    {
                        break port;
                    }
                }
            }
            if let Ok(Some(status)) = child.0.try_wait() {
                let err = std::fs::read_to_string(&err_path).unwrap_or_default();
                panic!("Chrome exited early ({status}) before opening DevTools:\n{err}");
            }
            assert!(
                Instant::now() < deadline,
                "Chrome did not open a DevTools port in time:\n{}",
                std::fs::read_to_string(&err_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        };

        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();
        let list_url = format!("http://127.0.0.1:{port}/json/list");
        let ws_path = loop {
            if let Ok(resp) = agent.get(&list_url).call() {
                if let Ok(targets) = resp.into_json::<Vec<Value>>() {
                    let found = targets.iter().find(|t| {
                        t["type"] == "page"
                            && t["url"].as_str().is_some_and(|u| u.starts_with("file://"))
                            && t["webSocketDebuggerUrl"].as_str().is_some()
                    });
                    if let Some(ws) = found.and_then(|t| t["webSocketDebuggerUrl"].as_str()) {
                        if let Some(idx) = ws.find("/devtools/") {
                            break ws[idx..].to_string();
                        }
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "Chrome DevTools target did not appear at {list_url}:\n{}",
                std::fs::read_to_string(&err_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(25));
        };

        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let req = format!(
            "GET {ws_path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
            assert!(head.len() < 16_384, "CDP WebSocket upgrade header too long");
        }
        let head_text = String::from_utf8_lossy(&head);
        assert!(
            head_text.starts_with("HTTP/1.1 101"),
            "CDP WebSocket upgrade failed: {head_text}"
        );

        Some(Self {
            stream,
            next_id: 0,
            child,
            _dir: dir,
        })
    }

    fn try_send_frame(&mut self, opcode: u8, payload: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        let mask = [0x13u8, 0x37, 0x42, 0x99];
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | len as u8);
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame)?;
        self.stream.flush()
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        self.try_send_frame(opcode, payload).unwrap();
    }

    fn recv_text(&mut self) -> String {
        use std::io::Read;
        let mut msg = Vec::new();
        loop {
            let mut hdr = [0u8; 2];
            self.stream.read_exact(&mut hdr).unwrap();
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let mut len = (hdr[1] & 0x7f) as u64;
            if len == 126 {
                let mut b = [0u8; 2];
                self.stream.read_exact(&mut b).unwrap();
                len = u16::from_be_bytes(b) as u64;
            } else if len == 127 {
                let mut b = [0u8; 8];
                self.stream.read_exact(&mut b).unwrap();
                len = u64::from_be_bytes(b);
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m).unwrap();
                Some(m)
            } else {
                None
            };
            let mut buf = vec![0u8; usize::try_from(len).unwrap()];
            self.stream.read_exact(&mut buf).unwrap();
            if let Some(m) = mask {
                for (i, b) in buf.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }
            match opcode {
                0x9 => self.send_frame(0xA, &buf), // ping -> pong
                0xA => {}                          // pong
                0x8 => panic!("CDP WebSocket closed unexpectedly"),
                0x1 | 0x0 => {
                    msg.extend_from_slice(&buf);
                    if fin {
                        return String::from_utf8(msg).unwrap();
                    }
                }
                other => panic!("unexpected CDP WebSocket opcode {other}"),
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let req = json!({"id": id, "method": method, "params": params});
        self.send_frame(0x1, req.to_string().as_bytes());
        loop {
            let raw = self.recv_text();
            let val: Value = serde_json::from_str(&raw).unwrap();
            if val.get("id").and_then(Value::as_u64) == Some(id) {
                assert!(
                    val.get("error").is_none(),
                    "CDP {method} failed: {}",
                    val["error"]
                );
                return val["result"].clone();
            }
        }
    }

    fn eval(&mut self, expr: &str) -> Value {
        let res = self.call(
            "Runtime.evaluate",
            json!({
                "expression": expr,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        );
        assert!(
            res.get("exceptionDetails").is_none(),
            "JS exception in CDP eval:\n{expr}\n{res}"
        );
        res["result"]["value"].clone()
    }
}

/// Real browser IME composition via CDP (`Input.imeSetComposition` then
/// `Input.insertText`): a redraw while composing must leave `composing` true,
/// leave the row count unchanged, keep the live `#q` node and unfinished text,
/// and filter only once composition ends. Also checks the `setHtml` re-entry
/// guard when a synchronous DOM event triggers a nested `setHtml`.
fn assert_real_ime_composition_and_reentry(v: &Value) {
    use std::time::{Duration, Instant};

    let Some(mut cdp) = CdpSession::open(v) else {
        return;
    };
    cdp.call("Page.bringToFront", json!({}));

    let ready_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if cdp
            .eval("Boolean(document.getElementById('q') && document.querySelectorAll('#tasks tbody tr').length > 0)")
            .as_bool()
            == Some(true)
        {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "hub page did not finish initial paint in CDP session"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let init = cdp.eval(
        r##"(() => {
  window.__ime = { starts: 0, ends: 0 };
  const t = document.getElementById("tasks");
  t.addEventListener("compositionstart", () => window.__ime.starts++);
  t.addEventListener("compositionend", () => window.__ime.ends++);
  window.__q0 = document.getElementById("q");
  window.__q0.focus();
  return {
    rows: document.querySelectorAll("#tasks tbody tr").length,
    focused: document.activeElement === window.__q0,
    composing,
  };
})()"##,
    );
    let before_rows = init["rows"].as_u64().unwrap();
    assert!(before_rows >= 2, "expected rows before composition: {init}");
    assert_eq!(init["focused"], true, "{init}");
    assert_eq!(init["composing"], false, "{init}");

    // Start a real browser IME composition via CDP.
    cdp.call(
        "Input.imeSetComposition",
        json!({"text": "comp\u{4e2d}", "selectionStart": 5, "selectionEnd": 5}),
    );
    let mid = cdp.eval(
        r##"(() => {
  const q = document.getElementById("q");
  return {
    composing,
    starts: window.__ime.starts,
    ends: window.__ime.ends,
    sameNode: q === window.__q0,
    focused: document.activeElement === q,
    value: q ? q.value : null,
    rows: document.querySelectorAll("#tasks tbody tr").length,
  };
})()"##,
    );
    assert_eq!(mid["composing"], true, "IME did not start: {mid}");
    assert_eq!(mid["starts"], 1, "{mid}");
    assert_eq!(mid["ends"], 0, "{mid}");
    assert_eq!(mid["sameNode"], true, "{mid}");
    assert_eq!(mid["focused"], true, "{mid}");
    assert_eq!(mid["value"], "comp\u{4e2d}", "{mid}");
    assert_eq!(
        mid["rows"], before_rows,
        "list filtered mid-composition: {mid}"
    );

    // Force a refresh redraw while the real IME composition is active.
    let after_paint = cdp.eval(
        r##"(() => {
  const next = Object.assign({}, lastData, {now: "2026-12-03 10:55 UTC"});
  document.getElementById("tasks")._html = "";
  paint(next);
  const q = document.getElementById("q");
  return {
    composing,
    starts: window.__ime.starts,
    ends: window.__ime.ends,
    sameNode: q === window.__q0,
    focused: document.activeElement === q,
    value: q ? q.value : null,
    rows: document.querySelectorAll("#tasks tbody tr").length,
    when: document.getElementById("when").textContent,
  };
})()"##,
    );
    assert_eq!(
        after_paint["composing"], true,
        "refresh ended IME composition: {after_paint}"
    );
    assert_eq!(after_paint["starts"], 1, "{after_paint}");
    assert_eq!(after_paint["ends"], 0, "{after_paint}");
    assert_eq!(
        after_paint["sameNode"], true,
        "#q was replaced during composition: {after_paint}"
    );
    assert_eq!(after_paint["focused"], true, "{after_paint}");
    assert_eq!(after_paint["value"], "comp\u{4e2d}", "{after_paint}");
    assert_eq!(
        after_paint["rows"], before_rows,
        "row count changed during composition: {after_paint}"
    );
    assert_eq!(
        after_paint["when"], "Updated 2026-12-03 10:55 UTC",
        "other sections did not refresh: {after_paint}"
    );

    // Update the still-live composition preedit; if the browser had ended the
    // session during paint, starts would increment to 2.
    cdp.call(
        "Input.imeSetComposition",
        json!({"text": "zzzz\u{4e2d}", "selectionStart": 5, "selectionEnd": 5}),
    );
    let updated = cdp.eval(
        r##"(() => ({
  composing,
  starts: window.__ime.starts,
  ends: window.__ime.ends,
  value: document.getElementById("q").value,
  rows: document.querySelectorAll("#tasks tbody tr").length,
}))()"##,
    );
    assert_eq!(updated["composing"], true, "{updated}");
    assert_eq!(updated["starts"], 1, "{updated}");
    assert_eq!(updated["ends"], 0, "{updated}");
    assert_eq!(updated["value"], "zzzz\u{4e2d}", "{updated}");
    assert_eq!(updated["rows"], before_rows, "{updated}");

    // Commit the composition via CDP Input.insertText: compositionend clears
    // composing and defers the redraw to the next tick, keeping focus on #q.
    cdp.call("Input.insertText", json!({"text": "zzzz\u{4e2d}"}));
    let committed = cdp.eval(
        r##"(async () => {
  await new Promise(r => setTimeout(r, 20));
  const q = document.getElementById("q");
  return {
    composing,
    starts: window.__ime.starts,
    ends: window.__ime.ends,
    value: q ? q.value : null,
    focused: document.activeElement === q,
    rows: document.querySelectorAll("#tasks tbody tr").length,
  };
})()"##,
    );
    assert_eq!(committed["composing"], false, "{committed}");
    assert_eq!(committed["starts"], 1, "{committed}");
    assert_eq!(committed["ends"], 1, "{committed}");
    assert_eq!(committed["value"], "zzzz\u{4e2d}", "{committed}");
    assert_eq!(committed["focused"], true, "{committed}");
    assert_eq!(
        committed["rows"], 0,
        "rows were not filtered after composition ended: {committed}"
    );

    // Ending a composition by Tabbing to the next filter control commits the
    // query and leaves focus on that filter rather than forcing it back to #q.
    cdp.eval(
        r##"(() => {
  work.q = "";
  paintWork();
  document.getElementById("q").focus();
})()"##,
    );
    cdp.call(
        "Input.imeSetComposition",
        json!({"text": "two", "selectionStart": 3, "selectionEnd": 3}),
    );
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({"type": "rawKeyDown", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}),
    );
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({"type": "keyUp", "key": "Tab", "code": "Tab", "windowsVirtualKeyCode": 9}),
    );
    let after_tab = cdp.eval(
        r##"(async () => {
  await new Promise(r => setTimeout(r, 30));
  const q = document.getElementById("q");
  const a = document.activeElement;
  return {
    composing,
    workQ: work.q,
    qValue: q ? q.value : null,
    activeFilter: a && a.dataset ? a.dataset.filter : null,
    rows: document.querySelectorAll("#tasks tbody tr").length,
  };
})()"##,
    );
    assert_eq!(after_tab["composing"], false, "{after_tab}");
    assert_eq!(after_tab["workQ"], "two", "{after_tab}");
    assert_eq!(after_tab["qValue"], "two", "{after_tab}");
    assert_eq!(
        after_tab["activeFilter"], "machine",
        "Tabbing out of composition did not keep focus on the machine filter: {after_tab}"
    );
    assert_eq!(
        after_tab["rows"], 1,
        "committed query did not filter after Tab: {after_tab}"
    );

    // Ending a composition by clicking another Work tab activates that tab,
    // commits the query, and keeps focus on the tab button.
    let btn_pos = cdp.eval(
        r##"(() => {
  work.q = "";
  paintWork();
  const q = document.getElementById("q");
  q.focus();
  const b = document.getElementById("tab-failed");
  b.scrollIntoView({block: "center"});
  const r = b.getBoundingClientRect();
  return {x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2)};
})()"##,
    );
    cdp.call(
        "Input.imeSetComposition",
        json!({"text": "app", "selectionStart": 3, "selectionEnd": 3}),
    );
    let bx = btn_pos["x"].as_i64().unwrap();
    let by = btn_pos["y"].as_i64().unwrap();
    cdp.call(
        "Input.dispatchMouseEvent",
        json!({"type": "mousePressed", "x": bx, "y": by, "button": "left", "clickCount": 1}),
    );
    // A real click holds the button for tens of milliseconds, so timers queued
    // by compositionend run before the release. Hold it here too, so the test
    // does not depend on how fast the release arrives.
    cdp.eval("new Promise(r => setTimeout(r, 50))");
    cdp.call(
        "Input.dispatchMouseEvent",
        json!({"type": "mouseReleased", "x": bx, "y": by, "button": "left", "clickCount": 1}),
    );
    let after_click = cdp.eval(
        r##"(async () => {
  await new Promise(r => setTimeout(r, 30));
  const q = document.getElementById("q");
  const a = document.activeElement;
  return {
    composing,
    tab: work.tab,
    workQ: work.q,
    qValue: q ? q.value : null,
    activeId: a ? a.id : null,
    rows: document.querySelectorAll("#tasks tbody tr").length,
  };
})()"##,
    );
    assert_eq!(after_click["composing"], false, "{after_click}");
    assert_eq!(
        after_click["tab"], "failed",
        "clicking a tab during composition was dropped: {after_click}"
    );
    assert_eq!(after_click["workQ"], "app", "{after_click}");
    assert_eq!(after_click["qValue"], "app", "{after_click}");
    assert_eq!(
        after_click["activeId"], "tab-failed",
        "clicked tab lost focus after composition ended: {after_click}"
    );
    assert!(
        after_click["rows"].as_u64().unwrap_or(0) >= 1,
        "expected failed rows matching committed query: {after_click}"
    );

    // Re-entry guard: a synchronous DOM event during setHtml calling setHtml
    // again must leave the latest markup, never the outer stale markup.
    let reentry = cdp.eval(
        r##"(() => {
  const host = document.createElement("div");
  document.body.appendChild(host);
  setHtml(host, '<input id="reentry-probe">');
  const inp = host.querySelector("#reentry-probe");
  inp.focus();
  let reentered = false;
  inp.addEventListener("blur", () => {
    reentered = true;
    setHtml(host, '<p id="reentry-final">latest</p>');
  });
  setHtml(host, '<p id="reentry-stale">stale</p>');
  const html = host.innerHTML;
  const cached = host._html;
  host.remove();
  return {reentered, html, cached};
})()"##,
    );
    assert_eq!(
        reentry["reentered"], true,
        "expected synchronous blur re-entry: {reentry}"
    );
    assert_eq!(
        reentry["html"], "<p id=\"reentry-final\">latest</p>",
        "outer setHtml overwrote re-entrant markup: {reentry}"
    );
    assert_eq!(
        reentry["cached"], "<p id=\"reentry-final\">latest</p>",
        "cached _html is stale after re-entry: {reentry}"
    );
}

/// #403: the Work box keeps one height whatever the tab holds: 200 failed
/// rows scroll inside it under a sticky header row, the tabs and filters stay
/// at its top, the page never scrolls sideways, a redraw (the 10 s refresh)
/// keeps the place and another tab starts at the top. At 360 and 1280 px.
#[test]
fn the_work_box_keeps_its_height_and_scrolls_inside() {
    let tasks: Vec<Value> = (0..200)
        .map(|n| {
            let mut t = task(
                &format!("task-{n}"),
                1000 + n,
                "failed",
                &format!("2026-12-03T{:02}:{:02}:00Z", 10 - n / 60, 59 - n % 60),
            );
            t["why"] = json!(format!("tests failed: {n} of 212"));
            t
        })
        .collect();
    let v = Fix::new(
        r#"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
"#,
    )
    .snap("host-a", up(status(tasks), 4))
    .build();
    let probe = r#"
setTimeout(() => {
  document.querySelector('button[data-tab="failed"]').click();
  const box = document.getElementById("tasks");
  const list = box.querySelector(".scroll");
  const bar = box.querySelector(".bar");
  const vh = window.innerHeight;
  const height = box.getBoundingClientRect().height;
  const rows = box.querySelectorAll("tbody tr").length;
  const inside = list.scrollHeight > list.clientHeight + 50;
  list.scrollTop = 600;
  const th = box.querySelector("thead th");
  // Below 600 px the rows are label/value blocks and the header row is hidden.
  const stuck = !th || th.offsetParent === null ||
    Math.abs(th.getBoundingClientRect().top - list.getBoundingClientRect().top) < 2;
  const barTop = Math.round(bar.getBoundingClientRect().top - box.getBoundingClientRect().top);
  paintWork();
  const kept = box.querySelector(".scroll").scrollTop;
  // A search is a filter too: its matches (still more than the box holds)
  // start at the top.
  const q = document.getElementById("q");
  q.value = "tests failed";
  q.dispatchEvent(new Event("input", {bubbles: true}));
  const searched = box.querySelector(".scroll");
  const qrows = box.querySelectorAll("tbody tr").length;
  const qover = searched.scrollHeight > searched.clientHeight + 50;
  const qtop = searched.scrollTop;
  q.value = "";
  q.dispatchEvent(new Event("input", {bubbles: true}));
  document.querySelector('button[data-tab="done"]').click();
  const done = box.querySelector(".scroll, .empty");
  report({vw: measure().vw, bad: measure().bad, vh, height, rows, inside, stuck, barTop, kept,
          qrows, qover, qtop, top: done && done.scrollTop !== undefined ? done.scrollTop : 0});
}, 1500);
"#;
    for (width, height) in [(360, 800), (1280, 900)] {
        let Some(r) = chrome_probe(&v, probe, width, height) else {
            return;
        };
        let vh = r["vh"].as_f64().unwrap();
        let box_h = r["height"].as_f64().unwrap();
        let cap = if width <= 600 { 0.8 } else { 0.65 };
        assert!(r["rows"].as_u64().unwrap() >= 30, "{width}: {r}");
        assert!(
            box_h <= (vh * cap).max(420.0) + 2.0,
            "{width}: the box grew: {r}"
        );
        assert!(box_h >= 318.0, "{width}: the box is too small: {r}");
        assert_eq!(
            r["inside"], true,
            "{width}: the rows do not scroll inside: {r}"
        );
        assert_eq!(
            r["stuck"], true,
            "{width}: the header row scrolled away: {r}"
        );
        assert!(
            r["barTop"].as_i64().unwrap() <= 1,
            "{width}: the tabs moved: {r}"
        );
        assert_eq!(r["kept"], 600, "{width}: a redraw lost the place: {r}");
        assert!(r["qrows"].as_u64().unwrap() >= 30, "{width}: {r}");
        assert_eq!(r["qover"], true, "{width}: the matches fit the box: {r}");
        assert_eq!(
            r["qtop"], 0,
            "{width}: a search did not start at the top: {r}"
        );
        assert_eq!(
            r["top"], 0,
            "{width}: another tab did not start at the top: {r}"
        );
        assert_eq!(
            r["bad"],
            json!([]),
            "{width}: these stick out sideways: {r}"
        );
    }
}

/// Runs `body` under node after the page's helpers between `// BEGIN {name}`
/// and `// END {name}`; skipped where node is not installed.
fn node_check(name: &str, body: &str) {
    let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
        assert!(std::env::var_os("CI").is_none(), "CI has no node");
        eprintln!("node is not installed: skipping");
        return;
    };
    assert!(node.status.success());
    let begin = PAGE.find(&format!("// BEGIN {name}")).unwrap();
    let end = PAGE.find(&format!("// END {name}")).unwrap();
    let script = format!(
        "{}\nconst assert = require(\"assert\");\n{body}",
        &PAGE[begin..end]
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("check.js");
    std::fs::write(&file, script).unwrap();
    let out = std::process::Command::new("node")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// #403: a machine card is one compact row: what it does, one capacity line,
/// a badge only when something is off; down and troubled machines first.
#[test]
fn the_machine_helpers_make_one_compact_row() {
    node_check(
        "machine helpers",
        r#"
const up = {name: "host-a", state: "up", level: "ok", word: "Up", note: "idle",
  compute: {load_pct: 16, mem_avail_mb: 21504, load_level: "ok", mem_level: "ok"},
  slots: {text: "1 of 2 slots free", rows: [{name: "coding", used: 1, max: 2}, {name: "total", used: 1, max: 2}]},
  running: [{what: "app #401", title: "Fix it"}], running_total: 3};
assert.strictEqual(machineDoing(up), "working on app #401: Fix it and 2 more");
assert.strictEqual(machineDoing(Object.assign({}, up, {running: []})), "idle");
assert.strictEqual(machineDoing({state: "down", word: "Down", note: "not answering; last answered 1 h ago"}), "not answering; last answered 1 h ago");
// #484: the installed RAM next to the free amount; a worker that does not
// report it (no mem_total_mb) keeps the short form.
assert.strictEqual(machineCapacity(up), "load 16% · 21.0 GB available · slots 1/2");
const sized = Object.assign({}, up, {compute: Object.assign({}, up.compute, {mem_total_mb: 49152})});
assert.strictEqual(machineCapacity(sized), "load 16% · 21.0 of 48 GB available (43%) · slots 1/2");
assert.strictEqual(machineCapacity(Object.assign({}, up, {compute: Object.assign({}, up.compute, {mem_total_mb: 0})})), "load 16% · 21.0 GB available · slots 1/2");
// A down machine has no live numbers; last known slots are not "now".
assert.strictEqual(machineCapacity({slots: {last_known: true, rows: [{name: "total", used: 0, max: 3}]}}), "");
assert.deepStrictEqual(machineWarnings(up), []);
const hot = Object.assign({}, up, {version_behind: true, compute: {load_pct: 92, load_level: "fail", mem_level: "warn"}});
assert.deepStrictEqual(machineWarnings(hot).map(w => w.text), ["atr behind the hub", "heavy load", "low memory"]);
assert.deepStrictEqual(machineWarnings(Object.assign({}, up, {version_ahead: true})).map(w => w.text), ["atr newer than the hub"]);
assert.deepStrictEqual(machineWarnings({push_heartbeat: {stale: true}, state: "up"}).map(w => w.text), ["heartbeat late"]);
// A down machine says it once (its state), not again as a late heartbeat.
assert.deepStrictEqual(machineWarnings({push_heartbeat: {stale: true}, state: "down"}), []);
// Only a machine expected to answer gets it: a resting laptop or a machine
// turned off is not late.
for (const state of ["up", "busy", "draining", "paused", "attention", "limited"]) {
  assert.deepStrictEqual(machineWarnings({push_heartbeat: {stale: true}, state}).map(w => w.text), ["heartbeat late"], state);
}
for (const state of ["down", "resting", "off"]) {
  assert.deepStrictEqual(machineWarnings({push_heartbeat: {stale: true}, state}), [], state);
  assert.strictEqual(machineRank({push_heartbeat: {stale: true}, state, level: "muted"}), 2, state);
}
assert.strictEqual(machineDoing({state: "up", note: "working", running: []}), "working");
// A slow but answering machine stays up with one badge (no "down").
assert.deepStrictEqual(machineWarnings({state: "up", slow: "slow to answer: 1 of 3 checks missed"}).map(w => w.text), ["slow to answer"]);
assert.strictEqual(machineRank({state: "up", level: "ok", slow: "slow to answer: 1 of 3 checks missed"}), 1);
const down = {name: "mac", level: "fail"};
assert.deepStrictEqual(orderMachines([up, hot, down]).map(w => w === up ? "up" : w === hot ? "hot" : "down"), ["down", "hot", "up"]);
assert.strictEqual(machinesCount([]), 0);
assert.strictEqual(machinesCount(null), 0);
assert.strictEqual(machinesCount([up, {name: "hub-host", hub_only: true, state: "up", level: "ok"}]), 2);
assert.deepStrictEqual(toggled(["b"], "a"), ["a", "b"]);
assert.deepStrictEqual(toggled(["a", "b"], "a"), ["b"]);
assert.deepStrictEqual(toggled(null, "a"), ["a"]);
"#,
    );
}

/// #403: a provider row says how much quota is LEFT (the tightest window
/// fills the bar), "not reported" once when there is no figure, and the
/// reset time only while it is limited; limited and cooling sort first.
#[test]
fn the_provider_helpers_say_what_is_left() {
    node_check(
        "usage helpers",
        r#"
assert.strictEqual(windowShort("5 hours"), "5h");
assert.strictEqual(windowShort("7 days · host-b"), "7d (host-b)");
assert.strictEqual(windowShort("Gemini, 5 hours"), "Gemini, 5 hours");
const bars = [{label: "5 hours", pct: 1, resets: "resets 13:40 UTC"}, {label: "7 days", pct: 11, resets: "resets Dec 8"}];
const ready = leftSummary({state: "ready"}, bars);
assert.deepStrictEqual(ready, {pct: 89, level: "ok", text: "5h: 99% left · 7d: 89% left · resets Dec 8"});
assert.strictEqual(leftSummary({state: "ready"}, [{label: "7 days", pct: 75}]).level, "warn");
assert.strictEqual(leftSummary({state: "ready"}, [{label: "7 days", pct: 95}]).level, "fail");
assert.deepStrictEqual(leftSummary({state: "ready"}, []), {pct: null, level: "muted", text: "usage left: not reported"});
assert.strictEqual(leftSummary({state: "ready"}, [{label: "7 days", pct: 40, stale: true}]).text, "usage left: not reported (last read is old)");
const lim = leftSummary({state: "limited", resets: "resets 12:09 UTC (in 1 h 4 min)"}, bars);
assert.deepStrictEqual(lim, {pct: 0, level: "fail", text: "quota reached · resets 12:09 UTC (in 1 h 4 min)"});
assert.strictEqual(leftSummary({state: "cooling"}, []).text, "cooling down");
const ps = [{name: "claude", state: "ready"}, {name: "spark", state: "off"}, {name: "agy", state: "limited"}, {name: "grok", state: "cooling"}];
assert.deepStrictEqual(orderProviders(ps).map(p => p.name), ["grok", "agy", "claude", "spark"]);
assert.strictEqual(fmtUsd(null), "–");
assert.strictEqual(fmtUsd(22.319), "$22.32");
assert.strictEqual(fmtUsd(1991.4), "$1,991");
// "in" by the kind's rule: a codex input already holds its cache writes.
const cx = {input: 40, cached: 160, cache_write: 10, output: 5};
assert.strictEqual(readTokens(cx, "codex"), 200);
assert.strictEqual(cacheHit(cx, "codex"), 80);
assert.strictEqual(readTokens(cx, "claude"), 210);
assert.strictEqual(cellTokens(cx, "codex"), 205);
const mixed = {days: ["d"], providers: [
  {name: "codex", kind: "codex", by_day: [cx]},
  {name: "claude", kind: "claude", by_day: [{input: 100, cached: 800, cache_write: 20, output: 5}]},
]};
assert.strictEqual(historyTotals(mixed, 1).read, 1120);
// Stuck rows come first in a Work tab.
"#,
    );
    node_check(
        "work helpers",
        r#"
const t = {waiting: {total: 3, rows: [{machine: "a"}, {machine: "b", stuck: "x"}, {machine: "c"}]}};
assert.deepStrictEqual(workRows(t, {tab: "waiting", days: 7, machine: "", provider: "", repo: ""}).map(r => r.machine), ["b", "a", "c"]);
"#,
    );
}

/// #403: one row per provider across the machines: the worst state that is
/// not off (and where, when only some machines have it), running n/max, the
/// models, its place in each class list, the reset time only while limited;
/// limited and cooling first.
#[test]
fn the_provider_summary_puts_limited_first_with_its_reset() {
    let provs = |cooling: bool, skip: bool| {
        json!([
            {"name": "claude", "kind": "claude", "enabled": true, "inflight": 1, "max_parallel": 2, "model": "opus"},
            {"name": "agy", "kind": "agy", "enabled": true, "inflight": 0, "max_parallel": 1, "model": "gemini-pro",
             "cooling": cooling, "skip_new": skip},
            {"name": "spark", "kind": "opencode", "enabled": false, "inflight": 0, "max_parallel": 1, "model": ""},
        ])
    };
    let mut a = status(vec![]);
    a["providers"] = provs(false, true);
    a["plan_usage"] = json!([plan("agy", "gemini_5h", 100.0, "2026-12-03T12:09:00Z")]);
    let mut b = status(vec![]);
    b["providers"] = provs(false, false);
    let v = Fix::new(
        r#"
[[provider]]
name = "agy"
kind = "agy"
cli = "/bin/true"
[labels."atr:code"]
providers = ["claude", "agy"]
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
[[worker]]
name = "host-b"
status_url = "http://127.0.0.1:4/status"
"#,
    )
    .snap("host-a", up(a, 2))
    .snap("host-b", up(b, 2))
    .build();
    let p = v["usage"]["providers"].as_array().unwrap();
    let names: Vec<&str> = p.iter().map(|x| x["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["agy", "claude", "spark"], "{p:?}");
    let agy = &p[0];
    assert_eq!(agy["state"], "limited");
    assert_eq!(agy["word"], "Limited");
    assert_eq!(agy["where"], json!(["host-a"]));
    assert_eq!(agy["models"], json!(["gemini-pro"]));
    assert_eq!(agy["classes"], json!(["atr:code 2nd"]));
    let resets = agy["resets"].as_str().unwrap();
    assert!(resets.starts_with("resets 12:09 UTC ("), "{agy}");
    assert!(resets.ends_with("(in 1 h 4 min)"), "{agy}");
    let claude = &p[1];
    assert_eq!(claude["state"], "ready");
    assert!(claude["where"].is_null() && claude["resets"].is_null());
    assert_eq!(
        (claude["inflight"].as_u64(), claude["max"].as_u64()),
        (Some(2), Some(4))
    );
    assert_eq!(claude["classes"], json!(["atr:code 1st"]));
    assert_eq!(p[2]["state"], "off");
    assert_eq!(p[2]["level"], "muted");
}

/// #527: a machine with no model set reports `-`; that is not a model, so
/// the provider's models list only the real ones, and the page drops a `-`
/// that a hub older than #527 still sends.
#[test]
fn a_dash_model_is_not_listed_as_a_model() {
    let mut a = status(vec![]);
    a["providers"] = json!([
        {"name": "grok", "kind": "grok", "enabled": true, "inflight": 0, "max_parallel": 1, "model": "grok-test-1"},
    ]);
    let mut b = status(vec![]);
    b["providers"] = json!([
        {"name": "grok", "kind": "grok", "enabled": true, "inflight": 0, "max_parallel": 1, "model": "-"},
    ]);
    let v = Fix::new(
        r#"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
[[worker]]
name = "host-b"
status_url = "http://127.0.0.1:4/status"
"#,
    )
    .snap("host-a", up(a, 2))
    .snap("host-b", up(b, 2))
    .build();
    let grok = &v["usage"]["providers"][0];
    assert_eq!(grok["name"], "grok");
    assert_eq!(grok["models"], json!(["grok-test-1"]), "{grok}");
    assert_eq!(grok["machines"][1]["model"], "", "{grok}");
    node_check(
        "usage helpers",
        r#"
assert.strictEqual(modelLine(["grok-test-1", "-"]), "grok-test-1");
assert.strictEqual(modelLine(["-"]), "");
assert.strictEqual(modelLine(["", "a", "b"]), "a, b");
assert.strictEqual(modelLine(undefined), "");
"#,
    );
}

#[test]
fn class_places_read_as_ordinals() {
    let got: Vec<String> = [1, 2, 3, 4, 11, 12, 13, 21, 22, 23, 101, 111, 112]
        .into_iter()
        .map(ordinal)
        .collect();
    assert_eq!(
        got,
        [
            "1st", "2nd", "3rd", "4th", "11th", "12th", "13th", "21st", "22nd", "23rd", "101st",
            "111th", "112th"
        ]
    );
}

/// #424: a needs_attention task whose repo has an owner is "sent back to"
/// that owner: no stuck row, no "needed a look" line, a neutral headline.
#[test]
fn needs_attention_sent_back_to_the_repo_owner_is_counted_per_owner() {
    let row = |key: &str, issue: i64, why: &str| {
        let mut t = task(key, issue, "needs_attention", "2026-12-03T10:00:00Z");
        t["repo"] = json!("example-app");
        t["why"] = json!(why);
        // The worker's notify went out for it (#424).
        t["attention_class"] = json!(crate::notify::needs_attention_class(why));
        t
    };
    let f = Fix::new(
        r#"
[[repo]]
name = "example-app"
path = "/tmp"
github = "example/app-repo"
owner = "app-bot"
"#,
    )
    .snap(
        "mhost",
        up(
            status(vec![
                row(
                    "example-app-1",
                    1,
                    "passed with nothing delivered: 1 unpushed commit",
                ),
                row("example-app-2", 2, "NO-OP example-app-2: no file changes"),
            ]),
            2,
        ),
    )
    .snap("m1", up(status(vec![]), 2));
    let v = f.build();
    assert_eq!(v["overall"]["level"], "ok", "{}", v["overall"]);
    assert_eq!(v["overall"]["sent_back"], "sent back to app-bot (2)");
    let summary = v["overall"]["summary"].as_str().unwrap();
    assert!(summary.ends_with("· sent back to app-bot (2)"), "{summary}");
    assert!(summary.contains("0 stuck"), "{summary}");
    let failed = v["tasks"]["failed_7d"]["rows"].as_array().unwrap();
    let r = failed
        .iter()
        .find(|r| r["what"] == "example-app #2")
        .unwrap();
    assert_eq!(
        r["reason"], "sent back to app-bot: NO-OP example-app-2: no file changes",
        "{r}"
    );
    assert!(r.get("stuck").is_none(), "{r}");
}

/// #424: the hub's `[notify] human_classes` read the worker's
/// `attention_class`: such a row stays a stuck "needs a look". A repo the hub
/// has no owner for uses the worker's `sent_back_to`.
#[test]
fn a_human_class_stays_stuck_and_a_worker_owner_is_used_when_the_hub_has_none() {
    let row = |key: &str, issue: i64, repo: &str, extra: Value| {
        let mut t = task(key, issue, "needs_attention", "2026-12-03T10:00:00Z");
        t["repo"] = json!(repo);
        t["why"] = json!("agent output");
        for (k, x) in extra.as_object().unwrap() {
            t[k.as_str()] = x.clone();
        }
        t
    };
    let f = Fix::new(
        r#"
[notify]
human_classes = ["tests_modified"]
[[repo]]
name = "example-app"
path = "/tmp"
github = "example/app-repo"
owner = "app-bot"
"#,
    )
    .snap(
        "mhost",
        up(
            status(vec![
                row(
                    "example-app-1",
                    1,
                    "example-app",
                    json!({"attention_class": "tests_modified", "sent_back_to": "app-bot"}),
                ),
                row(
                    "other-2",
                    2,
                    "other",
                    json!({"attention_class": "no_op", "sent_back_to": "other-bot"}),
                ),
                // A shadow task is never sent anywhere: it stays stuck.
                row(
                    "example-app-3",
                    3,
                    "example-app",
                    json!({"attention_class": "no_op", "shadow": true}),
                ),
            ]),
            2,
        ),
    )
    .snap("m1", up(status(vec![]), 2));
    let v = f.build();
    assert_eq!(v["overall"]["sent_back"], "sent back to other-bot (1)");
    let failed = v["tasks"]["failed_7d"]["rows"].as_array().unwrap();
    let human = failed
        .iter()
        .find(|r| r["what"] == "example-app #1")
        .unwrap();
    assert!(
        human["reason"]
            .as_str()
            .unwrap()
            .starts_with("needs a look"),
        "{human}"
    );
    assert!(human.get("stuck").is_some(), "{human}");
    let shadow = failed
        .iter()
        .find(|r| r["what"] == "example-app #3")
        .unwrap();
    assert!(
        shadow["reason"]
            .as_str()
            .unwrap()
            .starts_with("needs a look"),
        "{shadow}"
    );
    assert!(shadow.get("stuck").is_some(), "{shadow}");
}

/// #418: `/hub.json` says which release every host runs against the hub's,
/// by the shared rule (`crate::versions`); a machine turned off is left out.
#[test]
fn hub_json_summarises_every_host_release() {
    let mut f = Fix::new(
        r#"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
[[worker]]
name = "host-b"
status_url = "http://127.0.0.1:4/status"
"#,
    );
    f.hub_version = "0.1.82".into();
    let mut a = status(vec![]);
    a["version"] = json!("0.1.82 (abc1234)");
    let mut b = status(vec![]);
    b["version"] = json!("0.1.81");
    let v = f.snap("host-a", up(a, 2)).snap("host-b", up(b, 2)).build();
    let vs = &v["versions"];
    assert_eq!(vs["hub"], "0.1.82");
    // The two fixture machines that never answered are unknown, not behind.
    assert_eq!(vs["text"], "1 host not on 0.1.82 · 2 unknown", "{vs}");
    assert_eq!(vs["off"][0]["name"], "host-b");
    assert_eq!(vs["off"][0]["label"], "atr 0.1.81 (behind the hub)");
    assert_eq!(card(&v, "host-a")["version"], "0.1.82 (abc1234)");
    assert_eq!(card(&v, "host-b")["version_behind"], true);
    assert_eq!(
        card(&v, "host-b")["version_label"],
        "atr 0.1.81 (behind the hub)"
    );
    assert_eq!(card(&v, "host-a")["version_label"], "atr 0.1.82");
}

/// #418: the page's version line and the expanded card's atr line.
#[test]
fn the_version_helpers_say_the_release_once() {
    node_check(
        "version helpers",
        r#"
const esc = s => String(s);
const mark = l => "[" + l + "]";
const details = (id, label, inner) => inner ? "<details>" + label + inner + "</details>" : "";
assert.strictEqual(versionsLine(null), "");
assert.ok(versionsLine({text: "all hosts on 0.1.82", all_on: true}).includes("[ok]<span>all hosts on 0.1.82</span>"));
// A div, not a p: a details block inside a p would close the p early.
assert.ok(versionsLine({text: "x", all_on: true}).startsWith('<div class="vers">'));
const off = versionsLine({text: "1 host not on 0.1.82", all_on: false,
  off: [{name: "host-b", label: "atr 0.1.81 (behind the hub)"}], unknown: []});
assert.ok(off.includes("[warn]"));
assert.ok(off.includes("<li>host-b atr 0.1.81 (behind the hub)</li>"));
assert.strictEqual(shortVersion("0.1.82 (abc1234)"), "0.1.82");
assert.strictEqual(versionText({version: "0.1.81", version_label: "atr 0.1.81 (behind the hub)"}), "0.1.81 (behind the hub)");
assert.strictEqual(versionText({version: "dev", version_label: "atr dev (not the hub's 0.1.82)"}), "dev (not the hub's 0.1.82)");
assert.strictEqual(versionText({version: "0.1.83", version_ahead: true}), "0.1.83 (ahead of the hub)");
assert.strictEqual(versionText({version: "0.1.82 (abc)"}), "0.1.82");
assert.strictEqual(versionText({}), "version unknown");
"#,
    );
}

/// A healthy worker whose `/status` is slow: a missed read or two keeps its
/// last good read and an "up" card with a slow hint; the third miss in a row
/// makes it down (#448).
#[test]
fn a_slow_worker_stays_up_until_several_reads_in_a_row_are_missed() {
    let c = Cache::default();
    let t0 = now() - jiff::SignedDuration::from_secs(20);
    c.note("m1", Ok(&status(vec![])), t0);
    c.note("mhost", Ok(&status(vec![])), now());
    let cfg = cfg("");
    let down_after = down_after(&cfg);
    let view = |c: &Cache| {
        let mut snaps = c.snapshot();
        settle(&mut snaps, now(), down_after);
        let mut f = Fix::new("");
        f.snaps = snaps;
        f.build()
    };

    for missed in 1..DOWN_AFTER_MISSES {
        c.note("m1", Err("GET http://127.0.0.1:2/status: timed out"), now());
        let v = view(&c);
        let m1 = card(&v, "m1");
        assert_eq!(m1["word"], "Up", "{missed}: {m1}");
        assert_eq!(
            m1["slow"],
            format!("slow to answer: {missed} of 3 checks missed; last answered 20 s ago")
        );
        assert!(m1["error"].is_null());
        // Its last good numbers are still shown.
        assert_eq!(m1["slots"]["text"], "3 of 3 slots free");
        assert!(
            v["overall"]["problems"].as_array().unwrap().is_empty(),
            "{}",
            v["overall"]
        );
    }

    c.note("m1", Err("GET http://127.0.0.1:2/status: timed out"), now());
    let v = view(&c);
    let m1 = card(&v, "m1");
    assert_eq!(m1["word"], "Down");
    assert_eq!(
        m1["note"],
        "not answering; last answered 20 s ago, 3 checks in a row missed"
    );
    assert!(m1["slow"].is_null());
    assert_eq!(
        v["overall"]["problems"][0]["text"],
        "m1 is not answering (last answered 20 s ago, 3 checks in a row missed)"
    );

    // One answer brings it straight back.
    c.note("m1", Ok(&status(vec![])), now());
    let v = view(&c);
    assert_eq!(card(&v, "m1")["word"], "Up");
    assert!(card(&v, "m1")["slow"].is_null());
}

#[test]
fn settle_drops_a_kept_read_only_when_the_worker_counts_as_down() {
    let mut cfg = cfg("");
    cfg.hub.status_poll_interval = Duration::from_secs(60);
    let after = down_after(&cfg);
    assert_eq!(after, Duration::from_secs(180));
    // The page's own refresh sets the floor when the hub polls more often.
    cfg.hub.status_poll_interval = Duration::from_secs(1);
    assert_eq!(down_after(&cfg), REFRESH * 3);
    let kept = |misses: u32, ok_ago: i64, reading: bool| {
        let mut snaps = HashMap::from([(
            "m1".to_string(),
            Snap {
                misses,
                reading_since: reading.then(now),
                ..up(json!({"version": "1"}), ok_ago)
            },
        )]);
        settle(&mut snaps, now(), after);
        snaps["m1"].status.is_some()
    };
    // No miss: kept, however old (nothing says it is gone).
    assert!(kept(0, 3600, false));
    // A miss with a recent last answer: kept (slow, not down).
    assert!(kept(1, 30, false));
    assert!(kept(2, 179, false));
    // A miss and a last answer older than a few polls: down.
    assert!(!kept(1, 180, false));
    // ... unless a read of it is still running.
    assert!(kept(1, 600, true));
    // Several misses in a row: down, whatever the age.
    assert!(!kept(3, 5, false));
    assert!(!kept(3, 5, true));
}

#[test]
fn a_slow_answer_or_a_long_read_is_a_hint_not_down() {
    let slow = |s: Snap| {
        let v = Fix::new("")
            .snap("mhost", up(status(vec![]), 1))
            .snap("m1", s)
            .build();
        let m1 = card(&v, "m1").clone();
        (m1["word"].as_str().unwrap().to_string(), m1["slow"].clone())
    };
    // Answered, but it took longer than the page waits.
    let (word, hint) = slow(Snap {
        took: Some(Duration::from_millis(6_600)),
        ..up(status(vec![]), 3)
    });
    assert_eq!(word, "Up");
    assert_eq!(hint, "slow to answer: the last read took 6.6 s");
    // A quick answer: no hint.
    let (_, hint) = slow(Snap {
        took: Some(Duration::from_millis(1_200)),
        ..up(status(vec![]), 3)
    });
    assert!(hint.is_null());
    // A read has been running longer than the page waits.
    let (word, hint) = slow(Snap {
        reading_since: Some(now() - jiff::SignedDuration::from_secs(7)),
        ..up(status(vec![]), 15)
    });
    assert_eq!(word, "Up");
    assert_eq!(hint, "slow to answer: a read has been running for 7 s");

    // The very first read is still running: checking, not down.
    let v = Fix::new("")
        .snap("mhost", up(status(vec![]), 1))
        .snap(
            "m1",
            Snap {
                reading_since: Some(now()),
                ..Snap::default()
            },
        )
        .build();
    let m1 = card(&v, "m1");
    assert_eq!(m1["word"], "Checking");
    assert_eq!(m1["level"], "muted");
    assert!(v["overall"]["problems"].as_array().unwrap().is_empty());
    // Not counted as up until it answers.
    assert!(
        v["overall"]["summary"]
            .as_str()
            .unwrap_or_default()
            .starts_with("1 of 2 machines up"),
        "{}",
        v["overall"]
    );

    // Every machine still on its first read: not "Down" either.
    let checking = || Snap {
        reading_since: Some(now()),
        ..Snap::default()
    };
    let v = Fix::new("")
        .snap("mhost", checking())
        .snap("m1", checking())
        .build();
    assert_ne!(v["overall"]["headline"], "Down", "{}", v["overall"]);
    assert_ne!(v["overall"]["level"], "down", "{}", v["overall"]);
    assert!(
        v["overall"]["summary"]
            .as_str()
            .unwrap_or_default()
            .starts_with("0 of 2 machines up"),
        "{}",
        v["overall"]
    );
    assert!(v["overall"]["problems"].as_array().unwrap().is_empty());
}

#[test]
fn begin_lets_one_read_of_a_worker_run_at_a_time() {
    let c = Cache::default();
    assert!(c.begin("m1", now()));
    assert!(!c.begin("m1", now() + jiff::SignedDuration::from_secs(3)));
    // A read that never ended does not block reads for ever.
    assert!(c.begin("m1", now() + jiff::SignedDuration::from_secs(60)));
    let newer = now() + jiff::SignedDuration::from_secs(60);
    // A hub poll that ends meanwhile leaves the page's read marked.
    c.note("m1", Ok(&json!({"version": "1"})), now());
    assert_eq!(c.snapshot()["m1"].reading_since, Some(newer));
    // The old read that outlived its window does not clear the newer mark.
    c.end("m1", now());
    assert_eq!(c.snapshot()["m1"].reading_since, Some(newer));
    c.end("m1", newer);
    assert!(c.snapshot()["m1"].reading_since.is_none());
    assert!(c.begin("m1", now()));
    assert!(c.begin("m2", now()));
}

/// A task that ended needs_attention is a problem only while it is not
/// handled: no owner has it and its pull request (or issue) is still open.
/// One GitHub has merged or closed since stays in the Failed list, with no
/// stuck badge, no "needed a look" line and no sent-back count. A cancelled
/// task is not counted either.
#[test]
fn needs_attention_of_a_merged_or_closed_item_does_not_raise_the_headline() {
    let row = |key: &str, issue: i64, extra: Value| {
        let mut t = task(key, issue, "needs_attention", "2026-12-03T10:00:00Z");
        t["repo"] = json!("example-app");
        t["why"] = json!("passed with nothing delivered: 1 unpushed commit");
        t["issue_url"] = json!(format!(
            "https://github.com/example/app-repo/issues/{issue}"
        ));
        for (k, x) in extra.as_object().unwrap() {
            t[k.as_str()] = x.clone();
        }
        t
    };
    let routed = json!({"attention_class": "nothing_delivered"});
    let f = Fix::new(
        r#"
[[repo]]
name = "example-app"
path = "/tmp"
github = "example/app-repo"
owner = "app-bot"
[[worker]]
name = "host-a"
status_url = "http://127.0.0.1:3/status"
"#,
    )
    .snap(
        "host-a",
        up(
            status(vec![
                // No notify went out: not routed. Its pull request is merged.
                row(
                    "example-app-1",
                    1,
                    json!({"pr_url": "https://github.com/example/app-repo/pull/11"}),
                ),
                // Not routed, and its issue was closed.
                row("example-app-2", 2, json!({})),
                // Routed to the owner, and its pull request is merged.
                row(
                    "example-app-3",
                    3,
                    json!({"attention_class": "nothing_delivered",
                           "pr_url": "https://github.com/Example/App-Repo/pull/13"}),
                ),
                // Routed and still open: counted as sent back.
                row("example-app-4", 4, routed.clone()),
                // Cancelled by the operator: neither listed nor counted.
                task("example-app-5", 5, "cancelled", "2026-12-03T10:00:00Z"),
            ]),
            2,
        ),
    )
    .snap("mhost", up(status(vec![]), 2))
    .snap("m1", up(status(vec![]), 2))
    .gh_said("example/app-repo", 11, "merged")
    .gh_said("example/app-repo", 2, "closed")
    .gh_said("example/app-repo", 13, "merged")
    // An open answer is not an end.
    .gh_said("example/app-repo", 4, "open");
    let v = f.build();
    let overall = &v["overall"];
    assert_eq!(overall["level"], "ok", "{overall}");
    assert_eq!(overall["problems"], json!([]), "{overall}");
    assert!(!overall.to_string().contains("needed a look"), "{overall}");
    assert_eq!(overall["sent_back"], "sent back to app-bot (1)");
    assert!(
        overall["summary"].as_str().unwrap().contains("0 stuck"),
        "{overall}"
    );
    // History stays: every needs_attention row is still in the Failed tab.
    let failed = rows(&v, "failed_1d");
    assert_eq!(v["tasks"]["failed_1d"]["total"], 4, "{failed:?}");
    assert!(
        failed.iter().all(|r| r.get("stuck").is_none()),
        "{failed:?}"
    );
    let reason = |what: &str| {
        failed.iter().find(|r| r["what"] == what).unwrap()["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        reason("example-app #1"),
        "needed a look, pull request merged since: passed with nothing delivered: 1 unpushed commit"
    );
    assert!(
        reason("example-app #2").starts_with("needed a look, issue closed since: "),
        "{}",
        reason("example-app #2")
    );
    assert!(
        reason("example-app #3").starts_with("sent back to app-bot, pull request merged since: "),
        "{}",
        reason("example-app #3")
    );
    assert!(
        reason("example-app #4").starts_with("sent back to app-bot: "),
        "{}",
        reason("example-app #4")
    );
    // The machine card's recent list says the same.
    let recent = card(&v, "host-a")["recent"].as_array().unwrap().clone();
    let why = |title: &str| {
        recent
            .iter()
            .find(|r| r["title"].as_str().unwrap().contains(title))
            .unwrap()["why"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(
        why("#1").starts_with("needed a look, pull request merged since: "),
        "{recent:?}"
    );
    assert!(
        why("#3").starts_with("sent back to app-bot, pull request merged since: "),
        "{recent:?}"
    );
    assert_eq!(
        why("#2"),
        "needed a look, issue closed since: passed with nothing delivered: 1 unpushed commit"
    );
    // Still open and routed: no "since" suffix.
    assert_eq!(
        why("#4"),
        "sent back to app-bot: passed with nothing delivered: 1 unpushed commit"
    );
    assert_eq!(
        reason("example-app #4"),
        "sent back to app-bot: passed with nothing delivered: 1 unpushed commit"
    );
}

/// The same task while its pull request is open and no owner has it still
/// asks for the operator, and only then says "needed a look".
#[test]
fn an_unrouted_open_needs_attention_still_asks_for_you() {
    let mut t = task(
        "example-app-7",
        7,
        "needs_attention",
        "2026-12-03T10:00:00Z",
    );
    t["repo"] = json!("example-app");
    t["pr_url"] = json!("https://github.com/example/app-repo/pull/17");
    let f = Fix::new(
        r#"
[[repo]]
name = "example-app"
path = "/tmp"
github = "example/app-repo"
"#,
    )
    .snap("mhost", up(status(vec![t]), 2))
    .snap("m1", up(status(vec![]), 2))
    // Another item's end does not touch this one.
    .gh_said("example/app-repo", 7, "merged");
    let v = f.build();
    assert_eq!(v["overall"]["level"], "attention");
    let texts: Vec<&str> = v["overall"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["1 task needed a look in the last 24 hours"]);
}

#[test]
fn attention_item_is_the_pull_request_else_the_issue() {
    let t = json!({
        "pr_url": "https://github.com/example/app-repo/pull/12?x=1",
        "issue_url": "https://github.com/example/app-repo/issues/3",
    });
    assert_eq!(
        attention_item(&t),
        Some(("example/app-repo".into(), 12, true))
    );
    let t = json!({"pr_url": "", "issue_url": "https://github.com/example/app-repo/issues/3"});
    assert_eq!(
        attention_item(&t),
        Some(("example/app-repo".into(), 3, false))
    );
    for bad in [
        "https://example.com/example/app-repo/pull/1",
        "https://github.com/example/pull/1",
        "https://github.com/example/app-repo/pull/0",
        "https://github.com/example/app-repo/pull/x",
    ] {
        assert_eq!(attention_item(&json!({"pr_url": bad})), None, "{bad}");
    }
    let ended = gh_ended_of(&[
        ("Example/App-Repo".into(), 1, "merged".into(), String::new()),
        ("example/app-repo".into(), 2, "open".into(), String::new()),
    ]);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[&("example/app-repo".to_string(), 1)], "merged");
}

/// A page that stops waiting when a read signals done must see that read
/// as ended, or an unreachable worker shows "Checking" instead of "Down".
#[test]
fn a_read_is_ended_before_it_signals_done() {
    let cache = Cache::default();
    let at = Timestamp::now();
    assert!(cache.begin("w", at));
    let seen = std::cell::Cell::new(None);
    read_then_signal(
        &cache,
        "w",
        at,
        || cache.note("w", Err("connection refused"), at),
        || seen.set(Some(cache.snapshot()["w"].reading_since)),
    );
    assert_eq!(
        seen.get(),
        Some(None),
        "still reading when done was signalled"
    );
    // A read that panics is ended too.
    let at = Timestamp::now();
    assert!(cache.begin("w", at));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        read_then_signal(&cache, "w", at, || panic!("read failed"), || {})
    }));
    assert!(r.is_err());
    assert!(cache.snapshot()["w"].reading_since.is_none());
}

/// #466: a `proof = false` worker's card says it tests nothing and only
/// codes, in the main view and in its details; the others are unchanged.
#[test]
fn a_coding_only_worker_card_says_it_takes_no_proof_lane() {
    let f = Fix::new(
        "[[worker]]\nname = \"host-c\"\nstatus_url = \"http://127.0.0.1:3/status\"\nproof = false\n",
    )
    .snap("mhost", up(status(vec![]), 5))
    .snap("m1", up(status(vec![]), 5))
    .snap("host-c", up(status(vec![]), 5));
    let v = f.build();
    let c = card(&v, "host-c");
    assert_eq!(c["capabilities"], "nothing, coding only");
    assert!(
        c["details"]
            .to_string()
            .contains("nothing: coding only (proof = false)"),
        "{}",
        c["details"]
    );
    // Its live probe is not shown as "ready to test" beside that.
    assert!(
        !c["details"].to_string().contains("Ready to test right now"),
        "{}",
        c["details"]
    );
    assert_eq!(card(&v, "m1")["capabilities"], "ios, android (both ready)");
    assert!(card(&v, "m1")["details"]
        .to_string()
        .contains("Ready to test right now"));
}

#[test]
fn a_name_that_resolves_late_is_local_on_the_next_call_and_one_lookup_runs() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let memo: &'static HereMemo = Box::leak(Box::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let resolve: Resolver = Arc::new(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(400));
        vec!["127.0.0.1".parse().unwrap()]
    });
    let wait = Duration::from_millis(10);
    // The answer is not there in time: not local yet, and a second call while
    // the lookup runs starts no second one.
    assert!(!here_with(memo, "late.example.net", wait, resolve.clone()));
    assert!(!here_with(memo, "late.example.net", wait, resolve.clone()));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // The lookup ends by itself and the next call sees its answer.
    let mut local = false;
    for _ in 0..100 {
        if here_with(memo, "late.example.net", wait, resolve.clone()) {
            local = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(local, "the late answer was never used");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "kept, not looked up again");
    // A name that is not this host stays not local.
    let other: Resolver = Arc::new(|_| vec!["192.0.2.9".parse().unwrap()]);
    assert!(!here_with(
        memo,
        "far.example.net",
        Duration::from_secs(5),
        other
    ));
}

#[test]
fn a_stale_lookup_cannot_overwrite_a_newer_answer_and_a_failed_one_is_asked_again_soon() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let memo: &'static HereMemo = Box::leak(Box::default());
    // Plant a lookup started long ago that is given up on, then a newer one.
    let first_started = Arc::new(AtomicUsize::new(0));
    let release_first = Arc::new(AtomicUsize::new(0));
    let (fs, rf) = (first_started.clone(), release_first.clone());
    let slow_wrong: Resolver = Arc::new(move |_| {
        fs.store(1, Ordering::SeqCst);
        while rf.load(Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        vec!["192.0.2.9".parse().unwrap()]
    });
    assert!(!here_with(
        memo,
        "gen.example.net",
        Duration::from_millis(5),
        slow_wrong
    ));
    while first_started.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    // Give up on it (as RESOLVE_STUCK would) and start the newer lookup.
    crate::util::lock_or_recover(memo)
        .get_mut("gen.example.net")
        .unwrap()
        .pending = None;
    let fresh: Resolver = Arc::new(|_| vec!["127.0.0.1".parse().unwrap()]);
    assert!(here_with(
        memo,
        "gen.example.net",
        Duration::from_secs(5),
        fresh
    ));
    // The old lookup now ends with a different answer: it changes nothing.
    release_first.store(1, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(200));
    let never: Resolver = Arc::new(|_| panic!("held answer must not be looked up again"));
    assert!(here_with(
        memo,
        "gen.example.net",
        Duration::from_secs(5),
        never
    ));

    // A lookup that gave no address holds only for the short negative time.
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let failing: Resolver = Arc::new(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
        Vec::new()
    });
    assert!(!here_with(
        memo,
        "down.example.net",
        Duration::from_secs(5),
        failing.clone()
    ));
    assert!(!here_with(
        memo,
        "down.example.net",
        Duration::from_secs(5),
        failing.clone()
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let held = crate::util::lock_or_recover(memo)["down.example.net"]
        .done
        .unwrap();
    assert!(held.ttl < Duration::from_secs(60), "{:?}", held.ttl);
}

#[test]
fn pr_watch_dashboard_view_is_absent_when_off_and_uses_plain_words_when_on() {
    let dir = tempfile::tempdir().unwrap();
    let db = crate::db::Db::open(&dir.path().join("s.db")).unwrap();
    let off_cfg = cfg("");
    let when = When {
        tz: &off_cfg.display_timezone,
        now: now(),
    };
    assert!(
        super::super::pr_watch::dashboard_view(&db, &off_cfg, now(), &|t| when.stamp(t)).is_none(),
        "pr_watch must be absent while off and empty"
    );

    let mut on_cfg = cfg("");
    on_cfg.hub.pr_watch = true;
    crate::hub::pr_watch::save_record(
        &db,
        &crate::hub::pr_watch::PrWatchRecord {
            repo: "acme/app-repo".into(),
            number: 12,
            item_kind: "pr".into(),
            title: "Fix widget".into(),
            url: "https://github.com/acme/app-repo/pull/12".into(),
            head_branch: "feat/widget".into(),
            base_branch: "main".into(),
            head_sha: "abcdef123456".into(),
            last_result: "conflict".into(),
            last_detail: "merge conflict with main".into(),
            tries_used: 1,
            last_checked_at: "2026-12-03T11:00:00Z".into(),
            next_action: "fix queued (app-repo-pr-12-fix-1)".into(),
            ..Default::default()
        },
    )
    .unwrap();
    let view = super::super::pr_watch::dashboard_view(&db, &on_cfg, now(), &|t| when.stamp(t))
        .expect("pr_watch view must appear when enabled");
    assert_eq!(view["count"], 1);
    let row = &view["rows"][0];
    assert_eq!(row["status_label"], "Merge conflict");
    assert_eq!(row["tries_text"], "1 of 2");
    // Plain words only: no raw task key in main view.
    assert_eq!(row["next_action"], "Automatic fix queued");
    assert!(
        !row["next_action"]
            .as_str()
            .unwrap()
            .contains("app-repo-pr-12-fix-1"),
        "{row}"
    );
    assert!(row["checked"].as_str().unwrap().contains("UTC"), "{row}");
}

/// Runs the real `hub_dashboard.html` script against one `/hub.json` payload
/// under node and returns `(machines_count_text, rendered_card_count)`.
fn render_machines_under_node(payload: &Value) -> Option<(String, usize)> {
    let Ok(node) = std::process::Command::new("node").arg("--version").output() else {
        assert!(std::env::var_os("CI").is_none(), "CI has no node");
        eprintln!("node is not installed: skipping");
        return None;
    };
    assert!(node.status.success());
    let start = PAGE.find("<script>").unwrap() + "<script>".len();
    let end = PAGE.rfind("</script>").unwrap();
    let page_script = &PAGE[start..end];
    let json_text = serde_json::to_string(payload).unwrap();
    let harness = format!(
        r#"
const els = new Map();
function makeEl(id) {{
  if (!els.has(id)) {{
    els.set(id, {{
      id,
      className: "",
      textContent: "",
      innerHTML: "",
      value: id === "period" ? "24h" : "",
      hidden: false,
      style: {{}},
      dataset: {{}},
      classList: {{ remove() {{}}, add() {{}}, toggle() {{}} }},
      addEventListener() {{}},
      querySelector() {{ return null; }},
      querySelectorAll() {{ return []; }},
      setAttribute() {{}},
      getAttribute() {{ return null; }},
      focus() {{}},
    }});
  }}
  return els.get(id);
}}
global.document = {{
  title: "",
  activeElement: null,
  documentElement: {{ removeAttribute() {{}}, setAttribute() {{}} }},
  getElementById: makeEl,
  addEventListener() {{}},
  querySelector() {{ return {{ offsetHeight: 0 }}; }},
  querySelectorAll() {{ return []; }},
}};
global.localStorage = {{ getItem() {{ return null; }}, setItem() {{}} }};
global.window = {{ matchMedia() {{ return {{ matches: false }}; }}, addEventListener() {{}} }};
global.setTimeout = () => 0;
global.clearTimeout = () => {{}};
const payload = {json_text};
global.fetch = async () => ({{ ok: true, status: 200, json: async () => payload }});
{page_script}
setImmediate(() => {{
  const countText = makeEl("machines-count").textContent;
  const html = makeEl("machines").innerHTML;
  const cards = (html.match(/<section class="card machine /g) || []).length;
  process.stdout.write(JSON.stringify({{ countText, cards }}));
}});
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("paint.js");
    std::fs::write(&file, harness).unwrap();
    let out = std::process::Command::new("node")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    Some((
        r["countText"].as_str().unwrap().to_string(),
        r["cards"].as_u64().unwrap() as usize,
    ))
}

/// #518: the Machines heading count matches the number of machine cards shown:
/// workers plus the hub host card when the hub runs on its own host, and one
/// card counted once when the hub and a worker share a host.
#[test]
fn machines_heading_count_matches_cards_for_separate_and_shared_hub() {
    // Separate hub host + three remote workers => 4 cards, heading "Machines 4".
    let extra_worker = r#"
[[worker]]
name = "m2"
status_url = "https://m2.example.net/status"
"#;
    let separate = remote_workers(Fix::new(extra_worker))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5))
        .snap("m2", up(status(vec![]), 5))
        .build();
    assert_eq!(separate["workers"].as_array().unwrap().len(), 4);
    assert_eq!(card(&separate, "hub-host")["hub_only"], true);
    assert_eq!(
        separate["overall"]["summary"],
        "3 of 3 machines up · 0 tasks running · 0 waiting · 0 stuck"
    );
    if let Some((count_text, cards)) = render_machines_under_node(&separate) {
        assert_eq!(cards, 4);
        assert_eq!(format!("Machines {count_text}"), "Machines 4");
    }

    // Hub and a worker share one host + two other workers => 3 cards, "Machines 3".
    let mut shared_fix = remote_workers(Fix::new(extra_worker))
        .snap("mhost", up(status(vec![]), 5))
        .snap("m1", up(status(vec![]), 5))
        .snap("m2", up(status(vec![]), 5));
    shared_fix.cfg.workers[0].status_url = "http://127.0.0.1:7420/status".into();
    let shared = shared_fix.build();
    assert_eq!(shared["workers"].as_array().unwrap().len(), 3);
    assert_eq!(card(&shared, "mhost")["roles"], json!(["hub", "worker"]));
    assert!(shared["workers"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["hub_only"].is_null()));
    assert_eq!(
        shared["overall"]["summary"],
        "3 of 3 machines up · 0 tasks running · 0 waiting · 0 stuck"
    );
    if let Some((count_text, cards)) = render_machines_under_node(&shared) {
        assert_eq!(cards, 3);
        assert_eq!(format!("Machines {count_text}"), "Machines 3");
    }

    // Single host running both hub and worker => 1 card, counted once.
    let mut one_host = Fix::new("").snap("mhost", up(status(vec![]), 5));
    one_host.cfg.workers.truncate(1);
    one_host.cfg.workers[0].local = true;
    let one = one_host.build();
    assert_eq!(one["workers"].as_array().unwrap().len(), 1);
    assert_eq!(card(&one, "mhost")["roles"], json!(["hub", "worker"]));
    if let Some((count_text, cards)) = render_machines_under_node(&one) {
        assert_eq!(cards, 1);
        assert_eq!(format!("Machines {count_text}"), "Machines 1");
    }

    // Separate hub host with no workers configured => 1 hub card, heading "Machines 1",
    // while the top-line summary still reports zero workers configured.
    let mut hub_alone = Fix::new("");
    hub_alone.cfg.workers.clear();
    let alone = hub_alone.build();
    assert_eq!(alone["workers"].as_array().unwrap().len(), 1);
    assert_eq!(card(&alone, "hub-host")["hub_only"], true);
    assert_eq!(alone["overall"]["level"], "down");
    assert!(alone["overall"]["summary"]
        .as_str()
        .unwrap()
        .starts_with("0 of 0 machines up"));
    if let Some((count_text, cards)) = render_machines_under_node(&alone) {
        assert_eq!(cards, 1);
        assert_eq!(format!("Machines {count_text}"), "Machines 1");
    }
}

use super::*;
use crate::config::{load_config, parse_config_toml};

const PROVIDERS: &str = r#"
[[provider]]
name = "claude"
kind = "claude"
cli = "/bin/true"
[[provider]]
name = "grok"
kind = "grok"
cli = "/bin/true"
"#;

/// The hub: two class lists, two repos, a local worker and a remote one.
const HUB: &str = r#"
[shared_config]
serve = true
[hub]
enabled = true
[[worker]]
name = "mhost"
local = true
[[worker]]
name = "m1"
status_url = "https://m1.example.ts.net/status"
[labels."atr:code"]
providers = ["claude", "grok"]
strict = true
priority = 10
[labels."atr:test"]
providers = ["grok", "claude"]
[[repo]]
name = "app"
path = "/hub/app"
github = "acme/app"
label = "atr:mhost,atr:mhost:ios,atr:mhost:android"
notify_agent = "app-team"
[[repo]]
name = "atr"
path = "/hub/atr"
github = "acme/agent-task-runner"
label = "atr:mhost"
"#;

fn hub() -> Config {
    parse_config_toml(&format!("{PROVIDERS}{HUB}")).unwrap()
}

fn cfg(body: &str) -> Config {
    parse_config_toml(&format!("{PROVIDERS}{body}")).unwrap()
}

#[test]
fn settings_default_off_and_normalise_the_hub_url() {
    let c = cfg("");
    assert_eq!(c.shared_config, Settings::default());
    assert!(!c.shared_config.follows() && !c.shared_config.serve);

    let c = cfg("[shared_config]\nhub_url = \"https://hub.example.ts.net/shared-config/\"\nworker = \"m1\"\npoll_interval = \"30s\"\n");
    assert_eq!(c.shared_config.hub_url, "https://hub.example.ts.net");
    assert_eq!(
        c.shared_config.endpoint(),
        "https://hub.example.ts.net/shared-config"
    );
    assert_eq!(c.shared_config.poll_interval, Duration::from_secs(30));
    assert!(c.shared_config.follows());

    for (body, needle) in [
        (
            "[shared_config]\nserve = true\nhub_url = \"http://127.0.0.1:1\"\n",
            "one or the other",
        ),
        (
            "[shared_config]\nhub_url = \"hub.example.ts.net\"\n",
            "http:// or https://",
        ),
        (
            "[shared_config]\nhub_url = \"https://user:pw@hub.example\"\n",
            "plain base URL",
        ),
        (
            "[shared_config]\nhub_url = \"https://hub.example/?x=1\"\n",
            "plain base URL",
        ),
        (
            "[shared_config]\nhub_url = \"http://127.0.0.1:1\"\npoll_interval = \"100ms\"\n",
            "at least 1s",
        ),
        (
            "[shared_config]\nhub_url = \"http://127.0.0.1:1\"\nworker = \"m 1\"\n",
            "letters, digits",
        ),
    ] {
        let err = parse_config_toml(&format!("{PROVIDERS}{body}")).unwrap_err();
        assert!(format!("{err:#}").contains(needle), "{body}: {err:#}");
    }
}

#[test]
fn the_hub_publishes_class_lists_repos_and_worker_labels_and_nothing_local() {
    let doc = Published::from_config(&hub());
    assert_eq!(doc.schema, SCHEMA);
    assert_eq!(doc.version.len(), 12);
    assert_eq!(
        doc.classes.iter().map(|c| c.line()).collect::<Vec<_>>(),
        vec![
            "class atr:code (strict): claude > grok",
            "class atr:test: grok > claude"
        ]
    );
    assert_eq!(doc.classes[0].priority, 10);
    assert_eq!(
        doc.repos,
        vec![
            SharedRepo {
                name: "app".into(),
                github: "acme/app".into(),
                notify_agent: "app-team".into(),
                workers: vec![],
            },
            SharedRepo {
                name: "atr".into(),
                github: "acme/agent-task-runner".into(),
                notify_agent: String::new(),
                workers: vec![],
            },
        ]
    );
    assert_eq!(
        doc.workers,
        vec![
            SharedWorker {
                name: "m1".into(),
                label: "atr:m1".into()
            },
            SharedWorker {
                name: "mhost".into(),
                label: "atr:mhost".into()
            },
        ]
    );
    doc.validate().unwrap();
    // Machine-local settings never leave the hub: no path, no slot, no token
    // name, no CLI path anywhere in the document.
    let text = serde_json::to_string(&doc).unwrap();
    for local in ["/hub/app", "/bin/true", "path", "token", "max_"] {
        assert!(!text.contains(local), "{local} leaked into {text}");
    }
}

#[test]
fn the_version_follows_the_shared_lists_only() {
    let base = Published::from_config(&hub()).version;
    assert_eq!(base, Published::from_config(&hub()).version, "stable");
    // Local-only edits on the hub host: same version.
    let local = format!("{PROVIDERS}{HUB}")
        .replace("/hub/app", "/elsewhere/app")
        .replace("cli = \"/bin/true\"", "cli = \"/bin/echo\"")
        + "\n[host]\nmax_coding = 2\n";
    assert_eq!(
        Published::from_config(&parse_config_toml(&local).unwrap()).version,
        base
    );
    // Each shared field moves it.
    for (from, to) in [
        (
            "providers = [\"claude\", \"grok\"]",
            "providers = [\"grok\", \"claude\"]",
        ),
        ("strict = true", "strict = false"),
        ("priority = 10", "priority = 5"),
        ("notify_agent = \"app-team\"", "notify_agent = \"operator\""),
        ("github = \"acme/app\"", "github = \"acme/app2\""),
        ("name = \"m1\"", "name = \"m2\""),
    ] {
        let text = format!("{PROVIDERS}{HUB}");
        assert!(text.contains(from), "{from}");
        let changed = parse_config_toml(&text.replace(from, to)).unwrap();
        assert_ne!(Published::from_config(&changed).version, base, "{from}");
    }
}

#[test]
fn the_repo_list_is_the_hub_routed_enabled_repos_with_a_slug() {
    let narrowed = format!("{PROVIDERS}{HUB}").replace(
        "[hub]\nenabled = true",
        "[hub]\nenabled = true\nrepos = [\"app\"]",
    );
    let doc = Published::from_config(&parse_config_toml(&narrowed).unwrap());
    assert_eq!(doc.repos.len(), 1);
    assert_eq!(doc.repos[0].name, "app");

    let disabled = format!("{PROVIDERS}{HUB}").replace(
        "github = \"acme/agent-task-runner\"",
        "github = \"acme/agent-task-runner\"\nenabled = false",
    );
    let doc = Published::from_config(&parse_config_toml(&disabled).unwrap());
    assert_eq!(doc.repos.len(), 1);
}

#[test]
fn a_repo_kept_on_other_workers_is_not_missing_here() {
    // [hub.allowed_workers] keeps the atr repo on rhost (by [[repo]] name).
    let text = format!("{PROVIDERS}{HUB}\n[hub.allowed_workers]\natr = [\"rhost\"]\n");
    let doc = Published::from_config(&parse_config_toml(&text).unwrap());
    assert!(doc.repos[0].workers.is_empty(), "app: every worker");
    assert_eq!(doc.repos[1].workers, vec!["rhost"]);
    assert_ne!(doc.version, Published::from_config(&hub()).version);
    doc.validate().unwrap();

    // m1 has no checkout of it and is not in its list: nothing to fix on m1.
    let mut c = cfg(WORKER);
    let a = overlay(&mut c, &doc, "");
    assert!(a.missing_repos.is_empty(), "{:?}", a.missing_repos);
    // A worker in the list, or one that did not say who it is, still hears about it.
    for who in ["worker = \"rhost\"", ""] {
        let mut c = cfg(&WORKER.replace("worker = \"m1\"", who));
        let a = overlay(&mut c, &doc, "");
        assert_eq!(
            a.missing_repos,
            vec!["atr (acme/agent-task-runner)"],
            "{who}"
        );
    }
    let mut v = serde_json::to_value(&doc).unwrap();
    v["repos"][1]["workers"] = json!(["a b"]);
    assert!(parse_payload(v.to_string().as_bytes()).is_err());
}

#[test]
fn a_fetched_document_is_checked_before_use() {
    let good = Published::from_config(&hub());
    let bytes = serde_json::to_vec(&good).unwrap();
    assert_eq!(parse_payload(&bytes).unwrap(), good);
    // Unknown fields from a newer hub are ignored.
    let mut v = serde_json::to_value(&good).unwrap();
    v["future"] = json!({"x": 1});
    v["classes"][0]["future"] = json!(true);
    assert_eq!(parse_payload(v.to_string().as_bytes()).unwrap(), good);

    let bad = |edit: &dyn Fn(&mut Value)| -> String {
        let mut v = serde_json::to_value(&good).unwrap();
        edit(&mut v);
        format!("{:#}", parse_payload(v.to_string().as_bytes()).unwrap_err())
    };
    assert!(bad(&|v| v["schema"] = json!(2)).contains("schema 2 is not supported"));
    assert!(bad(&|v| v["version"] = json!("../x")).contains("version"));
    assert!(bad(&|v| v["classes"][0]["providers"] = json!([])).contains("no provider list"));
    assert!(bad(&|v| v["classes"][0]["providers"] = json!(["a b"])).contains("provider name"));
    assert!(bad(&|v| v["classes"][1]["name"] = json!("ATR:CODE")).contains("twice"));
    assert!(
        bad(&|v| v["repos"][0]["github"] = json!("https://evil.example/x")).contains("owner/name")
    );
    assert!(bad(&|v| v["repos"][0]["name"] = json!("../etc")).contains("repo name"));
    assert!(bad(&|v| v["repos"][0]["notify_agent"] = json!("-rf x")).contains("notify_agent"));
    assert!(bad(&|v| v["workers"][0]["label"] = json!("a,b")).contains("worker label"));
    assert!(parse_payload(b"<html>login</html>").is_err());
}

/// A worker with its own (different) lists and one of the two repos.
const WORKER: &str = r#"
[shared_config]
hub_url = "http://127.0.0.1:9"
worker = "m1"
[host]
max_coding = 2
[labels."atr:code"]
providers = ["grok"]
run_timeout = "3h"
[labels."mine"]
providers = ["claude"]
[[repo]]
name = "app-team"
path = "/m1/app"
github = "acme/app"
label = "atr:old"
max_parallel = 2
[[repo]]
name = "scratch"
path = "/m1/scratch"
github = "acme/scratch"
label = "atr:m1"
"#;

#[test]
fn overlay_replaces_the_shared_fields_and_leaves_local_ones() {
    let mut doc = Published::from_config(&hub());
    doc.classes[1].providers.push("spark".into());
    let mut c = cfg(WORKER);
    let before = c.clone();
    let a = overlay(&mut c, &doc, "2026-12-03T10:00:00Z");

    // Class lists are the hub's, verbatim, even with a provider this host lacks.
    let code = c.label_policy("atr:code");
    assert_eq!(code.providers.unwrap(), vec!["claude", "grok"]);
    assert_eq!(code.strict, Some(true));
    assert_eq!(code.priority, Some(10));
    assert_eq!(
        code.run_timeout,
        Some(Duration::from_secs(3 * 3600)),
        "other [labels] keys stay local"
    );
    assert_eq!(
        c.label_policy("atr:test").providers.unwrap(),
        vec!["grok", "claude", "spark"]
    );
    assert_eq!(a.missing_providers, vec!["spark"]);
    assert_eq!(a.overridden_classes, vec!["atr:code"]);
    // A list only this host has is kept (dropping it could un-strict a class) and flagged.
    assert_eq!(c.label_policy("mine").providers.unwrap(), vec!["claude"]);
    assert_eq!(a.local_only_classes, vec!["mine"]);

    // Repo matched by GitHub slug: notify agent and this worker's labels from the hub.
    let app = &c.repos[0];
    assert_eq!(app.notify_agent, "app-team");
    assert_eq!(app.label, "atr:m1,atr:m1:ios,atr:m1:android");
    // Local: name, path, per-repo cap.
    assert_eq!(app.name, "app-team");
    assert_eq!(app.path, before.repos[0].path);
    assert_eq!(app.max_parallel, 2);
    assert_eq!(
        a.renamed_repos,
        vec!["acme/app is app-team here, app on the hub"]
    );
    assert_eq!(a.missing_repos, vec!["atr (acme/agent-task-runner)"]);
    assert_eq!(a.local_only_repos, vec!["scratch"]);
    assert_eq!(
        c.repos[1].label, "atr:m1",
        "a repo the hub does not list is untouched"
    );

    // Everything else is as the local file says.
    assert_eq!(c.host.max_coding, before.host.max_coding);
    assert_eq!(c.providers.len(), before.providers.len());
    assert_eq!(c.listen, before.listen);
    assert_eq!(a.version, doc.version);
    assert_eq!(a.problems().len(), 5, "{:?}", a.problems());
}

#[test]
fn overlay_keeps_local_labels_without_a_worker_name_and_notes_an_unknown_one() {
    let doc = Published::from_config(&hub());
    let mut c = cfg(&WORKER.replace("worker = \"m1\"\n", ""));
    let a = overlay(&mut c, &doc, "");
    assert_eq!(c.repos[0].label, "atr:old");
    assert!(a.notes.is_empty());

    let mut c = cfg(&WORKER.replace("worker = \"m1\"", "worker = \"ghost\""));
    let a = overlay(&mut c, &doc, "");
    assert_eq!(c.repos[0].label, "atr:old");
    assert!(a.notes[0].contains("\"ghost\" is not a [[worker]] on the hub"));
}

fn write_cfg(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("config.toml");
    std::fs::write(
        &p,
        format!(
            "state_db = \"{}/state.db\"\n{PROVIDERS}{body}",
            dir.display()
        ),
    )
    .unwrap();
    p
}

#[test]
fn load_config_applies_the_cached_document_of_its_own_hub_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_cfg(dir.path(), WORKER);
    // Nothing pulled yet: the local lists.
    let c = load_config(&path).unwrap();
    assert!(c.shared_applied.is_none());
    assert_eq!(c.label_policy("atr:code").providers.unwrap(), vec!["grok"]);
    assert_eq!(
        cache_path(&c),
        dir.path().join("state.shared-config.json"),
        "beside the state db, named after it"
    );

    let doc = Published::from_config(&hub());
    let cache = Cache {
        hub_url: "http://127.0.0.1:9".into(),
        fetched: "2026-12-03T10:00:00Z".into(),
        config: doc.clone(),
    };
    write_cache(&cache_path(&c), &cache).unwrap();
    let c = load_config(&path).unwrap();
    assert_eq!(c.shared_applied.as_ref().unwrap().version, doc.version);
    assert_eq!(
        c.label_policy("atr:code").providers.unwrap(),
        vec!["claude", "grok"]
    );
    // The file on disk is never rewritten by the overlay.
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("providers = [\"grok\"]"));

    // A copy pulled from another hub is not this hub's word.
    write_cache(
        &cache_path(&c),
        &Cache {
            hub_url: "http://127.0.0.1:10".into(),
            ..cache.clone()
        },
    )
    .unwrap();
    assert!(load_config(&path).unwrap().shared_applied.is_none());
    // A damaged or invalid copy is ignored, never a load error.
    std::fs::write(cache_path(&c), "{not json").unwrap();
    assert!(load_config(&path).unwrap().shared_applied.is_none());
    let mut bad = cache;
    bad.config.schema = 99;
    std::fs::write(cache_path(&c), serde_json::to_string(&bad).unwrap()).unwrap();
    assert!(load_config(&path).unwrap().shared_applied.is_none());

    // The hub itself never overlays.
    let hub_path = write_cfg(dir.path(), HUB);
    assert!(load_config(&hub_path).unwrap().shared_applied.is_none());
}

#[test]
fn drift_compares_the_version_a_worker_reports() {
    let d = drift_of("aaaaaaaaaaaa", None);
    assert_eq!(d.state, DriftState::NotChecked);
    assert!(!d.state.flagged());

    // An older atr, or no [shared_config] hub_url: it keeps its own lists.
    for st in [json!({"version": "0.1.74"}), json!({"shared_config": null})] {
        let d = drift_of("aaaaaaaaaaaa", Some(&st));
        assert_eq!(d.state, DriftState::NotFollowing);
        assert!(d.state.flagged());
        assert!(d.text("aaaaaaaaaaaa").starts_with("NOT FOLLOWING"));
    }

    let st =
        json!({"shared_config": {"mode": "worker", "version": "aaaaaaaaaaaa", "problems": []}});
    let d = drift_of("aaaaaaaaaaaa", Some(&st));
    assert_eq!(d.state, DriftState::InSync);
    assert_eq!(d.text("aaaaaaaaaaaa"), "in sync");

    let st = json!({"shared_config": {"mode": "worker", "version": "bbbbbbbbbbbb",
        "error": "GET http://hub/shared-config: timed out",
        "problems": ["no [[provider]] here for: spark"]}});
    let d = drift_of("aaaaaaaaaaaa", Some(&st));
    assert_eq!(d.state, DriftState::Drift);
    assert!(d.state.flagged());
    assert_eq!(
        d.text("aaaaaaaaaaaa"),
        "DRIFT: has bbbbbbbbbbbb (hub aaaaaaaaaaaa); last pull failed: GET http://hub/shared-config: timed out; no [[provider]] here for: spark"
    );
    assert_eq!(d.to_json()["flagged"], json!(true));

    // Follows, but has pulled nothing yet.
    let st = json!({"shared_config": {"mode": "worker", "version": null}});
    let d = drift_of("aaaaaaaaaaaa", Some(&st));
    assert_eq!(d.state, DriftState::Drift);
    assert!(d.text("aaaaaaaaaaaa").contains("has nothing yet"));

    // In sync but cannot follow all of it: not drift, the notes still show.
    let st = json!({"shared_config": {"mode": "worker", "version": "aaaaaaaaaaaa",
        "problems": ["no [[repo]] checkout here for: atr (acme/agent-task-runner)"]}});
    let d = drift_of("aaaaaaaaaaaa", Some(&st));
    assert_eq!(d.state, DriftState::InSync);
    assert!(d
        .text("aaaaaaaaaaaa")
        .contains("in sync; no [[repo]] checkout"));
}

#[test]
fn the_revision_counts_up_once_per_change_and_only_in_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let mut doc = Published::from_config(&hub());
    // A CLI read before the service has published: no revision, db untouched.
    stamp(&db, &mut doc, false);
    assert_eq!((doc.revision, doc.updated.as_str()), (0, ""));
    assert_eq!(doc.label(), doc.version);

    stamp(&db, &mut doc, true);
    assert_eq!(doc.revision, 1);
    assert!(!doc.updated.is_empty());
    let first = doc.updated.clone();
    stamp(&db, &mut doc, true);
    assert_eq!(
        (doc.revision, doc.updated.clone()),
        (1, first),
        "same lists"
    );
    let mut read = Published::from_config(&hub());
    stamp(&db, &mut read, false);
    assert_eq!(read.revision, 1);
    assert_eq!(read.label(), format!("rev 1 {}", read.version));

    let changed = format!("{PROVIDERS}{HUB}").replace("strict = true", "strict = false");
    let mut next = Published::from_config(&parse_config_toml(&changed).unwrap());
    stamp(&db, &mut next, true);
    assert_eq!(next.revision, 2);
}

#[test]
fn status_json_is_null_off_and_shows_each_side() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("s.db")).unwrap();
    let rt = Runtime::default();
    assert!(status_json(&cfg(""), &db, &rt, true).is_null());
    assert_eq!(status_line(&Value::Null), None);

    // Hub: nothing seen yet, then a worker in sync, then one that differs.
    let h = hub();
    let version = Published::from_config(&h).version;
    // Outside the serving process nothing is recorded.
    assert_eq!(status_json(&h, &db, &rt, false)["revision"], 0);
    let v = status_json(&h, &db, &rt, true);
    assert_eq!(v["mode"], "hub");
    assert_eq!(v["version"], json!(version));
    assert_eq!(v["revision"], 1);
    assert_eq!(v["workers"][0]["name"], "mhost");
    assert_eq!(v["workers"][0]["state"], "local");
    assert_eq!(v["workers"][1]["state"], "not checked");
    assert_eq!(v["flagged"], 0);
    assert!(
        status_line(&v)
            .unwrap()
            .ends_with("(hub; 2 worker(s), not checked here; see `atr worker list`)"),
        "not checked is not the same as in sync"
    );
    assert_eq!(
        v["classes"][0]["line"],
        "class atr:code (strict): claude > grok"
    );

    rt.observe(
        "m1",
        Some(&json!({"tasks": [1, 2], "shared_config": {"mode": "worker", "version": version}})),
    );
    let v = status_json(&h, &db, &rt, true);
    assert_eq!(v["workers"][1]["state"], "in sync");
    assert!(v["workers"][1]["seen"].is_string());
    assert_eq!(
        status_line(&v).unwrap(),
        format!("shared config: rev 1 {version} (hub; 2 worker(s), none differ)")
    );

    rt.observe(
        "m1",
        Some(&json!({"shared_config": {"mode": "worker", "version": "0123456789ab"}})),
    );
    let v = status_json(&h, &db, &rt, true);
    assert_eq!(v["workers"][1]["state"], "drift");
    assert_eq!(v["flagged"], 1);
    assert!(status_line(&v)
        .unwrap()
        .contains("1 of 2 worker(s) differ: m1"));

    rt.observe("m1", None);
    assert_eq!(
        status_json(&h, &db, &rt, true)["workers"][1]["state"],
        "unreachable"
    );

    // Worker: before the first pull, after a failed one, and once applied.
    let mut w = cfg(WORKER);
    let v = status_json(&w, &db, &rt, true);
    assert_eq!(v["mode"], "worker");
    assert!(v["version"].is_null());
    assert!(status_line(&v)
        .unwrap()
        .contains("nothing pulled yet from http://127.0.0.1:9"));
    rt.record_pull(&Err(anyhow::anyhow!(
        "GET http://127.0.0.1:9/shared-config: refused"
    )));
    let v = status_json(&w, &db, &rt, true);
    assert!(v["error"].as_str().unwrap().contains("refused"));

    let doc = Published::from_config(&h);
    w.shared_applied = Some(overlay(&mut w.clone(), &doc, "2026-12-03T10:00:00Z"));
    rt.record_pull(&Ok(Pulled::Unchanged(doc.version.clone())));
    let v = status_json(&w, &db, &rt, true);
    assert_eq!(v["version"], json!(doc.version));
    assert!(v["error"].is_null());
    assert!(v["pulled"].is_string());
    assert_eq!(v["problems"].as_array().unwrap().len(), 4);
    // The hub reads exactly this block back.
    let d = drift_of(&doc.version, Some(&json!({"shared_config": v})));
    assert_eq!(d.state, DriftState::InSync);
    assert_eq!(d.notes.len(), 4);
}

#[test]
fn class_edits_keep_comments_validate_and_are_refused_on_a_follower() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_cfg(
        dir.path(),
        "# keep me\n[labels.\"atr:code\"]\nproviders = [\"claude\"] # first\nrun_timeout = \"3h\"\n",
    );
    let list = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();

    let c = preview_class(&path, "atr:code", &list(&["grok", "claude"]), Some(true)).unwrap();
    assert_eq!(
        (c.key.as_str(), c.old.as_str(), c.new.as_str()),
        ("class atr:code", "claude", "grok > claude (strict)")
    );
    assert!(
        !std::fs::read_to_string(&path).unwrap().contains("grok\", "),
        "a preview writes nothing"
    );

    set_class(&path, "ATR:Code", &list(&["grok", "claude"]), Some(true)).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("# keep me") && text.contains("run_timeout = \"3h\""),
        "{text}"
    );
    assert!(dir.path().join("config.toml.bak").exists());
    let cfg = load_config(&path).unwrap();
    assert_eq!(
        cfg.class_lists()[0].line(),
        "class atr:code (strict): grok > claude",
        "the existing key is reused whatever the case"
    );

    // A new class label.
    set_class(&path, "atr:test", &list(&["claude"]), None).unwrap();
    assert_eq!(load_config(&path).unwrap().class_lists().len(), 2);

    // A name that is no [[provider]] is refused and nothing is written.
    let before = std::fs::read_to_string(&path).unwrap();
    let err = set_class(&path, "atr:test", &list(&["nope"]), None).unwrap_err();
    assert!(
        format!("{err:#}").contains("is not a [[provider]]"),
        "{err:#}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

    // Remove: the list goes, the other keys of that label stay.
    let c = set_class(&path, "atr:code", &[], None).unwrap();
    assert_eq!(c.new, "(unset)");
    let cfg = load_config(&path).unwrap();
    assert_eq!(cfg.class_lists().len(), 1);
    assert_eq!(
        cfg.label_policy("atr:code").run_timeout,
        Some(Duration::from_secs(3 * 3600))
    );
    set_class(&path, "atr:test", &[], None).unwrap();
    assert!(!std::fs::read_to_string(&path).unwrap().contains("atr:test"));
    assert!(
        set_class(&path, "atr:test", &[], None).is_err(),
        "nothing to remove"
    );

    // A worker that follows a hub does not edit the lists.
    let follower = write_cfg(dir.path(), WORKER);
    let err = set_class(&follower, "atr:code", &list(&["claude"]), None).unwrap_err();
    assert!(
        format!("{err:#}").contains("edit the lists on the hub"),
        "{err:#}"
    );
    assert!(ensure_editable(&follower).is_err());
}

#[test]
fn provider_lists_parse_from_words_commas_and_arrows() {
    assert_eq!(
        parse_provider_list(&["claude,grok", ">", "agy", "claude"]),
        vec!["claude", "grok", "agy"]
    );
    assert_eq!(
        parse_provider_list(&["claude>grok"]),
        vec!["claude", "grok"]
    );
    assert!(parse_provider_list(&[",", ">"]).is_empty());
}

#[test]
fn the_text_view_names_the_lists_the_version_and_each_worker() {
    let h = hub();
    let version = Published::from_config(&h).version;
    let drifts = vec![
        (
            "mhost".to_string(),
            Drift {
                state: DriftState::Local,
                version: None,
                notes: vec![],
            },
        ),
        (
            "m1".to_string(),
            drift_of(
                &version,
                Some(&json!({"shared_config": {"mode": "worker", "version": "0123456789ab"}})),
            ),
        ),
    ];
    let t = text(&h, None, &drifts);
    assert!(
        t.starts_with(&format!("shared config {version} (this host is the hub)\n")),
        "{t}"
    );
    assert!(
        t.contains("  class atr:code (strict): claude > grok\n"),
        "{t}"
    );
    assert!(t.contains("  app  acme/app  notify app-team\n"), "{t}");
    assert!(t.contains("  mhost  local\n"), "{t}");
    assert!(
        t.contains(&format!("  m1  DRIFT: has 0123456789ab (hub {version})\n")),
        "{t}"
    );

    let off = text(&cfg(""), None, &[]);
    assert!(off.starts_with("shared config: off"), "{off}");

    let dir = tempfile::tempdir().unwrap();
    let path = write_cfg(dir.path(), WORKER);
    let w = load_config(&path).unwrap();
    assert!(text(&w, None, &[]).contains("nothing pulled yet from http://127.0.0.1:9"));
    write_cache(
        &cache_path(&w),
        &Cache {
            hub_url: "http://127.0.0.1:9".into(),
            fetched: "2026-12-03T10:00:00Z".into(),
            config: Published::from_config(&h),
        },
    )
    .unwrap();
    let w = load_config(&path).unwrap();
    let t = text(&w, None, &[]);
    assert!(
        t.starts_with(&format!(
            "shared config {version} from http://127.0.0.1:9\n"
        )),
        "{t}"
    );
    assert!(
        t.contains("  no [[repo]] checkout here for: atr (acme/agent-task-runner)\n"),
        "{t}"
    );
    assert!(t.contains("owned by the hub"), "{t}");
}

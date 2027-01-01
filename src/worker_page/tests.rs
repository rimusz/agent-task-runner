use super::*;
use serde_json::json;

fn at(text: &str) -> Timestamp {
    text.parse().unwrap()
}

fn dubai() -> DisplayTz {
    DisplayTz::parse("Asia/Dubai").unwrap()
}

/// A worker's `/status`, with only what the page reads.
fn status() -> Value {
    json!({
        "version": "0.1.76",
        "intake_paused": false,
        "github_auth": {"level": "ok"},
        "running": ["app-7-ios"],
        "tasks": [],
        "groups": {
            "running": [
                {"key": "app-7-ios", "status": "running", "title": "Add the widget",
                 "repo": "app", "issue": 7, "elapsed_s": 750,
                 "issue_url": "https://github.com/acme/app/issues/7"},
            ],
            "waiting": [
                {"key": "app-8", "status": "queued", "title": "Second thing", "repo": "app", "issue": 8},
                {"key": "app-9", "status": "held", "title": "Third thing", "repo": "app", "issue": 9},
                {"key": "cli-chat", "status": "queued", "title": ""},
            ],
            "failing": [
                {"key": "app-3", "status": "failed", "title": "An old failure", "repo": "app", "issue": 3},
            ],
            "done": [],
        },
        "host": {
            "waiting": "",
            "compute": {"cores": 10, "load1": 4.5, "available_memory_mb": 22528, "total_memory_mb": 49152},
            "slots": {
                "total": {"inflight": 1, "max": 4},
                "coding": {"inflight": 0, "max": 2},
                "testing": {"inflight": 1, "max": 1},
                "research": {"inflight": 0, "max": 0},
            },
        },
    })
}

fn link(last_ok: &str) -> Link {
    Link {
        target: "http://127.0.0.1:7421/hub/report".into(),
        worker: "mhost".into(),
        last_ok: last_ok.into(),
        ..Link::default()
    }
}

struct Case {
    status: Value,
    link: Option<Link>,
    full_page: bool,
}

impl Case {
    fn new() -> Self {
        Self {
            status: status(),
            link: Some(link("2026-12-04T11:04:48Z")),
            full_page: false,
        }
    }

    fn view(&self) -> View {
        let tz = dubai();
        build(&Input {
            now: at("2026-12-04T11:05:00Z"),
            tz: &tz,
            host: "host-a.local",
            status: &self.status,
            link: self.link.as_ref(),
            interval_secs: 30,
            started: Some(at("2026-12-04T09:00:00Z")),
            full_page: self.full_page,
        })
    }
}

fn fact(v: &View, label: &str) -> String {
    v.facts
        .iter()
        .find(|(l, _)| *l == label)
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| panic!("no {label:?} in {:?}", v.facts))
}

#[test]
fn says_who_it_is_how_it_is_and_what_it_runs_in_plain_words() {
    let v = Case::new().view();
    assert_eq!(v.name, "mhost", "the name the hub knows it by");
    assert_eq!((v.word, v.level, v.note.as_str()), ("Up", "ok", "working"));
    assert_eq!(v.as_of, "11:05 UTC (15:05 Dubai)");
    assert_eq!(
        v.facts.iter().map(|(l, _)| *l).collect::<Vec<_>>(),
        vec![
            "Computer",
            "atr version",
            "Running since",
            "Load",
            "Memory",
            "Slots",
            "Its hub"
        ]
    );
    assert_eq!(fact(&v, "Computer"), "host-a.local");
    assert_eq!(fact(&v, "atr version"), "0.1.76");
    assert_eq!(
        fact(&v, "Running since"),
        "09:00 UTC (13:00 Dubai), 2 h 5 min ago"
    );
    assert_eq!(fact(&v, "Load"), "45% (4.5 on 10 cores)");
    // The same words as hub cards and `atr status` (one decimal).
    assert_eq!(fact(&v, "Memory"), "22.0 of 48 GB available (45%)");
    assert_eq!(
        fact(&v, "Slots"),
        "1 of 4 in use (coding 0 of 2, testing 1 of 1)"
    );
    assert_eq!(fact(&v, "Its hub"), "http://127.0.0.1:7421");
    // #418: the hub's version, once the hub has answered with one.
    for (hub, said) in [
        ("0.1.76 (abc1234)", "0.1.76"),
        ("0.1.80 (abc1234)", "0.1.80 (this one is behind)"),
        ("0.1.70", "0.1.70 (this one is ahead)"),
    ] {
        let mut c = Case::new();
        c.link.as_mut().unwrap().hub_version = hub.into();
        assert_eq!(fact(&c.view(), "Hub's atr version"), said, "{hub}");
    }
    assert_eq!(
        v.heartbeat,
        Line {
            text: "12 s ago, at 11:04 UTC (15:04 Dubai)".into(),
            level: "ok"
        }
    );
    assert_eq!(
        v.running,
        vec![Running {
            title: "Add the widget".into(),
            what: "app #7 · iOS".into(),
            since: "12 min".into(),
            url: "https://github.com/acme/app/issues/7".into(),
        }]
    );
    assert_eq!(v.more_running, 0);
    // Tasks that wait are counts, never a list; a chat turn is not a task.
    assert_eq!((v.waiting, v.held), (1, 1));
}

#[test]
fn the_page_has_no_queue_no_task_names_no_raw_states_and_no_json() {
    let view = Case::new().view();
    let page = render(&view);
    let frag = render_fragment(&view);
    crate::dashboard::tests::assert_no_fast_meta_refresh(&page);
    assert!(!page.contains("http-equiv=\"refresh\""), "{page}");
    assert!(page.contains("visibilitychange"), "{page}");
    assert!(page.contains("<noscript>"), "{page}");
    assert!(!frag.contains("<script"), "{frag}");
    assert!(!frag.contains("<noscript"), "{frag}");
    assert!(!frag.contains("<!DOCTYPE"), "{frag}");
    for want in [
        "<title>atr worker mhost</title>",
        "<h1>mhost</h1>",
        "<span class=\"pill ok\">Up</span>",
        "As of 11:05 UTC (15:05 Dubai).",
        "Updates every 10 seconds while visible.",
        "<a href=\"./\">Refresh</a>",
        "<dt>Slots</dt><dd>1 of 4 in use (coding 0 of 2, testing 1 of 1)</dd>",
        "<dt>Last heartbeat to the hub</dt><dd class=\"ok\">12 s ago, at 11:04 UTC (15:04 Dubai)</dd>",
        "<h2>Running now</h2>",
        "<a href=\"https://github.com/acme/app/issues/7\" rel=\"noreferrer noopener\">Add the widget</a>",
        "<div class=\"sub\">app #7 · iOS · for 12 min</div>",
        "<p class=\"note\">1 task is waiting to start; 1 task is on hold.</p>",
        "The queue, usage and logs are on the hub dashboard.",
    ] {
        assert!(page.contains(want), "missing {want:?} in\n{page}");
    }
    // The fragment carries all body content needed for in-place replacement.
    for want in [
        "data-title=\"atr worker mhost\"",
        "<h1>mhost</h1>",
        "<span class=\"pill ok\">Up</span>",
        "<dt>Slots</dt><dd>1 of 4 in use (coding 0 of 2, testing 1 of 1)</dd>",
        "Add the widget",
        "<a href=\"./\">Refresh</a>",
    ] {
        assert!(frag.contains(want), "missing {want:?} in fragment\n{frag}");
    }
    // Nothing of the queue, of finished or failed work, or of how atr names
    // and stores things.
    for banned in [
        "Second thing",
        "Third thing",
        "An old failure",
        "app-7-ios",
        "app-8",
        "queued",
        "held",
        "failed",
        "inflight",
        "elapsed_s",
        "github_auth",
        "{\"",
        "\":",
        "/machine",
        "/dashboard.json",
    ] {
        assert!(!page.contains(banned), "{banned:?} in\n{page}");
        assert!(!frag.contains(banned), "{banned:?} in fragment\n{frag}");
    }
}

#[test]
fn draining_comes_from_the_hub_and_wins_over_everything_else() {
    let mut c = Case::new();
    c.link.as_mut().unwrap().drain = Some(true);
    c.status["intake_paused"] = json!(true);
    let v = c.view();
    assert_eq!(
        (v.word, v.level, v.note.as_str()),
        (
            "Draining",
            "info",
            "finishing its work; the hub gives it nothing new"
        )
    );
    assert!(render(&v).contains("<span class=\"pill info\">Draining</span>"));
    // The hub says "not draining", or never said: not draining.
    for drain in [Some(false), None] {
        let mut c = Case::new();
        c.link.as_mut().unwrap().drain = drain;
        assert_eq!(c.view().word, "Up", "{drain:?}");
    }
}

#[test]
fn other_states_read_as_they_do_on_the_hub_dashboard() {
    let mut c = Case::new();
    c.status["groups"]["running"] = json!([]);
    let v = c.view();
    assert_eq!((v.word, v.note.as_str()), ("Up", "idle"));
    assert!(render(&v).contains("Nothing is running."));

    c.status["host"]["waiting"] = json!("load 12.0 > 8.0");
    let v = c.view();
    assert_eq!(
        (v.word, v.level, v.note.as_str()),
        (
            "Busy",
            "ok",
            "under heavy load; new work waits until it calms down"
        )
    );
    c.status["intake_paused"] = json!(true);
    let v = c.view();
    assert_eq!(
        (v.word, v.level, v.note.as_str()),
        ("Paused", "info", "new work is paused on this machine")
    );
    // #245: GitHub intake off outranks a pause, as on the hub dashboard.
    c.status["github_intake"] = json!({"state": "off", "reason": "[github] enabled = false"});
    let v = c.view();
    assert_eq!(
        (v.word, v.level, v.note.as_str()),
        (
            "Limited",
            "info",
            "GitHub intake is off on this machine, so the hub cannot hand it work"
        )
    );
    // A worker that reports to no hub: the fact, without the hub.
    let link = c.link.take();
    assert_eq!(
        c.view().note,
        "GitHub intake is off on this machine, so labelled issues are not picked up"
    );
    c.link = link;
    c.status["github_auth"]["level"] = json!("fail");
    let v = c.view();
    assert_eq!(
        (v.word, v.level, v.note.as_str()),
        (
            "Needs attention",
            "warn",
            "GitHub sign-in is failing on this machine"
        )
    );
}

#[test]
fn the_heartbeat_line_says_never_late_failing_and_no_hub() {
    let text = |c: &Case| (c.view().heartbeat.text, c.view().heartbeat.level);
    let mut c = Case::new();
    c.link = Some(link(""));
    assert_eq!(text(&c), ("nothing sent yet".to_string(), "muted"));

    // Three missed 30 s heartbeats (at least 90 s) is late.
    c.link = Some(link("2026-12-04T11:03:30Z"));
    assert_eq!(text(&c).1, "ok", "90 s is not late yet");
    c.link = Some(link("2026-12-04T10:55:00Z"));
    assert_eq!(
        text(&c),
        (
            "late: 10 min ago, at 10:55 UTC (14:55 Dubai)".to_string(),
            "warn"
        )
    );

    // The last report failed: say so, with the last one that got through.
    let mut failing = link("2026-12-03T22:10:00Z");
    failing.last_error =
        "POST http://127.0.0.1:7421/hub/report: connection refused\nsecond line".into();
    failing.failures = 4;
    c.link = Some(failing.clone());
    assert_eq!(
        text(&c),
        (
            "the hub is not answering; it last answered 12 h 55 min ago, at Dec 3 22:10 UTC (02:10 Dubai)".to_string(),
            "fail"
        )
    );
    // The error has a row of its own, first line only.
    assert_eq!(
        c.view().heartbeat_why,
        "POST http://127.0.0.1:7421/hub/report: connection refused"
    );
    let page = render(&c.view());
    assert!(
        page.contains("<dt>Why the last report failed</dt><dd class=\"muted\">POST http://127.0.0.1:7421/hub/report: connection refused</dd>"),
        "{page}"
    );
    failing.last_ok.clear();
    c.link = Some(failing);
    assert_eq!(
        text(&c),
        ("the hub has not answered yet".to_string(), "fail")
    );
    // No failure, no such row.
    assert!(Case::new().view().heartbeat_why.is_empty());
    assert!(!render(&Case::new().view()).contains("Why the last report failed"));

    // No hub set: the machine goes by its own name and says so.
    c.link = None;
    let v = c.view();
    assert_eq!(v.name, "host-a.local");
    assert_eq!(
        (v.heartbeat.text.as_str(), v.heartbeat.level),
        ("this machine does not report to a hub", "muted")
    );
    assert!(v
        .facts
        .iter()
        .all(|(l, _)| *l != "Computer" && *l != "Its hub"));
}

#[test]
fn a_utc_display_zone_adds_nothing_in_brackets() {
    let tz = DisplayTz::parse("UTC").unwrap();
    let st = status();
    let v = build(&Input {
        now: at("2026-12-04T11:05:00Z"),
        tz: &tz,
        host: "box",
        status: &st,
        link: None,
        interval_secs: 30,
        started: None,
        full_page: false,
    });
    assert_eq!(v.as_of, "11:05 UTC");
    assert!(v.facts.iter().all(|(l, _)| *l != "Running since"));
}

#[test]
fn slots_and_compute_read_sensibly_when_the_machine_reports_less() {
    let mut c = Case::new();
    // No total limit: the kinds that have one.
    c.status["host"]["slots"]["total"] = json!({"inflight": 1, "max": 0});
    assert_eq!(
        fact(&c.view(), "Slots"),
        "in use: coding 0 of 2, testing 1 of 1"
    );
    // Research has a limit of its own, outside the total.
    c.status["host"]["slots"]["research"] = json!({"inflight": 2, "max": 3});
    assert_eq!(
        fact(&c.view(), "Slots"),
        "in use: coding 0 of 2, testing 1 of 1; research 2 of 3"
    );
    c.status["host"]["slots"]["total"] = json!({"inflight": 1, "max": 4});
    assert_eq!(
        fact(&c.view(), "Slots"),
        "1 of 4 in use (coding 0 of 2, testing 1 of 1); research 2 of 3"
    );
    c.status["host"]["slots"] = json!({"research": {"inflight": 0, "max": 3}});
    assert_eq!(fact(&c.view(), "Slots"), "research 0 of 3");
    // Research without a limit shows only while some runs.
    c.status["host"]["slots"] = json!({
        "total": {"inflight": 0, "max": 4},
        "research": {"inflight": 1, "max": 0},
    });
    assert_eq!(fact(&c.view(), "Slots"), "0 of 4 in use; research 1");
    c.status["host"]["slots"]["research"]["inflight"] = json!(0);
    assert_eq!(fact(&c.view(), "Slots"), "0 of 4 in use");
    // No limit at all.
    c.status["host"]["slots"] = json!({});
    assert_eq!(fact(&c.view(), "Slots"), "1 in use, no limit set");
    // An older worker that sends no installed RAM.
    c.status["host"]["compute"] = json!({"cores": 10, "load1": 1.0, "available_memory_mb": 13414});
    assert_eq!(fact(&c.view(), "Memory"), "13.1 GB available");
    // One core, and memory the host could not read.
    c.status["host"]["compute"] = json!({"cores": 1, "load1": 0.25});
    assert_eq!(fact(&c.view(), "Load"), "25% (0.2 on 1 core)");
    assert_eq!(fact(&c.view(), "Memory"), "not known");
    c.status["host"] = json!({});
    assert_eq!(fact(&c.view(), "Load"), "not known");
}

#[test]
fn running_rows_cap_at_five_and_name_untitled_work_without_a_task_name() {
    let mut c = Case::new();
    let mut rows = vec![
        // No title: an issue reads as `repo #N`.
        json!({"key": "app-11-android", "status": "running", "title": "", "repo": "app", "issue": 11}),
        // A chat turn holds a slot; it is not shown by its session name.
        json!({"key": "cli-ops", "status": "running", "title": ""}),
        // A pull request link wins over the issue link.
        json!({"key": "app-12", "status": "running", "title": "With a PR", "repo": "app", "issue": 12,
               "pr_url": "https://github.com/acme/app/pull/40", "issue_url": "https://github.com/acme/app/issues/12"}),
        // Only http links are links.
        json!({"key": "app-13", "status": "running", "title": "Odd link", "repo": "app", "issue": 13,
               "issue_url": "javascript:alert(1)"}),
    ];
    for n in 20..24 {
        rows.push(json!({"key": format!("app-{n}"), "status": "running", "title": format!("Task {n}"), "repo": "app", "issue": n}));
    }
    c.status["groups"]["running"] = json!(rows);
    let v = c.view();
    assert_eq!((v.running.len(), v.more_running), (5, 3));
    assert_eq!(
        (v.running[0].title.as_str(), v.running[0].what.as_str()),
        ("app #11 · Android", "")
    );
    assert_eq!(
        (v.running[1].title.as_str(), v.running[1].what.as_str()),
        ("A chat session", "")
    );
    assert_eq!(v.running[2].url, "https://github.com/acme/app/pull/40");
    assert_eq!(v.running[3].url, "");
    let page = render(&v);
    assert!(page.contains("<li class=\"sub\">and 3 more</li>"), "{page}");
    assert!(!page.contains("cli-ops") && !page.contains("javascript:"));
    // Counts read as numbers of tasks, and only the ones that are not zero.
    c.status["groups"]["waiting"] = json!([
        {"key": "app-8", "status": "queued"},
        {"key": "app-9", "status": "queued"},
    ]);
    assert!(render(&c.view()).contains("<p class=\"note\">2 tasks are waiting to start.</p>"));
    c.status["groups"]["waiting"] = json!([
        {"key": "app-8", "status": "held"},
        {"key": "app-9", "status": "held"},
    ]);
    assert!(render(&c.view()).contains("<p class=\"note\">2 tasks are on hold.</p>"));
    c.status["groups"]["waiting"] = json!([]);
    assert!(!render(&c.view()).contains("<p class=\"note\">"));
}

#[test]
fn every_value_is_escaped_and_the_full_page_link_shows_only_when_kept() {
    let mut c = Case::new();
    c.status["groups"]["running"][0]["title"] = json!("<script>alert('x')</script> & \"more\"");
    c.status["groups"]["running"][0]["issue_url"] =
        json!("https://example.com/?a=1&b=\"><img src=x>");
    c.link.as_mut().unwrap().worker = "<b>mhost</b>".into();
    let v = c.view();
    let page = render(&v);
    let frag = render_fragment(&v);
    assert!(!frag.contains("<script") && !frag.contains("<img") && !frag.contains("<b>"));
    assert!(!page.contains("<script>alert") && !page.contains("<img") && !page.contains("<b>"));
    assert!(page.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; &quot;more&quot;"));
    assert!(page.contains("href=\"https://example.com/?a=1&amp;b=&quot;&gt;&lt;img src=x&gt;\""));
    assert!(page.contains("<h1>&lt;b&gt;mhost&lt;/b&gt;</h1>"));
    assert!(!page.contains("href=\"/machine\""));

    c.full_page = true;
    assert!(render(&c.view()).contains("<a href=\"/machine\">This machine's full page</a>"));
}

#[test]
fn in_place_refresh_updates_dom_and_pauses_while_hidden() {
    let initial = Case::new().view();
    let mut updated_case = Case::new();
    updated_case.link.as_mut().unwrap().drain = Some(true);
    updated_case.link.as_mut().unwrap().worker = "mhost-2".into();
    let next_frag = render_fragment(&updated_case.view());
    let page = render(&initial);
    let probe = format!(
        r#"
(async () => {{
  const nextHtml = {next_json};
  let hidden = false;
  Object.defineProperty(document, "hidden", {{ configurable: true, get: () => hidden }});
  let calls = [];
  let aborted = 0;
  let releasePending = null;
  window.fetch = (url, opts) => {{
    calls.push(String(url));
    if (calls.length === 1) {{
      return new Promise((_, reject) => {{
        if (opts && opts.signal) {{
          opts.signal.addEventListener("abort", () => {{
            aborted++;
            const e = new Error("aborted");
            e.name = "AbortError";
            reject(e);
          }});
        }}
        releasePending = () => reject(new Error("should have aborted"));
      }});
    }}
    return Promise.resolve({{
      ok: true,
      headers: {{ get: k => k.toLowerCase() === "x-atr-fragment" ? "1" : null }},
      text: async () => nextHtml,
    }});
  }};
  // Trigger a fetch by toggling hidden -> visible; while that fetch is still
  // pending, hide again and verify the request is aborted with no error banner.
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 20));
  const callsWhilePending = calls.length;
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 20));
  const errAfterAbort = document.getElementById("err").hidden;
  // Becoming visible again fetches once and updates #content and title in place.
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 50));
  report({{
    calls,
    callsWhilePending,
    aborted,
    errAfterAbort,
    title: document.title,
    pill: document.querySelector(".pill").textContent,
    errHidden: document.getElementById("err").hidden,
  }});
}})();
"#,
        next_json = serde_json::to_string(&next_frag).unwrap()
    );
    let Some(r) = crate::hub::dash::tests::probe_page(&page, &probe, 680, 640) else {
        return;
    };
    assert_eq!(r["callsWhilePending"], 1, "{r}");
    assert_eq!(r["aborted"], 1, "{r}");
    assert_eq!(r["errAfterAbort"], true, "{r}");
    assert_eq!(r["calls"].as_array().unwrap().len(), 2, "{r}");
    assert!(
        r["calls"][1].as_str().unwrap().contains("fragment=1"),
        "{r}"
    );
    assert_eq!(r["title"], "atr worker mhost-2", "{r}");
    assert_eq!(r["pill"], "Draining", "{r}");
    assert_eq!(r["errHidden"], true, "{r}");
}

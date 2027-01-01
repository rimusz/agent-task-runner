use super::*;
use crate::automations::Kind as Auto;
use crate::bot_mail::Kind;
use crate::db::{BotSend, NewBotMessage};

const ON: &str = "[telegram.items]\nenabled = true\n[telegram.automations]\nenabled = true\n";
const ROSTER: &str = "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\nslack_channels = [\"C0TEAM001/1700000000.000100\", \"D0ALPHA01\"]\ndaily_turns = 50\n[[telegram.bot]]\nname = \"beta\"\ntelegram_chats = [8]\n";

struct Fix {
    _dir: tempfile::TempDir,
    db: Db,
    cfg: Config,
    secrets: Vec<String>,
}

impl Fix {
    fn new(extra: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = crate::config::parse_config_toml(&format!(
            "worktree_root = \"/home/user/atr\"\n[telegram]\nallowed_chat_ids = [42]\n{extra}\n[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n"
        ))
        .unwrap();
        cfg.display_timezone = crate::tz::DisplayTz::parse("Asia/Dubai").unwrap();
        Self {
            db: Db::open(&dir.path().join("s.db")).unwrap(),
            _dir: dir,
            cfg,
            secrets: Vec::new(),
        }
    }

    fn roster() -> Self {
        Self::new(&format!("{ON}{ROSTER}"))
    }

    fn input(&self) -> Input<'_> {
        Input {
            cfg: &self.cfg,
            db: &self.db,
            now: Timestamp::now(),
            secrets: &self.secrets,
        }
    }

    fn page(&self) -> Page {
        cards(&self.input()).unwrap()
    }

    fn html(&self) -> String {
        render_roster(&self.page())
    }

    /// The lines of one list on `bot`'s card, `text | sub`.
    fn list(&self, bot: &str, title: &str) -> Vec<String> {
        let page = self.page();
        let card = page.cards.iter().find(|c| c.name == bot).unwrap();
        let s = card.sections.iter().find(|s| s.title == title).unwrap();
        let mut out: Vec<String> = s
            .rows
            .iter()
            .map(|r| format!("{} | {}", r.text, r.sub))
            .collect();
        if !s.note.is_empty() {
            out.push(s.note.clone());
        }
        if s.more > 0 {
            out.push(format!("+{}", s.more));
        }
        out
    }

    fn task(&self, key: &str, bot: &str, title: &str) {
        self.db.upsert_task(key, "/r", None).unwrap();
        self.db.set_task_bot(key, bot).unwrap();
        self.db.set_task_title(key, title).unwrap();
    }

    fn send(&self, kind: Kind, from: &str, to: &str, body: &str, reply_to: Option<i64>) -> i64 {
        let limits = &self.cfg.telegram.bot_messages;
        let sent = self
            .db
            .bot_message_send(
                &NewBotMessage {
                    kind,
                    from,
                    to,
                    body,
                    from_session: "tg7",
                    to_session: "tg8",
                    reply_to,
                    item: (kind == Kind::Handoff).then_some(("Fix the docs", "merged", "tg:8")),
                },
                limits.max_hops,
                limits.max_messages,
            )
            .unwrap();
        match sent {
            BotSend::Stored { message, .. } => message.id,
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn no_roster_means_no_page_and_an_unchanged_dashboard() {
    let f = Fix::new(ON);
    assert!(cards(&f.input()).is_none());
    assert!(thread(&f.input(), 1).unwrap().is_none());
    let page = "<header></header>";
    assert!(matches!(with_link(page, "</header>", false), Cow::Borrowed(p) if p == page));
    let linked = with_link(page, "</header>", true);
    assert!(linked.contains("href=\"roster\"") && linked.ends_with("</header>"));
}

#[test]
fn each_card_has_only_its_own_bot_s_rows() {
    let f = Fix::roster();
    f.db.item_create_for("alpha", "Ship the widget", "", "tg:7")
        .unwrap();
    let ask =
        f.db.item_create_for("alpha", "Pick a name", "", "tg:7")
            .unwrap();
    f.db.item_needs_you(ask, "Which one?", &[]).unwrap();
    f.db.item_create_for("alpha", "Newer work", "", "tg:7")
        .unwrap();
    let done =
        f.db.item_create_for("alpha", "Old work", "", "tg:7")
            .unwrap();
    f.db.item_set_status(done, crate::items::Status::Done)
        .unwrap();
    f.db.item_create("Default assistant's item", "", "tg:42")
        .unwrap();
    f.db.automation_create_for(
        "beta",
        Auto::Remind,
        "09:00",
        "call back",
        "tg:8",
        Some("2030-01-02T05:00:00Z"),
    )
    .unwrap();
    f.task("demo-1", "alpha", "Add a button");
    f.task("demo-2", "", "Somebody else's task");
    f.task("tg7", "alpha", "");
    f.task("sl_C0TEAM001_t1700000000-000100", "alpha", "");

    let items = f.list("alpha", "Open items");
    assert_eq!(items.len(), 3, "{items:?}");
    assert!(
        items[0].starts_with("#2 Pick a name | needs you · Which one?"),
        "{items:?}"
    );
    assert_eq!(f.list("beta", "Open items"), ["No open items."]);
    assert_eq!(f.list("alpha", "Automations"), ["No active automations."]);
    let autos = f.list("beta", "Automations");
    assert_eq!(autos.len(), 1);
    assert!(
        autos[0].starts_with("#1 call back | reminder at Jan 2 05:00 UTC (09:00 Dubai)"),
        "{autos:?}"
    );
    let tasks = f.list("alpha", "Recent tasks");
    assert_eq!(tasks.len(), 1, "no chat sessions, no other task: {tasks:?}");
    assert!(tasks[0].starts_with("Add a button | queued"), "{tasks:?}");
    assert_eq!(
        f.list("beta", "Recent tasks"),
        ["No tasks started from its chats yet."]
    );

    let chats = f.list("alpha", "Chats");
    assert_eq!(chats.len(), 3, "{chats:?}");
    assert!(chats[0].starts_with("Telegram 7 | "), "{chats:?}");
    assert!(!chats[0].contains("no messages"), "{chats:?}");
    assert!(chats[1].starts_with("Slack C0TEAM001, thread 1700000000.000100 | "));
    assert!(!chats[1].contains("no messages"), "{chats:?}");
    assert_eq!(chats[2], "Slack D0ALPHA01 | no messages yet");
    assert_eq!(f.list("beta", "Chats"), ["Telegram 8 | no messages yet"]);

    let html = f.html();
    assert!(html.contains("<h2>alpha</h2>") && html.contains("<h2>beta</h2>"));
    assert!(html.contains("Today: 0 of 50 chat turns · 0 tokens · 1 task started"));
    assert!(!html.contains("Default assistant's") && !html.contains("Somebody else"));
}

#[test]
fn a_long_list_is_cut_and_counted_and_an_off_feature_says_so() {
    let f = Fix::roster();
    for n in 0..ROWS + 3 {
        f.db.item_create_for("alpha", &format!("item {n}"), "", "")
            .unwrap();
        f.task(&format!("demo-{n}"), "alpha", "work");
    }
    let items = f.list("alpha", "Open items");
    assert_eq!(items.len(), ROWS + 1);
    assert_eq!(items[ROWS], "+3");
    assert!(f.html().contains("and 3 more"));
    let tasks = f.list("alpha", "Recent tasks");
    assert_eq!((tasks.len(), tasks[ROWS].as_str()), (ROWS + 1, "+3"));

    let f = Fix::new(ROSTER);
    assert_eq!(f.list("alpha", "Open items"), ["Items are off."]);
    assert_eq!(f.list("alpha", "Automations"), ["Automations are off."]);
}

#[test]
fn a_thread_shows_who_wrote_what_and_where_the_limits_stand() {
    let f = Fix::roster();
    let q = f.send(Kind::Question, "alpha", "beta", "Is the build\nok?", None);
    assert!(f.db.bot_message_claim(q, "tg8").unwrap());
    f.db.bot_message_settle(q, true).unwrap();
    let r = f.send(Kind::Reply, "beta", "alpha", "Yes.", Some(q));
    let h = f.send(Kind::Handoff, "alpha", "beta", "Then fix the docs", Some(r));
    f.db.bot_message_settle(h, false).unwrap();
    let other = f.send(Kind::Question, "beta", "alpha", "Lunch?", None);

    let list = f.page().threads.unwrap();
    assert_eq!(list.rows.len(), 2);
    let row = list.rows.iter().find(|t| t.id == q).unwrap();
    assert_eq!(row.between, "alpha → beta");
    assert_eq!(row.about, "Is the build");
    assert_eq!(row.state, "open");
    assert_eq!(row.limits, "hop 2 of 4 · 3 of 8 messages");
    let html = f.html();
    for id in [q, other] {
        assert!(
            html.contains(&format!("href=\"roster/thread/{id}\"")),
            "{html}"
        );
    }

    let p = thread(&f.input(), q).unwrap().unwrap();
    let lines: Vec<String> = p
        .messages
        .iter()
        .map(|m| {
            format!(
                "{} {}→{} {} | {} | {}",
                m.id, m.from, m.to, m.kind, m.refs, m.state
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            "1 alpha→beta question | hop 0 | delivered",
            "2 beta→alpha reply | answers #1 · hop 1 | waiting to be read",
            "3 alpha→beta handoff | answers #2 · hop 2 · item #1 | not delivered",
        ]
    );
    let html = render_thread(&p);
    assert!(html.contains("Is the build\nok?"), "whole text: {html}");
    assert!(!html.contains("Lunch?"), "only its own messages: {html}");
    assert!(html.contains("href=\"../../roster\""));
    assert!(!html.contains("http-equiv"), "a thread never reloads");
    assert!(thread(&f.input(), 99).unwrap().is_none());
    // A message's number is not a thread's.
    assert!(thread(&f.input(), r).unwrap().is_none());
}

#[test]
fn a_stopped_thread_says_which_limit_it_hit() {
    let mut f = Fix::roster();
    f.cfg.telegram.bot_messages.max_messages = 2;
    let q = f.send(Kind::Question, "alpha", "beta", "One?", None);
    f.send(Kind::Reply, "beta", "alpha", "Two.", Some(q));
    // A limit raised later opens nothing and changes no words.
    f.cfg.telegram.bot_messages.max_messages = 9;
    let head = thread(&f.input(), q).unwrap().unwrap().head;
    assert!(!head.open);
    assert_eq!(head.state, "stopped: max_messages = 2");
    assert_eq!(head.limits, "hop 1 · 2 messages");
    assert!(f.html().contains("stopped: max_messages = 2"));
}

#[test]
fn one_bot_or_messages_off_has_cards_and_no_threads() {
    let one = "[[telegram.bot]]\nname = \"alpha\"\ntelegram_chats = [7]\n";
    let off = format!("{ROSTER}[telegram.bot_messages]\nenabled = false\n");
    for extra in [one, off.as_str()] {
        let f = Fix::new(extra);
        assert!(f.page().threads.is_none());
        let html = f.html();
        assert!(html.contains("<h2>alpha</h2>") && !html.contains("Messages between"));
        assert!(thread(&f.input(), 1).unwrap().is_none());
        assert!(!f.db.bot_mail_tables_exist());
    }
}

#[test]
fn text_is_escaped_and_secrets_are_blanked() {
    let mut f = Fix::roster();
    f.secrets = vec!["s3cret-value".into()];
    f.db.item_create_for("alpha", "<script>alert(1)</script> s3cret-value", "", "")
        .unwrap();
    f.task("demo-1", "alpha", "title s3cret-value");
    f.task("demo-s3cret-value", "alpha", "");
    let q = f.send(
        Kind::Question,
        "alpha",
        "beta",
        "<img src=x> s3cret-value",
        None,
    );
    let page = f.html();
    let frag = render_roster_fragment(&f.page());
    let thread = render_thread(&thread(&f.input(), q).unwrap().unwrap());
    for html in [&page, &frag, &thread] {
        assert!(!html.contains("s3cret-value"), "{html}");
        assert!(html.contains("***"), "{html}");
        assert!(
            !html.contains("<script>alert") && !html.contains("<img"),
            "{html}"
        );
        assert!(!html.contains("<form") && !html.contains("<button"));
    }
    assert!(!frag.contains("<script"), "{frag}");
    assert!(!thread.contains("<script"), "{thread}");
}

#[test]
fn roster_page_updates_in_place_without_fast_meta_refresh() {
    let f = Fix::roster();
    f.db.item_create_for("alpha", "First item", "", "tg:7")
        .unwrap();
    let page = f.html();
    let frag = render_roster_fragment(&f.page());
    crate::dashboard::tests::assert_no_fast_meta_refresh(&page);
    assert!(!page.contains("http-equiv"), "{page}");
    assert!(page.contains("visibilitychange"), "{page}");
    assert!(page.contains("<noscript>"), "{page}");
    assert!(page.contains("href=\"roster\""), "{page}");
    assert!(page.contains("First item"), "no-JS page renders content");
    assert!(frag.contains("First item"), "fragment carries content");
    assert!(
        !frag.contains("<script") && !frag.contains("<noscript") && !frag.contains("<!DOCTYPE")
    );

    f.db.item_create_for("alpha", "Updated item", "", "tg:7")
        .unwrap();
    let next_frag = render_roster_fragment(&f.page());
    let probe = format!(
        r#"
(async () => {{
  const nextHtml = {next_json};
  let hidden = false;
  Object.defineProperty(document, "hidden", {{ configurable: true, get: () => hidden }});
  let fetches = 0;
  window.fetch = () => {{
    fetches++;
    return Promise.resolve({{
      ok: true,
      headers: {{ get: k => k.toLowerCase() === "x-atr-fragment" ? "1" : null }},
      text: async () => nextHtml,
    }});
  }};
  hidden = true;
  document.dispatchEvent(new Event("visibilitychange"));
  const whileHidden = fetches;
  hidden = false;
  document.dispatchEvent(new Event("visibilitychange"));
  await new Promise(r => setTimeout(r, 50));
  report({{
    whileHidden,
    fetches,
    hasUpdated: document.getElementById("content").textContent.includes("Updated item"),
  }});
}})();
"#,
        next_json = serde_json::to_string(&next_frag).unwrap()
    );
    let Some(r) = crate::hub::dash::tests::probe_page(&page, &probe, 360, 640) else {
        return;
    };
    assert_eq!(r["whileHidden"], 0, "{r}");
    assert_eq!(r["fetches"], 1, "{r}");
    assert_eq!(r["hasUpdated"], true, "{r}");
}

#[test]
fn a_list_that_cannot_be_read_is_not_shown_as_empty() {
    let f = Fix::roster();
    f.db.item_create_for("alpha", "x", "", "").unwrap();
    f.db.execute_batch_for_test("ALTER TABLE items RENAME COLUMN title TO gone")
        .unwrap();
    assert_eq!(
        f.list("alpha", "Open items"),
        ["The items cannot be read right now; see atr doctor."]
    );
    f.db.execute_batch_for_test("ALTER TABLE tasks RENAME COLUMN updated TO gone")
        .unwrap();
    // The chats are the config's; only their activity is unknown.
    let chats = f.list("beta", "Chats");
    assert_eq!(chats[0], "Telegram 8 | ");
    assert!(chats[1].contains("cannot be read"), "{chats:?}");
    assert_eq!(
        f.list("beta", "Recent tasks"),
        ["The tasks cannot be read right now; see atr doctor."]
    );
}

/// A phone: nothing sticks out sideways on either page, however long a word
/// is, and what one taps is at least 44 px tall. To see it fail, drop
/// `overflow-wrap` from the body style.
#[test]
fn the_pages_fit_a_narrow_phone() {
    let f = Fix::roster();
    let word = "a_word_that_does_not_end_".repeat(12);
    f.db.item_create_for("alpha", &word, "", "").unwrap();
    f.task("demo-1", "alpha", &word);
    let q = f.send(Kind::Question, "alpha", "beta", &word, None);
    let thread = render_thread(&thread(&f.input(), q).unwrap().unwrap());
    let probe = r#"setTimeout(() => {
  const m = measure();
  const low = [...document.querySelectorAll("nav a, .threads a")].filter(a => a.getBoundingClientRect().height < 44).length;
  report({vw: m.vw, bad: m.bad, low, wide: document.documentElement.scrollWidth});
}, 200);"#;
    for page in [f.html(), thread] {
        assert!(page.contains("width=device-width") && page.contains("mobile-web-app-capable"));
        let Some(r) = crate::hub::dash::tests::probe_page(&page, probe, 320, 640) else {
            return;
        };
        assert_eq!(
            r,
            serde_json::json!({"vw": 320, "bad": [], "low": 0, "wide": 320})
        );
    }
}

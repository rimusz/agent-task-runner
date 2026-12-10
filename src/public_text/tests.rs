use super::*;
use std::io::Write;
use std::process::{Command, Stdio};

// Fixtures are built at run time: written out whole, this file would trip
// the very check it tests.
fn tailnet_name() -> String {
    format!("host-q.{}.ts.net", ["tail", "9q8w"].concat())
}
fn tailnet_ip() -> String {
    format!("100.{}.3.4", 101)
}
fn home_dir() -> String {
    format!("/Users/{}/src/app", "bob")
}
fn rule_id() -> String {
    format!("E-{}-{}", "OPS-GATE", 1234)
}
fn chat_key() -> String {
    format!("tg{}-17", 987_654_321)
}

/// Text with one of each internal detail atr must not publish.
fn leaky() -> String {
    format!(
        "Ran on {} ({}) in {}; see {} for task {}. Host host-q said hi.",
        tailnet_name(),
        tailnet_ip(),
        home_dir(),
        rule_id(),
        chat_key()
    )
}

fn names() -> Vec<String> {
    names_of("host-q.lan")
}

/// Exit code of `tests/public-hygiene.sh --stdin` on `text`, with no local
/// deny-list so the result does not depend on the machine.
fn hygiene(text: &str) -> i32 {
    let root = env!("CARGO_MANIFEST_DIR");
    let mut child = Command::new("sh")
        .arg(format!("{root}/tests/public-hygiene.sh"))
        .arg("--stdin")
        .env("PUBLIC_HYGIENE_LOCAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("run tests/public-hygiene.sh");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    child.wait().unwrap().code().unwrap_or(-1)
}

#[test]
fn every_internal_detail_is_replaced() {
    let out = scrub_with(&leaky(), &names());
    assert_eq!(
        out,
        "Ran on <host> (<tailnet-ip>) in ~/src/app; see <rule-id> for task tg<chat-id>-17. Host <host> said hi."
    );
    assert_eq!(scrub_with(&out, &names()), out, "idempotent");
}

#[test]
fn ordinary_text_is_left_alone() {
    for s in [
        "src/review_lane.rs:113 fn comment_body",
        "100.63.1.2 and 100.128.0.1 are outside the tailnet range",
        "E-1234 and E-ABC are not rule ids; nor is XE-ABC-1234",
        "tg12345 is a fixture key; stg1234567 is not a key",
        "/home and /Users/ alone; ~/x; a/Users/bob is not a home folder",
        "host-quick and ghost-q are other words",
        "café 100.64.1.2x ünïcode",
    ] {
        assert_eq!(scrub_with(s, &names()), s, "{s}");
    }
}

#[test]
fn host_names_are_whole_words_in_any_case() {
    let n = names();
    assert_eq!(n, vec!["host-q.lan".to_string(), "host-q".to_string()]);
    assert_eq!(
        scrub_with("HOST-Q, host-q.lan and (host-q)", &n),
        "<host>, <host> and (<host>)"
    );
    assert!(names_of("localhost").is_empty());
    assert!(names_of("ab").is_empty());
    assert_eq!(
        scrub_names_as("retried on host-q: down", &n, "<worker>"),
        "retried on <worker>: down"
    );
}

#[test]
fn tailnet_names_go_whole_even_inside_urls() {
    let url = format!("http://{}:8080/status", tailnet_name());
    assert_eq!(scrub_with(&url, &[]), "http://<host>:8080/status");
    let bare = format!("{}.ts.net", ["tail", "abcd"].concat());
    assert_eq!(scrub_with(&bare, &[]), "<host>");
}

/// The bodies atr builds pass the public hygiene check even when the model
/// text, the task brief and the key carry internal details; the same text
/// unscrubbed fails it, so the check is really looking.
#[test]
fn generated_public_bodies_pass_the_public_hygiene_check() {
    assert_eq!(hygiene(&leaky()), 1, "the fixture must trip the check");

    let review = crate::review_lane::comment_body(
        "review-cli",
        "abc1234",
        crate::review_lane::Verdict::Changes,
        &leaky(),
    );
    let mut task = crate::db::Task {
        key: chat_key(),
        title: format!("Fix {}", rule_id()),
        provider: Some("claude".into()),
        issue: Some(7),
        ..Default::default()
    };
    let pr = crate::output::pr_body(&task, &leaky(), " a.rs | 2 +-\n", &leaky());
    let commit = crate::output::commit_message(&task);
    let title = crate::output::pr_title(&task);
    task.title.clear();
    let bare_title = crate::output::pr_title(&task);
    let comment = crate::triage::public_comment_body(&leaky(), 4000);
    for (what, body) in [
        ("review lane comment", review),
        ("pull request body", pr),
        ("commit message", commit),
        ("pull request title", title),
        ("pull request title from the key", bare_title),
        ("issue comment", comment),
    ] {
        assert_eq!(hygiene(&body), 0, "{what} leaks:\n{body}");
    }
}

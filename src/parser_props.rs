//! Property tests for the parsers (#557).
//!
//! The parsers read text atr does not write: an agent's final answer (the
//! `VERDICT:` line of a proof or review lane, the driver review JSON, the
//! proof credit file), provider stdout (JSONL events), GitHub labels and the
//! config file. Each property below says what must hold for *any* input: the
//! parser never panics, and a well-formed input always gives the answer the
//! doc comment promises, whatever surrounds it.
//!
//! The same parsers have cargo-fuzz targets under `fuzz/` (not built by
//! default, not run in CI; see `fuzz/README.md`).

use crate::lane_result::parse_proof;
use crate::lane_verdict::{self, Verdict as ProofVerdict};
use crate::proof_attempt::may_run_a_suite;
use crate::providers::{self, ParsedEvent};
use crate::review::{self, Verdict as ReviewVerdict};
use crate::review_lane::{self, Verdict as LaneVerdict};
use proptest::prelude::*;
use serde_json::{json, Map, Value};

/// Provider kinds atr parses output for.
const KINDS: &[&str] = &["claude", "grok", "cursor", "codex", "opencode", "agy", ""];

/// Keys the provider parsers look at, so random JSON reaches the deep paths.
const EVENT_KEYS: &[&str] = &[
    "type",
    "event",
    "subtype",
    "session_id",
    "sessionId",
    "thread_id",
    "conversation_id",
    "usage",
    "result",
    "response",
    "text",
    "error",
    "message",
    "data",
    "is_error",
    "status",
    "state",
    "step_update",
    "init",
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "cache_read_tokens",
    "total_cost_usd",
    "cost_usd",
    "stats",
    "models",
    "tokens",
    "part",
    "info",
    "inputTokens",
    "outputTokens",
    "modelUsage",
];

/// Values of `type` / `event` / `state` / `status` the parsers branch on.
const EVENT_WORDS: &[&str] = &[
    "result",
    "error",
    "turn.failed",
    "turn.completed",
    "thread.started",
    "text",
    "message",
    "tool_use",
    "init",
    "step_update",
    "user",
    "DONE",
    "ACTIVE",
    "SUCCESS",
    "FAILED",
    "success",
    "error_max_turns",
    "step_finish",
];

/// Text that is mostly prose but often carries the words and marks the
/// verdict parsers care about.
fn answer_text() -> impl Strategy<Value = String> {
    let piece = prop_oneof![
        3 => any::<String>(),
        2 => "[a-zA-Z0-9 .,:=/()-]{0,24}",
        1 => prop::sample::select(vec![
            "VERDICT", "verdict", "Verdict:", "PASS", "FAIL", "FLAKY", "NOT PROVEN", "CHANGES",
            "**", "`", "> ", "# ", "- ", "\n", "\r\n", "3/5", "0/4", "7/7", "é", "🐛", "LOOPS",
            "loop1", "full", "{", "}", "```json", "```",
        ])
        .prop_map(str::to_string),
    ];
    prop::collection::vec(piece, 0..12).prop_map(|v| v.concat())
}

/// Random ASCII case, so a case-insensitive parser sees every mix.
fn mixed_case(word: &'static str) -> impl Strategy<Value = String> {
    prop::collection::vec(any::<bool>(), word.len()).prop_map(move |flips| {
        word.chars()
            .zip(flips)
            .map(|(c, up)| {
                if up {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect()
    })
}

/// A line of text with no newline in it.
fn one_line() -> impl Strategy<Value = String> {
    any::<String>().prop_map(|s| s.replace(['\n', '\r'], " "))
}

/// Arbitrary JSON, biased toward provider event shapes. Integers only, so
/// a value survives a text round trip unchanged.
fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<u32>().prop_map(Value::from),
        any::<String>().prop_map(Value::from),
        prop::sample::select(EVENT_WORDS).prop_map(Value::from),
    ];
    leaf.prop_recursive(4, 48, 6, |inner| {
        let key = prop_oneof![
            4 => prop::sample::select(EVENT_KEYS).prop_map(str::to_string),
            1 => "[a-z_]{1,8}",
        ];
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::vec((key, inner), 0..6)
                .prop_map(|kv| Value::Object(kv.into_iter().collect::<Map<_, _>>())),
        ]
    })
}

// ---------------------------------------------------------------- VERDICT line

fn proof_verdict() -> impl Strategy<Value = (ProofVerdict, &'static str)> {
    prop::sample::select(vec![
        (ProofVerdict::Pass, "PASS"),
        (ProofVerdict::Pass, "PASSED"),
        (ProofVerdict::Fail, "FAIL"),
        (ProofVerdict::Fail, "FAILED"),
        (ProofVerdict::Flaky, "FLAKY"),
        (ProofVerdict::NotProven, "NOT PROVEN"),
        (ProofVerdict::NotProven, "NOT_PROVEN"),
        (ProofVerdict::NotProven, "NOT-PROVEN"),
        (ProofVerdict::NotProven, "UNPROVEN"),
    ])
}

/// A `VERDICT: <word>` line in one of the shapes agents write.
fn verdict_line() -> impl Strategy<Value = (ProofVerdict, String)> {
    (
        proof_verdict(),
        "[#>*+_`| -]{0,4}",
        mixed_case("verdict"),
        "[*_` ]{0,3}",
        prop::sample::select(vec![":", "="]),
        "[*_` ]{0,3}",
        // Anything may follow the word, as long as the word stays whole.
        one_line().prop_filter("word stays whole", |t| {
            !t.chars().next().is_some_and(char::is_alphanumeric)
        }),
    )
        .prop_flat_map(|((v, word), lead, head, m1, sep, m2, tail)| {
            mixed_case(word).prop_map(move |w| (v, format!("{lead}{head}{m1}{sep}{m2}{w}{tail}")))
        })
}

/// Text that is one shell word inside single quotes.
fn quotable() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 |;&()$<>#\"\\\\\n]{0,40}"
}

proptest! {
    #[test]
    fn shell_commands_never_panic(
        cmd in "([a-z ]|\\$\\(|\\)|<<|['\"`\\\\\n;|&#(]|\\PC){0,120}"
    ) {
        let _ = may_run_a_suite(&cmd);
    }

    #[test]
    fn shell_quoted_text_and_here_documents_are_not_commands(text in quotable()) {
        prop_assert!(!may_run_a_suite(&format!("echo '{text}'")), "{text:?}");
        let doc = format!("cat > n.md <<'END_OF_NOTE'\n{text}\nEND_OF_NOTE\nls");
        prop_assert!(!may_run_a_suite(&doc), "{doc:?}");
    }

    #[test]
    fn shell_wrappers_keep_what_the_command_does(
        text in quotable(),
        (cmd, runs) in prop_oneof![Just(("maestro test", true)), Just(("cat", false))],
        (open, close) in prop_oneof![
            Just(("", "")), Just(("command ", "")), Just(("A=1 sudo ", "")),
            Just(("cd x && ", " | tail")), Just(("echo \"$(", ")\"")),
            Just(("if ", "; then ls; fi")), Just(("cat <<E\nx\nE\n", "")),
        ],
    ) {
        let text = text.replace(['(', ')'], "");
        let line = format!("{open}{cmd} '{text}'{close}");
        prop_assert_eq!(may_run_a_suite(&line), runs, "{:?}", line);
    }

    #[test]
    fn lane_verdict_never_panics_and_keeps_the_line_short(text in answer_text()) {
        if let Some((_, line)) = lane_verdict::parse(&text) {
            prop_assert!(line.chars().count() <= 200);
            prop_assert!(!line.contains(['*', '`', '\n']));
        }
    }

    #[test]
    fn lane_verdict_last_line_wins(prefix in answer_text(), (v, line) in verdict_line()) {
        let text = format!("{prefix}\n{line}");
        prop_assert_eq!(lane_verdict::parse_written(&text).map(|(v, _)| v), Some(v), "{:?}", text);
    }

    #[test]
    fn lane_verdict_without_flow_lines_is_the_written_one(text in answer_text()) {
        prop_assume!(lane_verdict::flows(&text).is_empty());
        prop_assert_eq!(lane_verdict::parse(&text), lane_verdict::parse_written(&text));
    }

    #[test]
    fn lane_verdict_is_never_less_strict_than_its_flows(
        prefix in answer_text(),
        (_, line) in verdict_line(),
        attempts in prop::collection::vec(prop::collection::vec(any::<bool>(), 1..4), 1..5),
    ) {
        let mut text = format!("{prefix}\n");
        for (i, a) in attempts.iter().enumerate() {
            let words: Vec<&str> = a.iter().map(|p| if *p { "PASS" } else { "FAIL" }).collect();
            text.push_str(&format!("FLOW: f{i} {}\n", words.join(" ")));
        }
        text.push_str(&line);
        let (v, shown) = lane_verdict::parse(&text).unwrap();
        prop_assert!(shown.chars().count() <= 200);
        let written = lane_verdict::parse_written(&text).unwrap().0;
        let worst = lane_verdict::flows_verdict(&lane_verdict::flows(&text)).unwrap();
        use lane_verdict::Verdict::*;
        match (written, worst) {
            (NotProven, _) => prop_assert_eq!(v, NotProven),
            (Fail, _) | (_, Fail) => prop_assert_eq!(v, Fail),
            (Flaky, _) | (_, Flaky) => prop_assert_eq!(v, Flaky),
            _ => prop_assert_eq!(v, Pass),
        }
        // A line atr wrote is read back to the same word.
        if v != written {
            prop_assert_eq!(lane_verdict::parse(&shown).map(|(v, _)| v), Some(v));
            prop_assert_eq!(parse_proof(&shown).map(|(w, _, _)| w), Some(v.as_str().to_string()));
        }
    }

    #[test]
    fn flow_status_with_phase_labels_follows_loop_rules(
        pre in prop::collection::vec(
            (prop::sample::select(vec!["full", "rerun", "re-run", "retry"]), any::<bool>()),
            0..3,
        ),
        loops in prop::collection::vec(any::<bool>(), 1..6),
        post in prop::collection::vec(
            (prop::sample::select(vec!["rerun", "re-run", "retry"]), any::<bool>()),
            0..2,
        ),
        use_plural in any::<bool>(),
    ) {
        use lane_verdict::{FlowStatus, Verdict};
        let word = |p: bool| if p { "PASS" } else { "FAIL" };
        let mut parts: Vec<String> = Vec::new();
        for (lbl, p) in &pre {
            parts.push(format!("{lbl} {}", word(*p)));
        }
        if use_plural {
            parts.push("loops".into());
            for p in &loops {
                parts.push(word(*p).into());
            }
        } else {
            for (i, p) in loops.iter().enumerate() {
                parts.push(format!("loop{} {}", i + 1, word(*p)));
            }
        }
        for (lbl, p) in &post {
            parts.push(format!("{lbl} {}", word(*p)));
        }
        let line = format!("FLOW: checkout {}", parts.join(" "));
        let parsed = lane_verdict::flows(&line);
        prop_assert_eq!(parsed.len(), 1, "{}", line);
        let all_pass = pre.iter().all(|(_, p)| *p)
            && loops.iter().all(|&p| p)
            && post.iter().all(|(_, p)| *p);
        let any_loop_pass = loops.iter().any(|&p| p);
        let want = if all_pass {
            FlowStatus::Pass
        } else if !any_loop_pass {
            FlowStatus::Fail
        } else {
            FlowStatus::Flaky
        };
        prop_assert_eq!(parsed[0].status(), want, "{}", line);
        prop_assert_eq!(&parsed[0].loops, &loops, "{}", line);
        let text = format!("{line}\nVERDICT: PASS");
        let (v, shown) = lane_verdict::parse(&text).unwrap();
        let want_v = match want {
            FlowStatus::Pass => Verdict::Pass,
            FlowStatus::Flaky => Verdict::Flaky,
            FlowStatus::Fail => Verdict::Fail,
        };
        prop_assert_eq!(v, want_v, "{}", text);
        prop_assert_eq!(parse_proof(&shown).map(|(w, _, _)| w), Some(want_v.as_str().into()));
    }

    #[test]
    fn lane_verdict_needs_the_word_verdict(text in answer_text()) {
        prop_assume!(!text.to_ascii_lowercase().contains("verdict"));
        prop_assert_eq!(lane_verdict::parse(&text), None);
    }

    #[test]
    fn lane_verdict_words_round_trip((v, word) in proof_verdict()) {
        prop_assert_eq!(ProofVerdict::from_word(v.as_str()), Some(v));
        prop_assert_eq!(ProofVerdict::from_word(word), Some(v));
    }
}

// --------------------------------------------------------- review lane comment

proptest! {
    #[test]
    fn review_lane_never_panics_and_a_missing_line_is_changes(text in answer_text()) {
        let (v, findings) = review_lane::parse(&text);
        // The review lane drops these marks before it looks for `VERDICT:`,
        // so `V**ERDICT: PASS` is a verdict line.
        let bare: String = text
            .chars()
            .filter(|c| !matches!(c, '*' | '_' | '`' | '#' | '>'))
            .collect();
        if !bare.to_ascii_uppercase().contains("VERDICT") {
            prop_assert_eq!(v, LaneVerdict::Changes);
            prop_assert!(findings.starts_with("No `VERDICT: PASS`"));
        }
    }

    #[test]
    fn review_lane_first_line_decides_and_the_rest_are_findings(
        prose in answer_text(),
        pass in any::<bool>(),
        marks in "[*_`#> ]{0,3}",
        tail in "[ .!0-9()-]{0,10}",
        rest in answer_text(),
    ) {
        // Prose before the verdict line never names a verdict.
        let prose: String = prose
            .lines()
            .filter(|l| {
            let bare: String = l
                .chars()
                .filter(|c| !matches!(c, '*' | '_' | '`' | '#' | '>'))
                .collect();
            !bare.to_ascii_uppercase().contains("VERDICT")
        })
            .collect::<Vec<_>>()
            .join("\n");
        let word = if pass { "pass" } else { "Changes" };
        let text = format!("{prose}\n{marks}VERDICT:{marks} {word}{tail}\n{rest}");
        let (v, findings) = review_lane::parse(&text);
        let want = if pass { LaneVerdict::Pass } else { LaneVerdict::Changes };
        prop_assert_eq!(v, want, "{:?}", text);
        let expected = rest.lines().collect::<Vec<_>>().join("\n");
        prop_assert_eq!(findings, expected.trim());
    }
}

// --------------------------------------------------------- driver review JSON

fn review_json(word: &str, comments: &str) -> Value {
    json!({"verdict": word, "comments": comments})
}

/// The places a provider puts the review object in its output.
fn wrap_review(shape: u8, v: &Value, prose: &str) -> String {
    match shape % 5 {
        0 => v.to_string(),
        1 => format!("{prose}\n```json\n{v:#}\n```\n{prose}"),
        2 => json!({"type": "result", "structured_output": v}).to_string(),
        3 => json!({"structuredOutput": v, "sessionId": "s"}).to_string(),
        _ => json!({"type": "result", "result": v.to_string()}).to_string(),
    }
}

proptest! {
    #[test]
    fn review_verdict_never_panics(text in answer_text()) {
        let _ = review::parse_verdict(&text);
    }

    #[test]
    fn review_verdict_reads_every_output_shape(
        approve in any::<bool>(),
        approve_word in prop::sample::select(vec!["approve", "approved", "lgtm", "ok"]),
        other_word in prop::sample::select(vec!["request_changes", "request-changes", "reject", "changes"]),
        comments in any::<String>(),
        shape in any::<u8>(),
        prose in "[a-zA-Z .,]{0,40}",
    ) {
        let word = if approve { approve_word } else { other_word };
        let text = wrap_review(shape, &review_json(word, &comments), &prose);
        let want = if approve {
            ReviewVerdict::Approve
        } else {
            ReviewVerdict::RequestChanges(comments.trim().to_string())
        };
        prop_assert_eq!(review::parse_verdict(&text).ok(), Some(want), "{}", text);
    }
}

// ------------------------------------------------------------ proof summaries

fn count_rule(n: u32, m: u32) -> &'static str {
    if n == m {
        "PASS"
    } else if n == 0 {
        "FAIL"
    } else {
        "FLAKY"
    }
}

proptest! {
    #[test]
    fn proof_result_never_panics(text in answer_text()) {
        if let Some((word, n, m)) = parse_proof(&text) {
            prop_assert!(["PASS", "FAIL", "FLAKY", "NOT PROVEN"].contains(&word.as_str()));
            prop_assert_eq!(n.is_some(), m.is_some());
            if let (Some(n), Some(m)) = (n, m) {
                prop_assert!(m > 0 && n <= m);
                prop_assert_eq!(word.as_str(), count_rule(n, m));
            }
        }
    }

    #[test]
    fn proof_result_loop_count_beats_the_word(
        prose in "[a-z .\n]{0,60}",
        word in prop::sample::select(vec!["PASS", "FAIL", "FLAKY"]),
        (m, n) in (1u32..500).prop_flat_map(|m| (Just(m), 0..=m)),
        verdict_line in any::<bool>(),
    ) {
        let line = if verdict_line {
            format!("VERDICT: {word} {n}/{m} loops")
        } else {
            format!("Proof: {word} ({n}/{m})")
        };
        let got = parse_proof(&format!("{prose}\n{line}"));
        prop_assert_eq!(got, Some((count_rule(n, m).to_string(), Some(n), Some(m))));
    }

    #[test]
    fn proof_result_not_proven_wins_over_earlier_passes(
        before in "[A-Z /0-9\n]{0,80}",
        after in "[a-z .]{0,30}",
    ) {
        let text = format!("{before}\nPASS 5/5\nVERDICT: NOT PROVEN {after}");
        prop_assert_eq!(parse_proof(&text), Some(("NOT PROVEN".to_string(), None, None)));
    }
}

// ------------------------------------------------------- proof credit lines

fn credit_line(suite: &'static [&'static str]) -> impl Strategy<Value = String> {
    let flow = prop::sample::select(suite).prop_flat_map(mixed_case);
    let phase = prop_oneof![
        mixed_case("full"),
        (0u32..4).prop_map(|n| format!("loop{n}")),
        Just("loopx".to_string()),
    ];
    prop_oneof![
        4 => (
            prop::sample::select(vec!["PASS", "pass", "Passed", "FAIL", "failed"]),
            phase,
            prop::sample::select(vec![" ", ":", "  "]),
            flow,
        )
            .prop_map(|(w, p, sep, f)| format!("{w} {p}{sep}{f}")),
        1 => (0u32..20, prop::option::of(0.0f64..90.0))
            .prop_map(|(n, m)| match m {
                Some(m) => format!("LOOPS {n} {m}min"),
                None => format!("loops {n}"),
            }),
        1 => one_line(),
    ]
}

/// What `parse_progress` must find: the last word per flow run, and the
/// count (and minutes) of the last `LOOPS <n>` line with `n > 0`.
type CreditModel = (Vec<String>, Vec<String>, Option<u32>, Option<f64>);

fn credit_model(lines: &[String], suite: &[String]) -> CreditModel {
    let mut last: std::collections::BTreeMap<String, bool> = Default::default();
    let (mut loops, mut minutes) = (None, None);
    for line in lines {
        let words: Vec<&str> = line
            .split(|c: char| c.is_whitespace() || c == ':')
            .filter(|w| !w.is_empty())
            .collect();
        if words
            .first()
            .is_some_and(|w| w.eq_ignore_ascii_case("loops"))
        {
            if let Some(n) = words
                .get(1)
                .and_then(|w| w.parse::<u32>().ok())
                .filter(|n| *n > 0)
            {
                loops = Some(n);
                minutes = words
                    .get(2)
                    .and_then(|w| w.trim_end_matches("min").parse::<f64>().ok())
                    .filter(|m| m.is_finite() && *m >= 0.0);
            }
            continue;
        }
        let pass = match words.first().map(|w| w.to_ascii_lowercase()).as_deref() {
            Some("pass" | "passed") => true,
            Some("fail" | "failed") => false,
            _ => continue,
        };
        let phase = match words.get(1).map(|w| w.to_ascii_lowercase()) {
            Some(p) if p == "full" => p,
            Some(p) => match p.strip_prefix("loop").and_then(|n| n.parse::<u32>().ok()) {
                Some(n) if n > 0 => format!("loop{n}"),
                _ => continue,
            },
            None => continue,
        };
        let Some(flow) = words
            .get(2)
            .and_then(|f| suite.iter().find(|s| s.eq_ignore_ascii_case(f)))
        else {
            continue;
        };
        last.insert(format!("{phase}:{flow}"), pass);
    }
    let pick = |want: bool| {
        last.iter()
            .filter(|(_, p)| **p == want)
            .map(|(k, _)| k.clone())
            .collect()
    };
    (pick(true), pick(false), loops, minutes)
}

const SUITE: &[&str] = &["login", "checkout", "Search"];

proptest! {
    #[test]
    fn proof_credit_last_line_per_flow_run_wins(
        lines in prop::collection::vec(credit_line(SUITE), 0..24),
    ) {
        let suite: Vec<String> = SUITE.iter().map(|s| s.to_string()).collect();
        let p = crate::proof_credit::parse_progress(&lines.join("\n"), &suite);
        let (passed, failed, loops, minutes) = credit_model(&lines, &suite);
        prop_assert_eq!(p.passed.iter().cloned().collect::<Vec<_>>(), passed);
        prop_assert_eq!(p.failed.iter().cloned().collect::<Vec<_>>(), failed);
        prop_assert_eq!(p.loops, loops);
        prop_assert_eq!(p.loop_minutes, minutes);
    }

    #[test]
    fn proof_credit_never_panics(text in answer_text()) {
        let suite: Vec<String> = SUITE.iter().map(|s| s.to_string()).collect();
        let p = crate::proof_credit::parse_progress(&text, &suite);
        prop_assert!(p.passed.is_disjoint(&p.failed));
    }
}

// ------------------------------------------------------ provider JSONL output

/// Recorded provider output and the kind it was recorded from.
const FIXTURES: &[(&str, &str)] = &[
    (
        "agy",
        include_str!("../tests/fixtures/usage/agy-first.json"),
    ),
    (
        "agy",
        include_str!("../tests/fixtures/usage/agy-resume.jsonl"),
    ),
    (
        "agy",
        include_str!("../tests/fixtures/usage/agy-tools.jsonl"),
    ),
    (
        "claude",
        include_str!("../tests/fixtures/usage/claude.json"),
    ),
    (
        "codex",
        include_str!("../tests/fixtures/usage/codex-completed.json"),
    ),
    (
        "codex",
        include_str!("../tests/fixtures/usage/codex-failed.json"),
    ),
    (
        "codex",
        include_str!("../tests/fixtures/usage/codex-started.json"),
    ),
    (
        "cursor",
        include_str!("../tests/fixtures/usage/cursor.json"),
    ),
    ("grok", include_str!("../tests/fixtures/usage/grok.json")),
];

proptest! {
    #[test]
    fn provider_line_never_panics(kind in prop::sample::select(KINDS), line in answer_text()) {
        let _ = providers::parse_line(kind, &line);
        let _ = providers::parse_blob(kind, &line);
        let _ = crate::live_state::stream_line_waits(kind, &line);
    }

    #[test]
    fn provider_value_never_panics_and_matches_its_line(
        kind in prop::sample::select(KINDS),
        v in json_value(),
    ) {
        let ev = providers::parse_value(kind, &v);
        prop_assert_eq!(providers::parse_line(kind, &v.to_string()), ev.clone());
        prop_assert_eq!(providers::parse_line(kind, &format!("  {v:#}\r")), ev);
    }

    #[test]
    fn provider_stream_ignores_noise_lines_and_crlf(
        (kind, text) in prop::sample::select(FIXTURES),
        noise in prop::collection::vec("x[a-zA-Z {}:,\"]{0,30}", 0..6),
        at in prop::collection::vec(any::<prop::sample::Index>(), 0..6),
        crlf in any::<bool>(),
    ) {
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        for (n, i) in noise.into_iter().zip(at) {
            let pos = i.index(lines.len() + 1);
            lines.insert(pos, n);
        }
        let joined = lines.join(if crlf { "\r\n" } else { "\n" });
        prop_assert_eq!(
            providers::sum_blob_usage(kind, &joined),
            providers::sum_blob_usage(kind, text),
            "{}",
            joined
        );
        let events = |t: &str| -> Vec<ParsedEvent> {
            t.lines().filter_map(|l| providers::parse_line(kind, l)).collect()
        };
        prop_assert_eq!(events(&joined), events(text));
    }
}

// ------------------------------------------------------------- labels

proptest! {
    #[test]
    fn config_labels_are_trimmed_unique_and_stable(raw in answer_text()) {
        let labels = crate::config::parse_labels(&raw);
        for (i, l) in labels.iter().enumerate() {
            prop_assert!(!l.is_empty() && !l.contains(','));
            prop_assert_eq!(l.trim(), l.as_str());
            prop_assert!(!labels[..i].iter().any(|o| o.eq_ignore_ascii_case(l)));
        }
        // Every non-empty piece is matched by one label.
        for piece in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            prop_assert!(labels.iter().any(|l| l.eq_ignore_ascii_case(piece)));
        }
        prop_assert_eq!(crate::config::parse_labels(&labels.join(",")), labels);
    }

    #[test]
    fn task_labels_never_panic(labels in prop::collection::vec(answer_text(), 0..6)) {
        let joined = labels.join(",");
        let _ = crate::task::needs_from_labels(&labels);
        let _ = crate::task::overrides_from_labels(&labels);
        let _ = crate::task::task_needs(&joined, &joined);
        let _ = crate::hub::router::difficulty_from_labels(&labels);
        let _ = crate::proof_scope::pr_from_labels(&joined);
        for l in &labels {
            let _ = crate::hub_config::lane_of_label(l);
        }
    }

    #[test]
    fn task_label_overrides_read_any_case(
        provider_head in mixed_case("provider:"),
        model_head in mixed_case("model:"),
        provider in "[a-z][a-z0-9-]{0,12}",
        model in "[a-z0-9.-]{1,16}",
        other in prop::collection::vec("[a-z:-]{0,12}", 0..4),
    ) {
        let mut labels: Vec<String> = other
            .into_iter()
            .filter(|l| {
                let l = l.to_ascii_lowercase();
                !l.starts_with("provider:") && !l.starts_with("model:")
            })
            .collect();
        labels.push(format!(" {model_head} {model} "));
        labels.push(format!("{provider_head}{provider}"));
        prop_assert_eq!(
            crate::task::overrides_from_labels(&labels),
            (Some(provider), Some(model))
        );
    }

    #[test]
    fn proof_pr_label_is_found_among_others(
        n in 1u64..1_000_000,
        head in prop::sample::select(vec!["pr-", "PR-", "pr:", "Pr:"]),
        other in prop::collection::vec("[a-z:🐛é ]{0,10}", 0..4),
    ) {
        let mut labels: Vec<String> = other
            .into_iter()
            .filter(|l| !l.to_ascii_lowercase().contains("pr"))
            .collect();
        labels.push(format!("{head}{n}"));
        prop_assert_eq!(crate::proof_scope::pr_from_labels(&labels.join(", ")), Some(n));
    }

    #[test]
    fn task_needs_parse_dedupes_and_rejects_unknown(
        items in prop::collection::vec("[a-zA-Z, ]{0,20}", 0..4),
    ) {
        match crate::task::parse_needs(&items) {
            Ok(needs) => {
                for (i, n) in needs.iter().enumerate() {
                    prop_assert!(crate::task::KNOWN_NEEDS.contains(&n.as_str()));
                    prop_assert!(!needs[..i].contains(n));
                }
            }
            Err(_) => {
                let unknown = items
                    .iter()
                    .flat_map(|i| i.split(|c: char| c == ',' || c.is_whitespace()))
                    .filter(|w| !w.is_empty())
                    .any(|w| !crate::task::KNOWN_NEEDS.contains(&w.to_ascii_lowercase().as_str()));
                prop_assert!(unknown);
            }
        }
    }
}

// ------------------------------------------------------------- config values

proptest! {
    #[test]
    fn durations_parse_what_they_format(secs in 0u64..10_000_000, ms in any::<u32>()) {
        use crate::duration::{format_duration, parse_duration};
        use std::time::Duration;
        let d = Duration::from_secs(secs);
        prop_assert_eq!(parse_duration(&format_duration(d)).unwrap(), d);
        prop_assert_eq!(
            parse_duration(&format!(" {ms}ms ")).unwrap(),
            Duration::from_millis(ms.into())
        );
    }

    #[test]
    fn durations_and_sizes_never_panic(raw in answer_text()) {
        let _ = crate::duration::parse_duration(&raw);
        let _ = crate::duration::parse_bytes(&raw);
    }

    #[test]
    fn sizes_scale_by_their_unit(
        n in 0u64..1_000_000,
        (unit, mult) in prop::sample::select(vec![
            ("", 1u64), ("b", 1), ("k", 1024), ("KB", 1024), ("m", 1 << 20), ("Mb", 1 << 20),
            ("g", 1 << 30), ("GB", 1 << 30),
        ]),
    ) {
        prop_assert_eq!(crate::duration::parse_bytes(&format!("{n}{unit}")).unwrap(), n * mult);
    }

    #[test]
    fn config_enums_parse_their_own_names(
        pad in "[ \t]{0,2}",
        upper in any::<bool>(),
        i in any::<prop::sample::Index>(),
    ) {
        use crate::config::TaskEndGc;
        use crate::task::{OutputKind, SourceKind, WorkspaceKind};
        let shown = |s: &str| {
            let s = if upper { s.to_ascii_uppercase() } else { s.to_string() };
            format!("{pad}{s}{pad}")
        };
        let gc = *i.get(&[TaskEndGc::Off, TaskEndGc::Delivered, TaskEndGc::Save]);
        prop_assert_eq!(TaskEndGc::parse(&shown(gc.as_str())).unwrap(), gc);
        let ws = *i.get(&[WorkspaceKind::Git, WorkspaceKind::Dir, WorkspaceKind::None]);
        prop_assert_eq!(WorkspaceKind::parse(&shown(ws.as_str())).unwrap(), ws);
        let out = *i.get(&[
            OutputKind::Reply, OutputKind::PullRequest, OutputKind::IssueComment,
            OutputKind::Branch, OutputKind::Patch, OutputKind::Text, OutputKind::Webhook,
            OutputKind::Triage,
        ]);
        prop_assert_eq!(OutputKind::parse(&shown(out.as_str())).unwrap(), out);
        let src = *i.get(&[
            SourceKind::Github, SourceKind::Mcp, SourceKind::Cli, SourceKind::Http,
            SourceKind::Telegram, SourceKind::Slack, SourceKind::Inbox,
        ]);
        prop_assert_eq!(SourceKind::parse(&shown(src.as_str())).unwrap(), src);
    }
}

// ------------------------------------------------------------- config file

const PROVIDER: &str = "[[provider]]\nname = \"claude\"\nkind = \"claude\"\ncli = \"/bin/true\"\n";

/// Sections and keys of `config.toml`, so random files reach the checks.
const CONFIG_KEYS: &[&str] = &[
    "github",
    "label",
    "labels",
    "repo",
    "repos",
    "provider",
    "providers",
    "name",
    "kind",
    "cli",
    "args",
    "hub",
    "telegram",
    "assistant",
    "dashboard",
    "bind",
    "gc",
    "on_task_end",
    "log",
    "max_bytes",
    "keep",
    "poll_interval",
    "run_timeout",
    "verify",
    "notify",
    "tui",
    "scheduler",
    "slots",
    "tokens",
    "enabled",
    "model",
];

fn toml_value() -> impl Strategy<Value = toml::Value> {
    let leaf = prop_oneof![
        any::<bool>().prop_map(toml::Value::Boolean),
        any::<i64>().prop_map(toml::Value::Integer),
        any::<String>().prop_map(toml::Value::String),
        "[0-9]{1,3}[smhd]?".prop_map(toml::Value::String),
        prop::sample::select(CONFIG_KEYS).prop_map(|s| toml::Value::String(s.into())),
    ];
    leaf.prop_recursive(3, 32, 6, |inner| {
        let key = prop_oneof![
            4 => prop::sample::select(CONFIG_KEYS).prop_map(str::to_string),
            1 => "[a-z_]{1,8}",
        ];
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(toml::Value::Array),
            prop::collection::vec((key, inner), 0..6)
                .prop_map(|kv| toml::Value::Table(kv.into_iter().collect())),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn config_file_never_panics(text in answer_text()) {
        let _ = crate::config::parse_config_toml(&text);
    }

    #[test]
    fn config_tables_never_panic(table in prop::collection::btree_map(
        prop::sample::select(CONFIG_KEYS).prop_map(str::to_string),
        toml_value(),
        0..6,
    )) {
        let table: toml::Table = table.into_iter().collect();
        if let Ok(text) = toml::to_string(&table) {
            let _ = crate::config::parse_config_toml(&text);
            let _ = crate::config::parse_config_toml(&format!("{PROVIDER}{text}"));
        }
    }

    #[test]
    fn config_github_label_is_kept_as_written(raw in any::<String>()) {
        let label = toml::Value::String(raw.clone());
        let text = format!("[github]\nenabled = false\nlabel = {label}\n\n{PROVIDER}");
        let cfg = crate::config::parse_config_toml(&text).unwrap();
        prop_assert_eq!(&cfg.github.label, &raw);
        prop_assert_eq!(
            crate::config::parse_labels(&cfg.github.label),
            crate::config::parse_labels(&raw)
        );
    }
}

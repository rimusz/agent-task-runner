//! The verdict line a proof/test lane ends its final message with (#362).
//!
//! A proof lane (`atr:test`, `atr:<worker>:ios`, `atr:<worker>:android`, see
//! `slots::is_proof_lane`) is told in its prompt (`prompt::proof_preauth`) to
//! end its final message with `VERDICT: PASS|FAIL|FLAKY|NOT PROVEN`. A green
//! run only means the agent answered; the verdict says whether the lane
//! proved anything. The worker parses it from the task's result and shows it
//! on `/status` (`tasks[].verdict`, `tasks[].verdict_line`); the hub passes a
//! proof lane only on `PASS`.

/// What a proof lane's agent said about its own run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    Flaky,
    NotProven,
}

impl Verdict {
    /// The word as it is shown on `/status` and in the hub's reasons.
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Flaky => "FLAKY",
            Verdict::NotProven => "NOT PROVEN",
        }
    }

    /// The inverse of [`Self::as_str`], case-insensitive. Also takes the
    /// spellings [`parse`] accepts after `VERDICT:`.
    pub fn from_word(word: &str) -> Option<Self> {
        word_at_start(word).map(|(v, _)| v)
    }

    /// The run outcome a proof lane's clean run is stored under (#685);
    /// `None` for `PASS`, which keeps the run's own (`success`, `checked`).
    /// None of these is a failed *run*: the hub reads such a lane by its
    /// verdict, so they stay out of `hub::policy::FAIL_OUTCOMES`.
    pub fn outcome(self) -> Option<&'static str> {
        match self {
            Verdict::Pass => None,
            Verdict::Fail => Some("proof_failed"),
            Verdict::Flaky => Some("proof_flaky"),
            Verdict::NotProven => Some("not_proven"),
        }
    }

    /// The inverse of [`Self::outcome`]: `None` for any other run outcome.
    pub fn from_outcome(outcome: &str) -> Option<Self> {
        [Verdict::Fail, Verdict::Flaky, Verdict::NotProven]
            .into_iter()
            .find(|v| v.outcome() == Some(outcome.trim()))
    }
}

/// The outcome of a proof lane run that ended with `outcome` and said `text`
/// (#685). Only a clean end (`success`, or `checked` for a check-only task)
/// is judged: exit 0 means the agent answered, the verdict says what it
/// proved. No verdict line is `not_proven`, as on the hub. Any other outcome
/// is kept.
pub fn lane_outcome<'a>(outcome: &'a str, text: &str) -> &'a str {
    if !matches!(outcome, "success" | "checked") {
        return outcome;
    }
    parse(text)
        .map_or(Verdict::NotProven, |(v, _)| v)
        .outcome()
        .unwrap_or(outcome)
}

/// How a `finished` notification names a proof lane that did not pass:
/// `outcome=proof_flaky`. [`noted_in`] reads it back.
pub fn finish_note(outcome: Option<&str>) -> String {
    outcome
        .and_then(Verdict::from_outcome)
        .and_then(Verdict::outcome)
        .map(|o| format!(" outcome={o}"))
        .unwrap_or_default()
}

/// The verdict a `finished` notification body names, if any.
pub fn noted_in(body: &str) -> Option<Verdict> {
    body.lines()
        .next()?
        .split_whitespace()
        .filter_map(|w| w.strip_prefix("outcome="))
        .find_map(Verdict::from_outcome)
}

/// Longest verdict line kept for `/status` and the hub's reasons.
const MAX_LINE: usize = 200;

/// The last verdict line of `text`: the verdict and the line as written
/// (markdown removed, at most 200 characters). `None` when no line says
/// `VERDICT: <PASS|FAIL|FLAKY|NOT PROVEN>`.
///
/// A line counts when, after list, quote, heading and emphasis marks, it
/// starts with `verdict` (any case), then `:` or `=` (emphasis may sit
/// around either), then the word: `PASS`/`PASSED`, `FAIL`/`FAILED`,
/// `FLAKY`, `NOT PROVEN` (also `NOT_PROVEN`, `NOT-PROVEN`, `UNPROVEN`).
/// Anything may follow the word (`VERDICT: PASS 48/48`). A verdict line
/// with another word is ignored, and so is prose that only mentions one
/// ("the lane is still NOT PROVEN"). Several lines: the last one wins.
pub fn parse(text: &str) -> Option<(Verdict, String)> {
    text.lines().rev().find_map(parse_line)
}

fn parse_line(raw: &str) -> Option<(Verdict, String)> {
    const LEAD: &[char] = &['#', '>', '-', '*', '+', '_', '`', '|', ' ', '\t'];
    const MARK: &[char] = &['*', '_', '`', ' ', '\t'];
    let line = raw.trim().trim_start_matches(LEAD);
    let head = line.get(..7)?;
    if !head.eq_ignore_ascii_case("verdict") {
        return None;
    }
    let rest = line[7..].trim_start_matches(MARK);
    let rest = rest.strip_prefix(':').or_else(|| rest.strip_prefix('='))?;
    let rest = rest.trim_start_matches(MARK);
    let (v, _) = word_at_start(rest)?;
    let shown: String = line
        .trim_end_matches(MARK)
        .replace(['*', '`'], "")
        .chars()
        .take(MAX_LINE)
        .collect();
    Some((v, shown.trim().to_string()))
}

/// The verdict word `s` starts with and what follows it.
fn word_at_start(s: &str) -> Option<(Verdict, &str)> {
    const WORDS: &[(&str, Verdict)] = &[
        ("NOT PROVEN", Verdict::NotProven),
        ("NOT_PROVEN", Verdict::NotProven),
        ("NOT-PROVEN", Verdict::NotProven),
        ("UNPROVEN", Verdict::NotProven),
        ("PASSED", Verdict::Pass),
        ("PASS", Verdict::Pass),
        ("FAILED", Verdict::Fail),
        ("FAIL", Verdict::Fail),
        ("FLAKY", Verdict::Flaky),
    ];
    let s = s.trim();
    WORDS.iter().find_map(|(w, v)| {
        let head = s.get(..w.len())?;
        if !head.eq_ignore_ascii_case(w) {
            return None;
        }
        let tail = &s[w.len()..];
        // A whole word: `PASSING` or `FLAKYNESS` is not a verdict.
        if tail.chars().next().is_some_and(|c| c.is_alphanumeric()) {
            return None;
        }
        Some((*v, tail))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clean_run_takes_its_outcome_from_the_verdict() {
        for clean in ["success", "checked"] {
            assert_eq!(lane_outcome(clean, "VERDICT: PASS 5/5"), clean);
            assert_eq!(lane_outcome(clean, "VERDICT: FAIL"), "proof_failed");
            assert_eq!(lane_outcome(clean, "VERDICT: FLAKY 2/3"), "proof_flaky");
            assert_eq!(lane_outcome(clean, "VERDICT: NOT PROVEN"), "not_proven");
            assert_eq!(lane_outcome(clean, "all good"), "not_proven");
            assert_eq!(lane_outcome(clean, ""), "not_proven");
        }
        // A run that did not end cleanly keeps what stopped it.
        for o in ["failed", "stalled", "verify_failed", "proof_hard_fail"] {
            assert_eq!(lane_outcome(o, "VERDICT: PASS"), o);
            assert_eq!(lane_outcome(o, "VERDICT: FLAKY"), o);
        }
    }

    #[test]
    fn verdict_outcomes_read_back_and_are_not_failed_runs() {
        for v in [Verdict::Fail, Verdict::Flaky, Verdict::NotProven] {
            let o = v.outcome().unwrap();
            assert_eq!(Verdict::from_outcome(o), Some(v));
            assert!(!crate::hub::is_fail_outcome(o), "{o}");
            assert!(!crate::kill_switch::is_failure_outcome(o), "{o}");
            let body = format!("finished k provider=p{}", finish_note(Some(o)));
            assert_eq!(noted_in(&body), Some(v));
        }
        assert_eq!(Verdict::from_outcome("success"), None);
        assert_eq!(finish_note(Some("success")), "");
        assert_eq!(noted_in("finished k provider=p"), None);
    }

    fn v(text: &str) -> Option<Verdict> {
        parse(text).map(|(v, _)| v)
    }

    #[test]
    fn the_four_words_in_any_case() {
        assert_eq!(v("VERDICT: PASS"), Some(Verdict::Pass));
        assert_eq!(v("verdict: pass"), Some(Verdict::Pass));
        assert_eq!(v("Verdict: Passed"), Some(Verdict::Pass));
        assert_eq!(v("VERDICT: FAIL"), Some(Verdict::Fail));
        assert_eq!(v("Verdict: failed"), Some(Verdict::Fail));
        assert_eq!(v("VERDICT: FLAKY"), Some(Verdict::Flaky));
        assert_eq!(v("VERDICT: NOT PROVEN"), Some(Verdict::NotProven));
        assert_eq!(v("verdict: not proven"), Some(Verdict::NotProven));
        assert_eq!(v("VERDICT: NOT_PROVEN"), Some(Verdict::NotProven));
        assert_eq!(v("VERDICT: not-proven"), Some(Verdict::NotProven));
        assert_eq!(v("VERDICT = UNPROVEN"), Some(Verdict::NotProven));
    }

    #[test]
    fn markdown_around_the_line_is_ignored() {
        assert_eq!(v("**VERDICT: NOT PROVEN**"), Some(Verdict::NotProven));
        assert_eq!(v("**Verdict:** PASS"), Some(Verdict::Pass));
        assert_eq!(v("## Verdict: FAIL"), Some(Verdict::Fail));
        assert_eq!(v("- VERDICT: FLAKY (2 of 5 runs)"), Some(Verdict::Flaky));
        assert_eq!(v("> `VERDICT: PASS`"), Some(Verdict::Pass));
        assert_eq!(v("_Verdict_: **pass**"), Some(Verdict::Pass));
        let (_, line) = parse("**VERDICT: NOT PROVEN** — fixtures not reset").unwrap();
        assert_eq!(line, "VERDICT: NOT PROVEN — fixtures not reset");
    }

    #[test]
    fn trailing_text_after_the_word_is_kept_in_the_line() {
        let (verdict, line) = parse("VERDICT: PASS. TOTAL: 48/48").unwrap();
        assert_eq!(verdict, Verdict::Pass);
        assert_eq!(line, "VERDICT: PASS. TOTAL: 48/48");
        assert_eq!(v("VERDICT: PASS 48/48"), Some(Verdict::Pass));
        let long = format!("VERDICT: FAIL {}", "x".repeat(400));
        assert_eq!(parse(&long).unwrap().1.chars().count(), MAX_LINE);
    }

    #[test]
    fn prose_that_mentions_a_verdict_is_not_one() {
        assert_eq!(v("The iOS proof lane is still NOT PROVEN."), None);
        assert_eq!(
            v("The dev-client suite did not reset its Preview fixtures.\nThe iOS proof lane is still NOT PROVEN"),
            None
        );
        assert_eq!(v("All 48 tests PASS"), None);
        assert_eq!(v("The verdict is PASS"), None);
        assert_eq!(v("Verdict: still NOT PROVEN"), None);
        assert_eq!(v("VERDICT: PASSING"), None);
        assert_eq!(v("VERDICT: unknown"), None);
        assert_eq!(v("VERDICT PASS"), None);
        assert_eq!(v(""), None);
    }

    #[test]
    fn the_last_verdict_line_wins() {
        let text = "VERDICT: PASS\nthen the second run broke\nVERDICT: FLAKY";
        assert_eq!(v(text), Some(Verdict::Flaky));
        let text = "Verdict: FAIL\nfixed the fixture and re-ran\n**VERDICT: PASS**\n";
        assert_eq!(v(text), Some(Verdict::Pass));
        // An unreadable verdict line after a good one does not erase it.
        assert_eq!(
            v("VERDICT: NOT PROVEN\nVERDICT: maybe"),
            Some(Verdict::NotProven)
        );
    }

    #[test]
    fn words_round_trip() {
        for x in [
            Verdict::Pass,
            Verdict::Fail,
            Verdict::Flaky,
            Verdict::NotProven,
        ] {
            assert_eq!(Verdict::from_word(x.as_str()), Some(x));
        }
        assert_eq!(Verdict::from_word("not proven"), Some(Verdict::NotProven));
        assert_eq!(Verdict::from_word("maybe"), None);
    }
}
